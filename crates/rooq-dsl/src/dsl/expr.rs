//! Expressions, columns, conditions and ordering, and the operator traits
//! that build them.

use std::marker::PhantomData;
use std::ops::{BitAnd, BitOr, Not};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use postgres_types::{Json, ToSql};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::source::{PathLink, TableSource};
use crate::ident::quote_ident;
use crate::types::{ArrayElement, PgType};

/// A bound parameter value: anything `tokio-postgres` can send as a `$n`
/// parameter.
///
/// Rendering a statement returns its SQL text and the binds in parameter
/// order.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use rooq::prelude::*;
/// use rooq::dsl::Bind;
/// # use rooq_doc_schema::*;
///
/// let isbn: Bind = Arc::new("978-0-441-17271-9".to_string());
/// let (_sql, binds): (String, Vec<Bind>) =
///     rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.isbn.eq("978-0-441-17271-9")).render();
/// assert_eq!(binds.len(), 1);
/// # let _ = isbn;
/// ```
pub type Bind = Arc<dyn ToSql + Send + Sync>;

/// Accumulates SQL text, bind values and the implicit-join paths a query uses.
///
/// Every [`Render`] implementation writes into one. Statements create it;
/// you need it directly only to implement [`Render`] for your own SQL.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use rooq::dsl::RenderCtx;
///
/// let mut ctx = RenderCtx::new();
/// ctx.push("price > ");
/// ctx.bind(Arc::new(10_i32));
/// assert_eq!(ctx.sql, "price > $1");
/// assert_eq!(ctx.binds.len(), 1);
/// ```
#[derive(Default)]
pub struct RenderCtx {
    /// The SQL text rendered so far.
    pub sql: String,
    /// The bind values, in parameter order: `binds[0]` is `$1`.
    pub binds: Vec<Bind>,
    /// The implicit-join paths referenced so far, parents first.
    pub paths: Vec<&'static PathLink>,
    /// Render bind values inline as literals (used for view DDL).
    pub inline: bool,
    /// Subquery nesting: 0 for the top-level statement.
    pub depth: u32,
}

impl RenderCtx {
    /// An empty context.
    ///
    /// # Examples
    ///
    /// ```
    /// let ctx = rooq::dsl::RenderCtx::new();
    /// assert!(ctx.sql.is_empty() && ctx.binds.is_empty());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends raw SQL text, unescaped.
    ///
    /// # Examples
    ///
    /// ```
    /// let mut ctx = rooq::dsl::RenderCtx::new();
    /// ctx.push("now()");
    /// assert_eq!(ctx.sql, "now()");
    /// ```
    pub fn push(&mut self, s: &str) {
        self.sql.push_str(s);
    }

    /// Adds a bind value and appends its placeholder (`$1`, `$2`, …).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    ///
    /// let mut ctx = rooq::dsl::RenderCtx::new();
    /// ctx.push("SELECT ");
    /// ctx.bind(Arc::new(1_i32));
    /// ctx.push(", ");
    /// ctx.bind(Arc::new("two".to_string()));
    /// assert_eq!(ctx.sql, "SELECT $1, $2");
    /// ```
    pub fn bind(&mut self, value: Bind) {
        self.binds.push(value);
        self.sql.push('$');
        self.sql.push_str(&self.binds.len().to_string());
    }

    /// Renders a column reference (`qualifier.name`, quoted when needed) and
    /// records the source's path for joining.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::RenderCtx;
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// ctx.column(BOOK.author().name.source(), "name");
    /// assert_eq!(ctx.sql, "books_author.name");
    /// assert_eq!(ctx.paths.len(), 1);
    /// ```
    pub fn column(&mut self, source: TableSource, name: &str) {
        self.note_source(source);
        self.sql.push_str(&quote_ident(&source.qualifier()));
        self.sql.push('.');
        self.sql.push_str(&quote_ident(name));
    }

    /// Records the joins a reference to `source` needs, without rendering
    /// anything.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::RenderCtx;
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// ctx.note_source(BOOK.author().name.source());
    /// ctx.note_source(BOOK.author().email.source()); // same path: recorded once
    /// assert_eq!(ctx.paths.len(), 1);
    /// assert!(ctx.sql.is_empty());
    /// ```
    pub fn note_source(&mut self, source: TableSource) {
        if let Some(link) = source.path {
            self.note_path(link);
        }
    }

    fn note_path(&mut self, link: &'static PathLink) {
        if let Some(parent) = link.parent.path {
            self.note_path(parent);
        }
        if !self.paths.iter().any(|p| std::ptr::eq(*p, link)) {
            self.paths.push(link);
        }
    }

    /// Renders a nested scope (a subquery) with its own path set; binds stay
    /// shared so parameter numbers remain global. Returns the scope's SQL and paths.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use rooq::prelude::*;
    /// use rooq::dsl::RenderCtx;
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// ctx.push("SELECT ");
    /// ctx.bind(Arc::new(1_i32));
    /// let (sub, paths) = ctx.scope(|c| {
    ///     c.column(BOOK.author().name.source(), "name");
    ///     c.push(" = ");
    ///     c.bind(Arc::new("Ann".to_string()));
    /// });
    /// assert_eq!(sub, "books_author.name = $2");
    /// assert_eq!(paths.len(), 1);
    /// assert_eq!(ctx.sql, "SELECT $1");
    /// assert!(ctx.paths.is_empty());
    /// ```
    pub fn scope(&mut self, f: impl FnOnce(&mut RenderCtx)) -> (String, Vec<&'static PathLink>) {
        let outer_sql = std::mem::take(&mut self.sql);
        let outer_paths = std::mem::take(&mut self.paths);
        self.depth += 1;
        f(self);
        self.depth -= 1;
        let sql = std::mem::replace(&mut self.sql, outer_sql);
        let paths = std::mem::replace(&mut self.paths, outer_paths);
        (sql, paths)
    }
}

/// Renders the implicit joins for a set of paths (already parent-first),
/// appending them to `out`: `LEFT JOIN` for optional steps, `JOIN` otherwise.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::{RenderCtx, render_joins};
/// # use rooq_doc_schema::*;
///
/// let mut ctx = RenderCtx::new();
/// ctx.note_source(BOOK.author().name.source());
/// let mut from = String::from("public.books");
/// render_joins(&ctx.paths, &mut from);
/// assert_eq!(
///     from,
///     "public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id"
/// );
/// ```
pub fn render_joins(paths: &[&'static PathLink], out: &mut String) {
    for link in paths {
        let target = TableSource::of_path(link);
        let join = if target.is_optional() {
            "LEFT JOIN"
        } else {
            "JOIN"
        };
        out.push_str(&format!(" {join} {} ON {}", target.render_from(), link_on(link)));
    }
}

/// The join condition of one path step: `target.col = parent.col AND …`, plus
/// the target's soft-delete predicate (`AND target.deleted_at IS NULL`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::link_on;
/// # use rooq_doc_schema::*;
///
/// let link = BOOK.author().name.source().path.unwrap();
/// assert_eq!(link_on(link), "books_author.id = books.author_id");
/// ```
pub fn link_on(link: &'static PathLink) -> String {
    let qualifier = quote_ident(&TableSource::of_path(link).qualifier());
    let parent = quote_ident(&link.parent.qualifier());
    let mut on = link
        .on
        .iter()
        .map(|(p, t)| format!("{qualifier}.{} = {parent}.{}", quote_ident(t), quote_ident(p)))
        .collect::<Vec<_>>()
        .join(" AND ");
    // In ON, so an outer join stays outer.
    if let Some(sd) = link.soft_delete {
        on.push_str(&format!(" AND {qualifier}.{} IS NULL", quote_ident(sd)));
    }
    on
}

/// Anything that renders to SQL.
///
/// Implement it to plug SQL the DSL doesn't cover into a query, then wrap the
/// value with [`Field::from_render`] or [`Condition::from_render`]. Write
/// values with [`RenderCtx::bind`], never into the text.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use rooq::prelude::*;
/// use rooq::dsl::{Field, Render, RenderCtx};
/// # use rooq_doc_schema::*;
///
/// /// `now() - interval '<days> days'`, with the day count bound.
/// struct DaysAgo(i32);
///
/// impl Render for DaysAgo {
///     fn render(&self, ctx: &mut RenderCtx) {
///         ctx.push("now() - make_interval(days => ");
///         ctx.bind(Arc::new(self.0));
///         ctx.push(")");
///     }
/// }
///
/// let since: Field<DateTime<Utc>> = Field::from_render(Arc::new(DaysAgo(30)));
/// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.created_at.gt(since)).render();
/// assert_eq!(
///     sql,
///     "SELECT books.title FROM public.books WHERE books.created_at > now() - make_interval(days => $1)"
/// );
/// ```
pub trait Render: Send + Sync + 'static {
    /// Writes the SQL text into `ctx`, binding values with
    /// [`RenderCtx::bind`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{Render, RenderCtx};
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// BOOK.price.gt(Decimal::new(10_00, 2)).render(&mut ctx);
    /// assert_eq!(ctx.sql, "books.price > $1");
    /// ```
    fn render(&self, ctx: &mut RenderCtx);
}

/// A typed SQL expression: a [`Column`], a [`Field`], or an aliased one.
///
/// The operator traits ([`ExprOps`], [`TextOps`], [`ArrayOps`],
/// [`RangeOps`], [`JsonOps`]) are implemented for every `Expr` whose
/// [`Type`](Expr::Type) fits, so generic code can take any expression.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::Expr;
/// # use rooq_doc_schema::*;
///
/// fn present<E: Expr>(e: E) -> Condition {
///     e.is_not_null()
/// }
/// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(present(AUTHOR.email)).render();
/// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE authors.email IS NOT NULL");
/// ```
pub trait Expr: Render + Clone {
    /// The Rust type of the expression's value.
    type Type: PgType;
}

/// A column of a table source.
///
/// Generated table constants expose one per entity field (`BOOK.title` is a
/// `Column<String>`, `BOOK.author_id` a `Column<Option<i64>>`). Columns are
/// `Copy` and render as `qualifier.name`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::Column;
/// # use rooq_doc_schema::*;
///
/// let title: Column<String> = BOOK.title;
/// assert_eq!(format!("{title:?}"), "Column(books.title)");
/// ```
pub struct Column<T> {
    source: TableSource,
    name: &'static str,
    _t: PhantomData<fn() -> T>,
}

impl<T> Clone for Column<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Column<T> {}

impl<T> std::fmt::Debug for Column<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Column({}.{})", self.source.qualifier(), self.name)
    }
}

impl<T> Column<T> {
    /// A column named `name` of `source`. Generated code builds the table
    /// constants with it.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::{Column, TableSource};
    ///
    /// const TITLE: Column<String> = Column::new(TableSource::new("public", "books"), "title");
    /// assert_eq!(TITLE.name(), "title");
    /// ```
    pub const fn new(source: TableSource, name: &'static str) -> Self {
        Column {
            source,
            name,
            _t: PhantomData,
        }
    }

    /// The column's name.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq_doc_schema::*;
    /// assert_eq!(BOOK.author_id.name(), "author_id");
    /// ```
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The table source the column belongs to.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq_doc_schema::*;
    /// assert_eq!(BOOK.title.source().table, "books");
    /// assert_eq!(BOOK.author().name.source().qualifier(), "books_author");
    /// ```
    pub fn source(&self) -> TableSource {
        self.source
    }
}

impl<T: PgType> Render for Column<T> {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.column(self.source, self.name);
    }
}

impl<T: PgType> Expr for Column<T> {
    type Type = T;
}

/// A computed expression of type `T` (functions, raw SQL fragments).
///
/// Returned by the functions of this module ([`count`], [`lower`],
/// [`coalesce`](super::coalesce), [`case_when`](super::case_when), …). Comparisons take a `Field` wherever they
/// take a value of its type.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::Field;
/// # use rooq_doc_schema::*;
///
/// let title: Field<String> = lower(BOOK.title);
/// let (sql, _binds) = rooq::dsl::select(BOOK.id).from(BOOK).where_(title.eq("dune")).render();
/// assert_eq!(sql, "SELECT books.id FROM public.books WHERE lower(books.title) = $1");
/// ```
pub struct Field<T> {
    inner: Arc<dyn Render>,
    _t: PhantomData<fn() -> T>,
    /// The subquery of a `multiset(…)` field, for `.into_maps()` and friends.
    origin: Option<Arc<dyn super::multiset::MultisetSource>>,
}

impl<T> Clone for Field<T> {
    fn clone(&self) -> Self {
        Field {
            inner: self.inner.clone(),
            _t: PhantomData,
            origin: self.origin.clone(),
        }
    }
}

impl<T> Field<T> {
    /// A field rendered by `render` (used by typed JSON paths and extensions).
    /// See [`Render`] for a complete example.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use rooq::prelude::*;
    /// use rooq::dsl::{Field, Render, RenderCtx};
    ///
    /// struct Now;
    /// impl Render for Now {
    ///     fn render(&self, ctx: &mut RenderCtx) { ctx.push("now()") }
    /// }
    /// let now: Field<DateTime<Utc>> = Field::from_render(Arc::new(Now));
    /// # let _ = now;
    /// ```
    pub fn from_render(render: Arc<dyn Render>) -> Self {
        Field {
            inner: render,
            _t: PhantomData,
            origin: None,
        }
    }

    #[doc(hidden)] pub fn with_origin(mut self, origin: Arc<dyn super::multiset::MultisetSource>) -> Self {
        self.origin = Some(origin);
        self
    }

    #[doc(hidden)] pub fn origin(&self) -> Option<&Arc<dyn super::multiset::MultisetSource>> {
        self.origin.as_ref()
    }
}

impl<T: PgType> Render for Field<T> {
    fn render(&self, ctx: &mut RenderCtx) {
        self.inner.render(ctx);
    }
}

impl<T: PgType> Expr for Field<T> {
    type Type = T;
}

struct RawSql(String);
impl Render for RawSql {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push(&self.0);
    }
}

struct Call {
    name: &'static str,
    args: Vec<Arc<dyn Render>>,
}
impl Render for Call {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push(self.name);
        ctx.push("(");
        for (i, a) in self.args.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            a.render(ctx);
        }
        ctx.push(")");
    }
}

/// A raw SQL expression of a declared type. The text is not escaped, so it
/// must never contain user input; bind values through a [`Render`]
/// implementation instead.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let year = raw_field::<i32>("extract(year from books.created_at)::int4");
/// let (sql, _binds) = rooq::dsl::select((BOOK.title, year)).from(BOOK).render();
/// assert_eq!(sql, "SELECT books.title, extract(year from books.created_at)::int4 FROM public.books");
/// ```
pub fn raw_field<T: PgType>(sql: impl Into<String>) -> Field<T> {
    Field {
        inner: Arc::new(RawSql(sql.into())),
        _t: PhantomData,
        origin: None,
    }
}

/// `count(*)`: the number of rows (in the group).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(count()).from(BOOK).render();
/// assert_eq!(sql, "SELECT count(*) FROM public.books");
/// ```
pub fn count() -> Field<i64> {
    raw_field("count(*)")
}

/// `count(expr)`: counts the rows where `expr` is not null.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(count_of(BOOK.author_id)).from(BOOK).render();
/// assert_eq!(sql, "SELECT count(books.author_id) FROM public.books");
/// ```
pub fn count_of<E: Expr>(e: E) -> Field<i64> {
    Field {
        inner: Arc::new(Call {
            name: "count",
            args: vec![Arc::new(e)],
        }),
        _t: PhantomData,
        origin: None,
    }
}

/// `lower(expr)`: the text in lower case. Keeps the nullability of `expr`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.id).from(BOOK).where_(lower(BOOK.title).eq("dune")).render();
/// assert_eq!(sql, "SELECT books.id FROM public.books WHERE lower(books.title) = $1");
/// ```
pub fn lower<E: Expr>(e: E) -> Field<E::Type>
where
    E::Type: PgType<Base = String>,
{
    Field {
        inner: Arc::new(Call {
            name: "lower",
            args: vec![Arc::new(e)],
        }),
        _t: PhantomData,
        origin: None,
    }
}

/// `upper(expr)`: the text in upper case. Keeps the nullability of `expr`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(upper(AUTHOR.email)).from(AUTHOR).render();
/// assert_eq!(sql, "SELECT upper(authors.email) FROM public.authors");
/// ```
pub fn upper<E: Expr>(e: E) -> Field<E::Type>
where
    E::Type: PgType<Base = String>,
{
    Field {
        inner: Arc::new(Call {
            name: "upper",
            args: vec![Arc::new(e)],
        }),
        _t: PhantomData,
        origin: None,
    }
}

struct BindExpr(Bind);
impl Render for BindExpr {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.bind(self.0.clone());
    }
}

/// Converts a value or expression into an expression of type `T`.
///
/// Operators take `impl IntoExpr<T>`, so they accept a Rust value of type
/// `T` (bound as a parameter), a `&str` for text, or a column or field of
/// type `T` or `Option<T>`. Implemented for the built-in scalars, by
/// `#[derive(PgEnum)]` and friends, and with [`impl_value_expr!`](crate::impl_value_expr) for your
/// own value types.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let by_value = BOOK.price.gt(Decimal::new(10_00, 2));       // a bound Decimal
/// let by_column = BOOK.author_id.eq(AUTHOR.id);               // another column
/// let by_text = AUTHOR.name.eq("Ann");                        // &str for text
/// # let _ = (by_value, by_column, by_text);
/// ```
pub trait IntoExpr<T> {
    /// The expression to render: a bind for values, the expression itself
    /// for columns and fields.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::{IntoExpr, RenderCtx};
    ///
    /// let mut ctx = RenderCtx::new();
    /// IntoExpr::<i64>::into_render(42_i64).render(&mut ctx);
    /// assert_eq!(ctx.sql, "$1");
    /// ```
    fn into_render(self) -> Arc<dyn Render>;
}

/// A bound value: renders as the next `$n` placeholder.
///
/// # Examples
///
/// ```
/// use rooq::dsl::{RenderCtx, bind};
///
/// let mut ctx = RenderCtx::new();
/// ctx.push("SELECT ");
/// bind(42_i64).render(&mut ctx);
/// assert_eq!(ctx.sql, "SELECT $1");
/// ```
pub fn bind<T: ToSql + Send + Sync + 'static>(v: T) -> Arc<dyn Render> {
    Arc::new(BindExpr(Arc::new(v)))
}

impl<U: PgType> IntoExpr<U::Base> for Column<U> {
    fn into_render(self) -> Arc<dyn Render> {
        Arc::new(self)
    }
}

impl<U: PgType> IntoExpr<U::Base> for Field<U> {
    fn into_render(self) -> Arc<dyn Render> {
        self.inner
    }
}

/// Implements `IntoExpr<T>` and `IntoExpr<Option<T>>` for a value type. Used for
/// the built-in types here and by `#[derive(PgEnum)]`.
///
/// Use it for a hand-written column type (one that implements `ToSql` and
/// [`PgType`](crate::PgType) itself), so its values can be compared with
/// columns of that type. The derives already call it.
///
/// # Examples
///
/// ```
/// use rooq::dsl::{IntoExpr, RenderCtx};
/// # use bytes::BytesMut;
/// # use postgres_types::{IsNull, ToSql, Type, to_sql_checked};
///
/// /// An ISBN stored as `text`.
/// #[derive(Debug)]
/// pub struct Isbn(pub String);
/// # impl ToSql for Isbn {
/// #     fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, rooq::BoxError> {
/// #         self.0.to_sql(ty, out)
/// #     }
/// #     fn accepts(ty: &Type) -> bool { <String as ToSql>::accepts(ty) }
/// #     to_sql_checked!();
/// # }
///
/// rooq::impl_value_expr!(Isbn);
///
/// let mut ctx = RenderCtx::new();
/// IntoExpr::<Isbn>::into_render(Isbn("978-0-441-17271-9".into())).render(&mut ctx);
/// assert_eq!(ctx.sql, "$1");
/// ```
#[macro_export]
macro_rules! impl_value_expr {
    ($($t:ty),* $(,)?) => {$(
        impl $crate::dsl::IntoExpr<$t> for $t {
            fn into_render(self) -> ::std::sync::Arc<dyn $crate::dsl::Render> { $crate::dsl::bind(self) }
        }
        impl $crate::dsl::IntoExpr<::std::option::Option<$t>> for $t {
            fn into_render(self) -> ::std::sync::Arc<dyn $crate::dsl::Render> { $crate::dsl::bind(Some(self)) }
        }
    )*};
}

impl_value_expr!(
    bool,
    i16,
    i32,
    i64,
    f32,
    f64,
    String,
    Decimal,
    Uuid,
    NaiveDate,
    NaiveTime,
    NaiveDateTime,
    DateTime<Utc>,
    serde_json::Value,
);

impl IntoExpr<String> for &str {
    fn into_render(self) -> Arc<dyn Render> {
        bind(self.to_string())
    }
}
impl IntoExpr<Option<String>> for &str {
    fn into_render(self) -> Arc<dyn Render> {
        bind(Some(self.to_string()))
    }
}

impl<T: PgType> IntoExpr<Option<T>> for Option<T> {
    fn into_render(self) -> Arc<dyn Render> {
        bind(self)
    }
}

// One impl for `bytea` (`Vec<u8>`) and arrays (`Vec<T: ArrayElement>`): with
// `ArrayElement` in `rooq-types`, two impls would need `u8: !ArrayElement`,
// which coherence can't assume across crates.
impl<T> IntoExpr<Vec<T>> for Vec<T>
where
    Vec<T>: PgType,
{
    fn into_render(self) -> Arc<dyn Render> {
        bind(self)
    }
}
impl<T> IntoExpr<Option<Vec<T>>> for Vec<T>
where
    Vec<T>: PgType,
{
    fn into_render(self) -> Arc<dyn Render> {
        bind(Some(self))
    }
}

impl<T> IntoExpr<Json<T>> for Json<T>
where
    T: Serialize + DeserializeOwned + std::fmt::Debug + Send + Sync + 'static,
{
    fn into_render(self) -> Arc<dyn Render> {
        bind(self)
    }
}

/// A boolean condition. Conditions are values: they can be stored, combined
/// with `&`, `|`, `!` and reused.
///
/// Combinations are parenthesized, so the SQL always means what the Rust
/// expression says. `Debug` shows the SQL without bind values.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let affordable = BOOK.price.lt(Decimal::new(20_00, 2));
/// let anonymous = BOOK.author_id.is_null();
/// let cond = (affordable | anonymous) & !BOOK.title.like("Draft%");
/// assert_eq!(
///     format!("{cond:?}"),
///     "Condition(((books.price < $1 OR books.author_id IS NULL) AND NOT (books.title LIKE $2)))"
/// );
/// ```
#[derive(Clone)]
pub struct Condition(Arc<dyn Render>);



impl std::fmt::Debug for Condition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut ctx = RenderCtx::new();
        self.0.render(&mut ctx);
        write!(f, "Condition({})", ctx.sql)
    }
}

impl Render for Condition {
    fn render(&self, ctx: &mut RenderCtx) {
        self.0.render(ctx);
    }
}

impl Condition {
    /// A condition rendered by `r`, for SQL the DSL doesn't cover. See
    /// [`Render`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{Render, RenderCtx};
    /// # use rooq_doc_schema::*;
    ///
    /// /// `num_nonnulls(…) > 0` over the author's optional columns.
    /// struct HasContact;
    /// impl Render for HasContact {
    ///     fn render(&self, ctx: &mut RenderCtx) {
    ///         ctx.push("num_nonnulls(authors.email) > 0");
    ///     }
    /// }
    /// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR)
    ///     .where_(Condition::from_render(HasContact))
    ///     .render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE num_nonnulls(authors.email) > 0");
    /// ```
    pub fn from_render(r: impl Render) -> Self {
        Condition(Arc::new(r))
    }

    /// A raw SQL condition. The text is not escaped, so it must never contain
    /// user input.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let recent = Condition::raw("books.created_at > now() - interval '7 days'");
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(recent).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.created_at > now() - interval '7 days'");
    /// ```
    pub fn raw(sql: impl Into<String>) -> Self {
        Condition(Arc::new(RawSql(sql.into())))
    }

    /// `TRUE`: matches every row. A neutral start for conditions built in
    /// a loop.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let mut cond = Condition::true_();
    /// for tag in ["rust", "async"] {
    ///     cond = cond & BOOK.tags.contains([tag]);
    /// }
    /// assert_eq!(format!("{cond:?}"), "Condition(((TRUE AND books.tags @> $1) AND books.tags @> $2))");
    /// ```
    pub fn true_() -> Self {
        Self::raw("TRUE")
    }

    /// `FALSE`: matches no row.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert_eq!(format!("{:?}", Condition::false_()), "Condition(FALSE)");
    /// ```
    pub fn false_() -> Self {
        Self::raw("FALSE")
    }

    /// `(self AND other)`; the same as `self & other`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let cond = BOOK.price.gt(Decimal::new(10_00, 2)).and(BOOK.status.eq(BookStatus::Published));
    /// assert_eq!(format!("{cond:?}"), "Condition((books.price > $1 AND books.status = $2))");
    /// ```
    pub fn and(self, other: Condition) -> Condition {
        Condition(Arc::new(Combine {
            op: " AND ",
            parts: vec![self, other],
        }))
    }

    /// `(self OR other)`; the same as `self | other`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let cond = BOOK.author_id.is_null().or(BOOK.status.eq(BookStatus::Draft));
    /// assert_eq!(format!("{cond:?}"), "Condition((books.author_id IS NULL OR books.status = $1))");
    /// ```
    pub fn or(self, other: Condition) -> Condition {
        Condition(Arc::new(Combine {
            op: " OR ",
            parts: vec![self, other],
        }))
    }

    /// AND of all conditions; `TRUE` when empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let filters = vec![BOOK.price.gt(Decimal::new(10_00, 2)), BOOK.tags.contains(["rust"])];
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(Condition::all(filters)).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE (books.price > $1 AND books.tags @> $2)");
    /// assert_eq!(format!("{:?}", Condition::all([])), "Condition(TRUE)");
    /// ```
    pub fn all(conds: impl IntoIterator<Item = Condition>) -> Condition {
        let parts: Vec<_> = conds.into_iter().collect();
        if parts.is_empty() {
            Self::true_()
        } else {
            Condition(Arc::new(Combine { op: " AND ", parts }))
        }
    }

    /// OR of all conditions; `FALSE` when empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let words = ["rust", "async"];
    /// let any_word = Condition::any(words.map(|w| BOOK.title.ilike(format!("%{w}%"))));
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(any_word).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE (books.title ILIKE $1 OR books.title ILIKE $2)");
    /// ```
    pub fn any(conds: impl IntoIterator<Item = Condition>) -> Condition {
        let parts: Vec<_> = conds.into_iter().collect();
        if parts.is_empty() {
            Self::false_()
        } else {
            Condition(Arc::new(Combine { op: " OR ", parts }))
        }
    }
}

struct Combine {
    op: &'static str,
    parts: Vec<Condition>,
}
impl Render for Combine {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("(");
        for (i, p) in self.parts.iter().enumerate() {
            if i > 0 {
                ctx.push(self.op);
            }
            p.render(ctx);
        }
        ctx.push(")");
    }
}

struct Negate(Condition);
impl Render for Negate {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("NOT (");
        self.0.render(ctx);
        ctx.push(")");
    }
}

impl BitAnd for Condition {
    type Output = Condition;
    fn bitand(self, rhs: Condition) -> Condition {
        self.and(rhs)
    }
}
impl BitOr for Condition {
    type Output = Condition;
    fn bitor(self, rhs: Condition) -> Condition {
        self.or(rhs)
    }
}
impl Not for Condition {
    type Output = Condition;
    fn not(self) -> Condition {
        Condition(Arc::new(Negate(self)))
    }
}

struct Binary {
    lhs: Arc<dyn Render>,
    op: &'static str,
    rhs: Arc<dyn Render>,
}
impl Render for Binary {
    fn render(&self, ctx: &mut RenderCtx) {
        self.lhs.render(ctx);
        ctx.push(self.op);
        self.rhs.render(ctx);
    }
}

struct Postfix {
    expr: Arc<dyn Render>,
    op: &'static str,
}
impl Render for Postfix {
    fn render(&self, ctx: &mut RenderCtx) {
        self.expr.render(ctx);
        ctx.push(self.op);
    }
}

struct AnyOf {
    expr: Arc<dyn Render>,
    values: Bind,
    negated: bool,
}
impl Render for AnyOf {
    fn render(&self, ctx: &mut RenderCtx) {
        if self.negated {
            ctx.push("NOT (");
        }
        self.expr.render(ctx);
        ctx.push(" = ANY(");
        ctx.bind(self.values.clone());
        ctx.push(")");
        if self.negated {
            ctx.push(")");
        }
    }
}

fn binary<E: Expr>(lhs: &E, op: &'static str, rhs: Arc<dyn Render>) -> Condition {
    Condition(Arc::new(Binary {
        lhs: Arc::new(lhs.clone()),
        op,
        rhs,
    }))
}

/// Comparison operators for every typed expression. In the prelude.
///
/// The right-hand side is anything that converts into the expression's
/// non-null type ([`IntoExpr`]): a Rust value (bound as `$n`), a column or a
/// field. Comparing a nullable column with a value follows SQL: rows where
/// the column is NULL never match `eq` or `ne`; use
/// [`is_null`](ExprOps::is_null) or
/// [`is_not_distinct_from`](ExprOps::is_not_distinct_from) for those.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.title)
///     .from(BOOK)
///     .where_(BOOK.price.between(Decimal::new(5_00, 2), Decimal::new(20_00, 2)))
///     .order_by(BOOK.price.desc())
///     .render();
/// assert_eq!(
///     sql,
///     "SELECT books.title FROM public.books WHERE (books.price >= $1 AND books.price <= $2) ORDER BY books.price DESC"
/// );
/// ```
pub trait ExprOps: Expr {
    /// `expr = rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.isbn.eq("978-0-441-17271-9")).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.isbn = $1");
    /// ```
    fn eq(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " = ", rhs.into_render())
    }
    /// `expr <> rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.status.ne(BookStatus::Draft)).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.status <> $1");
    /// ```
    fn ne(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " <> ", rhs.into_render())
    }
    /// `expr < rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.price.lt(Decimal::new(10_00, 2))).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.price < $1");
    /// ```
    fn lt(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " < ", rhs.into_render())
    }
    /// `expr <= rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.price.le(Decimal::new(10_00, 2))).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.price <= $1");
    /// ```
    fn le(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " <= ", rhs.into_render())
    }
    /// `expr > rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.price.gt(Decimal::new(10_00, 2))).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.price > $1");
    /// ```
    fn gt(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " > ", rhs.into_render())
    }
    /// `expr >= rhs`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let since = "2024-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.created_at.ge(since)).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.created_at >= $1");
    /// ```
    fn ge(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " >= ", rhs.into_render())
    }
    /// `IS NOT DISTINCT FROM`: equality that treats NULLs as equal, so a
    /// NULL column compared with a NULL expression matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.author_id.is_not_distinct_from(7_i64)).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.author_id IS NOT DISTINCT FROM $1");
    /// ```
    fn is_not_distinct_from(&self, rhs: impl IntoExpr<<Self::Type as PgType>::Base>) -> Condition {
        binary(self, " IS NOT DISTINCT FROM ", rhs.into_render())
    }
    /// `expr IS NULL`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.author_id.is_null()).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.author_id IS NULL");
    /// ```
    fn is_null(&self) -> Condition {
        Condition(Arc::new(Postfix {
            expr: Arc::new(self.clone()),
            op: " IS NULL",
        }))
    }
    /// `expr IS NOT NULL`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.email.is_not_null()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE authors.email IS NOT NULL");
    /// ```
    fn is_not_null(&self) -> Condition {
        Condition(Arc::new(Postfix {
            expr: Arc::new(self.clone()),
            op: " IS NOT NULL",
        }))
    }
    /// `expr = ANY($1)` with one array parameter, so the statement text doesn't
    /// depend on the number of values (and prepared statements are reused).
    /// An empty list matches no row.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.id.in_([1_i64, 2, 3])).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.id = ANY($1)");
    /// ```
    fn in_<V>(&self, values: impl IntoIterator<Item = V>) -> Condition
    where
        V: Into<<Self::Type as PgType>::Base>,
        Vec<<Self::Type as PgType>::Base>: ToSql,
    {
        let v: Vec<<Self::Type as PgType>::Base> = values.into_iter().map(Into::into).collect();
        Condition(Arc::new(AnyOf {
            expr: Arc::new(self.clone()),
            values: Arc::new(v),
            negated: false,
        }))
    }
    /// `NOT (expr = ANY($1))`: the negation of [`in_`](ExprOps::in_). An
    /// empty list matches every row where `expr` is not NULL.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.status.not_in([BookStatus::Draft, BookStatus::OutOfPrint])).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE NOT (books.status = ANY($1))");
    /// ```
    fn not_in<V>(&self, values: impl IntoIterator<Item = V>) -> Condition
    where
        V: Into<<Self::Type as PgType>::Base>,
        Vec<<Self::Type as PgType>::Base>: ToSql,
    {
        let v: Vec<<Self::Type as PgType>::Base> = values.into_iter().map(Into::into).collect();
        Condition(Arc::new(AnyOf {
            expr: Arc::new(self.clone()),
            values: Arc::new(v),
            negated: true,
        }))
    }
    /// `(expr >= low AND expr <= high)`: both bounds included.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.price.between(Decimal::new(5_00, 2), Decimal::new(20_00, 2))).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE (books.price >= $1 AND books.price <= $2)");
    /// ```
    fn between(
        &self,
        low: impl IntoExpr<<Self::Type as PgType>::Base>,
        high: impl IntoExpr<<Self::Type as PgType>::Base>,
    ) -> Condition {
        let lo = binary(self, " >= ", low.into_render());
        let hi = binary(self, " <= ", high.into_render());
        lo & hi
    }
    /// Ascending `ORDER BY` item. A bare column passed to `order_by` sorts
    /// ascending too.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).order_by(BOOK.title.asc()).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books ORDER BY books.title");
    /// ```
    fn asc(&self) -> OrderItem {
        OrderItem {
            expr: Arc::new(self.clone()),
            desc: false,
            nulls: None,
        }
    }
    /// Descending `ORDER BY` item.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).order_by(BOOK.price.desc()).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books ORDER BY books.price DESC");
    /// ```
    fn desc(&self) -> OrderItem {
        OrderItem {
            expr: Arc::new(self.clone()),
            desc: true,
            nulls: None,
        }
    }
}

impl<E: Expr> ExprOps for E {}

/// Text operators, for expressions of type `String` or `Option<String>`.
/// In the prelude.
///
/// Patterns are bound as parameters. `%` and `_` in them are wildcards; escape
/// them with `\` to match them literally.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.title.like("Rust%")).render();
/// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.title LIKE $1");
/// ```
pub trait TextOps: Expr {
    /// `expr LIKE pattern`, case-sensitive.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.title.like("The %")).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.title LIKE $1");
    /// ```
    fn like(&self, pattern: impl Into<String>) -> Condition {
        binary(self, " LIKE ", bind(pattern.into()))
    }
    /// `expr ILIKE pattern`, case-insensitive.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.email.ilike("%@example.com")).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE authors.email ILIKE $1");
    /// ```
    fn ilike(&self, pattern: impl Into<String>) -> Condition {
        binary(self, " ILIKE ", bind(pattern.into()))
    }
}
impl<E: Expr> TextOps for E where E::Type: PgType<Base = String> {}

/// Array operators, for expressions of type `Vec<X>` (`X[]`). In the
/// prelude.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.tags.contains(["rust"])).render();
/// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.tags @> $1");
/// ```
pub trait ArrayOps<X: ArrayElement>: Expr {
    /// `col @> $1`: the array contains every one of `values`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.tags.contains(["rust", "async"])).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.tags @> $1");
    /// ```
    fn contains<V: Into<X>>(&self, values: impl IntoIterator<Item = V>) -> Condition {
        let v: Vec<X> = values.into_iter().map(Into::into).collect();
        binary(self, " @> ", bind(v))
    }
    /// `col && $1`: the array shares at least one element with `values`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.tags.overlaps(["rust", "go"])).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.tags && $1");
    /// ```
    fn overlaps<V: Into<X>>(&self, values: impl IntoIterator<Item = V>) -> Condition {
        let v: Vec<X> = values.into_iter().map(Into::into).collect();
        binary(self, " && ", bind(v))
    }
}
impl<X: ArrayElement, E: Expr> ArrayOps<X> for E where E::Type: PgType<Base = Vec<X>> {}

/// One `ORDER BY` item, made by [`ExprOps::asc`] or [`ExprOps::desc`]. A
/// column converts into an ascending item.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.title).from(BOOK)
///     .order_by(BOOK.price.desc().nulls_last())
///     .order_by(BOOK.title)
///     .render();
/// assert_eq!(sql, "SELECT books.title FROM public.books ORDER BY books.price DESC NULLS LAST, books.title");
/// ```
#[derive(Clone)]
pub struct OrderItem {
    expr: Arc<dyn Render>,
    desc: bool,
    nulls: Option<bool>,
}

impl OrderItem {
    /// `NULLS FIRST`: NULLs sort before other values (the default for
    /// `DESC`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).order_by(AUTHOR.email.asc().nulls_first()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors ORDER BY authors.email NULLS FIRST");
    /// ```
    pub fn nulls_first(mut self) -> Self {
        self.nulls = Some(true);
        self
    }
    /// `NULLS LAST`: NULLs sort after other values (the default for `ASC`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).order_by(AUTHOR.email.desc().nulls_last()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors ORDER BY authors.email DESC NULLS LAST");
    /// ```
    pub fn nulls_last(mut self) -> Self {
        self.nulls = Some(false);
        self
    }
}

impl Render for OrderItem {
    fn render(&self, ctx: &mut RenderCtx) {
        self.expr.render(ctx);
        if self.desc {
            ctx.push(" DESC");
        }
        match self.nulls {
            Some(true) => ctx.push(" NULLS FIRST"),
            Some(false) => ctx.push(" NULLS LAST"),
            None => {}
        }
    }
}

impl<T: PgType> From<Column<T>> for OrderItem {
    fn from(c: Column<T>) -> Self {
        c.asc()
    }
}

/// A SQL literal of type `T`, rendered inline (escaped). Use in view queries,
/// which can't carry bound parameters, and where PostgreSQL can't infer a
/// bound parameter's type (`jsonb_build_object`, `CASE` branches).
///
/// The value is rendered with `Display` and quoted as a string literal;
/// PostgreSQL casts it to the expected type.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, binds) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.title.ne(lit::<String>("it's"))).render();
/// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.title <> 'it''s'");
/// assert!(binds.is_empty());
/// ```
pub fn lit<T: PgType>(value: impl std::fmt::Display) -> Field<T> {
    raw_field(crate::ident::quote_literal(&value.to_string()))
}

/// Range operators (`int4range`, `tstzrange`, custom ranges), for
/// expressions of type `PgRange<X>`. In the prelude.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "reservations")]
/// # pub struct Reservation {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     pub seats: PgRange<i32>,
/// # }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
///
/// let wanted = PgRange::closed_open(10, 20);
/// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION)
///     .where_(RESERVATION.seats.overlaps_range(wanted))
///     .render();
/// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE reservations.seats && $1");
/// ```
pub trait RangeOps<X: crate::pgtypes::RangeSubtype>: Expr {
    /// `col @> $1::subtype`: the range contains the value. The value is cast
    /// to the element type so PostgreSQL picks the element form of `@>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reservations")]
    /// # pub struct Reservation {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub seats: PgRange<i32>,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION).where_(RESERVATION.seats.contains_value(12)).render();
    /// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE reservations.seats @> $1::integer");
    /// ```
    fn contains_value(&self, value: impl Into<X>) -> Condition {
        binary(
            self,
            " @> ",
            Arc::new(Cast {
                inner: bind(value.into()),
                ty: X::sql_type().to_string(),
            }),
        )
    }
    /// `col @> $1`: the range contains the other range.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reservations")]
    /// # pub struct Reservation {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub seats: PgRange<i32>,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION).where_(RESERVATION.seats.contains_range(PgRange::closed_open(10, 20))).render();
    /// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE reservations.seats @> $1");
    /// ```
    fn contains_range(&self, range: crate::pgtypes::PgRange<X>) -> Condition {
        binary(self, " @> ", bind(range))
    }
    /// `col && $1`: the ranges have a value in common.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reservations")]
    /// # pub struct Reservation {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub seats: PgRange<i32>,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION).where_(RESERVATION.seats.overlaps_range(PgRange::closed(10, 19))).render();
    /// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE reservations.seats && $1");
    /// ```
    fn overlaps_range(&self, range: crate::pgtypes::PgRange<X>) -> Condition {
        binary(self, " && ", bind(range))
    }
    /// `col -|- $1`: the ranges touch without overlapping.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reservations")]
    /// # pub struct Reservation {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub seats: PgRange<i32>,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION).where_(RESERVATION.seats.adjacent_to(PgRange::closed_open(20, 30))).render();
    /// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE reservations.seats -|- $1");
    /// ```
    fn adjacent_to(&self, range: crate::pgtypes::PgRange<X>) -> Condition {
        binary(self, " -|- ", bind(range))
    }
    /// `isempty(col)`: the range is empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reservations")]
    /// # pub struct Reservation {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub seats: PgRange<i32>,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Reservation]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(RESERVATION.id).from(RESERVATION).where_(RESERVATION.seats.is_empty_range()).render();
    /// assert_eq!(sql, "SELECT reservations.id FROM public.reservations WHERE isempty(reservations.seats)");
    /// ```
    fn is_empty_range(&self) -> Condition {
        Condition(Arc::new(Call {
            name: "isempty",
            args: vec![Arc::new(self.clone())],
        }))
    }
}
impl<X: crate::pgtypes::RangeSubtype, E: Expr> RangeOps<X> for E where
    E::Type: PgType<Base = crate::pgtypes::PgRange<X>>
{
}

/// A JSON object key or array index. `&'static str` keys and indexes are
/// inlined (they match expression indexes); `String` keys are bound, so a
/// runtime key can never inject SQL.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     pub attributes: JsonValue,
/// # }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
///
/// let size = PRODUCT.attributes.get_text("size");               // inlined literal
/// let first = PRODUCT.attributes.get(0);                         // inlined index
/// let custom = PRODUCT.attributes.get_text(String::from("size")); // bound
/// let (sql, _binds) = rooq::dsl::select((size, first, custom)).from(PRODUCT).render();
/// assert_eq!(
///     sql,
///     "SELECT (products.attributes ->> 'size'), (products.attributes -> 0), \
///      (products.attributes ->> $1::text) FROM public.products"
/// );
/// ```
pub trait JsonKey {
    /// The key as SQL: a literal, an index, or a `$n::text` bind.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::{JsonKey, RenderCtx};
    ///
    /// let mut ctx = RenderCtx::new();
    /// "size".render_key().render(&mut ctx);
    /// assert_eq!(ctx.sql, "'size'");
    /// ```
    fn render_key(self) -> Arc<dyn Render>;
}
impl JsonKey for &'static str {
    fn render_key(self) -> Arc<dyn Render> {
        Arc::new(RawSql(crate::ident::quote_literal(self)))
    }
}
impl JsonKey for String {
    fn render_key(self) -> Arc<dyn Render> {
        Arc::new(Cast {
            inner: bind(self),
            ty: "text".into(),
        })
    }
}
impl JsonKey for i32 {
    fn render_key(self) -> Arc<dyn Render> {
        Arc::new(RawSql(self.to_string()))
    }
}

struct Cast {
    inner: Arc<dyn Render>,
    ty: String,
}
impl Render for Cast {
    fn render(&self, ctx: &mut RenderCtx) {
        self.inner.render(ctx);
        ctx.push("::");
        ctx.push(&self.ty);
    }
}

struct Infix {
    lhs: Arc<dyn Render>,
    op: &'static str,
    rhs: Arc<dyn Render>,
}
impl Render for Infix {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("(");
        self.lhs.render(ctx);
        ctx.push(self.op);
        self.rhs.render(ctx);
        ctx.push(")");
    }
}

fn infix<T>(lhs: Arc<dyn Render>, op: &'static str, rhs: Arc<dyn Render>) -> Field<T> {
    Field {
        inner: Arc::new(Infix { lhs, op, rhs }),
        _t: PhantomData,
        origin: None,
    }
}

fn text_array(path: impl IntoIterator<Item = impl Into<String>>) -> Arc<dyn Render> {
    let v: Vec<String> = path.into_iter().map(Into::into).collect();
    Arc::new(Cast {
        inner: bind(v),
        ty: "text[]".into(),
    })
}

/// Dynamic JSON operators on `jsonb` columns. In the prelude.
/// Every extraction is nullable: a document may lack the key.
///
/// For columns with a known shape, the typed paths of
/// [`JsonFieldsOps::fields`](crate::json::JsonFieldsOps::fields) are checked
/// at compile time instead.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     pub attributes: JsonValue,
/// # }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
///
/// let red = PRODUCT.attributes.contains_json(serde_json::json!({"color": "red"}));
/// let (sql, _binds) = rooq::dsl::select(PRODUCT.attributes.get_text("size"))
///     .from(PRODUCT)
///     .where_(red)
///     .render();
/// assert_eq!(
///     sql,
///     "SELECT (products.attributes ->> 'size') FROM public.products WHERE products.attributes @> $1"
/// );
/// ```
pub trait JsonOps: Expr {
    /// `col -> k`: the value at key or index `k`, as `jsonb`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.attributes.get("dimensions")).from(PRODUCT).render();
    /// assert_eq!(sql, "SELECT (products.attributes -> 'dimensions') FROM public.products");
    /// ```
    fn get(&self, key: impl JsonKey) -> Field<Option<serde_json::Value>> {
        infix(Arc::new(self.clone()), " -> ", key.render_key())
    }
    /// `col ->> k`: the value at key or index `k`, as text.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.get_text("color").eq("red")).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE (products.attributes ->> 'color') = $1");
    /// ```
    fn get_text(&self, key: impl JsonKey) -> Field<Option<String>> {
        infix(Arc::new(self.clone()), " ->> ", key.render_key())
    }
    /// `col #> $1::text[]`: the value at a nested path, as `jsonb`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.attributes.path(["shipping", "carrier"])).from(PRODUCT).render();
    /// assert_eq!(sql, "SELECT (products.attributes #> $1::text[]) FROM public.products");
    /// ```
    fn path(
        &self,
        path: impl IntoIterator<Item = impl Into<String>>,
    ) -> Field<Option<serde_json::Value>> {
        infix(Arc::new(self.clone()), " #> ", text_array(path))
    }
    /// `col #>> $1::text[]`: the value at a nested path, as text.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.attributes.path_text(["shipping", "carrier"])).from(PRODUCT).render();
    /// assert_eq!(sql, "SELECT (products.attributes #>> $1::text[]) FROM public.products");
    /// ```
    fn path_text(
        &self,
        path: impl IntoIterator<Item = impl Into<String>>,
    ) -> Field<Option<String>> {
        infix(Arc::new(self.clone()), " #>> ", text_array(path))
    }
    /// `col @> $1`: the document contains `doc` (GIN-indexable).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.contains_json(serde_json::json!({"color": "red"}))).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @> $1");
    /// ```
    fn contains_json(&self, doc: serde_json::Value) -> Condition {
        binary(self, " @> ", bind(doc))
    }
    /// `col <@ $1`: the document is contained in `doc`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.contained_by(serde_json::json!({"color": "red", "size": "M"}))).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes <@ $1");
    /// ```
    fn contained_by(&self, doc: serde_json::Value) -> Condition {
        binary(self, " <@ ", bind(doc))
    }
    /// `col ? $1`: the top-level key exists.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.has_key("color")).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes ? $1");
    /// ```
    fn has_key(&self, key: impl Into<String>) -> Condition {
        binary(self, " ? ", bind(key.into()))
    }
    /// `col ?| $1::text[]`: any of the top-level keys exists.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.has_any_key(["color", "size"])).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes ?| $1::text[]");
    /// ```
    fn has_any_key(&self, keys: impl IntoIterator<Item = impl Into<String>>) -> Condition {
        binary(self, " ?| ", text_array(keys))
    }
    /// `col ?& $1::text[]`: all of the top-level keys exist.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.has_all_keys(["color", "size"])).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes ?& $1::text[]");
    /// ```
    fn has_all_keys(&self, keys: impl IntoIterator<Item = impl Into<String>>) -> Condition {
        binary(self, " ?& ", text_array(keys))
    }
    /// `col @? $1::jsonpath`: the SQL/JSON path returns an item. The path is
    /// bound, never inlined.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.path_exists("$.sizes[*] ? (@ == \"M\")")).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @? $1::text::jsonpath");
    /// ```
    fn path_exists(&self, jsonpath: impl Into<String>) -> Condition {
        binary(
            self,
            " @? ",
            Arc::new(Cast {
                inner: bind(jsonpath.into()),
                ty: "text::jsonpath".into(),
            }),
        )
    }
    /// `col @@ $1::jsonpath`: the SQL/JSON path predicate is true.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(PRODUCT.attributes.path_match("$.stock > 0")).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @@ $1::text::jsonpath");
    /// ```
    fn path_match(&self, jsonpath: impl Into<String>) -> Condition {
        binary(
            self,
            " @@ ",
            Arc::new(Cast {
                inner: bind(jsonpath.into()),
                ty: "text::jsonpath".into(),
            }),
        )
    }
    /// `jsonb_typeof(col)`: `object`, `array`, `string`, `number`, `boolean`
    /// or `null`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.attributes.json_type()).from(PRODUCT).render();
    /// assert_eq!(sql, "SELECT jsonb_typeof(products.attributes) FROM public.products");
    /// ```
    fn json_type(&self) -> Field<Option<String>> {
        Field {
            inner: Arc::new(Call {
                name: "jsonb_typeof",
                args: vec![Arc::new(self.clone())],
            }),
            _t: PhantomData,
            origin: None,
        }
    }
}
impl<E: Expr> JsonOps for E where E::Type: PgType<Base = serde_json::Value> {}

/// Builds the index-friendly form of a runtime list of JSON conditions:
/// equalities merge into one `@>` document, comparisons and existence checks
/// into one bound `@?` jsonpath.
///
/// Both forms can use a GIN index on the column, and keys and values are
/// bound, so filters built from user input are safe. Convert it with
/// [`into_condition`](JsonFilter::into_condition) or `.into()`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::JsonCmp;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     pub attributes: JsonValue,
/// # }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
///
/// let filter = JsonFilter::on(PRODUCT.attributes)
///     .eq(["color"], "red")
///     .eq(["shipping", "carrier"], "DHL")
///     .cmp(["stock"], JsonCmp::Gt, 0)
///     .exists(["sku"]);
/// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(filter.into()).render();
/// assert_eq!(
///     sql,
///     "SELECT products.id FROM public.products \
///      WHERE (products.attributes @> $1 AND products.attributes @? $2::text::jsonpath)"
/// );
/// // $1 = {"color": "red", "shipping": {"carrier": "DHL"}}
/// // $2 = '$ ? (@."stock" > 0 && exists(@."sku"))'
/// ```
#[derive(Clone)]
pub struct JsonFilter {
    column: Arc<dyn Render>,
    contains: serde_json::Map<String, serde_json::Value>,
    path: Vec<String>,
}

/// The comparison of a [`JsonFilter`] term, for [`JsonFilter::cmp`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     pub attributes: JsonValue,
/// # }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
///
/// use rooq::JsonCmp;
///
/// let low_stock = JsonFilter::on(PRODUCT.attributes).cmp(["stock"], JsonCmp::Le, 5);
/// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(low_stock.into()).render();
/// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @? $1::text::jsonpath");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonCmp {
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `!=`
    Ne,
}

impl JsonFilter {
    /// An empty filter on a `jsonb` column; it matches every row until terms
    /// are added.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(JsonFilter::on(PRODUCT.attributes).into()).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE TRUE");
    /// ```
    pub fn on<E: Expr>(column: E) -> Self
    where
        E::Type: PgType<Base = serde_json::Value>,
    {
        JsonFilter {
            column: Arc::new(column),
            contains: serde_json::Map::new(),
            path: Vec::new(),
        }
    }

    /// `path = value`, merged into the containment document. A later term
    /// on the same path replaces an earlier one.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(JsonFilter::on(PRODUCT.attributes).eq(["color"], "red").into()).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @> $1");
    /// ```
    pub fn eq<K: AsRef<str>>(
        mut self,
        path: impl IntoIterator<Item = K>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        let keys: Vec<String> = path.into_iter().map(|k| k.as_ref().to_string()).collect();
        let mut node = &mut self.contains;
        for (i, k) in keys.iter().enumerate() {
            if i + 1 == keys.len() {
                node.insert(k.clone(), value.into());
                break;
            }
            let next = node
                .entry(k.clone())
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            if !next.is_object() {
                *next = serde_json::Value::Object(Default::default());
            }
            node = next.as_object_mut().unwrap();
        }
        self
    }

    /// `path <op> value`, as a jsonpath predicate. Keys are escaped by
    /// jsonpath string rules and the whole path is bound.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// use rooq::JsonCmp;
    ///
    /// let heavy = JsonFilter::on(PRODUCT.attributes).cmp(["weight", "kg"], JsonCmp::Ge, 20);
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(heavy.into()).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @? $1::text::jsonpath");
    /// ```
    pub fn cmp<K: AsRef<str>>(
        mut self,
        path: impl IntoIterator<Item = K>,
        op: JsonCmp,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        let op = match op {
            JsonCmp::Lt => "<",
            JsonCmp::Le => "<=",
            JsonCmp::Gt => ">",
            JsonCmp::Ge => ">=",
            JsonCmp::Ne => "!=",
        };
        self.path
            .push(format!("{} {op} {}", jsonpath_of(path), value.into()));
        self
    }

    /// The key exists at `path`, as a jsonpath `exists(…)` predicate.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(JsonFilter::on(PRODUCT.attributes).exists(["shipping", "carrier"]).into()).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @? $1::text::jsonpath");
    /// ```
    pub fn exists<K: AsRef<str>>(mut self, path: impl IntoIterator<Item = K>) -> Self {
        self.path.push(format!("exists({})", jsonpath_of(path)));
        self
    }

    /// The filter as a condition: `col @> $1` for the equalities, `col @?
    /// $2::jsonpath` for the rest, joined with `AND`; `TRUE` when empty.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     pub attributes: JsonValue,
    /// # }
    /// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Product]; }
    ///
    /// let (sql, _binds) = rooq::dsl::select(PRODUCT.id).from(PRODUCT).where_(JsonFilter::on(PRODUCT.attributes).eq(["color"], "red").into_condition()).render();
    /// assert_eq!(sql, "SELECT products.id FROM public.products WHERE products.attributes @> $1");
    /// ```
    pub fn into_condition(self) -> Condition {
        let mut parts: Vec<Condition> = Vec::new();
        if !self.contains.is_empty() {
            let doc = serde_json::Value::Object(self.contains);
            parts.push(Condition(Arc::new(Binary {
                lhs: self.column.clone(),
                op: " @> ",
                rhs: bind(doc),
            })));
        }
        if !self.path.is_empty() {
            let p = format!("$ ? ({})", self.path.join(" && "));
            parts.push(Condition(Arc::new(Binary {
                lhs: self.column.clone(),
                op: " @? ",
                rhs: Arc::new(Cast {
                    inner: bind(p),
                    ty: "text::jsonpath".into(),
                }),
            })));
        }
        parts
            .into_iter()
            .reduce(|a, b| a & b)
            .unwrap_or_else(|| Condition(Arc::new(RawSql("TRUE".into()))))
    }
}

impl From<JsonFilter> for Condition {
    fn from(f: JsonFilter) -> Condition {
        f.into_condition()
    }
}

/// `@."a"."b"`, keys escaped by jsonpath string rules.
fn jsonpath_of<K: AsRef<str>>(path: impl IntoIterator<Item = K>) -> String {
    let mut s = String::from("@");
    for k in path {
        s.push('.');
        s.push_str(&serde_json::Value::String(k.as_ref().to_string()).to_string());
    }
    s
}
