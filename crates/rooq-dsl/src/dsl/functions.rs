//! SQL expressions beyond comparisons: `CASE`, JSON construction, `coalesce`,
//! aggregates with `FILTER`, casts and string concatenation.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq::dsl::{count_filter, select};
//! # use rooq_doc_schema::*;
//!
//! let published = count_filter(BOOK.status.eq(BookStatus::Published));
//! let (sql, _binds) = select((AUTHOR.name, published))
//!     .from(AUTHOR)
//!     .group_by(AUTHOR.name)
//!     .render();
//! assert_eq!(
//!     sql,
//!     "SELECT authors.name, count(*) FILTER (WHERE books.status = $1) FROM public.authors GROUP BY authors.name"
//! );
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use super::expr::{Condition, Expr, Field, IntoExpr, Render, RenderCtx};
use crate::ident::quote_literal;
use crate::types::PgType;

/// `CASE WHEN … THEN … [WHEN …] [ELSE …] END`, built by [`case_when`].
///
/// Add arms with [`when`](Case::when), then finish with
/// [`otherwise`](Case::otherwise) or [`end`](Case::end) to get a
/// [`Field`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::case_when;
/// # use rooq_doc_schema::*;
///
/// let label = case_when(BOOK.status.eq(BookStatus::Draft), lit::<String>("unpublished"))
///     .otherwise(BOOK.title);
/// let (sql, _binds) = rooq::dsl::select(label).from(BOOK).render();
/// assert_eq!(sql, "SELECT CASE WHEN books.status = $1 THEN 'unpublished' ELSE books.title END FROM public.books");
/// ```
pub struct Case<T> {
    arms: Vec<(Condition, Arc<dyn Render>)>,
    _t: PhantomData<fn() -> T>,
}

/// Starts a searched `CASE`: `case_when(c1, a).when(c2, b).otherwise(d)`.
/// The result is nullable: a `CASE` without `ELSE` (or with a NULL branch)
/// yields NULL.
///
/// Branch values may be expressions or Rust values (bound as parameters).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::case_when;
/// # use rooq_doc_schema::*;
///
/// let band = case_when(BOOK.price.lt(Decimal::new(10_00, 2)), lit::<String>("cheap"))
///     .when(BOOK.price.lt(Decimal::new(50_00, 2)), lit::<String>("regular"))
///     .otherwise(lit::<String>("premium"));
/// let (sql, binds) = rooq::dsl::select((BOOK.title, band)).from(BOOK).render();
/// assert_eq!(
///     sql,
///     "SELECT books.title, CASE WHEN books.price < $1 THEN 'cheap' \
///      WHEN books.price < $2 THEN 'regular' ELSE 'premium' END FROM public.books"
/// );
/// assert_eq!(binds.len(), 2);
/// ```
pub fn case_when<T: PgType>(cond: Condition, then: impl IntoExpr<T>) -> Case<T> {
    Case {
        arms: vec![(cond, then.into_render())],
        _t: PhantomData,
    }
}

impl<T: PgType> Case<T> {
    /// Another `WHEN … THEN …` arm, tried after the previous ones.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::case_when;
    /// # use rooq_doc_schema::*;
    ///
    /// let state = case_when::<String>(BOOK.status.eq(BookStatus::Draft), "draft")
    ///     .when(BOOK.status.eq(BookStatus::OutOfPrint), "gone")
    ///     .end();
    /// # let _ = state;
    /// ```
    pub fn when(mut self, cond: Condition, then: impl IntoExpr<T>) -> Self {
        self.arms.push((cond, then.into_render()));
        self
    }

    /// `ELSE expr END`: the value when no arm matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::case_when;
    /// # use rooq_doc_schema::*;
    ///
    /// let author = case_when(BOOK.author_id.is_null(), lit::<String>("anonymous"))
    ///     .otherwise(BOOK.author().name);
    /// let (sql, _binds) = rooq::dsl::select(author).from(BOOK).render();
    /// assert!(sql.starts_with("SELECT CASE WHEN books.author_id IS NULL THEN 'anonymous' ELSE books_author.name END"));
    /// ```
    pub fn otherwise(self, value: impl IntoExpr<T>) -> Field<Option<T>> {
        self.finish(Some(value.into_render()))
    }

    /// `END` without `ELSE`: NULL when no arm matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::case_when;
    /// # use rooq_doc_schema::*;
    ///
    /// let draft = case_when::<String>(BOOK.status.eq(BookStatus::Draft), "draft").end();
    /// let (sql, binds) = rooq::dsl::select(draft).from(BOOK).render();
    /// assert_eq!(sql, "SELECT CASE WHEN books.status = $1 THEN $2 END FROM public.books");
    /// assert_eq!(binds.len(), 2);
    /// ```
    pub fn end(self) -> Field<Option<T>> {
        self.finish(None)
    }

    fn finish(self, otherwise: Option<Arc<dyn Render>>) -> Field<Option<T>> {
        Field::from_render(Arc::new(CaseExpr {
            arms: self.arms,
            otherwise,
        }))
    }
}

struct CaseExpr {
    arms: Vec<(Condition, Arc<dyn Render>)>,
    otherwise: Option<Arc<dyn Render>>,
}

impl Render for CaseExpr {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("CASE");
        for (cond, then) in &self.arms {
            ctx.push(" WHEN ");
            cond.render(ctx);
            ctx.push(" THEN ");
            then.render(ctx);
        }
        if let Some(e) = &self.otherwise {
            ctx.push(" ELSE ");
            e.render(ctx);
        }
        ctx.push(" END");
    }
}

/// `jsonb_build_object('key', value, …)`, built by [`jsonb_object`].
///
/// Keys are rendered as literals. Values are any expressions; a bound
/// parameter has no type PostgreSQL can infer here (the function takes
/// `VARIADIC "any"`), so pass constants with [`lit`](super::lit) or
/// [`raw_field`](super::raw_field) rather than as Rust values.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::jsonb_object;
/// # use rooq_doc_schema::*;
///
/// let doc = jsonb_object().key("title", BOOK.title).key("price", BOOK.price).build();
/// let (sql, _binds) = rooq::dsl::select(doc).from(BOOK).render();
/// assert_eq!(sql, "SELECT jsonb_build_object('title', books.title, 'price', books.price) FROM public.books");
/// ```
#[derive(Clone, Default)]
pub struct JsonbObject {
    pairs: Vec<(String, Arc<dyn Render>)>,
}

/// Starts a `jsonb_build_object(…)`; add entries with [`JsonbObject::key`]
/// and finish with [`JsonbObject::build`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::jsonb_object;
/// # use rooq_doc_schema::*;
///
/// let author: rooq::dsl::Field<JsonValue> =
///     jsonb_object().key("name", AUTHOR.name).key("email", AUTHOR.email).build();
/// # let _ = author;
/// ```
pub fn jsonb_object() -> JsonbObject {
    JsonbObject::default()
}

impl JsonbObject {
    /// Adds `'key', value`. The key is rendered as an escaped literal.
    /// PostgreSQL limits a call to 50 entries.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{jsonb_object, lit};
    /// # use rooq_doc_schema::*;
    ///
    /// let doc = jsonb_object().key("kind", lit::<String>("book")).key("isbn", BOOK.isbn).build();
    /// let (sql, _binds) = rooq::dsl::select(doc).from(BOOK).render();
    /// assert_eq!(sql, "SELECT jsonb_build_object('kind', 'book', 'isbn', books.isbn) FROM public.books");
    /// ```
    pub fn key(mut self, key: &str, value: impl Render) -> Self {
        self.pairs.push((key.to_string(), Arc::new(value)));
        self
    }

    /// The object as a typed `jsonb` expression.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::jsonb_object;
    /// # use rooq_doc_schema::*;
    ///
    /// let doc = jsonb_object().key("id", BOOK.id).build();
    /// let (sql, _binds) = rooq::dsl::select(doc).from(BOOK).render();
    /// assert_eq!(sql, "SELECT jsonb_build_object('id', books.id) FROM public.books");
    /// ```
    pub fn build(self) -> Field<serde_json::Value> {
        Field::from_render(Arc::new(self))
    }
}

impl Render for JsonbObject {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("jsonb_build_object(");
        for (i, (k, v)) in self.pairs.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            ctx.push(&quote_literal(k));
            ctx.push(", ");
            v.render(ctx);
        }
        ctx.push(")");
    }
}

struct Call1 {
    name: &'static str,
    arg: Arc<dyn Render>,
}

impl Render for Call1 {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push(self.name);
        ctx.push("(");
        self.arg.render(ctx);
        ctx.push(")");
    }
}

/// `jsonb_agg(expr)`: the group's values as a JSON array, NULL for no rows.
///
/// Wrap it in [`coalesce`] with `lit::<JsonValue>("[]")` for an empty array
/// instead of NULL.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::{jsonb_agg, select};
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = select((BOOK.author_id, jsonb_agg(BOOK.title)))
///     .from(BOOK)
///     .group_by(BOOK.author_id)
///     .render();
/// assert_eq!(sql, "SELECT books.author_id, jsonb_agg(books.title) FROM public.books GROUP BY books.author_id");
/// ```
pub fn jsonb_agg<E: Expr>(e: E) -> Field<Option<serde_json::Value>> {
    Field::from_render(Arc::new(Call1 {
        name: "jsonb_agg",
        arg: Arc::new(e),
    }))
}

/// `jsonb_agg(DISTINCT expr)`: like [`jsonb_agg`], without duplicates.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::jsonb_agg_distinct;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(jsonb_agg_distinct(BOOK.status)).from(BOOK).render();
/// assert_eq!(sql, "SELECT jsonb_agg(DISTINCT books.status) FROM public.books");
/// ```
pub fn jsonb_agg_distinct<E: Expr>(e: E) -> Field<Option<serde_json::Value>> {
    Field::from_render(Arc::new(Call1 {
        name: "jsonb_agg",
        arg: Arc::new(Prefixed("DISTINCT ", Arc::new(e))),
    }))
}

struct Prefixed(&'static str, Arc<dyn Render>);

impl Render for Prefixed {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push(self.0);
        self.1.render(ctx);
    }
}

/// A call to a one-argument SQL function returning `T`:
/// `sql_fn::<String>("initcap", BOOK.title)`. The name is written as
/// given, so it must be a constant, never user input.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::sql_fn;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(sql_fn::<String>("initcap", BOOK.title)).from(BOOK).render();
/// assert_eq!(sql, "SELECT initcap(books.title) FROM public.books");
/// ```
pub fn sql_fn<T: PgType>(name: &'static str, arg: impl Render) -> Field<T> {
    Field::from_render(Arc::new(Call1 {
        name,
        arg: Arc::new(arg),
    }))
}

struct Coalesce {
    first: Arc<dyn Render>,
    fallback: Arc<dyn Render>,
}

impl Render for Coalesce {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("COALESCE(");
        self.first.render(ctx);
        ctx.push(", ");
        self.fallback.render(ctx);
        ctx.push(")");
    }
}

/// `COALESCE(expr, fallback)`: `expr` unless it is NULL.
///
/// The result has the non-null type of `expr`: `coalesce` of an
/// `Option<String>` column and a `&str` is a `Field<String>`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::coalesce;
/// # use rooq_doc_schema::*;
///
/// let email = coalesce(AUTHOR.email, "unknown"); // Field<String>
/// let (sql, binds) = rooq::dsl::select(email).from(AUTHOR).render();
/// assert_eq!(sql, "SELECT COALESCE(authors.email, $1) FROM public.authors");
/// assert_eq!(binds.len(), 1);
/// ```
pub fn coalesce<E: Expr>(
    e: E,
    fallback: impl IntoExpr<<E::Type as PgType>::Base>,
) -> Field<<E::Type as PgType>::Base> {
    Field::from_render(Arc::new(Coalesce {
        first: Arc::new(e),
        fallback: fallback.into_render(),
    }))
}

struct CountFilter(Condition);

impl Render for CountFilter {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("count(*) FILTER (WHERE ");
        self.0.render(ctx);
        ctx.push(")");
    }
}

/// `count(*) FILTER (WHERE cond)`: counts the group's rows matching `cond`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::count_filter;
/// # use rooq_doc_schema::*;
///
/// let drafts = count_filter(BOOK.status.eq(BookStatus::Draft));
/// let (sql, _binds) = rooq::dsl::select((count(), drafts)).from(BOOK).render();
/// assert_eq!(sql, "SELECT count(*), count(*) FILTER (WHERE books.status = $1) FROM public.books");
/// ```
pub fn count_filter(cond: Condition) -> Field<i64> {
    Field::from_render(Arc::new(CountFilter(cond)))
}

struct CastTo {
    inner: Arc<dyn Render>,
    ty: String,
}

impl Render for CastTo {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("(");
        self.inner.render(ctx);
        ctx.push(")::");
        ctx.push(&self.ty);
    }
}

struct Concat(Arc<dyn Render>, Arc<dyn Render>);

impl Render for Concat {
    fn render(&self, ctx: &mut RenderCtx) {
        // `concat` takes `"any"`: a bound value needs a type, so the operand
        // is cast (the receiver is an expression with a known type).
        ctx.push("concat(");
        self.0.render(ctx);
        ctx.push(", (");
        self.1.render(ctx);
        ctx.push(")::text)");
    }
}

/// Casts and string functions on any expression. In the prelude.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let (sql, _binds) = rooq::dsl::select(BOOK.price.cast_to::<String>()).from(BOOK).render();
/// assert_eq!(sql, "SELECT (books.price)::text FROM public.books");
/// ```
pub trait FunctionOps: Expr {
    /// `(expr)::type`, the type being `T`'s SQL type:
    /// `BOOK.price.cast_to::<String>()` renders `(books.price)::text`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let year = BOOK.created_at.cast_to::<NaiveDate>();
    /// let (sql, _binds) = rooq::dsl::select(year).from(BOOK).render();
    /// assert_eq!(sql, "SELECT (books.created_at)::date FROM public.books");
    /// ```
    fn cast_to<T: PgType>(&self) -> Field<T> {
        Field::from_render(Arc::new(CastTo {
            inner: Arc::new(self.clone()),
            ty: T::sql_type().to_string(),
        }))
    }

    /// `concat(expr, other)`. Unlike `||`, NULL operands count as empty
    /// strings, so the result is never NULL. `other` may be a text expression
    /// or a Rust string (bound and cast to `text`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let label = AUTHOR.name.concat(" <").concat(AUTHOR.email).concat(">");
    /// let (sql, binds) = rooq::dsl::select(label).from(AUTHOR).render();
    /// assert_eq!(
    ///     sql,
    ///     "SELECT concat(concat(concat(authors.name, ($1)::text), (authors.email)::text), ($2)::text) FROM public.authors"
    /// );
    /// assert_eq!(binds.len(), 2);
    /// ```
    fn concat(&self, other: impl IntoExpr<String>) -> Field<String>
    where
        Self::Type: PgType<Base = String>,
    {
        Field::from_render(Arc::new(Concat(
            Arc::new(self.clone()),
            other.into_render(),
        )))
    }
}

impl<E: Expr> FunctionOps for E {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsl::{lit, raw_field};

    fn sql(r: &impl Render) -> (String, usize) {
        let mut ctx = RenderCtx::new();
        r.render(&mut ctx);
        (ctx.sql, ctx.binds.len())
    }

    #[test]
    fn case_renders_arms_in_order() {
        let a: Field<Option<String>> = raw_field("a");
        let c = case_when::<String>(Condition::raw("x"), a.clone())
            .when(Condition::raw("y"), "lit")
            .otherwise(a);
        assert_eq!(
            sql(&c),
            ("CASE WHEN x THEN a WHEN y THEN $1 ELSE a END".into(), 1)
        );
        let e = case_when::<String>(Condition::raw("x"), lit::<String>("v")).end();
        assert_eq!(sql(&e).0, "CASE WHEN x THEN 'v' END");
    }

    #[test]
    fn json_object_quotes_keys() {
        let o = jsonb_object()
            .key("id", raw_field::<i64>("t.id"))
            .key("it's", lit::<String>("x"))
            .build();
        assert_eq!(
            sql(&o).0,
            "jsonb_build_object('id', t.id, 'it''s', 'x')"
        );
    }

    #[test]
    fn aggregates_casts_and_concat() {
        let agg = coalesce(jsonb_agg(raw_field::<i64>("t.id")), lit::<serde_json::Value>("[]"));
        assert_eq!(sql(&agg).0, "COALESCE(jsonb_agg(t.id), '[]')");
        assert_eq!(
            sql(&count_filter(Condition::raw("ok"))).0,
            "count(*) FILTER (WHERE ok)"
        );
        let d = jsonb_agg_distinct(sql_fn::<Option<String>>("initcap", raw_field::<String>("t.s")));
        assert_eq!(sql(&d).0, "jsonb_agg(DISTINCT initcap(t.s))");
        let c = raw_field::<Option<String>>("t.s").cast_to::<Option<serde_json::Value>>();
        assert_eq!(sql(&c).0, "(t.s)::jsonb");
        let s = raw_field::<Option<String>>("a").concat(lit::<String>(" (")).concat("z");
        assert_eq!(sql(&s), ("concat(concat(a, (' (')::text), ($1)::text)".into(), 1));
    }
}
