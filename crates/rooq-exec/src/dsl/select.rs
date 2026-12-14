//! `SELECT` queries: [`Select`] for a select list of columns and
//! expressions, [`SelectFrom`] for whole entities, and subquery helpers
//! ([`exists`], [`not_exists`], [`SubqueryOps`], [`Select::as_field`]).
//!
//! A query built from [`DslContext::select`] can run; one built from the
//! free function [`select`] has no context and is used as a subquery, or
//! rendered:
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::dsl::select;
//!
//! let (sql, binds) = select((BOOK.title, BOOK.author().name))
//!     .from(BOOK)
//!     .where_(BOOK.price.gt(Decimal::new(1000, 2)))
//!     .render();
//! assert_eq!(
//!     sql,
//!     "SELECT books.title, books_author.name FROM public.books \
//!      LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id \
//!      WHERE books.price > $1"
//! );
//! assert_eq!(binds.len(), 1);
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use tokio_postgres::Row;

use crate::dsl::{
    Bind, Condition, Expr, Field, FromTarget, OrderItem, PathLink, Render,
    RenderCtx, SelectItem, SelectList, Table, TableSource, link_on, render_joins,
};
use crate::entity::Entity;
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::record::RecordState;
use crate::types::PgType;

/// A select list of every column of an entity's table, decoded into the
/// entity struct: the list behind [`SelectFrom`].
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{EntityColumns, select};
///
/// let genres = select(EntityColumns::<Genre>::new(GENRE.source())).from(GENRE);
/// assert_eq!(genres.render().0, "SELECT genres.id, genres.name FROM public.genres");
/// ```
pub struct EntityColumns<E: Entity> {
    source: TableSource,
    _e: PhantomData<fn() -> E>,
}

impl<E: Entity> EntityColumns<E> {
    /// The columns of `E`, qualified by `source` (a table or an alias).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::EntityColumns;
    ///
    /// let all_genre_columns = EntityColumns::<Genre>::new(GENRE.source());
    /// ```
    pub fn new(source: TableSource) -> Self {
        EntityColumns {
            source,
            _e: PhantomData,
        }
    }
}

impl<E: Entity> SelectList for EntityColumns<E> {
    type Row = E;
    fn render_list(&self, ctx: &mut RenderCtx) {
        for (i, c) in E::META.columns.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            ctx.column(self.source, c.name);
        }
    }
    fn decode(row: &Row) -> Result<E> {
        E::from_row(row, 0)
    }
}

/// The kind of an explicit join: [`Select::join`] or [`Select::left_join`].
///
/// # Examples
///
/// ```
/// use rooq::dsl::JoinKind;
///
/// assert_ne!(JoinKind::Inner, JoinKind::Left);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// `JOIN`: only rows with a match.
    Inner,
    /// `LEFT JOIN`: every row of the left side, NULLs when there's no match.
    Left,
}

struct Join {
    kind: JoinKind,
    source: TableSource,
    on: Condition,
}

/// A `SELECT` statement with a typed select list `L`.
///
/// `L` is a column, a field, or a tuple of them; it fixes the row type that
/// [`fetch`](Self::fetch) decodes (`(String, Option<String>)` for
/// `(BOOK.title, BOOK.author().name)`). Build one with
/// [`DslContext::select`] to run it, or with [`select`] for a subquery. The
/// builder methods consume and return the query; clauses render in SQL order
/// whatever the call order.
///
/// Paths such as `BOOK.author().name` used anywhere in the query add the
/// joins they need (a `LEFT JOIN` when the foreign key is nullable). On a
/// `soft_delete` entity, soft-deleted rows are left out unless
/// [`with_deleted`](Self::with_deleted) is called.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let rows: Vec<(String, Option<String>)> = ctx
///     .select((BOOK.title, BOOK.author().name))
///     .from(BOOK)
///     .where_(BOOK.status.eq(BookStatus::Published))
///     .order_by(BOOK.title)
///     .limit(20)
///     .fetch()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct Select<L: SelectList> {
    ctx: Option<DslContext>,
    list: L,
    distinct: bool,
    /// `DISTINCT ON (…)` expressions.
    distinct_on: Vec<Arc<dyn Render>>,
    from: Option<TableSource>,
    joins: Vec<Join>,
    where_: Option<Condition>,
    group_by: Vec<Arc<dyn Render>>,
    having: Option<Condition>,
    order: Vec<OrderItem>,
    limit: Option<i64>,
    offset: Option<i64>,
    lock: Option<&'static str>,
    /// Raw predicates ANDed into `WHERE` (soft delete).
    filters: Vec<String>,
    /// `(bind, sql)`: the `FROM` source replaced by a subquery; `$as_of` in
    /// `sql` is the bind's placeholder (`as_of`).
    from_sql: Option<(Bind, String)>,
    /// `/* rooq:op=… */` leading comment.
    label: Option<String>,
    /// `partitions(require_key_filter)`: `(table, key column)` the `WHERE`
    /// must constrain.
    require_key: Option<(&'static str, &'static str)>,
    /// `read_from = "primary"` on a table this query reads.
    primary_only: bool,
    /// `#[rooq(skewed)]` columns of the tables read: a `WHERE` on one of them
    /// runs with `plan_cache_mode = force_custom_plan`.
    skewed: Vec<&'static str>,
    /// `.partitionwise()`.
    partitionwise: bool,
}

/// Starts a `SELECT` without a context: for subqueries
/// ([`exists`], [`multiset`](crate::dsl::multiset), `in_query`, …) and for
/// rendering. To run a query, start it with [`DslContext::select`].
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::select;
///
/// let (sql, _) = select(BOOK.title).from(BOOK).render();
/// assert_eq!(sql, "SELECT books.title FROM public.books");
/// ```
pub fn select<L: SelectList>(list: L) -> Select<L> {
    Select::new(None, list)
}

/// A join in progress, from [`Select::join`] or [`Select::left_join`];
/// finish it with [`on`](Self::on).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::select;
///
/// let query = select((BOOK.title, AUTHOR.name))
///     .from(BOOK)
///     .join(AUTHOR)
///     .on(BOOK.author_id.eq(AUTHOR.id));
/// assert_eq!(
///     query.render().0,
///     "SELECT books.title, authors.name FROM public.books JOIN public.authors ON books.author_id = authors.id"
/// );
/// ```
pub struct JoinBuilder<L: SelectList> {
    select: Select<L>,
    kind: JoinKind,
    source: TableSource,
    /// Soft-delete and tenant predicates on the joined table, ANDed into `ON`.
    extra: Vec<String>,
}

impl<L: SelectList> JoinBuilder<L> {
    /// The join condition; returns the query.
    ///
    /// On a `soft_delete` table, a `deleted_at IS NULL` predicate is added to
    /// the condition (see [`with_deleted`](Self::with_deleted)), and under
    /// `for_tenant` the tenant predicate too.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select((AUTHOR.name, BOOK.title))
    ///     .from(AUTHOR)
    ///     .left_join(BOOK)
    ///     .on(BOOK.author_id.eq(AUTHOR.id));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT authors.name, books.title FROM public.authors LEFT JOIN public.books ON books.author_id = authors.id"
    /// );
    /// ```
    pub fn on(mut self, cond: Condition) -> Select<L> {
        let on = self
            .extra
            .into_iter()
            .fold(cond, |c, e| {
                let e = e.strip_prefix(SOFT_DELETE_MARK).map(str::to_string).unwrap_or(e);
                c.and(Condition::raw(e))
            });
        self.select.joins.push(Join {
            kind: self.kind,
            source: self.source,
            on,
        });
        self.select
    }

    /// Includes the joined table's soft-deleted rows. Call it before
    /// [`on`](Self::on).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reviews", soft_delete)]
    /// # pub struct Review {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub book_id: i64,
    /// #     pub body: String,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Review]; }
    /// use rooq::dsl::select;
    ///
    /// let query = select((BOOK.title, REVIEW.body))
    ///     .from(BOOK)
    ///     .left_join(REVIEW)
    ///     .with_deleted()
    ///     .on(REVIEW.book_id.eq(BOOK.id));
    /// assert_eq!(query.render().0, "SELECT books.title, reviews.body FROM public.books LEFT JOIN public.reviews ON reviews.book_id = books.id");
    /// ```
    pub fn with_deleted(mut self) -> Self {
        self.extra.retain(|f| !f.starts_with(SOFT_DELETE_MARK));
        self
    }
}

impl<L: SelectList> Select<L> {
    pub(crate) fn new(ctx: Option<DslContext>, list: L) -> Self {
        Select {
            ctx,
            list,
            distinct: false,
            distinct_on: Vec::new(),
            from: None,
            joins: Vec::new(),
            where_: None,
            group_by: Vec::new(),
            having: None,
            order: Vec::new(),
            limit: None,
            offset: None,
            lock: None,
            filters: Vec::new(),
            from_sql: None,
            label: None,
            require_key: None,
            primary_only: false,
            skewed: Vec::new(),
            partitionwise: false,
        }
    }

    /// Enables partition-wise joins and aggregates for this statement:
    /// `enable_partitionwise_join` and `enable_partitionwise_aggregate` are
    /// set transaction-locally when it runs. The SQL text is unchanged.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let per_author: Vec<(Option<i64>, i64)> = ctx
    ///     .select((BOOK.author_id, count()))
    ///     .from(BOOK)
    ///     .group_by(BOOK.author_id)
    ///     .partitionwise()
    ///     .fetch()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn partitionwise(mut self) -> Self {
        self.partitionwise = true;
        self
    }

    /// Tags the statement with a leading `/* rooq:op=<label> */` comment, so
    /// it can be found in `pg_stat_activity`, logs and observers.
    ///
    /// Use stable values only, so each call site stays one prepared
    /// statement; `pg_stat_statements` ignores the comment when grouping.
    /// Characters other than ASCII letters, digits and `_-.:/=,` are dropped,
    /// and the label is cut at 120 characters.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select(BOOK.title).from(BOOK).label("books.list");
    /// assert_eq!(query.render().0, "/* rooq:op=books.list */ SELECT books.title FROM public.books");
    /// ```
    pub fn label(mut self, label: &str) -> Self {
        self.label = Some(sanitize_label(label));
        self
    }

    /// Includes soft-deleted rows of the `FROM` entity, which are left out by
    /// default. Call it after [`from`](Self::from).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reviews", soft_delete)]
    /// # pub struct Review {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub book_id: i64,
    /// #     pub body: String,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Review]; }
    /// use rooq::dsl::select;
    ///
    /// let default = select(REVIEW.body).from(REVIEW);
    /// assert_eq!(default.render().0, "SELECT reviews.body FROM public.reviews WHERE reviews.deleted_at IS NULL");
    /// let all = select(REVIEW.body).from(REVIEW).with_deleted();
    /// assert_eq!(all.render().0, "SELECT reviews.body FROM public.reviews");
    /// ```
    pub fn with_deleted(mut self) -> Self {
        self.filters.retain(|f| !f.starts_with(SOFT_DELETE_MARK));
        self
    }

    /// Only soft-deleted rows of the `FROM` entity. Call it after
    /// [`from`](Self::from).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reviews", soft_delete)]
    /// # pub struct Review {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub book_id: i64,
    /// #     pub body: String,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Review]; }
    /// use rooq::dsl::select;
    ///
    /// let deleted = select(REVIEW.body).from(REVIEW).only_deleted();
    /// assert_eq!(deleted.render().0, "SELECT reviews.body FROM public.reviews WHERE reviews.deleted_at IS NOT NULL");
    /// ```
    pub fn only_deleted(mut self) -> Self {
        for f in &mut self.filters {
            if let Some(rest) = f.strip_prefix(SOFT_DELETE_MARK) {
                *f = format!(
                    "{SOFT_DELETE_MARK}{}",
                    rest.replace(" IS NULL", " IS NOT NULL")
                );
            }
        }
        self
    }

    /// `(schema, table)` when the query reads one whole table: no filter, join,
    /// grouping, limit or subquery source (the count estimate uses `reltuples`).
    pub(crate) fn plain_table(&self) -> Option<(&'static str, &'static str)> {
        let from = self.from?;
        let plain = self.where_.is_none()
            && self.filters.is_empty()
            && self.joins.is_empty()
            && self.from_sql.is_none()
            && self.group_by.is_empty()
            && self.having.is_none()
            && self.limit.is_none()
            && self.offset.is_none()
            && !self.distinct
            && self.distinct_on.is_empty()
            && from.path.is_none();
        plain.then_some((from.schema, from.table))
    }

    pub(crate) fn with_from_subquery(mut self, bind: Bind, sql: String) -> Self {
        self.from_sql = Some((bind, sql));
        self
    }

    /// `SELECT DISTINCT`: removes duplicate rows.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let statuses = select(BOOK.status).distinct().from(BOOK);
    /// assert_eq!(statuses.render().0, "SELECT DISTINCT books.status FROM public.books");
    /// ```
    pub fn distinct(mut self) -> Self {
        self.distinct = true;
        self
    }

    /// `DISTINCT ON (expr, …)`: one row per distinct value, the first in
    /// `ORDER BY` order. PostgreSQL requires `ORDER BY` to start with the same
    /// expressions. Call once per expression. Takes precedence over
    /// [`distinct`](Self::distinct).
    ///
    /// # Examples
    ///
    /// The newest book of each author:
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let newest = select((BOOK.author_id, BOOK.title))
    ///     .distinct_on(BOOK.author_id)
    ///     .from(BOOK)
    ///     .order_by(BOOK.author_id)
    ///     .order_by(BOOK.created_at.desc());
    /// assert_eq!(
    ///     newest.render().0,
    ///     "SELECT DISTINCT ON (books.author_id) books.author_id, books.title FROM public.books \
    ///      ORDER BY books.author_id, books.created_at DESC"
    /// );
    /// ```
    pub fn distinct_on(mut self, expr: impl Render) -> Self {
        self.distinct_on.push(Arc::new(expr));
        self
    }

    /// The `FROM` clause: a table, or a relationship path (see
    /// [`FromTarget`]).
    ///
    /// At the top level, a path reads from its root table joined along the
    /// path. In a subquery, a path is correlated with the outer query's row:
    /// `select(AUTHOR.books().title).from(AUTHOR.books())` inside a query on
    /// `AUTHOR` reads that author's books. On a `soft_delete` entity, a
    /// `deleted_at IS NULL` filter is added; under `for_tenant`, the tenant
    /// predicate too.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let titles = select(AUTHOR.books().title).from(AUTHOR.books());
    /// assert_eq!(
    ///     titles.render().0,
    ///     "SELECT authors_books.title FROM public.authors \
    ///      JOIN public.books AS authors_books ON authors_books.author_id = authors.id"
    /// );
    /// ```
    pub fn from<T: FromTarget>(mut self, table: T) -> Self {
        let source = table.query_source();
        self.from = Some(source);
        let meta = <T::Entity as crate::entity::Entity>::META;
        if let Some(col) = meta.soft_delete {
            if source.path.is_none() {
                self.filters
                    .push(soft_delete_filter(&source.qualifier(), col));
            }
        }
        if let Some(col) = meta.require_partition_key {
            self.require_key = Some((meta.table, col));
        }
        self.primary_only |= meta.read_from == Some("primary");
        self.skewed
            .extend(meta.columns.iter().filter(|c| c.skewed).map(|c| c.name));
        // TenantFilter: under `for_tenant`, the tenant predicate is also
        // spelled out, so plans and partition pruning don't depend on RLS.
        if source.path.is_none() {
            if let Some(f) = self.tenant_filter(meta, &source) {
                self.filters.push(f);
            }
        }
        self
    }

    /// Whether the `WHERE` constrains a `#[rooq(skewed)]` column.
    fn filters_skewed(&self) -> bool {
        if self.skewed.is_empty() {
            return false;
        }
        let mut c = RenderCtx::new();
        if let Some(w) = &self.where_ {
            w.render(&mut c);
        }
        self.skewed.iter().any(|col| c.sql.contains(&quote_ident(col)))
    }

    /// `Error::MissingPartitionKey` when a `require_key_filter` table has no
    /// predicate on its partition key.
    fn check_partition_key(&self) -> Result<()> {
        let Some((table, col)) = self.require_key else {
            return Ok(());
        };
        let mut c = RenderCtx::new();
        if let Some(w) = &self.where_ {
            w.render(&mut c);
        }
        if c.sql.contains(&quote_ident(col)) {
            Ok(())
        } else {
            Err(Error::MissingPartitionKey {
                table: table.to_string(),
                column: col.to_string(),
            })
        }
    }

    /// Starts an explicit inner `JOIN`; finish it with
    /// [`on`](JoinBuilder::on).
    ///
    /// Relationship paths (`BOOK.author().name`) usually make explicit joins
    /// unnecessary; use one to join on a condition no relationship declares.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select((BOOK.title, AUTHOR.name))
    ///     .from(BOOK)
    ///     .join(AUTHOR)
    ///     .on(BOOK.author_id.eq(AUTHOR.id));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT books.title, authors.name FROM public.books JOIN public.authors ON books.author_id = authors.id"
    /// );
    /// ```
    pub fn join<T: Table>(self, table: T) -> JoinBuilder<L> {
        self.join_kind(table, JoinKind::Inner)
    }

    /// Starts an explicit `LEFT JOIN`; finish it with
    /// [`on`](JoinBuilder::on). Columns of the joined table are NULL for rows
    /// without a match, so select them through nullable types.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select((AUTHOR.name, BOOK.title))
    ///     .from(AUTHOR)
    ///     .left_join(BOOK)
    ///     .on(BOOK.author_id.eq(AUTHOR.id));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT authors.name, books.title FROM public.authors LEFT JOIN public.books ON books.author_id = authors.id"
    /// );
    /// ```
    pub fn left_join<T: Table>(self, table: T) -> JoinBuilder<L> {
        self.join_kind(table, JoinKind::Left)
    }

    fn join_kind<T: Table>(self, table: T, kind: JoinKind) -> JoinBuilder<L> {
        let source = table.source();
        let meta = <T::Entity as crate::entity::Entity>::META;
        let mut extra = Vec::new();
        if let Some(col) = meta.soft_delete {
            extra.push(soft_delete_filter(&source.qualifier(), col));
        }
        if let Some(f) = self.tenant_filter(meta, &source) {
            extra.push(f);
        }
        JoinBuilder {
            select: self,
            kind,
            source,
            extra,
        }
    }

    /// `<qualifier>.<tenant> = current_setting(…)::<type>` under `for_tenant`.
    fn tenant_filter(
        &self,
        meta: &'static crate::meta::EntityMeta,
        source: &TableSource,
    ) -> Option<String> {
        let col = meta.tenant_column?;
        let setting = self
            .ctx
            .as_ref()
            .and_then(|c| c.tenant_setting.as_deref())
            .unwrap_or(crate::ops::DEFAULT_TENANT_SETTING);
        let set = self
            .ctx
            .as_ref()
            .is_some_and(|c| c.settings().iter().any(|(n, _)| n == setting));
        let c = meta.column(col)?;
        set.then(|| {
            format!(
                "{}.{} = current_setting({})::{}",
                quote_ident(&source.qualifier()),
                quote_ident(col),
                crate::ident::quote_literal(setting),
                (c.sql_type)()
            )
        })
    }

    /// Sets the `WHERE` condition; calling it again ANDs the conditions.
    ///
    /// Values in conditions are bound as `$n` parameters, never spliced into
    /// the SQL text.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let (sql, binds) = select(BOOK.title)
    ///     .from(BOOK)
    ///     .where_(BOOK.status.eq(BookStatus::Published))
    ///     .where_(BOOK.price.lt(Decimal::new(2000, 2)))
    ///     .render();
    /// assert_eq!(
    ///     sql,
    ///     "SELECT books.title FROM public.books WHERE (books.status = $1 AND books.price < $2)"
    /// );
    /// assert_eq!(binds.len(), 2);
    /// ```
    pub fn where_(mut self, cond: Condition) -> Self {
        self.where_ = Some(match self.where_.take() {
            Some(prev) => prev & cond,
            None => cond,
        });
        self
    }

    /// Adds an expression to `GROUP BY`; call once per expression.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let per_author = select((BOOK.author_id, count())).from(BOOK).group_by(BOOK.author_id);
    /// assert_eq!(
    ///     per_author.render().0,
    ///     "SELECT books.author_id, count(*) FROM public.books GROUP BY books.author_id"
    /// );
    /// ```
    pub fn group_by(mut self, expr: impl Render) -> Self {
        self.group_by.push(Arc::new(expr));
        self
    }

    /// Sets the `HAVING` condition, filtering groups. Unlike
    /// [`where_`](Self::where_), calling it again replaces the condition.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let prolific = select((BOOK.author_id, count()))
    ///     .from(BOOK)
    ///     .group_by(BOOK.author_id)
    ///     .having(count().gt(2));
    /// assert_eq!(
    ///     prolific.render().0,
    ///     "SELECT books.author_id, count(*) FROM public.books GROUP BY books.author_id HAVING count(*) > $1"
    /// );
    /// ```
    pub fn having(mut self, cond: Condition) -> Self {
        self.having = Some(cond);
        self
    }

    /// Adds a sort key to `ORDER BY`: a column (ascending), or an expression's
    /// `.asc()` / `.desc()`. Call once per key, most significant first.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select(BOOK.title).from(BOOK).order_by(BOOK.price.desc()).order_by(BOOK.title);
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT books.title FROM public.books ORDER BY books.price DESC, books.title"
    /// );
    /// ```
    pub fn order_by(mut self, item: impl Into<OrderItem>) -> Self {
        self.order.push(item.into());
        self
    }

    /// `LIMIT n`: at most `n` rows. The number is part of the SQL text, not a
    /// bind.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let page = select(BOOK.title).from(BOOK).order_by(BOOK.title).limit(10).offset(20);
    /// assert_eq!(
    ///     page.render().0,
    ///     "SELECT books.title FROM public.books ORDER BY books.title LIMIT 10 OFFSET 20"
    /// );
    /// ```
    pub fn limit(mut self, n: i64) -> Self {
        self.limit = Some(n);
        self
    }

    /// `OFFSET n`: skips the first `n` rows. The number is part of the SQL
    /// text, not a bind.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let third_page = select(BOOK.title).from(BOOK).order_by(BOOK.id).limit(25).offset(50);
    /// assert!(third_page.render().0.ends_with("LIMIT 25 OFFSET 50"));
    /// ```
    pub fn offset(mut self, n: i64) -> Self {
        self.offset = Some(n);
        self
    }

    /// `FOR UPDATE`: locks the selected rows until the transaction ends. The
    /// query always runs on the primary, even with read replicas.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select(BOOK.id).from(BOOK).where_(BOOK.status.eq(BookStatus::Draft)).for_update();
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT books.id FROM public.books WHERE books.status = $1 FOR UPDATE"
    /// );
    /// ```
    pub fn for_update(mut self) -> Self {
        self.lock = Some("FOR UPDATE");
        self
    }

    /// `FOR UPDATE SKIP LOCKED`: locks the selected rows, skipping rows other
    /// transactions hold; the usual way to claim work from a queue table.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let next = select(BOOK.id).from(BOOK).limit(1).for_update_skip_locked();
    /// assert_eq!(next.render().0, "SELECT books.id FROM public.books LIMIT 1 FOR UPDATE SKIP LOCKED");
    /// ```
    pub fn for_update_skip_locked(mut self) -> Self {
        self.lock = Some("FOR UPDATE SKIP LOCKED");
        self
    }

    /// `FOR NO KEY UPDATE`: a weaker row lock that doesn't block inserts of
    /// rows referencing the locked ones.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select(BOOK.id).from(BOOK).for_no_key_update();
    /// assert_eq!(query.render().0, "SELECT books.id FROM public.books FOR NO KEY UPDATE");
    /// ```
    pub fn for_no_key_update(mut self) -> Self {
        self.lock = Some("FOR NO KEY UPDATE");
        self
    }

    /// `FOR SHARE`: a shared row lock; other transactions can read and
    /// share-lock the rows but not change them.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let query = select(BOOK.id).from(BOOK).for_share();
    /// assert_eq!(query.render().0, "SELECT books.id FROM public.books FOR SHARE");
    /// ```
    pub fn for_share(mut self) -> Self {
        self.lock = Some("FOR SHARE");
        self
    }

    /// Renders the statement: SQL text with `$n` placeholders, and the binds
    /// in placeholder order.
    ///
    /// Nothing is sent to the database. Useful in tests, for logging, or to
    /// run the SQL elsewhere.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let (sql, binds) = select(BOOK.title).from(BOOK).where_(BOOK.isbn.eq("978-0441013593")).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.isbn = $1");
    /// assert_eq!(binds.len(), 1);
    /// ```
    pub fn render(&self) -> (String, Vec<Bind>) {
        let mut ctx = RenderCtx::new();
        self.render_into(&mut ctx);
        (ctx.sql, ctx.binds)
    }

    pub(super) fn render_into(&self, ctx: &mut RenderCtx) {
        self.render_into_list(ctx, None);
    }

    /// Renders with `list` in place of the select list, when given.
    pub(super) fn render_into_list(&self, ctx: &mut RenderCtx, list_override: Option<&Arc<dyn Render>>) {
        // Every clause renders into the shared context so that binds are numbered
        // in text order and implicit-join paths are collected from all clauses;
        // the statement is assembled afterwards, with the joins after FROM.
        let start_paths = ctx.paths.len();
        let take = |ctx: &mut RenderCtx, f: &dyn Fn(&mut RenderCtx)| {
            let outer = std::mem::take(&mut ctx.sql);
            f(ctx);
            std::mem::replace(&mut ctx.sql, outer)
        };
        let distinct_on: Vec<String> = self
            .distinct_on
            .iter()
            .map(|e| take(ctx, &|c| e.render(c)))
            .collect();
        let list = take(ctx, &|c| match list_override {
            Some(o) => o.render(c),
            None => self.list.render_list(c),
        });
        let joins: Vec<String> = self
            .joins
            .iter()
            .map(|j| {
                let on = take(ctx, &|c| j.on.render(c));
                let kw = match j.kind {
                    JoinKind::Inner => "JOIN",
                    JoinKind::Left => "LEFT JOIN",
                };
                format!(" {kw} {} ON {on}", j.source.render_from())
            })
            .collect();
        let mut where_ = self.where_.as_ref().map(|w| take(ctx, &|c| w.render(c)));
        if !self.filters.is_empty() {
            let mut parts: Vec<String> = self
                .filters
                .iter()
                .map(|f| f.trim_start_matches(SOFT_DELETE_MARK).to_string())
                .collect();
            if let Some(w) = where_.take() {
                parts.insert(0, format!("({w})"));
            }
            where_ = Some(parts.join(" AND "));
        }
        let from_sql = self.from_sql.as_ref().map(|(b, sql)| {
            let n = take(ctx, &|c| c.bind(b.clone()));
            sql.replace("$as_of", &n)
        });
        let group: Vec<String> = self
            .group_by
            .iter()
            .map(|g| take(ctx, &|c| g.render(c)))
            .collect();
        let having = self.having.as_ref().map(|h| take(ctx, &|c| h.render(c)));
        let order: Vec<String> = self
            .order
            .iter()
            .map(|o| take(ctx, &|c| o.render(c)))
            .collect();
        let mut paths: Vec<_> = ctx.paths.drain(start_paths..).collect();
        // `FROM` a path: its steps are read here, not joined again.
        let mut from_path: Option<String> = None;
        if let Some(last) = self.from.and_then(|f| f.path) {
            let mut chain = vec![last];
            while let Some(parent) = chain[chain.len() - 1].parent.path {
                chain.push(parent);
            }
            chain.reverse();
            paths.retain(|p| !chain.iter().any(|c| std::ptr::eq(*c, *p)));
            let joins = |steps: &[&'static PathLink]| {
                steps
                    .iter()
                    .map(|l| {
                        format!(
                            " JOIN {} ON {}",
                            TableSource::of_path(l).render_from(),
                            link_on(l)
                        )
                    })
                    .collect::<String>()
            };
            if ctx.depth > 0 {
                // Correlated: the first step's condition refers to the outer table.
                let first = chain[0];
                from_path = Some(format!(
                    "{}{}",
                    TableSource::of_path(first).render_from(),
                    joins(&chain[1..])
                ));
                let corr = link_on(first);
                where_ = Some(match where_.take() {
                    Some(w) => format!("{corr} AND ({w})"),
                    None => corr,
                });
            } else {
                from_path = Some(format!("{}{}", chain[0].parent.render_from(), joins(&chain)));
            }
        }

        let mut sql = match &self.label {
            Some(l) => format!("/* rooq:op={l} */ SELECT "),
            None => String::from("SELECT "),
        };
        if !distinct_on.is_empty() {
            sql.push_str(&format!("DISTINCT ON ({}) ", distinct_on.join(", ")));
        } else if self.distinct {
            sql.push_str("DISTINCT ");
        }
        sql.push_str(&list);
        if let Some(from) = self.from {
            sql.push_str(" FROM ");
            match &from_sql {
                Some(sub) => {
                    sql.push_str(&format!("({sub}) AS {}", quote_ident(&from.qualifier())))
                }
                None => match &from_path {
                    Some(p) => sql.push_str(p),
                    None => sql.push_str(&from.render_from()),
                },
            }
        }
        for j in &joins {
            sql.push_str(j);
        }
        render_joins(&paths, &mut sql);
        if let Some(w) = where_ {
            sql.push_str(" WHERE ");
            sql.push_str(&w);
        }
        if !group.is_empty() {
            sql.push_str(" GROUP BY ");
            sql.push_str(&group.join(", "));
        }
        if let Some(h) = having {
            sql.push_str(" HAVING ");
            sql.push_str(&h);
        }
        if !order.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&order.join(", "));
        }
        if let Some(n) = self.limit {
            sql.push_str(&format!(" LIMIT {n}"));
        }
        if let Some(n) = self.offset {
            sql.push_str(&format!(" OFFSET {n}"));
        }
        if let Some(lock) = self.lock {
            sql.push(' ');
            sql.push_str(lock);
        }
        ctx.push(&sql);
    }

    fn context(&self) -> Result<&DslContext> {
        self.ctx.as_ref().ok_or(Error::NoContext)
    }

    /// Runs the query and decodes every row into the select list's row type.
    ///
    /// # Errors
    ///
    /// `Error::NoContext` when the query was started with the free function
    /// [`select`]; `Error::MissingPartitionKey` when a table with
    /// `require_key_filter` isn't filtered on its partition key; database and
    /// decoding errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).order_by(BOOK.title).fetch().await?;
    /// let pairs: Vec<(String, Decimal)> = ctx.select((BOOK.title, BOOK.price)).from(BOOK).fetch().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch(&self) -> Result<Vec<L::Row>> {
        let rows = self.run(None).await?;
        rows.iter().map(L::decode).collect()
    }

    async fn run(&self, list: Option<&Arc<dyn Render>>) -> Result<Vec<Row>> {
        self.check_partition_key()?;
        let mut rctx = RenderCtx::new();
        self.render_into_list(&mut rctx, list);
        let (sql, binds) = (rctx.sql, rctx.binds);
        let ctx = self.context()?;
        let mut local: Vec<(&str, &str)> = Vec::new();
        if self.filters_skewed() {
            local.push(("plan_cache_mode", "force_custom_plan"));
        }
        if self.partitionwise {
            local.push(("enable_partitionwise_join", "on"));
            local.push(("enable_partitionwise_aggregate", "on"));
        }
        let primary = self.primary_only || self.lock.is_some();
        ctx.with_local(&local, async |c| c.read_binds(&sql, &binds, primary).await)
            .await
    }

    /// Runs the query and returns its only row.
    ///
    /// # Errors
    ///
    /// `Error::NotFound` when there is no row, `Error::TooManyRows` when
    /// there are several; otherwise as for [`fetch`](Self::fetch).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let total: i64 = ctx.select(count()).from(BOOK).fetch_one().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_one(&self) -> Result<L::Row> {
        let mut rows = self.fetch().await?;
        match rows.len() {
            0 => Err(Error::NotFound {
                table: self.table_name(),
            }),
            1 => Ok(rows.remove(0)),
            _ => Err(Error::TooManyRows),
        }
    }

    /// Runs the query and returns its row, or `None` when there is none.
    ///
    /// # Errors
    ///
    /// `Error::TooManyRows` when there are several rows; otherwise as for
    /// [`fetch`](Self::fetch).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let title: Option<String> = ctx
    ///     .select(BOOK.title)
    ///     .from(BOOK)
    ///     .where_(BOOK.isbn.eq("978-0441013593"))
    ///     .fetch_optional()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_optional(&self) -> Result<Option<L::Row>> {
        let mut rows = self.fetch().await?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(Some(rows.remove(0))),
            _ => Err(Error::TooManyRows),
        }
    }

    fn table_name(&self) -> String {
        self.from
            .map(|f| f.table.to_string())
            .unwrap_or_else(|| "query".into())
    }
}

impl<L: SelectList> Render for Select<L> {
    /// A `SELECT` used as a subquery.
    fn render(&self, ctx: &mut RenderCtx) {
        let (sql, _) = ctx.scope(|c| self.render_into(c));
        ctx.push("(");
        ctx.push(&sql);
        ctx.push(")");
    }
}

/// Marks the soft-delete predicate among `Select::filters`.
const SOFT_DELETE_MARK: &str = "\u{1}sd:";

fn soft_delete_filter(qualifier: &str, column: &str) -> String {
    format!(
        "{SOFT_DELETE_MARK}{}.{} IS NULL",
        quote_ident(qualifier),
        quote_ident(column)
    )
}

/// Keeps a label usable inside a `/* … */` comment.
pub(crate) fn sanitize_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '=' | ',')
        })
        .take(120)
        .collect()
}

/// A whole-entity query, from [`DslContext::select_from`]: every column of
/// one table, returned as records or entity structs.
///
/// It has the filtering, ordering and locking methods of [`Select`], plus
/// [`load`](Self::load) to fill relations of the fetched rows.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut drafts = ctx
///     .select_from(BOOK)
///     .where_(BOOK.status.eq(BookStatus::Draft))
///     .order_by(BOOK.created_at)
///     .load(Book::genres)
///     .fetch()
///     .await?;
/// for book in &mut drafts {
///     book.set_status(BookStatus::Published);
///     book.store().await?;
/// }
/// # Ok(())
/// # }
/// ```
pub struct SelectFrom<T: Table> {
    inner: Select<EntityColumns<T::Entity>>,
    loads: Vec<std::sync::Arc<dyn crate::rel::Load<T::Entity>>>,
}

impl<T: Table> SelectFrom<T> {
    pub(crate) fn new(ctx: Option<DslContext>, table: T) -> Self {
        let source = table.source();
        SelectFrom {
            inner: Select::new(ctx, EntityColumns::new(source)).from(table),
            loads: Vec::new(),
        }
    }

    /// Loads a relation into every fetched row, with one more query per
    /// relation (not per row).
    ///
    /// Accepts a relation constant (`Book::genres`), a nested load
    /// (`Author::books.then(Book::genres)`), a filtered load
    /// (`Author::books.filter(cond)`), a recursive load
    /// (`Category::children.recursive()`) or an element collection. Call it
    /// once per relation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let authors = ctx
    ///     .select_from(AUTHOR)
    ///     .load(Author::books.then(Book::genres))
    ///     .fetch_into()
    ///     .await?;
    /// for author in &authors {
    ///     for book in author.books.get()? {
    ///         println!("{}: {} ({} genres)", author.name, book.title, book.genres.get()?.len());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn load(mut self, spec: impl crate::rel::Load<T::Entity> + 'static) -> Self {
        self.loads.push(std::sync::Arc::new(spec));
        self
    }

    async fn rows(&self) -> Result<Vec<T::Entity>> {
        let mut rows = self.inner.fetch().await?;
        crate::rel::run_loads(self.inner.context()?, &mut rows, &self.loads).await?;
        Ok(rows)
    }

    /// An inner `JOIN` on `on`, to filter by another table's columns; the
    /// result still has only the entity's columns.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx
    ///     .select_from(BOOK)
    ///     .join(AUTHOR, BOOK.author_id.eq(AUTHOR.id))
    ///     .where_(AUTHOR.name.eq("Ursula K. Le Guin"));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT books.id, books.isbn, books.title, books.author_id, books.price, books.status, books.tags, books.version, books.created_at \
    ///      FROM public.books JOIN public.authors ON books.author_id = authors.id WHERE authors.name = $1"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn join(self, table: impl Table, on: Condition) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.join(table).on(on),
        }
    }

    /// A `LEFT JOIN` on `on`; the result still has only the entity's columns.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx
    ///     .select_from(BOOK)
    ///     .left_join(AUTHOR, BOOK.author_id.eq(AUTHOR.id))
    ///     .where_(AUTHOR.id.is_null());
    /// assert!(query.render().0.contains("LEFT JOIN public.authors ON books.author_id = authors.id"));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn left_join(self, table: impl Table, on: Condition) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.left_join(table).on(on),
        }
    }

    /// Sets the `WHERE` condition; calling it again ANDs the conditions.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Published));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT books.id, books.isbn, books.title, books.author_id, books.price, books.status, books.tags, books.version, books.created_at \
    ///      FROM public.books WHERE books.status = $1"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn where_(self, cond: Condition) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.where_(cond),
        }
    }

    /// Adds a sort key to `ORDER BY`; call once per key.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(BOOK).order_by(BOOK.created_at.desc()).order_by(BOOK.title);
    /// assert!(query.render().0.ends_with("ORDER BY books.created_at DESC, books.title"));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn order_by(self, item: impl Into<OrderItem>) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.order_by(item),
        }
    }

    /// `LIMIT n`: at most `n` rows.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(BOOK).order_by(BOOK.title).limit(5);
    /// assert!(query.render().0.ends_with("ORDER BY books.title LIMIT 5"));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn limit(self, n: i64) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.limit(n),
        }
    }

    /// `OFFSET n`: skips the first `n` rows.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(BOOK).order_by(BOOK.id).limit(20).offset(40);
    /// assert!(query.render().0.ends_with("LIMIT 20 OFFSET 40"));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn offset(self, n: i64) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.offset(n),
        }
    }

    /// `FOR UPDATE`: locks the fetched rows until the transaction ends. Run
    /// it inside [`DslContext::transaction`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     let mut book = tx.select_from(BOOK).where_(BOOK.id.eq(42)).for_update().fetch_one().await?;
    ///     book.set_price(book.price * Decimal::new(9, 1));
    ///     book.store().await?;
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn for_update(self) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.for_update(),
        }
    }

    /// Enables partition-wise joins and aggregates for this statement; see
    /// [`Select::partitionwise`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books = ctx.select_from(BOOK).partitionwise().fetch().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn partitionwise(self) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.partitionwise(),
        }
    }

    /// `FOR UPDATE SKIP LOCKED`: locks the fetched rows, skipping rows other
    /// transactions hold.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     let next = tx
    ///         .select_from(BOOK)
    ///         .where_(BOOK.status.eq(BookStatus::Draft))
    ///         .limit(1)
    ///         .for_update_skip_locked()
    ///         .fetch_optional()
    ///         .await?;
    ///     if let Some(mut book) = next {
    ///         book.set_status(BookStatus::Published);
    ///         book.store().await?;
    ///     }
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn for_update_skip_locked(self) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.for_update_skip_locked(),
        }
    }

    pub(crate) fn plain_table(&self) -> Option<(&'static str, &'static str)> {
        self.inner.plain_table()
    }

    /// Tags the statement with `/* rooq:op=<label> */`; see [`Select::label`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(GENRE).label("genres.all");
    /// assert_eq!(
    ///     query.render().0,
    ///     "/* rooq:op=genres.all */ SELECT genres.id, genres.name FROM public.genres"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn label(self, label: &str) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.label(label),
        }
    }

    /// Includes soft-deleted rows, which are left out by default.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reviews", soft_delete)]
    /// # pub struct Review {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub book_id: i64,
    /// #     pub body: String,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Review]; }
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let all = ctx.select_from(REVIEW).with_deleted();
    /// assert_eq!(all.render().0, "SELECT reviews.id, reviews.book_id, reviews.body, reviews.deleted_at FROM public.reviews");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn with_deleted(self) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.with_deleted(),
        }
    }

    /// Only soft-deleted rows.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "reviews", soft_delete)]
    /// # pub struct Review {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub book_id: i64,
    /// #     pub body: String,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Review]; }
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let trash = ctx.select_from(REVIEW).only_deleted();
    /// assert_eq!(trash.render().0, "SELECT reviews.id, reviews.book_id, reviews.body, reviews.deleted_at FROM public.reviews WHERE reviews.deleted_at IS NOT NULL");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn only_deleted(self) -> Self {
        SelectFrom {
            loads: self.loads,
            inner: self.inner.only_deleted(),
        }
    }

    /// The rows as they were at `ts`: live rows whose `sys_period` contains
    /// `ts`, plus versions from `<table>_history`.
    ///
    /// Needs `history(mode = "system_versioned")` on the entity. Records
    /// fetched this way should not be stored back.
    ///
    /// # Panics
    ///
    /// When the entity has no `history(…)`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "prices", history(mode = "system_versioned"))]
    /// pub struct Price {
    ///     #[rooq(primary_key)]
    ///     pub isbn: String,
    ///     pub amount: Decimal,
    /// }
    /// # rooq::schema! { pub struct S; pg_version = 18; extensions = ["btree_gist"]; entities = [Price]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let new_year = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    /// let then = ctx.select_from(PRICE).as_of(new_year).fetch_into().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn as_of(self, ts: chrono::DateTime<chrono::Utc>) -> Self {
        let meta = <T::Entity as crate::entity::Entity>::META;
        assert!(
            meta.history.is_some(),
            "{} has no history(…)",
            meta.rust_name
        );
        let cols = meta
            .columns
            .iter()
            .map(|c| quote_ident(c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let live = meta.qualified_name();
        let hist = crate::ident::qualified(meta.schema, &format!("{}_history", meta.table));
        let sql = format!(
            "SELECT {cols} FROM {live} WHERE sys_period @> $as_of::timestamptz \
             UNION ALL SELECT {cols} FROM {hist} WHERE sys_period @> $as_of::timestamptz"
        );
        SelectFrom {
            loads: self.loads,
            inner: self.inner.with_from_subquery(std::sync::Arc::new(ts), sql),
        }
    }

    /// Renders the statement: SQL text with `$n` placeholders, and the binds.
    /// Loads added with [`load`](Self::load) run as separate queries and are
    /// not part of it.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, binds) = ctx.select_from(GENRE).where_(GENRE.name.eq("Fantasy")).render();
    /// assert_eq!(sql, "SELECT genres.id, genres.name FROM public.genres WHERE genres.name = $1");
    /// assert_eq!(binds.len(), 1);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn render(&self) -> (String, Vec<Bind>) {
        self.inner.render()
    }

    /// Runs the query and returns plain entity structs (no change tracking),
    /// with the requested relations loaded.
    ///
    /// # Errors
    ///
    /// As for [`Select::fetch`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books: Vec<Book> = ctx.select_from(BOOK).where_(BOOK.price.lt(Decimal::new(500, 2))).fetch_into().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_into(&self) -> Result<Vec<T::Entity>> {
        self.rows().await
    }

    /// Runs the query and returns updatable records, with the requested
    /// relations loaded.
    ///
    /// # Errors
    ///
    /// As for [`Select::fetch`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut books = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Published)).fetch().await?;
    /// for book in &mut books {
    ///     book.set_price(book.price + Decimal::new(100, 2));
    ///     book.store().await?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch(&self) -> Result<Vec<<T::Entity as Entity>::Record>> {
        let ctx = self.inner.context()?.clone();
        let rows = self.rows().await?;
        Ok(rows
            .into_iter()
            .map(|r| crate::record::into_record(RecordState::new(r, ctx.clone())))
            .collect())
    }

    /// Runs the query and returns its only row as a record.
    ///
    /// # Errors
    ///
    /// `Error::NotFound` when there is no row, `Error::TooManyRows` when
    /// there are several; otherwise as for [`Select::fetch`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.select_from(BOOK).where_(BOOK.isbn.eq("978-0441013593")).fetch_one().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_one(&self) -> Result<<T::Entity as Entity>::Record> {
        self.fetch_optional().await?.ok_or_else(|| Error::NotFound {
            table: self.inner.table_name(),
        })
    }

    /// Runs the query and returns its row as a record, or `None` when there
    /// is none.
    ///
    /// # Errors
    ///
    /// `Error::TooManyRows` when there are several rows; otherwise as for
    /// [`Select::fetch`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let found = ctx.select_from(AUTHOR).where_(AUTHOR.email.eq("frank@example.com")).fetch_optional().await?;
    /// if let Some(author) = found {
    ///     println!("{}", author.name);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_optional(&self) -> Result<Option<<T::Entity as Entity>::Record>> {
        let ctx = self.inner.context()?.clone();
        let mut rows = self.rows().await?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(Some(crate::record::into_record(RecordState::new(rows.remove(0), ctx)))),
            _ => Err(Error::TooManyRows),
        }
    }
}

// ---- subqueries ------------------------------------------------------------------


impl<L: crate::dsl::MultisetList> Select<L> {
    pub(super) fn list_json(&self) -> Arc<dyn Render> {
        self.list.json()
    }

    pub(super) fn list_json_object(&self) -> Arc<dyn Render> {
        self.list.json_object()
    }

    /// Runs the query and returns each row as a JSON object keyed by the
    /// aliases (`.as_("…")`), or the column names: `{"id": 1, "name": "admin"}`.
    ///
    /// An expression without an alias is `column1`, `column2`, … by position;
    /// two items with the same key panic: alias one of them. `numeric` values
    /// are strings, so they keep their precision. PostgreSQL builds the
    /// objects.
    ///
    /// # Errors
    ///
    /// As for [`fetch`](Self::fetch).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rows = ctx
    ///     .select((BOOK.title.as_("name"), BOOK.price))
    ///     .from(BOOK)
    ///     .fetch_json()
    ///     .await?;
    /// // [{"name": "Dune", "price": "9.99"}, …]
    /// println!("{}", serde_json::Value::Array(rows));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_json(&self) -> Result<Vec<serde_json::Value>> {
        self.fetch_as().await
    }

    /// Runs the query and decodes each row, as a JSON object (see
    /// [`fetch_json`](Self::fetch_json)), into `T` with serde: the struct's
    /// field names match the aliases or column names.
    ///
    /// # Errors
    ///
    /// `Error::Convert` when a row doesn't decode into `T` (the message
    /// leaves out row values); otherwise as for [`fetch`](Self::fetch).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// #[derive(serde::Deserialize)]
    /// struct BookDto {
    ///     title: String,
    ///     author: Option<String>,
    /// }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books: Vec<BookDto> = ctx
    ///     .select((BOOK.title, BOOK.author().name.as_("author")))
    ///     .from(BOOK)
    ///     .fetch_as()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_as<T: serde::de::DeserializeOwned>(&self) -> Result<Vec<T>> {
        let rows = self.run(Some(&self.list.json_object())).await?;
        rows.iter()
            .map(|row| {
                let value = row
                    .try_get::<_, postgres_types::Json<serde_json::Value>>(0)
                    .map_err(|e| Error::decode(row, 0, e))?
                    .0;
                // serde's messages quote values: keep row data out of errors.
                crate::dsl::from_json_redacted(value).map_err(|message| Error::Convert {
                    column: "row (fetch_as)".into(),
                    message,
                })
            })
            .collect()
    }
}

/// A `SELECT` nested in another statement: `prefix(SELECT …)`.
///
/// The subquery renders in its own scope: implicit-join paths it uses are
/// joined inside it (a path from the outer `FROM` table is then correlated
/// through that table), and binds keep one global numbering.
struct Subquery<L: SelectList> {
    prefix: &'static str,
    query: Select<L>,
}

impl<L: SelectList> Render for Subquery<L> {
    fn render(&self, ctx: &mut RenderCtx) {
        let (sql, _) = ctx.scope(|c| self.query.render_into(c));
        ctx.push(self.prefix);
        ctx.push("(");
        ctx.push(&sql);
        ctx.push(")");
    }
}

/// `EXISTS (subquery)`: true when the subquery returns a row.
///
/// The subquery may reference the outer query's tables (a correlated
/// subquery). For relationships, the path forms `AUTHOR.books().exists(…)`
/// and `.is_not_empty()` say the same with less code.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{exists, select};
///
/// let with_books = select(AUTHOR.name)
///     .from(AUTHOR)
///     .where_(exists(select(BOOK.id).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id))));
/// assert_eq!(
///     with_books.render().0,
///     "SELECT authors.name FROM public.authors \
///      WHERE EXISTS (SELECT books.id FROM public.books WHERE books.author_id = authors.id)"
/// );
/// ```
pub fn exists<L: SelectList>(query: Select<L>) -> Condition {
    Condition::from_render(Subquery {
        prefix: "EXISTS ",
        query,
    })
}

/// `NOT EXISTS (subquery)`: true when the subquery returns no row.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{not_exists, select};
///
/// let idle = select(AUTHOR.name)
///     .from(AUTHOR)
///     .where_(not_exists(select(BOOK.id).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id))));
/// assert_eq!(
///     idle.render().0,
///     "SELECT authors.name FROM public.authors \
///      WHERE NOT EXISTS (SELECT books.id FROM public.books WHERE books.author_id = authors.id)"
/// );
/// ```
pub fn not_exists<L: SelectList>(query: Select<L>) -> Condition {
    Condition::from_render(Subquery {
        prefix: "NOT EXISTS ",
        query,
    })
}

impl<L: SelectList + SelectItem> Select<L> {
    /// The query as a scalar subquery, `(SELECT …)`: NULL when it returns no
    /// row, an error at run time when it returns more than one. The field is
    /// therefore nullable. Use it in a select list or a condition.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let book_count = select(count()).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)).as_field();
    /// let query = select((AUTHOR.name, book_count)).from(AUTHOR);
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT authors.name, (SELECT count(*) FROM public.books WHERE books.author_id = authors.id) \
    ///      FROM public.authors"
    /// );
    /// ```
    pub fn as_field(self) -> Field<Option<<<L as SelectItem>::Out as PgType>::Base>> {
        Field::from_render(Arc::new(Subquery {
            prefix: "",
            query: self,
        }))
    }
}

struct InQuery {
    lhs: Arc<dyn Render>,
    negated: bool,
    query: Arc<dyn Render>,
}

impl Render for InQuery {
    fn render(&self, ctx: &mut RenderCtx) {
        self.lhs.render(ctx);
        ctx.push(if self.negated { " NOT IN " } else { " IN " });
        self.query.render(ctx);
    }
}

/// `IN (subquery)` on any expression; the subquery selects one column of the
/// same base type (nullability may differ).
///
/// Implemented for every expression; it is in the prelude.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::select;
///
/// let pricey = select(BOOK.author_id).from(BOOK).where_(BOOK.price.gt(Decimal::new(5000, 2)));
/// let authors = select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.id.in_query(pricey));
/// assert_eq!(
///     authors.render().0,
///     "SELECT authors.name FROM public.authors \
///      WHERE authors.id IN (SELECT books.author_id FROM public.books WHERE books.price > $1)"
/// );
/// ```
pub trait SubqueryOps: Expr {
    /// `expr IN (SELECT …)`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let fantasy = select(GENRE.id).from(GENRE).where_(GENRE.name.like("Fan%"));
    /// let query = select(GENRE.name).from(GENRE).where_(GENRE.id.in_query(fantasy));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT genres.name FROM public.genres \
    ///      WHERE genres.id IN (SELECT genres.id FROM public.genres WHERE genres.name LIKE $1)"
    /// );
    /// ```
    fn in_query<L>(&self, query: Select<L>) -> Condition
    where
        L: SelectList + SelectItem,
        <L as SelectItem>::Out: PgType<Base = <Self::Type as PgType>::Base>,
    {
        Condition::from_render(InQuery {
            lhs: Arc::new(self.clone()),
            negated: false,
            query: Arc::new(Subquery { prefix: "", query }),
        })
    }

    /// `expr NOT IN (SELECT …)`. Beware SQL semantics: a NULL in the
    /// subquery's result makes the condition NULL for every row; prefer
    /// [`not_exists`] when the column is nullable.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::dsl::select;
    ///
    /// let s_genres = select(GENRE.id).from(GENRE).where_(GENRE.name.like("S%"));
    /// let query = select(GENRE.name).from(GENRE).where_(GENRE.id.not_in_query(s_genres));
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT genres.name FROM public.genres \
    ///      WHERE genres.id NOT IN (SELECT genres.id FROM public.genres WHERE genres.name LIKE $1)"
    /// );
    /// ```
    fn not_in_query<L>(&self, query: Select<L>) -> Condition
    where
        L: SelectList + SelectItem,
        <L as SelectItem>::Out: PgType<Base = <Self::Type as PgType>::Base>,
    {
        Condition::from_render(InQuery {
            lhs: Arc::new(self.clone()),
            negated: true,
            query: Arc::new(Subquery { prefix: "", query }),
        })
    }
}

impl<E: Expr> SubqueryOps for E {}

/// A query that defines a view (`#[derive(View)] #[rooq(query = …)]`):
/// rendered once into the view's DDL. Implemented by [`Select`] and
/// [`SelectFrom`].
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::select;
///
/// use rooq::dsl::ViewQuery;
///
/// let published = select((BOOK.id, BOOK.title))
///     .from(BOOK)
///     .where_(BOOK.status.eq(lit::<BookStatus>("published")));
/// let (sql, binds) = published.render_view();
/// assert_eq!(sql, "SELECT books.id, books.title FROM public.books WHERE books.status = 'published'");
/// assert!(binds.is_empty()); // a view can't take parameters
/// ```
pub trait ViewQuery {
    /// The row type, checked against the view struct's fields.
    type Row;
    /// The SQL text and the binds (which must be empty for a view).
    fn render_view(&self) -> (String, Vec<Bind>);
}

impl<L: SelectList> ViewQuery for Select<L> {
    type Row = L::Row;
    fn render_view(&self) -> (String, Vec<Bind>) {
        self.render()
    }
}

impl<T: Table> ViewQuery for SelectFrom<T> {
    type Row = T::Entity;
    fn render_view(&self) -> (String, Vec<Bind>) {
        self.render()
    }
}

/// The view DDL text of a query. Views can't carry parameters, so a bound
/// value is a schema-definition error: write literals with `rooq::dsl::lit`.
#[doc(hidden)]
pub fn view_sql<Q: ViewQuery>(q: Q) -> String {
    let (sql, binds) = q.render_view();
    if !binds.is_empty() {
        panic!(
            "a view query can't contain bound values ({} found); use rooq::dsl::lit(…) for literals: {sql}",
            binds.len()
        );
    }
    sql
}

/// Ties a view struct's field types to its query's row type at compile time.
#[doc(hidden)]
pub fn view_row<Q: ViewQuery>(_: fn() -> Q) -> std::marker::PhantomData<Q::Row> {
    std::marker::PhantomData
}
