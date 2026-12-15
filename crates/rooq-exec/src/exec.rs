//! [`DslContext`]: the entry point for queries, records and transactions.
//!
//! A context wraps a connection pool (or, inside
//! [`transaction`](DslContext::transaction), one connection with an open
//! transaction). It is cheap to clone: clones share the pool. Every statement
//! Rooq runs goes through a context.
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example() -> rooq::Result<()> {
//! let ctx = DslContext::connect("postgres://app@localhost/bookstore")?;
//! let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
//! let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
//! book.set_status(BookStatus::Published);
//! book.store().await?;
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;

use deadpool_postgres::{Object, Pool};
use postgres_types::ToSql;
use tokio::sync::Mutex;
use tokio_postgres::Row;
use tracing::Instrument;

use crate::dsl::{Bind, Delete, Select, SelectFrom, SelectList, Table, Update};
use crate::entity::{Entity, KeyValue, NewRow, PatchRow};
use crate::error::{Error, Result};
use crate::ident::quote_ident;
use crate::record::RecordState;

#[derive(Clone)]
enum Executor {
    Pool(Pool),
    /// A connection with an open transaction; `depth` counts nested savepoints.
    Tx {
        conn: Arc<Mutex<Object>>,
        depth: u32,
        /// What the transaction wrote so far: 0 nothing, 1 only `durability =
        /// "relaxed"` entities, 2 at least one other.
        durability: Arc<std::sync::atomic::AtomicU8>,
    },
}

/// Runs queries against a pool, or inside a transaction.
///
/// Create one with [`connect`](Self::connect) (or [`new`](Self::new) around
/// an existing `deadpool_postgres` pool) and share it: cloning is cheap and
/// every clone uses the same pool. Methods such as
/// [`with_setting`](Self::with_setting) return a modified copy and leave the
/// original alone.
///
/// The context is the entry point for:
/// - typed queries: [`select`](Self::select), [`select_from`](Self::select_from),
///   [`update`](Self::update), [`delete_from`](Self::delete_from);
/// - entity operations: [`fetch_by_pk`](Self::fetch_by_pk),
///   [`insert_new`](Self::insert_new), [`insert_all`](Self::insert_all),
///   [`update_by_pk`](Self::update_by_pk), [`delete_by_pk`](Self::delete_by_pk),
///   [`upsert`](Self::upsert), [`save`](Self::save), [`insert`](Self::insert);
/// - relations: [`load`](Self::load), [`fetch_ref`](Self::fetch_ref),
///   [`link`](Self::link), [`set_links`](Self::set_links);
/// - transactions: [`transaction`](Self::transaction) (savepoints when nested);
/// - raw SQL: [`query`](Self::query), [`execute`](Self::execute),
///   [`batch_execute`](Self::batch_execute).
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://app@localhost/bookstore")?;
/// let cheap: Vec<String> = ctx
///     .select(BOOK.title)
///     .from(BOOK)
///     .where_(BOOK.price.lt(Decimal::new(1000, 2)))
///     .fetch()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct DslContext {
    exec: Executor,
    /// The URL given to [`DslContext::connect`], for dev tooling (`sync_schema`).
    url: Option<Arc<str>>,
    /// Transaction-local settings (`set_config(name, value, true)`) applied at the
    /// start of every transaction this context runs: tenant id, actor, workload
    /// class timeouts, durability, plan mode, application name.
    settings: Arc<Vec<(String, String)>>,
    /// `/* rooq:op=… */` prepended to every statement.
    pub(crate) label: Option<Arc<str>>,
    /// The setting `for_tenant` writes; `app.tenant_id` by default.
    pub(crate) tenant_setting: Option<Arc<str>>,
    /// Workload classes registered with `register_class`.
    pub(crate) classes: Arc<Vec<(crate::ops::QueryClass, crate::ops::ClassSettings)>>,
    /// Read replicas.
    pub(crate) replicas: Option<Arc<crate::replica::Replicas>>,
    pub(crate) write_token: Arc<crate::replica::WriteToken>,
    pub(crate) route: crate::replica::Route,
    /// The pooler in front of the database.
    pub(crate) pooler: crate::runtime::PoolerMode,
    /// Checked-out connections, for cancel on drop and shutdown.
    pub(crate) inflight: Arc<crate::runtime::Inflight>,
    /// Observer and slow-query threshold.
    pub(crate) observe: Option<Arc<crate::observe::Observe>>,
    /// What logs and spans carry, and the slow thresholds.
    pub(crate) logging: Arc<crate::logging::LogConfig>,
    /// The most prepared statements a connection keeps.
    pub(crate) stmt_cache_limit: usize,
    /// `/* rooq:op=…,src=… */`, rendered once when the label or call site is set.
    pub(crate) tag: Option<Arc<str>>,
    /// This context runs on a replica pool, for observers.
    pub(crate) on_replica_pool: bool,
    /// The call site captured by `labeled` / `here` (`#[track_caller]`).
    pub(crate) src: Option<&'static std::panic::Location<'static>>,
    /// `(from, to)` schema renames applied to every statement: schema per
    /// tenant.
    pub(crate) schema_map: Arc<Vec<(String, String)>>,
    /// `tenancy = schema_per_tenant(template, prefix)`.
    pub(crate) tenant_schemas: Option<Arc<(String, String)>>,
    /// Retention pauses while replicas lag more than this.
    pub(crate) retention_lag_limit: Option<std::time::Duration>,
}

impl std::fmt::Debug for DslContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.exec {
            Executor::Pool(_) => f.write_str("DslContext(pool)"),
            Executor::Tx { depth, .. } => write!(f, "DslContext(transaction, depth {depth})"),
        }
    }
}

pub(crate) fn refs(binds: &[Bind]) -> Vec<&(dyn ToSql + Sync)> {
    binds
        .iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

impl DslContext {
    /// Wraps an existing `deadpool_postgres` connection pool.
    ///
    /// Use it when the application builds the pool itself (TLS, custom
    /// recycling, hooks); otherwise [`connect`](Self::connect) is simpler.
    /// [`database_url`](Self::database_url) is `None` on such a context.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # let pool = DslContext::connect("postgres://localhost/bookstore")?.pool().unwrap().clone();
    /// // `pool`: a deadpool_postgres::Pool built by the application.
    /// let ctx = DslContext::new(pool);
    /// assert!(!ctx.in_transaction());
    /// assert_eq!(ctx.database_url(), None);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn new(pool: Pool) -> Self {
        DslContext {
            exec: Executor::Pool(pool),
            url: None,
            settings: Arc::default(),
            label: None,
            tenant_setting: None,
            classes: Arc::default(),
            replicas: None,
            write_token: Arc::default(),
            route: crate::replica::Route::Auto,
            pooler: crate::runtime::PoolerMode::Session,
            inflight: Arc::default(),
            observe: None,
            logging: Arc::default(),
            stmt_cache_limit: crate::connect::STATEMENT_CACHE,
            tag: None,
            on_replica_pool: false,
            src: None,
            schema_map: Arc::default(),
            tenant_schemas: None,
            retention_lag_limit: None,
        }
    }

    /// This context without the setting `name` (see
    /// [`with_setting`](Self::with_setting)); other settings are kept.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let audited = ctx.with_setting("app.actor", "alice");
    /// let plain = audited.without_setting("app.actor");
    /// assert!(plain.settings().is_empty());
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn without_setting(&self, name: &str) -> DslContext {
        let mut settings = (*self.settings).clone();
        settings.retain(|(n, _)| n != name);
        DslContext {
            settings: Arc::new(settings),
            ..self.clone()
        }
    }

    /// A context whose transactions (and single statements, which then run in
    /// one) start with `set_config(name, value, true)`.
    ///
    /// The setting is transaction-local, so a pooled connection never carries
    /// the value to another request, and transaction-mode poolers such as
    /// PgBouncer work. Row-level security policies, audit triggers and
    /// `current_setting(…)` in SQL can read it. Tenancy, actors, workload
    /// classes, durability and plan modes are built on it. Setting the same
    /// name again replaces the value.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let ctx = ctx.with_setting("app.actor", "alice");
    /// assert_eq!(ctx.settings(), [("app.actor".to_string(), "alice".to_string())]);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn with_setting(&self, name: impl Into<String>, value: impl Into<String>) -> DslContext {
        let mut settings = (*self.settings).clone();
        let name = name.into();
        settings.retain(|(n, _)| *n != name);
        settings.push((name, value.into()));
        DslContext {
            settings: Arc::new(settings),
            ..self.clone()
        }
    }

    /// The settings [`with_setting`](Self::with_setting) added, as
    /// `(name, value)` pairs in the order they were set (setting a name again
    /// moves it to the end).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// assert!(ctx.settings().is_empty());
    /// let ctx = ctx.with_setting("app.actor", "alice").with_setting("app.actor", "bob");
    /// assert_eq!(ctx.settings().len(), 1);
    /// assert_eq!(ctx.settings()[0].1, "bob");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn settings(&self) -> &[(String, String)] {
        &self.settings
    }

    /// The prepared `SELECT set_config($1, $2, true), …` for `settings`, and
    /// its parameters. The statement depends only on the number of settings,
    /// so it comes from the connection's statement cache after the first use.
    async fn set_config_stmt<'s>(
        client: &deadpool_postgres::ClientWrapper,
        settings: &'s [(String, String)],
    ) -> std::result::Result<(tokio_postgres::Statement, Vec<&'s (dyn ToSql + Sync)>), tokio_postgres::Error> {
        let mut sql = String::from("SELECT ");
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(settings.len() * 2);
        for (i, (n, v)) in settings.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("set_config(${}, ${}, true)", 2 * i + 1, 2 * i + 2));
            params.push(n);
            params.push(v);
        }
        Ok((client.prepare_cached(&sql).await?, params))
    }

    /// `BEGIN` and the settings, pipelined: one round trip. Rolls back when a
    /// setting is refused.
    async fn begin_with(client: &deadpool_postgres::ClientWrapper, settings: &[(String, String)]) -> Result<()> {
        if settings.is_empty() {
            return Ok(client.batch_execute("BEGIN").await?);
        }
        let (stmt, params) = Self::set_config_stmt(client, settings).await?;
        let (begin, set) = crate::runtime::join2(client.batch_execute("BEGIN"), client.query(&stmt, &params)).await;
        begin?;
        if let Err(e) = set {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(e.into());
        }
        Ok(())
    }

    /// One statement in its own transaction, so transaction-local settings
    /// apply.
    ///
    /// `BEGIN`, the settings, the statement and `COMMIT` go out pipelined, in
    /// one round trip instead of four or five. The statement is prepared
    /// first, so nothing between `BEGIN` and `COMMIT` waits for an answer and
    /// the statement can't run after `COMMIT`. When a step fails, the server
    /// refuses the rest of the transaction and `COMMIT` rolls it back; the
    /// first error is returned.
    async fn in_settings_tx<R>(
        &self,
        pool: &Pool,
        sql: &str,
        f: impl AsyncFnOnce(
            &deadpool_postgres::ClientWrapper,
            &tokio_postgres::Statement,
        ) -> std::result::Result<R, tokio_postgres::Error>,
    ) -> Result<R> {
        let call = crate::runtime::PooledCall::new(self.checkout(pool).await?, &self.inflight);
        let conn = call.client();
        let r = async {
            let stmt = self.prep(conn, sql).await?;
            let (set_stmt, params) = Self::set_config_stmt(conn, &self.settings).await?;
            let (begin, set, r, commit) = crate::runtime::join4(
                conn.batch_execute("BEGIN"),
                conn.query(&set_stmt, &params),
                f(conn, &stmt),
                conn.batch_execute("COMMIT"),
            )
            .await;
            begin?;
            set?;
            let v = r?;
            commit?;
            Ok(v)
        }
        .await;
        call.finish();
        r
    }

    /// The URL the context was created from, if it was created by
    /// [`connect`](Self::connect), [`connect_with_size`](Self::connect_with_size)
    /// or [`connect_warm`](Self::connect_warm); `None` for [`new`](Self::new).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// let ctx = DslContext::connect("postgres://app@localhost/bookstore")?;
    /// assert_eq!(ctx.database_url(), Some("postgres://app@localhost/bookstore"));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn database_url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    /// Creates a context with a pool of up to 16 connections for a
    /// `postgres://` URL (no TLS).
    ///
    /// No connection is opened here: the pool connects on first use, so a
    /// wrong password or an unreachable host shows up as an error from the
    /// first query. For TLS, build a `deadpool_postgres` pool yourself and use
    /// [`new`](Self::new).
    ///
    /// # Errors
    ///
    /// `Error::Db` when the URL can't be parsed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// let ctx = DslContext::connect("postgres://app:secret@localhost:5432/bookstore")?;
    /// assert!(ctx.pool().is_some());
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn connect(url: &str) -> Result<Self> {
        Self::connect_with_size(url, 16)
    }

    /// [`connect_with_size`](Self::connect_with_size), preparing the CRUD
    /// statements of every `#[rooq(warm)]` entity in `entities` on each new
    /// connection, pipelined in one round trip.
    ///
    /// The prepared statements are the ones [`fetch_by_pk`](Self::fetch_by_pk),
    /// [`delete_by_pk`](Self::delete_by_pk) and a full single-row insert use
    /// (see [`warm_statements`]), so the first request on a new connection
    /// doesn't pay for parsing and planning them. Entities without
    /// `#[rooq(warm)]` are skipped.
    ///
    /// # Errors
    ///
    /// `Error::Db` when the URL can't be parsed. A statement that fails to
    /// prepare (for example, a table that doesn't exist yet) makes checking
    /// out a new connection fail.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # fn example() -> rooq::Result<()> {
    /// let ctx = DslContext::connect_warm(
    ///     "postgres://app@localhost/bookstore",
    ///     32,
    ///     AppSchema::entities(),
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn connect_warm(
        url: &str,
        max_size: usize,
        entities: impl IntoIterator<Item = &'static crate::meta::EntityMeta>,
    ) -> Result<Self> {
        let stmts: Arc<Vec<String>> = Arc::new(
            entities
                .into_iter()
                .filter(|m| m.warm)
                .flat_map(warm_statements)
                .collect(),
        );
        let options = crate::connect::ConnectOptions::new().max_size(max_size);
        let hook = deadpool_postgres::Hook::async_fn(move |client, _| {
            let stmts = stmts.clone();
            Box::pin(async move {
                let prepared = stmts.iter().map(|s| client.prepare_cached(s));
                for r in futures_join(prepared).await {
                    r.map_err(deadpool_postgres::HookError::Backend)?;
                }
                Ok(())
            })
        });
        let pool = crate::connect::build_pool(url, &options, Some(hook))?;
        Ok(Self::from_parts(pool, url, &options))
    }

    /// Creates a context with a pool of up to `max_size` connections for a
    /// `postgres://` URL (no TLS).
    ///
    /// Like [`connect`](Self::connect), no connection is opened until the
    /// first statement runs.
    ///
    /// # Errors
    ///
    /// `Error::Db` when the URL can't be parsed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// let ctx = DslContext::connect_with_size("postgres://app@localhost/bookstore", 4)?;
    /// assert_eq!(ctx.pool().unwrap().status().max_size, 4);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn connect_with_size(url: &str, max_size: usize) -> Result<Self> {
        Self::connect_with(url, crate::connect::ConnectOptions::new().max_size(max_size))
    }

    async fn pooled(pool: &Pool) -> Result<Object> {
        pool.get().await.map_err(|e| match e {
            deadpool_postgres::PoolError::Backend(e) => Error::Db(e),
            other => Error::Pool(other.to_string()),
        })
    }

    /// A checkout, reporting the wait to the observer.
    async fn checkout(&self, pool: &Pool) -> Result<Object> {
        let start = std::time::Instant::now();
        let r = Self::pooled(pool).await;
        let wait = start.elapsed();
        if let Some(o) = self.observer() {
            o.on_pool_wait(wait);
        }
        crate::logging::checkout_finished(self, pool, wait, r.as_ref().err());
        r
    }

    /// `prepare_cached`, reporting statement-cache hits.
    async fn prep(
        &self,
        c: &deadpool_postgres::ClientWrapper,
        sql: &str,
    ) -> std::result::Result<tokio_postgres::Statement, tokio_postgres::Error> {
        let before = c.statement_cache.size();
        let st = c.prepare_cached(sql).await?;
        let size = c.statement_cache.size();
        if let Some(o) = self.observer() {
            o.on_statement_cache(size == before);
        }
        if size > self.stmt_cache_limit {
            // Bounded: SQL built from data (labels, tenant schemas, IN lists)
            // would otherwise grow this connection's cache, and its server
            // process, forever. `st` stays valid; the hot statements come back
            // on their next use.
            c.statement_cache.clear();
            crate::logging::statement_cache_cleared(size, self.stmt_cache_limit);
        }
        Ok(st)
    }

    /// `sql` with the context's tag comment (`/* rooq:op=…,src=… */`) and
    /// schema mapping, if any.
    pub(crate) fn labeled_sql<'a>(&self, sql: &'a str) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        let mut out: Cow<'a, str> = Cow::Borrowed(sql);
        if let Some(tag) = &self.tag
            && !sql.starts_with("/*")
        {
            let mut s = String::with_capacity(tag.len() + 1 + sql.len());
            s.push_str(tag);
            s.push(' ');
            s.push_str(sql);
            out = Cow::Owned(s);
        }
        if !self.schema_map.is_empty()
            && let Cow::Owned(mapped) = crate::runtime::map_schemas_cow(&out, &self.schema_map)
        {
            out = Cow::Owned(mapped);
        }
        out
    }

    /// Renders [`tag`](Self::tag) from the label and call site; call after
    /// changing either.
    pub(crate) fn refresh_tag(&mut self) {
        if self.label.is_none() && self.src.is_none() {
            self.tag = None;
            return;
        }
        let mut parts = Vec::new();
        if let Some(l) = &self.label {
            parts.push(format!("op={l}"));
        }
        if let Some(src) = self.src {
            parts.push(format!(
                "src={}:{}",
                crate::dsl::sanitize_label(&src.file().replace('\\', "/")),
                src.line()
            ));
        }
        self.tag = Some(Arc::from(format!("/* rooq:{} */", parts.join(","))));
    }

    /// Records the URL a context was created from and its statement cache size.
    pub(crate) fn set_origin(&mut self, url: Arc<str>, stmt_cache_limit: usize) {
        self.url = Some(url);
        self.stmt_cache_limit = stmt_cache_limit;
    }

    /// The transaction's durability state, inside a transaction.
    pub(crate) fn tx_durability(&self) -> Option<&std::sync::atomic::AtomicU8> {
        match &self.exec {
            Executor::Tx { durability, .. } => Some(durability),
            Executor::Pool(_) => None,
        }
    }

    /// Whether this context runs inside a transaction: `true` for the
    /// context [`transaction`](Self::transaction) passes to its closure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// assert!(!ctx.in_transaction());
    /// ctx.transaction(async |tx: DslContext| {
    ///     assert!(tx.in_transaction());
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn in_transaction(&self) -> bool {
        matches!(self.exec, Executor::Tx { .. })
    }

    /// The `deadpool_postgres` pool behind this context (`None` inside a
    /// transaction).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// let ctx = DslContext::connect_with_size("postgres://app@localhost/bookstore", 8)?;
    /// let status = ctx.pool().expect("not in a transaction").status();
    /// assert_eq!(status.max_size, 8);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn pool(&self) -> Option<&Pool> {
        match &self.exec {
            Executor::Pool(p) => Some(p),
            Executor::Tx { .. } => None,
        }
    }

    /// The same context (settings, labels, observers, …) on another pool.
    ///
    /// Use it for bulkheads: give slow reporting queries their own small
    /// pool so they can't take every connection from request handlers.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// let ctx = DslContext::connect("postgres://app@localhost/bookstore")?;
    /// # let reporting_pool = DslContext::connect_with_size("postgres://app@localhost/bookstore", 2)?.pool().unwrap().clone();
    /// // `reporting_pool`: a second deadpool_postgres::Pool with 2 connections.
    /// let reports = ctx.with_setting("app.actor", "reports").on_pool(reporting_pool);
    /// assert_eq!(reports.pool().unwrap().status().max_size, 2);
    /// assert_eq!(reports.settings().len(), 1);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn on_pool(&self, pool: Pool) -> DslContext {
        DslContext {
            exec: Executor::Pool(pool),
            ..self.clone()
        }
    }

    /// Runs a raw SQL statement with `$1, $2, …` parameters and returns its
    /// rows as `tokio_postgres::Row`s.
    ///
    /// The statement is prepared and cached per connection. It gets the
    /// context's settings (in a transaction of its own when there are any),
    /// its `/* rooq:… */` label, and is reported to observers, like the
    /// statements Rooq generates.
    ///
    /// # Errors
    ///
    /// `Error::Db` for database errors; `Error::Pool` when no connection can
    /// be checked out.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rows = ctx
    ///     .query("SELECT title FROM books WHERE price < $1", &[&Decimal::new(1000, 2)])
    ///     .await?;
    /// let titles: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    /// # Ok(())
    /// # }
    /// ```
    pub async fn query(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>> {
        let sql = &*self.labeled_sql(sql);
        let span = crate::logging::statement_span(self, sql);
        let start = std::time::Instant::now();
        let r = self.query_inner(sql, params).instrument(span.clone()).await;
        let elapsed = start.elapsed();
        let rows = r.as_ref().ok().map(|v| v.len() as u64);
        crate::logging::statement_finished(self, &span, sql, elapsed, rows, r.as_ref().err());
        if self.observe.is_some() {
            self.observe_query(sql, elapsed, rows, r.as_ref().err())
                .instrument(span)
                .await;
        }
        r
    }

    /// [`query`](Self::query) without tagging or observing.
    pub(crate) async fn query_inner(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        match &self.exec {
            Executor::Pool(pool) if !self.settings.is_empty() => {
                // Settings are transaction-local: wrap the statement in one.
                // Boxed: the four pipelined futures are ~10 KB, and inline
                // they would make every statement's future that large, with
                // or without settings (deep call chains then overflow the
                // stack in debug builds).
                Box::pin(self.in_settings_tx(pool, sql, async |c, stmt| c.query(stmt, params).await))
                    .await
            }
            Executor::Pool(pool) => {
                let call = crate::runtime::PooledCall::new(self.checkout(pool).await?, &self.inflight);
                let conn = call.client();
                let r = async {
                    let stmt = self.prep(conn, sql).await?;
                    conn.query(&stmt, params).await
                }
                .await;
                call.finish();
                Ok(r?)
            }
            Executor::Tx { conn, .. } => {
                let conn = conn.lock().await;
                let stmt = self.prep(&conn, sql).await?;
                Ok(conn.query(&stmt, params).await?)
            }
        }
    }

    /// Runs `sql` with the simple-query protocol and returns the first column
    /// of each row as text. For statements that keep `$n` placeholders
    /// unbound, such as `EXPLAIN (GENERIC_PLAN) …`.
    pub(crate) async fn simple_text(&self, sql: &str) -> Result<Vec<String>> {
        fn rows(msgs: Vec<tokio_postgres::SimpleQueryMessage>) -> Vec<String> {
            msgs.into_iter()
                .filter_map(|m| match m {
                    tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).map(str::to_string),
                    _ => None,
                })
                .collect()
        }
        match &self.exec {
            Executor::Pool(pool) => {
                let call = crate::runtime::PooledCall::new(self.checkout(pool).await?, &self.inflight);
                let r = call.client().simple_query(sql).await;
                call.finish();
                Ok(rows(r?))
            }
            Executor::Tx { conn, .. } => {
                let conn = conn.lock().await;
                Ok(rows(conn.simple_query(sql).await?))
            }
        }
    }

    /// Runs a raw SQL statement with `$1, $2, …` parameters and returns the
    /// number of rows it affected.
    ///
    /// Settings, labels and observers apply as for [`query`](Self::query).
    ///
    /// # Errors
    ///
    /// `Error::Db` for database errors; `Error::Pool` when no connection can
    /// be checked out.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let n = ctx
    ///     .execute("UPDATE books SET status = 'out_of_print' WHERE created_at < $1", &[&Utc::now()])
    ///     .await?;
    /// println!("{n} books retired");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        let sql = &*self.labeled_sql(sql);
        let span = crate::logging::statement_span(self, sql);
        let start = std::time::Instant::now();
        let r = self.execute_inner(sql, params).instrument(span.clone()).await;
        let elapsed = start.elapsed();
        let rows = r.as_ref().ok().copied();
        crate::logging::statement_finished(self, &span, sql, elapsed, rows, r.as_ref().err());
        if self.observe.is_some() {
            self.observe_query(sql, elapsed, rows, r.as_ref().err())
                .instrument(span)
                .await;
        }
        r
    }

    async fn execute_inner(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        match &self.exec {
            Executor::Pool(pool) if !self.settings.is_empty() => {
                // Boxed for the same reason as in `query_inner`.
                Box::pin(self.in_settings_tx(pool, sql, async |c, stmt| c.execute(stmt, params).await))
                    .await
            }
            Executor::Pool(pool) => {
                let call = crate::runtime::PooledCall::new(self.checkout(pool).await?, &self.inflight);
                let conn = call.client();
                let r = async {
                    let stmt = self.prep(conn, sql).await?;
                    conn.execute(&stmt, params).await
                }
                .await;
                call.finish();
                Ok(r?)
            }
            Executor::Tx { conn, .. } => {
                let conn = conn.lock().await;
                let stmt = self.prep(&conn, sql).await?;
                Ok(conn.execute(&stmt, params).await?)
            }
        }
    }

    /// Runs one or more `;`-separated statements without parameters, with the
    /// simple-query protocol.
    ///
    /// For DDL, scripts and statements that can't be prepared. Nothing is
    /// cached, labelled or observed, and the context's settings are not
    /// applied outside a transaction.
    ///
    /// # Errors
    ///
    /// `Error::Db` for database errors. Behind a transaction-mode pooler
    /// ([`PoolerMode::Transaction`](crate::PoolerMode::Transaction)), a
    /// session-level `SET` or advisory lock outside a transaction is refused
    /// before it is sent.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.batch_execute("ANALYZE books; ANALYZE authors").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn batch_execute(&self, sql: &str) -> Result<()> {
        let head = sql.trim_start().to_ascii_uppercase();
        if !self.in_transaction()
            && (head.starts_with("SET ") && !head.starts_with("SET LOCAL")
                || head.contains("PG_ADVISORY_LOCK("))
        {
            self.require_session("session SET / session advisory locks")?;
        }
        // Schema per tenant: raw statements go to the tenant's schema
        // too, never to the template.
        let mapped;
        let sql = if self.schema_map.is_empty() {
            sql
        } else {
            mapped = crate::runtime::map_schemas(sql, &self.schema_map);
            mapped.as_str()
        };
        let start = std::time::Instant::now();
        let r: Result<()> = match &self.exec {
            Executor::Pool(pool) => async { Ok(Self::pooled(pool).await?.batch_execute(sql).await?) }.await,
            Executor::Tx { conn, .. } => Ok(conn.lock().await.batch_execute(sql).await?),
        };
        crate::logging::batch_finished(self, sql, start.elapsed(), r.as_ref().err());
        r
    }

    /// Runs `f` with a dedicated pooled connection, outside any transaction.
    ///
    /// The closure gets the raw `tokio_postgres::Client`; Rooq's settings,
    /// labels and observers don't apply to what it runs. Catalog
    /// introspection uses it, as it manages its own transaction.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` inside [`transaction`](Self::transaction) or
    /// behind a transaction-mode pooler; `Error::Pool` / `Error::Db` when no
    /// connection can be checked out. Errors of `f` are part of `R`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let pid = ctx
    ///     .with_connection(async |client| client.query_one("SELECT pg_backend_pid()", &[]).await)
    ///     .await??;
    /// let pid: i32 = pid.get(0);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn with_connection<R>(
        &self,
        f: impl AsyncFnOnce(&tokio_postgres::Client) -> R,
    ) -> Result<R> {
        self.require_session("a dedicated connection (with_connection)")?;
        match &self.exec {
            Executor::Pool(pool) => {
                let conn = Self::pooled(pool).await?;
                let client: &tokio_postgres::Client = &conn;
                Ok(f(client).await)
            }
            Executor::Tx { .. } => Err(Error::Unsupported(
                "this operation needs its own connection; call it outside ctx.transaction(…)"
                    .into(),
            )),
        }
    }

    pub(crate) async fn query_binds(&self, sql: &str, binds: &[Bind]) -> Result<Vec<Row>> {
        self.query(sql, &refs(binds)).await
    }

    pub(crate) async fn execute_binds(&self, sql: &str, binds: &[Bind]) -> Result<u64> {
        self.execute(sql, &refs(binds)).await
    }

    /// Runs `f` in a transaction: committed when it returns `Ok`, rolled back
    /// otherwise. Nested calls use savepoints.
    ///
    /// `f` receives a context bound to the transaction's connection; run
    /// every statement of the transaction through it. Calling `transaction`
    /// on that context again opens a `SAVEPOINT`, released on `Ok` and rolled
    /// back to on `Err`. The context's settings are applied right after
    /// `BEGIN`. If the future is dropped mid-transaction, the running query
    /// is cancelled and the transaction rolled back.
    ///
    /// Records fetched inside the closure keep the transaction's connection;
    /// store them before the closure returns.
    ///
    /// # Errors
    ///
    /// The closure's error (after the rollback), or the error of
    /// `BEGIN` / `COMMIT`. When the connection is lost while `COMMIT` is in
    /// flight, the outcome is unknown and the error is `Error::CommitUnknown`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book_id = ctx
    ///     .transaction(async |tx: DslContext| {
    ///         let author = tx.fetch_by_pk(AUTHOR, 7).await?;
    ///         let mut book = tx.fetch_by_pk(BOOK, 42).await?;
    ///         book.set_author_id(Some(author.id));
    ///         book.store().await?;
    ///         Ok(book.id)
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn transaction<T, F>(&self, f: F) -> Result<T>
    where
        F: AsyncFnOnce(DslContext) -> Result<T>,
    {
        match &self.exec {
            Executor::Pool(pool) => {
                let log = crate::logging::TxLog::begin(self);
                let r = async {
                    let obj = self.checkout(pool).await?;
                    let token = obj.cancel_token();
                    let conn = Arc::new(Mutex::new(obj));
                    let guard = crate::runtime::TxGuard::new(conn.clone(), token, &self.inflight);
                    let r = self.run_tx(conn, f).await;
                    guard.finish();
                    r
                }
                .instrument(log.span.clone())
                .await;
                log.finish(self, &r);
                r
            }
            Executor::Tx {
                conn,
                depth,
                durability,
            } => {
                let depth = depth + 1;
                let name = format!("rooq_sp_{depth}");
                let ctx = DslContext {
                    exec: Executor::Tx {
                        conn: conn.clone(),
                        depth,
                        durability: durability.clone(),
                    },
                    ..self.clone()
                };
                ctx.batch_execute(&format!("SAVEPOINT {name}")).await?;

                match f(ctx.clone()).await {
                    Ok(v) => {
                        ctx.batch_execute(&format!("RELEASE SAVEPOINT {name}"))
                            .await?;
                        crate::logging::savepoint_finished(depth, true, None);
                        Ok(v)
                    }
                    Err(e) => {
                        let _ = ctx
                            .batch_execute(&format!("ROLLBACK TO SAVEPOINT {name}"))
                            .await;
                        crate::logging::savepoint_finished(depth, false, Some(&e));
                        Err(e)
                    }
                }
            }
        }
    }

    /// The top-level transaction on `conn`.
    async fn run_tx<T, F>(&self, conn: Arc<Mutex<Object>>, f: F) -> Result<T>
    where
        F: AsyncFnOnce(DslContext) -> Result<T>,
    {
        {
            let guard = conn.lock().await;
            // Boxed: see `query_inner`.
            Box::pin(Self::begin_with(&guard, &self.settings)).await?;
        }
        let ctx = DslContext {
            exec: Executor::Tx {
                conn,
                depth: 0,
                durability: Arc::default(),
            },
            ..self.clone()
        };
        match f(ctx.clone()).await {
            Ok(v) => match ctx.batch_execute("COMMIT").await {
                Ok(()) => Ok(v),
                // The server didn't answer COMMIT: it may have committed.
                Err(Error::Db(e)) if e.as_db_error().is_none() => {
                    Err(Error::CommitUnknown(e.to_string()))
                }
                Err(e) => Err(e),
            },
            Err(e) => {
                let _ = ctx.batch_execute("ROLLBACK").await;
                Err(e)
            }
        }
    }

    // ---- DSL entry points -------------------------------------------------

    /// Starts a `SELECT` of `list`: a column, a field, or a tuple of them.
    ///
    /// The list fixes the row type: `ctx.select((BOOK.title, BOOK.price))`
    /// fetches `(String, Decimal)` rows. Continue with
    /// [`from`](Select::from), [`where_`](Select::where_) and the other
    /// [`Select`] methods, then [`fetch`](Select::fetch).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rows: Vec<(String, Decimal)> = ctx
    ///     .select((BOOK.title, BOOK.price))
    ///     .from(BOOK)
    ///     .where_(BOOK.status.eq(BookStatus::Published))
    ///     .order_by(BOOK.price.desc())
    ///     .fetch()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn select<L: SelectList>(&self, list: L) -> Select<L> {
        Select::new(Some(self.clone()), list)
    }

    /// Starts a `SELECT <all columns> FROM table` that returns records
    /// ([`fetch`](SelectFrom::fetch)) or entity structs
    /// ([`fetch_into`](SelectFrom::fetch_into)).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let query = ctx.select_from(GENRE).order_by(GENRE.name);
    /// assert_eq!(
    ///     query.render().0,
    ///     "SELECT genres.id, genres.name FROM public.genres ORDER BY genres.name"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn select_from<T: Table>(&self, table: T) -> SelectFrom<T> {
        SelectFrom::new(Some(self.clone()), table)
    }

    /// Starts an `UPDATE` of many rows: chain [`set`](Update::set) and
    /// [`where_`](Update::where_), then [`execute`](Update::execute).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, _) = ctx
    ///     .update(BOOK)
    ///     .set(BOOK.status, BookStatus::OutOfPrint)
    ///     .where_(BOOK.status.eq(BookStatus::Published))
    ///     .render()?;
    /// assert_eq!(sql, "UPDATE public.books SET status = $1 WHERE books.status = $2");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn update<T: Table>(&self, table: T) -> Update<T> {
        Update::new(Some(self.clone()), table)
    }

    /// Starts a `DELETE` of many rows: chain [`where_`](Delete::where_),
    /// then [`execute`](Delete::execute). It always deletes for real, also on
    /// `soft_delete` entities.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, _) = ctx.delete_from(BOOK).where_(BOOK.status.eq(BookStatus::Draft)).render()?;
    /// assert_eq!(sql, "DELETE FROM public.books WHERE books.status = $1");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn delete_from<T: Table>(&self, table: T) -> Delete<T> {
        Delete::new(Some(self.clone()), table)
    }

    // ---- Entity operations --------------------------------------------------

    pub(crate) fn key_condition<E: Entity>(
        key: &E::Key,
        first_param: usize,
    ) -> (String, Vec<&(dyn ToSql + Sync)>) {
        let pk = E::META.primary_key();
        let values = key.key_values();
        let sql = pk
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} = ${}", quote_ident(c), first_param + i))
            .collect::<Vec<_>>()
            .join(" AND ");
        (sql, values)
    }

    fn require_key<E: Entity>() -> Result<()> {
        if E::META.primary_key().is_empty() {
            Err(Error::Unsupported(format!(
                "{} has no primary key",
                E::META.rust_name
            )))
        } else {
            Ok(())
        }
    }

    pub(crate) fn column_list<E: Entity>() -> String {
        E::META
            .columns
            .iter()
            .map(|c| quote_ident(c.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Fetches one row by primary key as an updatable record.
    ///
    /// Renders `SELECT <columns> FROM <table> WHERE <key> = $1`. On a
    /// `soft_delete` entity, soft-deleted rows are not found. Relations marked
    /// `fetch = "always"` are loaded too. Composite keys take the generated
    /// key type (`BookKey`-style) or a tuple convertible into it.
    ///
    /// # Errors
    ///
    /// `Error::NotFound` when no row has this key; `Error::Unsupported` when
    /// the entity has no primary key. Use [`fetch_by_pk_opt`](Self::fetch_by_pk_opt)
    /// to get `None` instead of an error.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_title("Dune".to_string());
    /// book.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_by_pk<T: Table>(
        &self,
        table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<<T::Entity as Entity>::Record> {
        self.fetch_by_pk_opt(table, key)
            .await?
            .ok_or_else(|| Error::NotFound {
                table: <T::Entity as Entity>::META.table.to_string(),
            })
    }

    /// Fetches one row by primary key as an updatable record, or `None` when
    /// it doesn't exist.
    ///
    /// Same query as [`fetch_by_pk`](Self::fetch_by_pk).
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no primary key; database
    /// errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// match ctx.fetch_by_pk_opt(BOOK, 42).await? {
    ///     Some(book) => println!("{}", book.title),
    ///     None => println!("no book 42"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_by_pk_opt<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<Option<<T::Entity as Entity>::Record>> {
        type E<T> = <T as Table>::Entity;
        Self::require_key::<E<T>>()?;
        let key = key.into();
        let (mut cond, params) = Self::key_condition::<E<T>>(&key, 1);
        if let Some(sd) = E::<T>::META.soft_delete {
            cond.push_str(&format!(" AND {} IS NULL", quote_ident(sd)));
        }
        let sql = format!(
            "SELECT {} FROM {} WHERE {cond}",
            Self::column_list::<E<T>>(),
            E::<T>::META.qualified_name()
        );
        let rows = self
            .read(&sql, &params, E::<T>::META.read_from == Some("primary"))
            .await?;
        match rows.first() {
            Some(row) => {
                let mut entity = [E::<T>::from_row(row, 0)?];
                crate::rel::run_loads(self, &mut entity, &[]).await?;
                let [entity] = entity;
                Ok(Some(crate::record::into_record(RecordState::new(entity, self.clone()))))
            }
            None => Ok(None),
        }
    }

    /// Deletes one row by primary key; returns the number of rows deleted
    /// (0 when there was none).
    ///
    /// On a `soft_delete` entity this sets the deletion column to `now()`
    /// instead, and runs the declared soft-delete cascades in the same
    /// transaction; [`hard_delete`](Self::hard_delete) removes the row for
    /// real.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no primary key; database
    /// errors, such as a foreign key that still references the row.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let deleted = ctx.delete_by_pk(BOOK, 42).await?;
    /// assert!(deleted <= 1);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete_by_pk<T: Table>(
        &self,
        table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<u64> {
        type E<T> = <T as Table>::Entity;
        if E::<T>::META.soft_delete.is_none() {
            return self.hard_delete(table, key).await;
        }
        Self::require_key::<E<T>>()?;
        let key = key.into();
        let (cond, params) = Self::key_condition::<E<T>>(&key, 1);
        let rows = self
            .set_deleted_rows(E::<T>::META, true, &cond, &params)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[E::<T>::META]))?;
        Ok(rows.len() as u64)
    }

    /// Restores a soft-deleted row, with the children its cascade deleted;
    /// returns the number of rows restored.
    ///
    /// On an entity with `soft_delete(mode = "archive")`, moves the row back
    /// from `<table>_archive`.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has neither `soft_delete` nor an
    /// archive, or no primary key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "reviews", soft_delete)]
    /// pub struct Review {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub body: String,
    ///     pub deleted_at: Option<DateTime<Utc>>,
    /// }
    /// # rooq::schema! { pub struct ReviewSchema; pg_version = 18; entities = [Review]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.delete_by_pk(REVIEW, 7).await?; // sets deleted_at
    /// ctx.restore(REVIEW, 7).await?; // clears it again
    /// # Ok(())
    /// # }
    /// ```
    pub async fn restore<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<u64> {
        type E<T> = <T as Table>::Entity;
        let meta = E::<T>::META;
        Self::require_key::<E<T>>()?;
        let key = key.into();
        let (cond, params) = Self::key_condition::<E<T>>(&key, 1);
        if meta.archive {
            return Ok(self
                .unarchive_rows(meta, &cond, &params)
                .await
                .map_err(|e| crate::privacy::reference_error(e, &[meta]))?
                .len() as u64);
        }
        if meta.soft_delete.is_none() {
            return Err(Error::Unsupported(format!(
                "{} has no soft_delete(…)",
                meta.rust_name
            )));
        }
        let rows = self
            .set_deleted_rows(meta, false, &cond, &params)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[meta]))?;
        Ok(rows.len() as u64)
    }

    /// A real `DELETE` by primary key, also on `soft_delete` entities;
    /// returns the number of rows deleted.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no primary key; database
    /// errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "reviews", soft_delete)]
    /// pub struct Review {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub body: String,
    ///     pub deleted_at: Option<DateTime<Utc>>,
    /// }
    /// # rooq::schema! { pub struct ReviewSchema; pg_version = 18; entities = [Review]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// // Erases the row instead of setting deleted_at.
    /// ctx.hard_delete(REVIEW, 7).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn hard_delete<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<u64> {
        type E<T> = <T as Table>::Entity;
        Self::require_key::<E<T>>()?;
        let key = key.into();
        let (cond, params) = Self::key_condition::<E<T>>(&key, 1);
        let meta = E::<T>::META;
        let dml = format!("DELETE FROM {} WHERE {cond}", meta.qualified_name());
        let sql = crate::changes::Write {
            meta,
            op: crate::changes::WriteOp::Delete,
            ctes: "",
            dml: &dml,
            before: None,
            returning: None,
        }
        .sql();
        self.writer(meta)
            .await?
            .execute(&sql, &params)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[meta]))
    }

    /// Inserts one row and returns it as a record, with every default,
    /// identity and generated value filled in.
    ///
    /// Renders `INSERT INTO <table> (…) VALUES (…) RETURNING <columns>`.
    /// Fields set to `Defaultable::Default` render as `DEFAULT`, so the
    /// column's database default applies.
    ///
    /// # Errors
    ///
    /// Database errors: a unique or check violation, or a foreign key to a
    /// missing row (reported as `Error::ReferenceNotFound`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx
    ///     .insert_new(NewBook {
    ///         isbn: "978-0441013593".into(),
    ///         title: "Dune".into(),
    ///         author_id: Some(7),
    ///         price: Defaultable::Value(Decimal::new(1099, 2)),
    ///         status: Defaultable::Default,
    ///         tags: Defaultable::Default,
    ///         version: Defaultable::Default,
    ///         created_at: Defaultable::Default,
    ///     })
    ///     .await?;
    /// println!("book {} created at {}", book.id, book.created_at);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn insert_new<N: NewRow>(&self, new: N) -> Result<<N::Entity as Entity>::Record> {
        let mut records = self.insert_all(vec![new]).await?;
        Ok(records.remove(0))
    }

    /// Inserts many rows in as few statements as possible (one per 60,000
    /// parameters) and returns them as records, in order.
    ///
    /// Several rows are sent as one array per column
    /// (`INSERT … SELECT * FROM unnest($1::t[], …) RETURNING …`), so the
    /// statement is the same for any row count and is prepared once. A column
    /// that is `Defaultable::Default` in every row is left out. When a column
    /// is `Default` in some rows only, or has an array type, the rows go in a
    /// multi-row `INSERT … VALUES (…), (…)` with `DEFAULT` slots instead.
    ///
    /// # Errors
    ///
    /// Database errors, as for [`insert_new`](Self::insert_new). Without an
    /// enclosing [`transaction`](Self::transaction), the statements of a
    /// batch larger than one statement commit separately.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let genres = ctx
    ///     .insert_all(vec![
    ///         NewGenre { name: "Science fiction".into() },
    ///         NewGenre { name: "Fantasy".into() },
    ///     ])
    ///     .await?;
    /// assert_eq!(genres.len(), 2);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn insert_all<N: NewRow>(
        &self,
        rows: Vec<N>,
    ) -> Result<Vec<<N::Entity as Entity>::Record>> {
        if let Some(o) = self.observer() {
            o.on_batch(<N::Entity as Entity>::META.rust_name, rows.len());
        }
        let mut entities = self.insert_rows_with(&rows, &[]).await?;
        crate::rel::run_loads(self, &mut entities, &[]).await?;
        Ok(entities
            .into_iter()
            .map(|e| crate::record::into_record(RecordState::new(e, self.clone())))
            .collect())
    }

    /// Inserts `rows`, replacing the values of `overrides` columns (FK columns
    /// filled from a parent). Returns the inserted entities.
    pub(crate) async fn insert_rows_with<N: NewRow>(
        &self,
        rows: &[N],
        overrides: &[(&'static str, Bind)],
    ) -> Result<Vec<N::Entity>> {
        self.insert_rows_conflict(rows, overrides, None).await
    }

    /// [`insert_rows_with`](Self::insert_rows_with) with an `ON CONFLICT …` clause.
    pub(crate) async fn insert_rows_conflict<N: NewRow>(
        &self,
        rows: &[N],
        overrides: &[(&'static str, Bind)],
        conflict: Option<&str>,
    ) -> Result<Vec<N::Entity>> {
        let meta = <N::Entity as Entity>::META;
        let cols = N::insert_columns();
        if let (Some(_), Some(_)) = (conflict, meta.columns.iter().find(|c| c.numbered.is_some())) {
            return Err(Error::Unsupported(format!(
                "{}: upserts on a `numbered` entity aren't supported",
                meta.rust_name
            )));
        }
        if let Some(nc) = meta.columns.iter().find(|c| c.numbered.is_some()) {
            if cols.contains(&nc.name) {
                return self.insert_numbered(rows, overrides, nc).await;
            }
        }
        let per_row = cols.len().max(1);
        let chunk = (60_000 / per_row).max(1);
        let mut out = Vec::with_capacity(rows.len());
        // `key_allocation = "client_generated"`: UUIDv7 keys made here.
        let client_keys: Vec<&'static str> = meta
            .columns
            .iter()
            .filter(|c| c.key_allocation == Some(crate::meta::KeyAllocation::ClientGenerated))
            .map(|c| c.name)
            .collect();
        let generated: Vec<Vec<Option<uuid::Uuid>>> = rows
            .iter()
            .map(|r| {
                r.values()
                    .into_iter()
                    .zip(cols)
                    .map(|(v, c)| {
                        (v.is_none() && client_keys.contains(c)).then(uuid::Uuid::now_v7)
                    })
                    .collect()
            })
            .collect();
        for (part_no, part) in rows.chunks(chunk).enumerate() {
            // Several rows bind one array per column (`SELECT * FROM unnest(…)`),
            // so the statement is the same for every row count and is prepared
            // once. VALUES lists would make each row count a new statement.
            let base = part_no * chunk;
            let vals: Vec<Vec<Option<&(dyn ToSql + Sync)>>> = part.iter().map(|r| r.values()).collect();
            let slot = |ri: usize, ci: usize| -> Option<&(dyn ToSql + Sync)> {
                match overrides.iter().find(|(o, _)| *o == cols[ci]) {
                    Some((_, b)) => Some(b.as_ref() as &(dyn ToSql + Sync)),
                    None => vals[ri][ci]
                        .or_else(|| generated[base + ri][ci].as_ref().map(|u| u as &(dyn ToSql + Sync))),
                }
            };
            let arrays = if part.len() > 1 {
                unnest_columns(meta, cols, part.len(), slot)
            } else {
                None
            };
            let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
            if let Some(arrays) = &arrays {
                let names: Vec<String> = arrays.iter().map(|(ci, _, _)| quote_ident(cols[*ci])).collect();
                let sources: Vec<String> = arrays
                    .iter()
                    .enumerate()
                    .map(|(i, (_, ty, a))| {
                        params.push(a);
                        format!("${}::{ty}[]", i + 1)
                    })
                    .collect();
                let dml = format!(
                    "INSERT INTO {} ({}) SELECT * FROM unnest({})",
                    meta.qualified_name(),
                    names.join(", "),
                    sources.join(", "),
                );
                let dml = match conflict {
                    Some(c) => format!("{dml} {c}"),
                    None => dml,
                };
                for e in self.insert_returning::<N::Entity>(meta, &dml, &params).await? {
                    out.push(e);
                }
                continue;
            }
            let mut tuples = Vec::with_capacity(part.len());
            for (row_no, row) in part.iter().enumerate() {
                let gen_row = &generated[part_no * chunk + row_no];
                let slots: Vec<String> = row
                    .values()
                    .into_iter()
                    .zip(cols)
                    .enumerate()
                    .map(|(ci, (v, c))| match overrides.iter().find(|(o, _)| o == c) {
                        Some((_, b)) => {
                            params.push(b.as_ref() as &(dyn ToSql + Sync));
                            format!("${}", params.len())
                        }
                        None => match (v, &gen_row[ci]) {
                            (Some(v), _) => {
                                params.push(v);
                                format!("${}", params.len())
                            }
                            (None, Some(id)) => {
                                params.push(id);
                                format!("${}", params.len())
                            }
                            (None, None) => "DEFAULT".to_string(),
                        },
                    })
                    .collect();
                tuples.push(format!("({})", slots.join(", ")));
            }
            let dml = if cols.is_empty() {
                format!("INSERT INTO {} DEFAULT VALUES", meta.qualified_name())
            } else {
                format!(
                    "INSERT INTO {} ({}) VALUES {}",
                    meta.qualified_name(),
                    cols.iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", "),
                    tuples.join(", "),
                )
            };
            let dml = match conflict {
                Some(c) => format!("{dml} {c}"),
                None => dml,
            };
            for e in self.insert_returning::<N::Entity>(meta, &dml, &params).await? {
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Runs the `INSERT` `dml` with change capture and `RETURNING` the
    /// entity's columns.
    async fn insert_returning<E: Entity>(
        &self,
        meta: &'static crate::meta::EntityMeta,
        dml: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<E>> {
        let ret = Self::column_list::<E>();
        let sql = crate::changes::Write {
            meta,
            op: crate::changes::WriteOp::Insert,
            ctes: "",
            dml,
            before: None,
            returning: Some(&ret),
        }
        .sql();
        let rows = self
            .writer(meta)
            .await?
            .query(&sql, params)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[meta]))?;
        rows.iter().map(|row| E::from_row(row, 0)).collect()
    }

    /// Reserves `n` keys of `table`'s identity column ahead of inserts.
    ///
    /// By default it takes `n` `nextval`s in one round trip. With
    /// `key_allocation = "pooled"` on the column, it takes one `nextval` per
    /// block of `increment` keys (the sequence must be created with that
    /// increment). The keys are never handed out again, even if unused.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no identity column.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let ids = ctx.allocate_keys(GENRE, 3).await?;
    /// assert_eq!(ids.len(), 3);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn allocate_keys<T: Table>(&self, _table: T, n: usize) -> Result<Vec<i64>> {
        let meta = <T::Entity as Entity>::META;
        let col = meta
            .columns
            .iter()
            .find(|c| c.identity.is_some())
            .ok_or_else(|| Error::Unsupported(format!("{} has no identity column", meta.rust_name)))?;
        let seq_sql = "pg_get_serial_sequence($1, $2)";
        let table = meta.qualified_name();
        let n_i = n as i64;
        match col.key_allocation {
            Some(crate::meta::KeyAllocation::Pooled) => {
                let inc = col.identity.and_then(|i| i.increment).unwrap_or(1).max(1);
                let blocks = (n_i + inc - 1) / inc;
                let rows = self
                    .query(
                        &format!("SELECT nextval({seq_sql}) FROM generate_series(1, $3::bigint)"),
                        &[&table, &col.name, &blocks],
                    )
                    .await?;
                let mut out = Vec::with_capacity(n);
                for r in rows {
                    let start: i64 = r.get(0);
                    out.extend(start..start + inc);
                }
                out.truncate(n);
                Ok(out)
            }
            _ => {
                let rows = self
                    .query(
                        &format!("SELECT nextval({seq_sql}) FROM generate_series(1, $3::bigint)"),
                        &[&table, &col.name, &n_i],
                    )
                    .await?;
                Ok(rows.iter().map(|r| r.get(0)).collect())
            }
        }
    }

    /// Inserts rows of an entity with a `numbered(within = …)` key part,
    /// one statement per row. With a counter on the parent, one
    /// `UPDATE … RETURNING` reserves the number in the same statement;
    /// otherwise the parent row is locked (`FOR NO KEY UPDATE`) and the next
    /// number is `max + 1` among its children, in one transaction.
    async fn insert_numbered<N: NewRow>(
        &self,
        rows: &[N],
        overrides: &[(&'static str, Bind)],
        nc: &'static crate::meta::ColumnMeta,
    ) -> Result<Vec<N::Entity>> {
        let meta = <N::Entity as Entity>::META;
        let numbered = nc.numbered.expect("numbered column");
        let cols = N::insert_columns();
        // The FK whose columns are the `within` columns leads to the parent.
        let parent = meta.constraints.iter().find_map(|c| match &c.kind {
            crate::meta::ConstraintKind::ForeignKey {
                columns,
                target,
                ref_columns,
                ..
            } if columns.len() == numbered.within.len()
                && numbered.within.iter().all(|w| columns.contains(w)) =>
            {
                let t = target();
                let refs: Vec<&'static str> = if ref_columns.is_empty() {
                    t.primary_key().to_vec()
                } else {
                    ref_columns.to_vec()
                };
                // (child column, parent column) in `within` order.
                let pairs: Vec<(&'static str, &'static str)> = numbered
                    .within
                    .iter()
                    .map(|w| {
                        let i = columns.iter().position(|c| c == w).expect("within column");
                        (*w, refs[i])
                    })
                    .collect();
                Some((t, pairs))
            }
            _ => None,
        });
        let run = async |ctx: DslContext| -> Result<Vec<N::Entity>> {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
                let mut slots: Vec<String> = Vec::new();
                let mut numbered_default = false;
                for (v, c) in row.values().into_iter().zip(cols) {
                    match overrides.iter().find(|(o, _)| o == c) {
                        Some((_, b)) => {
                            params.push(b.as_ref() as &(dyn ToSql + Sync));
                            slots.push(format!("${}", params.len()));
                        }
                        None => match v {
                            Some(v) => {
                                params.push(v);
                                slots.push(format!("${}", params.len()));
                            }
                            None if *c == nc.name => {
                                numbered_default = true;
                                slots.push(String::new());
                            }
                            None => slots.push("DEFAULT".into()),
                        },
                    }
                }
                let slot_of = |col: &str| -> Option<String> {
                    cols.iter()
                        .position(|c| *c == col)
                        .map(|i| slots[i].clone())
                        .filter(|s| s.starts_with('$'))
                };
                let within: Vec<(&'static str, String)> = numbered
                    .within
                    .iter()
                    .map(|w| {
                        slot_of(w).map(|s| (*w, s)).ok_or_else(|| {
                            Error::Unsupported(format!(
                                "{}: numbered(within = …) needs a value for {w}",
                                meta.rust_name
                            ))
                        })
                    })
                    .collect::<Result<_>>()?;
                let n_pos = cols.iter().position(|c| *c == nc.name).expect("numbered column");
                let col_list = cols
                    .iter()
                    .map(|c| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let (ctes, dml) = if !numbered_default {
                    (String::new(), format!(
                        "INSERT INTO {} ({col_list}) VALUES ({})",
                        meta.qualified_name(),
                        slots.join(", "),
                    ))
                } else if let Some((sch, tbl, counter)) = numbered.counter {
                    let (_, pairs) = parent.as_ref().ok_or_else(|| {
                        Error::Unsupported(format!(
                            "{}: numbered(counter = …) needs a foreign key on the within columns",
                            meta.rust_name
                        ))
                    })?;
                    let cond = pairs
                        .iter()
                        .map(|(child, p)| {
                            let s = &within.iter().find(|(w, _)| w == child).expect("within").1;
                            format!("{} = {s}", quote_ident(p))
                        })
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    slots[n_pos] = "__n.v".into();
                    let c = quote_ident(counter);
                    (
                        format!(
                            "__n AS (UPDATE {} SET {c} = {c} + 1 WHERE {cond} RETURNING {c} - 1 AS v)",
                            crate::ident::qualified(sch, tbl),
                        ),
                        format!(
                            "INSERT INTO {} ({col_list}) SELECT {} FROM __n",
                            meta.qualified_name(),
                            slots.join(", "),
                        ),
                    )
                } else {
                    match &parent {
                        Some((t, pairs)) => {
                            let mut lock_params: Vec<&(dyn ToSql + Sync)> = Vec::new();
                            let cond = pairs
                                .iter()
                                .map(|(child, p)| {
                                    let s = &within.iter().find(|(w, _)| w == child).expect("within").1;
                                    let idx: usize = s[1..].parse().expect("slot number");
                                    lock_params.push(params[idx - 1]);
                                    format!("{} = ${}", quote_ident(p), lock_params.len())
                                })
                                .collect::<Vec<_>>()
                                .join(" AND ");
                            ctx.query(
                                &format!(
                                    "SELECT 1 FROM {} WHERE {cond} FOR NO KEY UPDATE",
                                    t.qualified_name()
                                ),
                                &lock_params,
                            )
                            .await?;
                        }
                        None => {
                            ctx.batch_execute(&format!(
                                "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
                                meta.qualified_name()
                            ))
                            .await?;
                        }
                    }
                    let cond = within
                        .iter()
                        .map(|(w, s)| format!("{} = {s}", quote_ident(w)))
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    slots[n_pos] = format!(
                        "(SELECT COALESCE(max({}), 0) + 1 FROM {} WHERE {cond})",
                        quote_ident(nc.name),
                        meta.qualified_name()
                    );
                    (String::new(), format!(
                        "INSERT INTO {} ({col_list}) VALUES ({})",
                        meta.qualified_name(),
                        slots.join(", "),
                    ))
                };
                let ret = Self::column_list::<N::Entity>();
                let sql = crate::changes::Write {
                    meta,
                    op: crate::changes::WriteOp::Insert,
                    ctes: &ctes,
                    dml: &dml,
                    before: None,
                    returning: Some(&ret),
                }
                .sql();
                let rows = ctx
                    .writer(meta)
                    .await?
                    .query(&sql, &params)
                    .await
                    .map_err(|e| crate::privacy::reference_error(e, &[meta]))?;
                for r in rows {
                    out.push(N::Entity::from_row(&r, 0)?);
                }
            }
            Ok(out)
        };
        if numbered.counter.is_some() && self.in_transaction() {
            run(self.clone()).await
        } else {
            self.transaction(run).await
        }
    }

    /// Updates the fields set in `patch` on one row, without fetching it
    /// first; returns the number of rows updated (0 when the patch is empty or
    /// the row doesn't exist).
    ///
    /// Renders `UPDATE <table> SET <set fields> WHERE <key> = $n`; a version
    /// column is incremented but not checked. To check it, use a record and
    /// [`store`](crate::RecordState::store).
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no primary key; database
    /// errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let patch = BookPatch {
    ///     price: Some(Decimal::new(899, 2)),
    ///     status: Some(BookStatus::Published),
    ///     ..Default::default()
    /// };
    /// let updated = ctx.update_by_pk(42, &patch).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn update_by_pk<P: PatchRow>(
        &self,
        key: impl Into<<P::Entity as Entity>::Key>,
        patch: &P,
    ) -> Result<u64> {
        Self::require_key::<P::Entity>()?;
        let changes = patch.changes();
        if changes.is_empty() {
            return Ok(0);
        }
        let key = key.into();
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
        let mut sets = Vec::new();
        for (col, v) in &changes {
            params.push(*v);
            sets.push(format!("{} = ${}", quote_ident(col), params.len()));
        }
        if let Some(version) = <P::Entity as Entity>::META.version_column() {
            sets.push(version.version_bump());
        }
        let (cond, key_params) = Self::key_condition::<P::Entity>(&key, params.len() + 1);
        params.extend(key_params);
        let meta = <P::Entity as Entity>::META;
        let t = meta.qualified_name();
        let dml = format!("UPDATE {t} SET {} WHERE {cond}", sets.join(", "));
        let sql = crate::changes::Write {
            meta,
            op: crate::changes::WriteOp::Update,
            ctes: "",
            dml: &dml,
            before: Some((&t, &cond)),
            returning: None,
        }
        .sql();
        self.writer(meta)
            .await?
            .execute(&sql, &params)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[<P::Entity as Entity>::META]))
    }
}

/// A pending `REFRESH MATERIALIZED VIEW`, from
/// [`DslContext::refresh_materialized`]; `.await` it to run.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(View, Debug, Clone)]
/// # #[rooq(view = "author_stats", materialized, sql = "SELECT 1::bigint AS author_id, 0::bigint AS books")]
/// # pub struct AuthorStats { pub author_id: i64, pub books: i64 }
/// # rooq::schema! { pub struct S; pg_version = 18; entities = [AuthorStats]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// ctx.refresh_materialized(AUTHOR_STATS).concurrently().await?;
/// # Ok(())
/// # }
/// ```
pub struct RefreshMaterialized {
    ctx: DslContext,
    name: String,
    concurrently: bool,
}

impl RefreshMaterialized {
    /// Adds `CONCURRENTLY`: readers aren't blocked while the view refreshes.
    ///
    /// PostgreSQL requires a unique index on the view for this, and the view
    /// must already be populated.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(View, Debug, Clone)]
    /// # #[rooq(view = "author_stats", materialized, sql = "SELECT 1::bigint AS author_id, 0::bigint AS books")]
    /// # pub struct AuthorStats { pub author_id: i64, pub books: i64 }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [AuthorStats]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.refresh_materialized(AUTHOR_STATS).concurrently().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn concurrently(mut self) -> Self {
        self.concurrently = true;
        self
    }
}

impl std::future::IntoFuture for RefreshMaterialized {
    type Output = Result<()>;
    type IntoFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let c = if self.concurrently {
                "CONCURRENTLY "
            } else {
                ""
            };
            self.ctx
                .batch_execute(&format!("REFRESH MATERIALIZED VIEW {c}{}", self.name))
                .await
        })
    }
}

impl DslContext {
    /// Refreshes a materialized view declared with `#[derive(View)] #[rooq(materialized)]`.
    ///
    /// Returns a [`RefreshMaterialized`] to `.await`; call
    /// [`concurrently`](RefreshMaterialized::concurrently) on it first to keep
    /// readers unblocked. Renders `REFRESH MATERIALIZED VIEW [CONCURRENTLY] <view>`.
    ///
    /// # Panics
    ///
    /// In debug builds, when `view` is not a materialized view.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(View, Debug, Clone)]
    /// #[rooq(
    ///     view = "author_stats",
    ///     materialized,
    ///     sql = "SELECT author_id, count(*) AS books FROM public.books GROUP BY author_id"
    /// )]
    /// pub struct AuthorStats {
    ///     pub author_id: Option<i64>,
    ///     pub books: i64,
    /// }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [AuthorStats]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.refresh_materialized(AUTHOR_STATS).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn refresh_materialized<T: Table>(&self, view: T) -> RefreshMaterialized {
        let meta = <T::Entity as Entity>::META;
        debug_assert!(
            meta.view.as_ref().is_some_and(|v| v.materialized),
            "{} is not a materialized view",
            meta.table
        );
        let source = view.source();
        RefreshMaterialized {
            ctx: self.clone(),
            name: crate::ident::qualified(source.schema, source.table),
            concurrently: false,
        }
    }
}

/// Polls all futures together: tokio-postgres pipelines their messages on
/// one connection, so the prepares take one round trip.
/// The columns of a batch as arrays for `unnest(…)`: `(column index, SQL
/// type, values)`. A column DEFAULT in every row is left out, so the server
/// fills it in. `None` when that doesn't work: a column is DEFAULT in some
/// rows only, every column is DEFAULT, or a column's type can't be an array
/// element (`unnest` flattens arrays of arrays).
fn unnest_columns<'a>(
    meta: &'static crate::meta::EntityMeta,
    cols: &[&'static str],
    rows: usize,
    slot: impl Fn(usize, usize) -> Option<&'a (dyn ToSql + Sync)>,
) -> Option<Vec<(usize, String, ValueArray<'a>)>> {
    let mut out = Vec::with_capacity(cols.len());
    for (ci, col) in cols.iter().enumerate() {
        let values: Vec<Option<&(dyn ToSql + Sync)>> = (0..rows).map(|ri| slot(ri, ci)).collect();
        let present = values.iter().filter(|v| v.is_some()).count();
        if present == 0 {
            continue;
        }
        if present < rows {
            return None;
        }
        let ty = crate::rel::sql_type_of(meta, col);
        let lower = ty.to_ascii_lowercase();
        if lower.ends_with(']') || lower.contains("serial") || lower.contains(" to ") {
            return None;
        }
        out.push((ci, without_typmod(&ty), ValueArray(values.into_iter().flatten().collect())));
    }
    (!out.is_empty()).then_some(out)
}

/// `ty` without its type modifiers: `varchar(17)` → `varchar`,
/// `numeric(10, 2)` → `numeric`, `timestamp(3) with time zone` →
/// `timestamp with time zone`.
///
/// The `unnest` arrays are cast to this, not to the column's full type: an
/// explicit cast to `varchar(n)`, `char(n)` or `bit(n)` silently truncates,
/// where storing into the column rejects a value that is too long (22001), as
/// a single-row insert does.
fn without_typmod(ty: &str) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut depth = 0u32;
    for ch in ty.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Borrowed values bound as one PostgreSQL array (binary format), like
/// [`BindArray`](crate::dsl::BindArray) without owning them.
#[derive(Debug)]
struct ValueArray<'a>(Vec<&'a (dyn ToSql + Sync)>);

impl ToSql for ValueArray<'_> {
    fn to_sql(
        &self,
        ty: &postgres_types::Type,
        out: &mut bytes::BytesMut,
    ) -> std::result::Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        use bytes::BufMut;
        let elem = match ty.kind() {
            postgres_types::Kind::Array(e) => e,
            _ => return Err(format!("ValueArray bound to non-array type {ty}").into()),
        };
        out.put_i32(1); // dimensions
        let null_flag = out.len();
        out.put_i32(0);
        out.put_u32(elem.oid());
        out.put_i32(i32::try_from(self.0.len())?);
        out.put_i32(1); // lower bound
        let mut has_null = false;
        for v in &self.0 {
            let len_at = out.len();
            out.put_i32(0);
            match v.to_sql_checked(elem, out)? {
                postgres_types::IsNull::Yes => {
                    has_null = true;
                    out[len_at..len_at + 4].copy_from_slice(&(-1i32).to_be_bytes());
                }
                postgres_types::IsNull::No => {
                    let len = i32::try_from(out.len() - len_at - 4)?;
                    out[len_at..len_at + 4].copy_from_slice(&len.to_be_bytes());
                }
            }
        }
        if has_null {
            out[null_flag..null_flag + 4].copy_from_slice(&1i32.to_be_bytes());
        }
        Ok(postgres_types::IsNull::No)
    }

    fn accepts(ty: &postgres_types::Type) -> bool {
        matches!(ty.kind(), postgres_types::Kind::Array(_))
    }

    postgres_types::to_sql_checked!();
}

async fn futures_join<F: std::future::Future>(futs: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut futs: Vec<std::pin::Pin<Box<F>>> = futs.map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = futs.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (f, o) in futs.iter_mut().zip(out.iter_mut()) {
            if o.is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => *o = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.into_iter().map(|o| o.expect("ready")).collect()
}

/// The SQL of `fetch_by_pk`, `delete_by_pk` and a full single-row insert on
/// `meta`, exactly as those operations render it, so that warm-up fills the
/// statement cache they use.
///
/// [`DslContext::connect_warm`] prepares these on every new connection.
/// Returns nothing for views and entities without a primary key; the insert
/// is left out for entities with a `numbered` column.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let sql = rooq::exec::warm_statements(Genre::META);
/// assert_eq!(sql[0], "SELECT id, name FROM public.genres WHERE id = $1");
/// ```
pub fn warm_statements(meta: &'static crate::meta::EntityMeta) -> Vec<String> {
    let pk = meta.primary_key();
    if pk.is_empty() || meta.is_view() {
        return Vec::new();
    }
    let cols = meta
        .columns
        .iter()
        .map(|c| quote_ident(c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let cond = pk
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} = ${}", quote_ident(c), i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let t = meta.qualified_name();
    let mut fetch_cond = cond.clone();
    if let Some(sd) = meta.soft_delete {
        fetch_cond.push_str(&format!(" AND {} IS NULL", quote_ident(sd)));
    }
    let fetch = format!("SELECT {cols} FROM {t} WHERE {fetch_cond}");
    let delete = match meta.soft_delete {
        Some(sd) => {
            let c = quote_ident(sd);
            let state = format!("({cond}) AND {c} IS NULL");
            let mut sets = vec![format!("{c} = now()")];
            if let Some(v) = meta.version_column() {
                sets.push(v.version_bump());
            }
            let dml = format!("UPDATE {t} SET {} WHERE {state}", sets.join(", "));
            crate::changes::Write {
                meta,
                op: crate::changes::WriteOp::Update,
                ctes: "",
                dml: &dml,
                before: Some((&t, &state)),
                returning: Some(&cols),
            }
            .sql()
        }
        None => {
            let dml = format!("DELETE FROM {t} WHERE {cond}");
            crate::changes::Write {
                meta,
                op: crate::changes::WriteOp::Delete,
                ctes: "",
                dml: &dml,
                before: None,
                returning: None,
            }
            .sql()
        }
    };
    // The single-row insert with every writable column given (no `DEFAULT`).
    let ins_cols: Vec<&str> = meta
        .columns
        .iter()
        .filter(|c| c.generated.is_none() && !c.identity.is_some_and(|i| i.always))
        .map(|c| c.name)
        .collect();
    let mut out = vec![fetch, delete];
    if !ins_cols.is_empty() && meta.columns.iter().all(|c| c.numbered.is_none()) {
        let dml = format!(
            "INSERT INTO {t} ({}) VALUES ({})",
            ins_cols.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", "),
            (1..=ins_cols.len()).map(|i| format!("${i}")).collect::<Vec<_>>().join(", ")
        );
        out.push(
            crate::changes::Write {
                meta,
                op: crate::changes::WriteOp::Insert,
                ctes: "",
                dml: &dml,
                before: None,
                returning: Some(&cols),
            }
            .sql(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::without_typmod;

    #[test]
    fn without_typmod_keeps_the_base_type() {
        assert_eq!(without_typmod("varchar(17)"), "varchar");
        assert_eq!(without_typmod("numeric(10, 2)"), "numeric");
        assert_eq!(without_typmod("character(3)"), "character");
        assert_eq!(without_typmod("timestamp(3) with time zone"), "timestamp with time zone");
        assert_eq!(without_typmod("public.book_status"), "public.book_status");
        assert_eq!(without_typmod("text"), "text");
    }
}
