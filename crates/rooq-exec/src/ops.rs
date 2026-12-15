//! Operations, governance and distribution helpers on [`DslContext`].
//!
//! This module holds the runtime side of the features declared on entities
//! and in `schema!`: tenancy and workload settings, estimated counts, managed
//! partitions, history and audit trails, retention, queues, the
//! transactional outbox, advisory locks, and health checks (`doctor`, index
//! advice, the runtime-role check, row layout analysis). Every helper renders
//! plain SQL that is visible in traces and runs through [`DslContext`], so
//! transaction-local settings and statement labels apply.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let books = ctx.select_from(BOOK);
//! let n = ctx.count(&books, Count::Estimated).await?;
//! println!("about {} books", n.value());
//!
//! for finding in ctx.doctor().await? {
//!     println!("{finding}");
//! }
//! # Ok(())
//! # }
//! ```

use std::fmt::Write as _;
use std::time::Duration;

use chrono::{DateTime, Utc};
use postgres_types::ToSql;

use crate::dsl::{Bind, Select, SelectFrom, SelectList, Table};
use crate::entity::{Entity, KeyValue, NewRow};
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::{qualified, quote_ident};
use crate::meta::EntityMeta;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// The default setting that carries the tenant id.
///
/// [`DslContext::for_tenant`] writes it unless
/// `schema! { tenancy = shared(setting = …) }` names another one; the
/// row-level security policies Rooq generates read it back with
/// `current_setting`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::ops::DEFAULT_TENANT_SETTING, "app.tenant_id");
/// ```
pub const DEFAULT_TENANT_SETTING: &str = "app.tenant_id";
/// The setting that carries the actor written to history and audit rows.
///
/// [`DslContext::with_actor`] writes it; the history triggers read it.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::ops::DEFAULT_ACTOR_SETTING, "app.actor");
/// ```
pub const DEFAULT_ACTOR_SETTING: &str = "app.actor";

/// A workload class: a name for a set of session settings and, optionally,
/// a pool of its own.
///
/// Register a class's [`ClassSettings`] with [`DslContext::register_class`]
/// and apply them with [`DslContext::class`], or apply settings directly with
/// [`DslContext::with_class`].
///
/// # Examples
///
/// ```
/// use rooq::QueryClass;
///
/// assert_eq!(QueryClass::Report.name(), "report");
/// assert_eq!(QueryClass::Custom("export".into()).name(), "export");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum QueryClass {
    /// Short, latency-sensitive requests.
    Interactive,
    /// Long-running reads such as reports.
    Report,
    /// Background and bulk work.
    Batch,
    /// A class with a name of your choice.
    Custom(String),
}

impl QueryClass {
    /// The class's name: `interactive`, `report`, `batch` or the custom name.
    ///
    /// It appears as `application_name = rooq/<name>` (unless the class sets
    /// its own) and as the `class` label of [`Metrics`](crate::Metrics).
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::QueryClass::Batch.name(), "batch");
    /// ```
    pub fn name(&self) -> &str {
        match self {
            QueryClass::Interactive => "interactive",
            QueryClass::Report => "report",
            QueryClass::Batch => "batch",
            QueryClass::Custom(n) => n,
        }
    }
}

/// Settings of a workload class, applied with `set_config(…, true)` at the
/// start of each transaction.
///
/// Every field is optional: [`Default`] leaves the server's values alone,
/// except `application_name`, which becomes `rooq/<class>`. Apply the
/// settings with [`DslContext::with_class`], or register them once with
/// [`DslContext::register_class`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use std::time::Duration;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let reports = ClassSettings {
///     statement_timeout: Some(Duration::from_secs(30)),
///     work_mem: Some("64MB".into()),
///     ..Default::default()
/// };
/// let ctx = ctx.with_class(&QueryClass::Report, &reports);
/// let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
pub struct ClassSettings {
    /// `statement_timeout`: statements running longer are cancelled.
    pub statement_timeout: Option<Duration>,
    /// `lock_timeout`: how long a statement waits for a lock.
    pub lock_timeout: Option<Duration>,
    /// `idle_in_transaction_session_timeout`.
    pub idle_in_transaction_session_timeout: Option<Duration>,
    /// `transaction_timeout` (PostgreSQL 17+).
    pub transaction_timeout: Option<Duration>,
    /// `work_mem`, written as PostgreSQL accepts it (`"64MB"`).
    pub work_mem: Option<String>,
    /// `application_name`; defaults to `rooq/<class>`.
    pub application_name: Option<String>,
    /// A pool of the class's own (a bulkhead), used outside transactions.
    pub pool: Option<deadpool_postgres::Pool>,
    /// Any other `(setting, value)` pairs.
    pub extra: Vec<(String, String)>,
    /// Where the class's reads go; `None` keeps the context's routing.
    pub read_from: Option<ReadFrom>,
}

/// Read routing of a workload class ([`ClassSettings::read_from`]).
///
/// # Examples
///
/// ```
/// use rooq::{ClassSettings, ReadFrom};
///
/// let reports = ClassSettings { read_from: Some(ReadFrom::Replica), ..Default::default() };
/// assert_eq!(reports.read_from, Some(ReadFrom::Replica));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFrom {
    /// Reads go to the primary.
    Primary,
    /// Reads go to a fresh replica, falling back as the replica policy says.
    Replica,
    /// The default routing (see [`replica`](crate::replica)).
    Auto,
}

impl std::fmt::Debug for ClassSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassSettings")
            .field("statement_timeout", &self.statement_timeout)
            .field("lock_timeout", &self.lock_timeout)
            .field("transaction_timeout", &self.transaction_timeout)
            .field("work_mem", &self.work_mem)
            .field("pool", &self.pool.is_some())
            .finish_non_exhaustive()
    }
}

/// The `synchronous_commit` setting of a context's transactions.
///
/// Set it with [`DslContext::with_durability`]. Without an explicit setting,
/// a transaction that writes only entities declared with
/// `#[rooq(durability = "relaxed")]` commits as [`Relaxed`](Durability::Relaxed).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// # fn main() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://localhost/app")?;
/// let fast = ctx.with_durability(Durability::Relaxed);
/// assert!(fast.settings().contains(&("synchronous_commit".into(), "off".into())));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// `on`: the server default.
    Strict,
    /// `off`: commits don't wait for the WAL flush; a crash can lose the last
    /// few hundred milliseconds of commits, never half a transaction.
    Relaxed,
    /// `remote_apply`: the commit returns once synchronous standbys can serve it.
    ReplicaVisible,
}

/// The `plan_cache_mode` setting of a context's statements.
///
/// Set it with [`DslContext::with_plan`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// # fn main() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://localhost/app")?.with_plan(PlanMode::Custom);
/// assert!(ctx.settings().contains(&("plan_cache_mode".into(), "force_custom_plan".into())));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanMode {
    /// `auto`: the server default.
    Auto,
    /// `force_custom_plan`: plan with the actual bind values (skewed columns).
    Custom,
    /// `force_generic_plan`.
    Generic,
}

fn millis(d: Duration) -> String {
    format!("{}ms", d.as_millis())
}

impl DslContext {
    /// Sets the tenant for every transaction of the returned context:
    /// `set_config('app.tenant_id', $1, true)` after `BEGIN`. Row-level
    /// security then shows and accepts only this tenant's rows, and inserts
    /// fill the tenant column from the setting.
    ///
    /// The setting is [`DEFAULT_TENANT_SETTING`] unless
    /// [`with_tenant_setting`](Self::with_tenant_setting) named another one.
    /// With [`with_tenant_schemas`](Self::with_tenant_schemas) (schema per
    /// tenant), it instead renders the template schema as `<prefix><tenant>`
    /// in every statement; the tenant must then be letters, digits and `_`.
    ///
    /// # Panics
    ///
    /// With schema per tenant, panics when `tenant` is empty, contains
    /// anything but ASCII letters, digits and `_`, or maps to the template
    /// schema itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let shop = ctx.for_tenant(42);
    /// assert!(shop.settings().contains(&("app.tenant_id".into(), "42".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn for_tenant(&self, tenant: impl ToString) -> DslContext {
        let tenant = tenant.to_string();
        if let Some(ts) = self.tenant_schemas.clone() {
            let (template, prefix) = &*ts;
            assert!(
                !tenant.is_empty() && tenant.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "rooq: a schema-per-tenant id must be letters, digits and `_`: {tenant:?}"
            );
            let schema = format!("{prefix}{tenant}");
            assert!(&schema != template, "rooq: tenant {tenant:?} would be the template schema");
            return self.with_schema_mapping(template, schema);
        }
        let setting = self
            .tenant_setting
            .as_deref()
            .unwrap_or(DEFAULT_TENANT_SETTING)
            .to_string();
        self.with_setting(setting, tenant)
    }

    /// Enables schema-per-tenant routing: tenant-scoped entities live in the
    /// `template` schema, and [`for_tenant`](Self::for_tenant) maps it to
    /// `<prefix><tenant>`.
    ///
    /// `schemas` is `(template, prefix)`; pass
    /// `<AppSchema as SchemaDef>::TENANT_SCHEMAS`, which
    /// `schema! { tenancy = schema_per_tenant(template = …, prefix = …) }`
    /// sets. `None` turns the routing off.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?
    ///     .with_tenant_schemas(Some(("tenant_template", "tenant_")));
    /// let acme = ctx.for_tenant("acme");
    /// assert_eq!(acme.mapped_schema("tenant_template"), "tenant_acme");
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_tenant_schemas(&self, schemas: Option<(&str, &str)>) -> DslContext {
        let mut c = self.clone();
        c.tenant_schemas = schemas.map(|(t, p)| std::sync::Arc::new((t.to_string(), p.to_string())));
        c
    }

    /// Renders the schema `from` as `to` in every statement of the returned
    /// context.
    ///
    /// Rooq always qualifies table names and never relies on `search_path`;
    /// this is how one set of entities serves several schemas. A later mapping
    /// of the same `from` replaces the earlier one.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?
    ///     .with_schema_mapping("public", "staging");
    /// assert_eq!(ctx.mapped_schema("public"), "staging");
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_schema_mapping(&self, from: &str, to: impl Into<String>) -> DslContext {
        let mut c = self.clone();
        let mut map: Vec<(String, String)> = c
            .schema_map
            .iter()
            .filter(|(f, _)| f != from)
            .cloned()
            .collect();
        map.push((from.to_string(), to.into()));
        c.schema_map = std::sync::Arc::new(map);
        c
    }

    /// The schema `schema` renders as in this context: its mapping from
    /// [`with_schema_mapping`](Self::with_schema_mapping), or `schema` itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// assert_eq!(ctx.mapped_schema("public"), "public");
    /// # Ok(())
    /// # }
    /// ```
    pub fn mapped_schema<'a>(&'a self, schema: &'a str) -> &'a str {
        self.schema_map
            .iter()
            .find(|(f, _)| f == schema)
            .map(|(_, t)| t.as_str())
            .unwrap_or(schema)
    }

    /// Sets the setting [`for_tenant`](Self::for_tenant) writes; `None`
    /// restores [`DEFAULT_TENANT_SETTING`].
    ///
    /// Pass `<AppSchema as SchemaDef>::TENANT_SETTING`, which
    /// `schema! { tenancy = shared(setting = …) }` sets.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?
    ///     .with_tenant_setting(Some("app.store_id"));
    /// let store = ctx.for_tenant(7);
    /// assert!(store.settings().contains(&("app.store_id".into(), "7".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_tenant_setting(&self, setting: Option<&str>) -> DslContext {
        let mut c = self.clone();
        c.tenant_setting = setting.map(Into::into);
        c
    }

    /// Sets the actor recorded in history and audit rows written through the
    /// returned context, through the [`DEFAULT_ACTOR_SETTING`] setting.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let as_user = ctx.with_actor("user:7");
    /// assert!(as_user.settings().contains(&("app.actor".into(), "user:7".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_actor(&self, actor: impl ToString) -> DslContext {
        self.with_setting(DEFAULT_ACTOR_SETTING, actor.to_string())
    }

    /// Applies a workload class's settings, its read routing, and its pool if
    /// it has one (outside a transaction).
    ///
    /// Timeouts are written in milliseconds; `application_name` defaults to
    /// `rooq/<class>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use std::time::Duration;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let batch = ClassSettings { lock_timeout: Some(Duration::from_secs(2)), ..Default::default() };
    /// let ctx = ctx.with_class(&QueryClass::Batch, &batch);
    /// assert!(ctx.settings().contains(&("lock_timeout".into(), "2000ms".into())));
    /// assert!(ctx.settings().contains(&("application_name".into(), "rooq/batch".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_class(&self, class: &QueryClass, s: &ClassSettings) -> DslContext {
        let mut ctx = self.clone();
        let mut set = |n: &str, v: String| ctx = ctx.with_setting(n, v);
        if let Some(d) = s.statement_timeout {
            set("statement_timeout", millis(d));
        }
        if let Some(d) = s.lock_timeout {
            set("lock_timeout", millis(d));
        }
        if let Some(d) = s.idle_in_transaction_session_timeout {
            set("idle_in_transaction_session_timeout", millis(d));
        }
        if let Some(d) = s.transaction_timeout {
            set("transaction_timeout", millis(d));
        }
        if let Some(w) = &s.work_mem {
            set("work_mem", w.clone());
        }
        set(
            "application_name",
            s.application_name
                .clone()
                .unwrap_or_else(|| format!("rooq/{}", class.name())),
        );
        for (k, v) in &s.extra {
            set(k, v.clone());
        }
        ctx = match s.read_from {
            Some(ReadFrom::Primary) => ctx.on_primary(),
            Some(ReadFrom::Replica) => ctx.on_replica(),
            Some(ReadFrom::Auto) => ctx.with_route(crate::replica::Route::Auto),
            None => ctx,
        };
        match &s.pool {
            Some(p) if !ctx.in_transaction() => ctx.on_pool(p.clone()),
            _ => ctx,
        }
    }

    /// Registers a class's settings on the returned context (and its clones);
    /// [`class`](Self::class) applies them later. Registering a class again
    /// replaces its settings.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use std::time::Duration;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?.register_class(
    ///     QueryClass::Report,
    ///     ClassSettings { statement_timeout: Some(Duration::from_secs(30)), ..Default::default() },
    /// );
    /// let reports = ctx.class(QueryClass::Report);
    /// assert!(reports.settings().contains(&("statement_timeout".into(), "30000ms".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn register_class(&self, class: QueryClass, settings: ClassSettings) -> DslContext {
        let mut classes = (*self.classes).clone();
        classes.retain(|(c, _)| *c != class);
        classes.push((class, settings));
        let mut c = self.clone();
        c.classes = std::sync::Arc::new(classes);
        c
    }

    /// The context for a class registered with
    /// [`register_class`](Self::register_class); unchanged when it isn't
    /// registered.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let titles: Vec<String> = ctx
    ///     .class(QueryClass::Report)
    ///     .select(BOOK.title)
    ///     .from(BOOK)
    ///     .fetch()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn class(&self, class: QueryClass) -> DslContext {
        match self.classes.iter().find(|(c, _)| *c == class) {
            Some((c, s)) => self.with_class(c, &s.clone()),
            None => self.clone(),
        }
    }

    /// Sets `synchronous_commit` for this context's transactions.
    ///
    /// An explicit durability overrides the automatic one of
    /// `#[rooq(durability = "relaxed")]` entities.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let visible = ctx.with_durability(Durability::ReplicaVisible);
    /// assert!(visible.settings().contains(&("synchronous_commit".into(), "remote_apply".into())));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_durability(&self, d: Durability) -> DslContext {
        let v = match d {
            Durability::Strict => "on",
            Durability::Relaxed => "off",
            Durability::ReplicaVisible => "remote_apply",
        };
        self.with_setting("synchronous_commit", v)
    }

    /// Sets `plan_cache_mode` for this context's statements.
    ///
    /// [`PlanMode::Custom`] helps queries on skewed columns, where one generic
    /// plan fits some values badly.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let drafts = ctx
    ///     .with_plan(PlanMode::Custom)
    ///     .select_from(BOOK)
    ///     .where_(BOOK.status.eq(BookStatus::Draft))
    ///     .fetch_into()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_plan(&self, p: PlanMode) -> DslContext {
        let v = match p {
            PlanMode::Auto => "auto",
            PlanMode::Custom => "force_custom_plan",
            PlanMode::Generic => "force_generic_plan",
        };
        self.with_setting("plan_cache_mode", v)
    }

    /// Sets `application_name = '<app>/<traceparent>'`: the trace id shows in
    /// `pg_stat_activity` and, through `%a` in `log_line_prefix`, in the
    /// server log. The value is truncated to PostgreSQL's 63 bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let traced = ctx.with_trace("api", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01");
    /// let app = traced.settings().iter().find(|(n, _)| n == "application_name").unwrap();
    /// assert_eq!(app.1, "api/00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01");
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_trace(&self, app: &str, traceparent: &str) -> DslContext {
        let mut v = format!("{app}/{traceparent}");
        while v.len() > 63 {
            v.pop();
        }
        self.with_setting("application_name", v)
    }

    /// Prefixes every statement of the returned context with
    /// `/* rooq:op=<label>,src=<file>:<line> */`; the call site is captured
    /// with `#[track_caller]`.
    ///
    /// The tag shows in `pg_stat_activity`, `pg_stat_statements` and the server
    /// log, and the label becomes the `op` of [`QueryEvent`](crate::QueryEvent)
    /// and [`Metrics`](crate::Metrics).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let titles: Vec<String> = ctx
    ///     .labeled("list_titles")
    ///     .select(BOOK.title)
    ///     .from(BOOK)
    ///     .fetch()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[track_caller]
    pub fn labeled(&self, label: &str) -> DslContext {
        let mut c = self.clone();
        c.label = Some(crate::dsl::sanitize_label(label).into());
        c.src = Some(std::panic::Location::caller());
        c.refresh_tag();
        c
    }

    /// Tags the statements of the returned context with the call site only:
    /// `/* rooq:src=<file>:<line> */`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.here().fetch_by_pk(BOOK, 42).await?;
    /// # Ok(())
    /// # }
    /// ```
    #[track_caller]
    pub fn here(&self) -> DslContext {
        let mut c = self.clone();
        c.src = Some(std::panic::Location::caller());
        c.refresh_tag();
        c
    }

    /// Closes the pool at once: new checkouts fail and idle connections are
    /// closed. [`shutdown_graceful`](Self::shutdown_graceful) waits for
    /// connections in use first.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # fn example(ctx: DslContext) {
    /// ctx.shutdown();
    /// # }
    /// ```
    pub fn shutdown(&self) {
        if let Some(p) = self.pool() {
            p.close();
        }
    }
}

// ---------------------------------------------------------------------------
// Estimated counts
// ---------------------------------------------------------------------------

/// How [`DslContext::count`] counts.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let books = ctx.select_from(BOOK);
/// let n = ctx.count(&books, Count::Auto { exact_below: 10_000 }).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// `SELECT count(*) FROM (…) AS q`.
    Exact,
    /// The planner's estimate (`EXPLAIN`), or `reltuples` for a whole table.
    Estimated,
    /// Estimate first; count exactly when the estimate is below the threshold.
    Auto {
        /// Count exactly when the estimate is below this many rows.
        exact_below: i64,
    },
}

/// Which kind of number [`DslContext::count`] returned.
///
/// # Examples
///
/// ```
/// use rooq::CountResult;
///
/// let n = CountResult::Estimated(1_200);
/// assert_eq!(n.value(), 1_200);
/// assert!(n.is_estimate());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountResult {
    /// Counted with `count(*)`.
    Exact(i64),
    /// The planner's estimate.
    Estimated(i64),
}

impl CountResult {
    /// The number, exact or estimated.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::CountResult::Exact(7).value(), 7);
    /// ```
    pub fn value(self) -> i64 {
        match self {
            CountResult::Exact(n) | CountResult::Estimated(n) => n,
        }
    }

    /// Whether the number is the planner's estimate.
    ///
    /// # Examples
    ///
    /// ```
    /// assert!(!rooq::CountResult::Exact(7).is_estimate());
    /// ```
    pub fn is_estimate(self) -> bool {
        matches!(self, CountResult::Estimated(_))
    }
}

/// A query [`DslContext::count`] can count: [`Select`] and [`SelectFrom`]
/// implement it.
///
/// # Examples
///
/// ```
/// use rooq::ops::Countable;
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// # fn main() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://localhost/app")?;
/// assert_eq!(ctx.select_from(BOOK).whole_table(), Some(("public", "books")));
/// let costly = ctx.select_from(BOOK).where_(BOOK.price.gt(Decimal::new(1000, 2)));
/// assert_eq!(costly.whole_table(), None);
/// # Ok(())
/// # }
/// ```
pub trait Countable {
    /// The query's SQL and bind values; `count` wraps it in
    /// `SELECT count(*) FROM (…) AS q` or explains it.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::Countable;
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let (sql, binds) = ctx.select_from(BOOK).render_count();
    /// assert!(sql.starts_with("SELECT"));
    /// assert!(binds.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    fn render_count(&self) -> (String, Vec<Bind>);

    /// `(schema, table)` when the query reads one whole table (no filter,
    /// join or limit), so the table statistics can answer an estimate.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::Countable;
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// assert_eq!(ctx.select_from(AUTHOR).whole_table(), Some(("public", "authors")));
    /// # Ok(())
    /// # }
    /// ```
    fn whole_table(&self) -> Option<(&'static str, &'static str)>;
}

impl<L: SelectList> Countable for Select<L> {
    fn render_count(&self) -> (String, Vec<Bind>) {
        self.render()
    }
    fn whole_table(&self) -> Option<(&'static str, &'static str)> {
        self.plain_table()
    }
}

impl<T: Table> Countable for SelectFrom<T> {
    fn render_count(&self) -> (String, Vec<Bind>) {
        self.render()
    }
    fn whole_table(&self) -> Option<(&'static str, &'static str)> {
        self.plain_table()
    }
}

fn refs(binds: &[Bind]) -> Vec<&(dyn ToSql + Sync)> {
    binds
        .iter()
        .map(|b| b.as_ref() as &(dyn ToSql + Sync))
        .collect()
}

impl DslContext {
    /// Counts the rows of a query, exactly or by estimate.
    ///
    /// - [`Count::Exact`] runs `SELECT count(*) FROM (<query>) AS q`.
    /// - [`Count::Estimated`] reads `reltuples` (summed over the leaf
    ///   partitions) when the query reads one whole table, and the planner's
    ///   row estimate (`EXPLAIN (FORMAT JSON)`) otherwise. Without a usable
    ///   estimate (a table never analyzed) it counts exactly.
    /// - [`Count::Auto`] estimates first and counts exactly when the estimate
    ///   is below the threshold.
    ///
    /// The [`CountResult`] says which kind of number came back.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let drafts = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Draft));
    /// match ctx.count(&drafts, Count::Estimated).await? {
    ///     CountResult::Exact(n) => println!("{n} drafts"),
    ///     CountResult::Estimated(n) => println!("about {n} drafts"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn count(&self, q: &impl Countable, mode: Count) -> Result<CountResult> {
        let exact = async {
            let (sql, binds) = q.render_count();
            let rows = self
                .query(&format!("SELECT count(*) FROM ({sql}) AS q"), &refs(&binds))
                .await?;
            Ok::<_, Error>(CountResult::Exact(rows[0].get::<_, i64>(0)))
        };
        let estimate = match mode {
            Count::Exact => return exact.await,
            Count::Estimated | Count::Auto { .. } => self.estimate(q).await?,
        };
        match (mode, estimate) {
            (_, None) => exact.await,
            (Count::Auto { exact_below }, Some(n)) if n < exact_below => exact.await,
            (_, Some(n)) => Ok(CountResult::Estimated(n)),
        }
    }

    /// `None` when there is no usable estimate (a table never analyzed).
    async fn estimate(&self, q: &impl Countable) -> Result<Option<i64>> {
        if let Some((schema, table)) = q.whole_table() {
            let rows = self
                .query(
                    "WITH t AS (SELECT $1::text::regclass AS r),
                          leaves AS (SELECT p.relid FROM t, pg_partition_tree(t.r) p WHERE p.isleaf
                                     UNION
                                     SELECT t.r FROM t JOIN pg_class c ON c.oid = t.r WHERE c.relkind <> 'p')
                     SELECT sum(c.reltuples)::float8, bool_or(c.reltuples < 0)
                     FROM leaves l JOIN pg_class c ON c.oid = l.relid",
                    &[&qualified(schema, table)],
                )
                .await?;
            let (sum, never): (Option<f64>, Option<bool>) = (rows[0].get(0), rows[0].get(1));
            return Ok(match (sum, never) {
                (Some(n), Some(false)) => Some(n.round() as i64),
                _ => None,
            });
        }
        let (sql, binds) = q.render_count();
        let rows = self
            .query(&format!("EXPLAIN (FORMAT JSON) {sql}"), &refs(&binds))
            .await?;
        let plan: serde_json::Value = rows[0].get(0);
        Ok(plan
            .pointer("/0/Plan/Plan Rows")
            .and_then(|v| v.as_f64())
            .map(|n| n.round() as i64))
    }
}

// ---------------------------------------------------------------------------
// Managed partitions
// ---------------------------------------------------------------------------

/// Calendar arithmetic for partition bounds, without a time-zone database:
/// days are counted since 1970-01-01 (UTC).
///
/// [`DslContext::maintain_partitions`] uses these to name and bound range
/// partitions; they are public for tooling and tests that pass an explicit
/// "today" to [`DslContext::maintain_partitions_meta`].
///
/// # Examples
///
/// ```
/// use rooq::ops::calendar::{days_from_civil, initial_partitions};
///
/// let today = days_from_civil(2026, 12, 10);
/// let parts = initial_partitions("events", "1 months", 1, today);
/// assert_eq!(parts[0].0, "events_p20261201");
/// assert_eq!(parts[1].1, "FOR VALUES FROM ('2027-01-01') TO ('2027-02-01')");
/// ```
pub mod calendar {
    /// Days since the epoch, today (UTC).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, today};
    ///
    /// assert!(today() > days_from_civil(2020, 1, 1));
    /// ```
    pub fn today() -> i64 {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        (secs / 86_400) as i64
    }

    /// The civil date `(year, month, day)` of a day number (Howard Hinnant's
    /// algorithm).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::civil_from_days;
    ///
    /// assert_eq!(civil_from_days(0), (1970, 1, 1));
    /// assert_eq!(civil_from_days(-1), (1969, 12, 31));
    /// ```
    pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    /// The day number of a civil date.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::days_from_civil;
    ///
    /// assert_eq!(days_from_civil(1970, 1, 2), 1);
    /// ```
    pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = (y - era * 400) as u64;
        let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
        let doy = (153 * mp + 2) / 5 + d as u64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe as i64 - 719_468
    }

    /// `(count, unit)` of an interval written `N days|weeks|months|years`.
    /// A missing count is 1 and a missing unit is `months`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::parse_interval;
    ///
    /// assert_eq!(parse_interval("3 months"), (3, "months"));
    /// assert_eq!(parse_interval(""), (1, "months"));
    /// ```
    pub fn parse_interval(interval: &str) -> (i64, &str) {
        let mut it = interval.split_whitespace();
        let n = it.next().and_then(|n| n.parse().ok()).unwrap_or(1);
        (n, it.next().unwrap_or("months"))
    }

    /// `day` moved by `k` intervals (negative: back), keeping the day of month
    /// where it exists and using the month's last day where it doesn't.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, shift, ymd};
    ///
    /// let march_31 = days_from_civil(2026, 3, 31);
    /// assert_eq!(ymd(shift(march_31, "1 months", -1)), "2026-02-28");
    /// assert_eq!(ymd(shift(march_31, "2 weeks", 1)), "2026-04-14");
    /// ```
    pub fn shift(day: i64, interval: &str, k: i64) -> i64 {
        let (n, unit) = parse_interval(interval);
        match unit {
            "days" | "day" => day + k * n,
            "weeks" | "week" => day + 7 * k * n,
            "years" | "year" | "months" | "month" => {
                let months = if unit.starts_with("year") { 12 * n } else { n } * k;
                let (y, m, d) = civil_from_days(day);
                let t = y * 12 + (m as i64 - 1) + months;
                let (ny, nm) = (t.div_euclid(12), (t.rem_euclid(12) + 1) as u32);
                let mut nd = d;
                while nd > 28 && civil_from_days(days_from_civil(ny, nm, nd)).1 != nm {
                    nd -= 1;
                }
                days_from_civil(ny, nm, nd)
            }
            _ => day,
        }
    }

    /// The start of the interval containing `day`, moved by `k` intervals.
    /// Weeks start on Monday; months and years on their first day.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, interval_start, ymd};
    ///
    /// let dec_10 = days_from_civil(2026, 12, 10);
    /// assert_eq!(ymd(interval_start("1 months", dec_10, 0)), "2026-12-01");
    /// assert_eq!(ymd(interval_start("3 months", dec_10, 0)), "2026-10-01");
    /// assert_eq!(ymd(interval_start("1 weeks", dec_10, 0)), "2026-12-07");
    /// ```
    pub fn interval_start(interval: &str, day: i64, k: i64) -> i64 {
        let (n, unit) = parse_interval(interval);
        match unit {
            "days" | "day" => day - day.rem_euclid(n) + k * n,
            // ISO weeks start on Monday; 1970-01-05 was a Monday.
            "weeks" | "week" => day - (day - 4).rem_euclid(7 * n) + k * 7 * n,
            "years" | "year" => {
                let (y, _, _) = civil_from_days(day);
                days_from_civil(y - y.rem_euclid(n) + k * n, 1, 1)
            }
            _ => {
                let (y, m, _) = civil_from_days(day);
                let months = y * 12 + (m as i64 - 1);
                let m0 = months - months.rem_euclid(n) + k * n;
                days_from_civil(m0.div_euclid(12), (m0.rem_euclid(12) + 1) as u32, 1)
            }
        }
    }

    /// A day number as `YYYY-MM-DD`.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ops::calendar::ymd(0), "1970-01-01");
    /// ```
    pub fn ymd(day: i64) -> String {
        let (y, m, d) = civil_from_days(day);
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// The name (`<table>_p<YYYYMMDD>`) and bound of the partition
    /// `[from, to)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, partition_for};
    ///
    /// let (name, bound) = partition_for("events", days_from_civil(2026, 12, 1), days_from_civil(2027, 1, 1));
    /// assert_eq!(name, "events_p20261201");
    /// assert_eq!(bound, "FOR VALUES FROM ('2026-12-01') TO ('2027-01-01')");
    /// ```
    pub fn partition_for(table: &str, from: i64, to: i64) -> (String, String) {
        let (fy, fm, fd) = civil_from_days(from);
        let name = crate::ident::make_object_name(table, "", &format!("p{fy:04}{fm:02}{fd:02}"));
        (
            name,
            format!("FOR VALUES FROM ('{}') TO ('{}')", ymd(from), ymd(to)),
        )
    }

    /// The partitions, as [`partition_for`] returns them, for the interval
    /// containing `today` and `premake` more.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, initial_partitions};
    ///
    /// let parts = initial_partitions("events", "1 months", 2, days_from_civil(2026, 12, 10));
    /// let names: Vec<&str> = parts.iter().map(|(n, _)| n.as_str()).collect();
    /// assert_eq!(names, ["events_p20261201", "events_p20270101", "events_p20270201"]);
    /// ```
    pub fn initial_partitions(
        table: &str,
        interval: &str,
        premake: u32,
        today: i64,
    ) -> Vec<(String, String)> {
        (0..=premake as i64)
            .map(|k| {
                partition_for(
                    table,
                    interval_start(interval, today, k),
                    interval_start(interval, today, k + 1),
                )
            })
            .collect()
    }

    /// The lower bound encoded in a partition name (`…_pYYYYMMDD`), as a day
    /// number; `None` for other names.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ops::calendar::{days_from_civil, lower_from_name};
    ///
    /// assert_eq!(lower_from_name("events_p20261201"), Some(days_from_civil(2026, 12, 1)));
    /// assert_eq!(lower_from_name("events_default"), None);
    /// ```
    pub fn lower_from_name(name: &str) -> Option<i64> {
        let digits = &name[name.rfind("_p")? + 2..];
        if digits.len() != 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (y, m, d) = (
            digits[..4].parse().ok()?,
            digits[4..6].parse().ok()?,
            digits[6..].parse().ok()?,
        );
        Some(days_from_civil(y, m, d))
    }
}

/// What [`DslContext::maintain_partitions`] did.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(
/// #     table = "events",
/// #     partition_by = "range (created_at)",
/// #     partitions(interval = "1 month", premake = 2, retention = "12 months", on_expire = "drop")
/// # )]
/// # pub struct Event {
/// #     #[rooq(primary_key)]
/// #     pub id: i64,
/// #     #[rooq(primary_key)]
/// #     pub created_at: DateTime<Utc>,
/// #     pub kind: String,
/// # }
/// # rooq::schema! { pub struct Events; pg_version = 18; entities = [Event]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.maintain_partitions(EVENT).await?;
/// println!("created {:?}, dropped {:?}", report.created, report.dropped);
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartitionReport {
    /// Partitions created.
    pub created: Vec<String>,
    /// Partitions detached because they passed the retention.
    pub detached: Vec<String>,
    /// Detached partitions that were dropped (`on_expire = "drop"`).
    pub dropped: Vec<String>,
}

fn lock_hash_sql() -> &'static str {
    "hashtextextended($1, 0)"
}

impl DslContext {
    /// Creates the partitions for the current interval and `premake` more,
    /// and detaches (then drops, with `on_expire = "drop"`) partitions past
    /// `retention`, for an entity declared with
    /// `#[rooq(partitions(interval = …))]`.
    ///
    /// Idempotent; a session advisory lock keeps instances from racing. It
    /// needs its own connection: call it outside a transaction
    /// (`DETACH … CONCURRENTLY` can't run inside one). Run it from a
    /// scheduler, or with `rooq partitions maintain`.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity has no
    /// `partitions(interval = …)` or declares `partitions(external)`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(
    ///     table = "events",
    ///     partition_by = "range (created_at)",
    ///     partitions(interval = "1 month", premake = 2, retention = "12 months", on_expire = "drop")
    /// )]
    /// pub struct Event {
    ///     #[rooq(primary_key)]
    ///     pub id: i64,
    ///     #[rooq(primary_key)]
    ///     pub created_at: DateTime<Utc>,
    ///     pub kind: String,
    /// }
    /// # rooq::schema! { pub struct Events; pg_version = 18; entities = [Event]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let report = ctx.maintain_partitions(EVENT).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn maintain_partitions<T: Table>(&self, _table: T) -> Result<PartitionReport> {
        let meta = <T::Entity as Entity>::META;
        self.maintain_partitions_meta(meta, calendar::today()).await
    }

    /// [`maintain_partitions`](Self::maintain_partitions) by metadata, with an
    /// explicit "today" in days since the epoch (see [`calendar`]).
    ///
    /// # Errors
    ///
    /// As [`maintain_partitions`](Self::maintain_partitions).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "events", partition_by = "range (created_at)", partitions(interval = "1 month"))]
    /// # pub struct Event {
    /// #     #[rooq(primary_key)]
    /// #     pub id: i64,
    /// #     #[rooq(primary_key)]
    /// #     pub created_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Events; pg_version = 18; entities = [Event]; }
    /// use rooq::ops::calendar;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let next_month = calendar::shift(calendar::today(), "1 months", 1);
    /// let report = ctx.maintain_partitions_meta(<Event as Entity>::META, next_month).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn maintain_partitions_meta(
        &self,
        meta: &'static EntityMeta,
        today: i64,
    ) -> Result<PartitionReport> {
        let mp = meta.managed_partitions.ok_or_else(|| {
            Error::Unsupported(format!(
                "{} has no partitions(interval = …)",
                meta.rust_name
            ))
        })?;
        if mp.external {
            return Err(Error::Unsupported(format!(
                "{}: partitions(external) are created and expired outside rooq (pg_partman or scripts)",
                meta.rust_name
            )));
        }
        let parent = meta.qualified_name();
        let lock_key = format!("rooq.partitions:{parent}");
        self.with_connection(async |c: &tokio_postgres::Client| -> Result<PartitionReport> {
                c.query(&format!("SELECT pg_advisory_lock({})", lock_hash_sql()), &[&lock_key]).await?;
                let r = async {
                    let mut report = PartitionReport::default();
                    let existing: Vec<String> = c
                        .query(
                            "SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
                             WHERE i.inhparent = $1::text::regclass ORDER BY 1",
                            &[&parent],
                        )
                        .await?
                        .iter()
                        .map(|r| r.get(0))
                        .collect();
                    let cutoff = mp.retention.map(|r| {
                        let (n, unit) = calendar::parse_interval(r);
                        calendar::shift(today, &format!("1 {unit}"), -n)
                    });
                    for (name, bound) in calendar::initial_partitions(meta.table, mp.interval, mp.premake, today) {
                        let from = calendar::lower_from_name(&name).unwrap_or(today);
                        let expired = cutoff.is_some_and(|c| calendar::interval_start(mp.interval, from, 1) <= c);
                        if !existing.contains(&name) && !expired {
                            c.batch_execute(&format!("CREATE TABLE IF NOT EXISTS {} PARTITION OF {parent} {bound}", qualified(meta.schema, &name)))
                                .await?;
                            report.created.push(name);
                        }
                    }
                    if let Some(cutoff) = cutoff {
                        let has_default = existing.iter().any(|n| n == &format!("{}_default", meta.table));
                        for name in &existing {
                            let Some(from) = calendar::lower_from_name(name) else { continue };
                            if calendar::interval_start(mp.interval, from, 1) > cutoff {
                                continue;
                            }
                            let q = qualified(meta.schema, name);
                            if has_default {
                                // CONCURRENTLY is not allowed while a default partition exists.
                                c.batch_execute(&format!(
                                    "BEGIN; SET LOCAL lock_timeout = '5s'; ALTER TABLE {parent} DETACH PARTITION {q}; COMMIT"
                                ))
                                .await?;
                            } else {
                                c.batch_execute(&format!("ALTER TABLE {parent} DETACH PARTITION {q} CONCURRENTLY")).await?;
                            }
                            report.detached.push(name.clone());
                            if mp.drop_expired {
                                c.batch_execute(&format!("DROP TABLE {q}")).await?;
                                report.dropped.push(name.clone());
                            }
                        }
                    }
                    Ok(report)
                }
                .await;
                if r.is_err() {
                    let _ = c.batch_execute("ROLLBACK").await;
                }
                c.query(&format!("SELECT pg_advisory_unlock({})", lock_hash_sql()), &[&lock_key]).await?;
                r
            })
            .await?
    }
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

/// One version of a row, from [`DslContext::history`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "invoices", history)]
/// # pub struct Invoice {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     pub status: String,
/// # }
/// # rooq::schema! { pub struct Billing; pg_version = 18; entities = [Invoice]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for v in ctx.history(INVOICE, 7).await? {
///     println!("{} {} from {:?} by {:?}", v.op, v.row.status, v.valid_from, v.actor);
/// }
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Clone, Debug)]
pub struct HistoryEntry<E> {
    /// The row as it was during this version.
    pub row: E,
    /// When this version became current.
    pub valid_from: Option<DateTime<Utc>>,
    /// When it stopped being current; `None` for the live version.
    pub valid_to: Option<DateTime<Utc>>,
    /// The actor ([`DslContext::with_actor`]) who replaced or deleted this
    /// version; `None` for the live row.
    pub actor: Option<String>,
    /// `'U'` (replaced by an update), `'D'` (deleted) or `'L'` (the live row).
    pub op: char,
}

impl DslContext {
    /// Every version of one row, oldest first, for an entity declared with
    /// `#[rooq(history)]` (system versioning).
    ///
    /// Reads the row's past versions from `<table>_history` and adds the live
    /// row last, with [`op`](HistoryEntry::op) `'L'`. For point-in-time reads
    /// of whole queries, use `select_from(…).as_of(…)`.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity has no
    /// `history(…)`, or uses `history(mode = "changes")` (read
    /// [`audit_log`](Self::audit_log) then).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "invoices", history)]
    /// pub struct Invoice {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub status: String,
    /// }
    /// # rooq::schema! { pub struct Billing; pg_version = 18; entities = [Invoice]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let versions = ctx.history(INVOICE, 7).await?;
    /// let statuses: Vec<&str> = versions.iter().map(|v| v.row.status.as_str()).collect();
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn history<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<Vec<HistoryEntry<T::Entity>>> {
        type E<T> = <T as Table>::Entity;
        let meta = E::<T>::META;
        match meta.history {
            None => {
                return Err(Error::Unsupported(format!(
                    "{} has no history(…)",
                    meta.rust_name
                )));
            }
            Some(h) if h.changes => {
                return Err(Error::Unsupported(format!(
                    "{} uses history(mode = \"changes\"): no row versions or as-of queries; read audit_log(…)",
                    meta.rust_name
                )));
            }
            Some(_) => {}
        }
        let key = key.into();
        let (cond, params) = Self::key_condition::<E<T>>(&key, 1);
        let cols = Self::column_list::<E<T>>();
        let hist = qualified(meta.schema, &format!("{}_history", meta.table));
        let sql = format!(
            "SELECT {cols}, lower(sys_period), upper(sys_period), actor, op::text FROM {hist} WHERE {cond}
             UNION ALL
             SELECT {cols}, lower(sys_period), NULL::timestamptz, NULL::text, 'L' FROM {} WHERE {cond}
             ORDER BY {n}",
            meta.qualified_name(),
            n = meta.columns.len() + 1
        );
        let rows = self.query(&sql, &params).await?;
        let n = meta.columns.len();
        rows.iter()
            .map(|r| {
                Ok(HistoryEntry {
                    row: E::<T>::from_row(r, 0)?,
                    valid_from: r.get(n),
                    valid_to: r.get(n + 1),
                    actor: r.get(n + 2),
                    op: r.get::<_, String>(n + 3).chars().next().unwrap_or('?'),
                })
            })
            .collect()
    }
}

/// One row of the shared `rooq_audit` table, from [`DslContext::audit_log`]
/// (entities declared with `history(mode = "changes")`).
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "invoices", history(mode = "changes"))]
/// # pub struct Invoice {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     pub status: String,
/// # }
/// # rooq::schema! { pub struct Billing; pg_version = 18; entities = [Invoice]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for e in ctx.audit_log(INVOICE, 7).await? {
///     println!("{} {} {:?} by {:?}", e.at, e.op, e.changed, e.actor);
/// }
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Clone, Debug)]
pub struct AuditEntry {
    /// When the change was written.
    pub at: DateTime<Utc>,
    /// `'I'`, `'U'` or `'D'`.
    pub op: char,
    /// Inserted / deleted rows: every column; updates: only the changed ones.
    /// `pii`, encrypted and blind-index columns are left out.
    pub changed: Option<serde_json::Value>,
    /// The actor ([`DslContext::with_actor`]) who made the change.
    pub actor: Option<String>,
}

impl DslContext {
    /// The audit trail of one row, oldest first, for an entity declared with
    /// `#[rooq(history(mode = "changes"))]`.
    ///
    /// Change-mode history keeps one row per insert, update or delete in the
    /// shared `public.rooq_audit` table instead of full row versions.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity has no
    /// `history(mode = "changes")`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "invoices", history(mode = "changes", retention = "7 years"))]
    /// pub struct Invoice {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub status: String,
    /// }
    /// # rooq::schema! { pub struct Billing; pg_version = 18; entities = [Invoice]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let trail = ctx.audit_log(INVOICE, 7).await?;
    /// let updates = trail.iter().filter(|e| e.op == 'U').count();
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn audit_log<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<Vec<AuditEntry>> {
        type E<T> = <T as Table>::Entity;
        let meta = E::<T>::META;
        if !meta.history.is_some_and(|h| h.changes) {
            return Err(Error::Unsupported(format!(
                "{} has no history(mode = \"changes\")",
                meta.rust_name
            )));
        }
        let key = key.into();
        let binds = key.key_binds();
        let name = format!("{}.{}", meta.schema, meta.table);
        let mut rc = crate::dsl::RenderCtx::new();
        rc.push("SELECT at, op::text, changed, actor FROM public.rooq_audit WHERE table_name = ");
        rc.bind(std::sync::Arc::new(name));
        rc.push(" AND row_key = jsonb_build_array(");
        for (i, (b, c)) in binds.into_iter().zip(meta.primary_key()).enumerate() {
            if i > 0 {
                rc.push(", ");
            }
            rc.bind(b);
            rc.push(&format!("::{}", crate::rel::sql_type_of(meta, c)));
        }
        rc.push(") ORDER BY id");
        let rows = self.query_binds(&rc.sql, &rc.binds).await?;
        Ok(rows
            .iter()
            .map(|r| AuditEntry {
                at: r.get(0),
                op: r.get::<_, String>(1).chars().next().unwrap_or('?'),
                changed: r.get(2),
                actor: r.get(3),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------

impl DslContext {
    /// Deletes rows older than `retention(keep = …)`, for an entity declared
    /// with `#[rooq(retention(keep = "…", by = <timestamp field>))]`, and
    /// prunes history or audit rows older than `history(retention = …)`.
    /// Returns the number of rows deleted.
    ///
    /// A table whose managed partitions use the `by` column expires through
    /// [`maintain_partitions`](Self::maintain_partitions) instead. Otherwise
    /// rows go in primary-key chunks of `chunk`, one statement (and commit)
    /// each, with `FOR UPDATE SKIP LOCKED`; between chunks it waits while
    /// replicas lag more than
    /// [`with_retention_lag_limit`](Self::with_retention_lag_limit). Inside a
    /// transaction it deletes one chunk only.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity has
    /// neither `retention(…)` nor `history(retention = …)`, or has no primary
    /// key for chunked deletes.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "page_views", retention(keep = "30 days", by = viewed_at))]
    /// pub struct PageView {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub viewed_at: DateTime<Utc>,
    ///     pub path: String,
    /// }
    /// # rooq::schema! { pub struct Analytics; pg_version = 18; entities = [PageView]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let deleted = ctx.enforce_retention(PAGE_VIEW, 5_000).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn enforce_retention<T: Table>(&self, _table: T, chunk: i64) -> Result<u64> {
        self.enforce_retention_meta(<T::Entity as Entity>::META, chunk)
            .await
    }

    /// [`enforce_retention`](Self::enforce_retention) by metadata, as
    /// `rooq retention run` calls it.
    ///
    /// # Errors
    ///
    /// As [`enforce_retention`](Self::enforce_retention).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "page_views", retention(keep = "30 days", by = viewed_at))]
    /// # pub struct PageView {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub viewed_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Analytics; pg_version = 18; entities = [PageView]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let deleted = ctx.enforce_retention_meta(<PageView as Entity>::META, 5_000).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn enforce_retention_meta(
        &self,
        meta: &'static EntityMeta,
        chunk: i64,
    ) -> Result<u64> {
        // `history(retention = …)` prunes history / audit rows.
        let mut history_deleted = 0;
        if let Some(h) = meta.history {
            if let Some(keep) = h.retention {
                let keep = keep.to_string();
                history_deleted = if h.changes {
                    let name = format!("{}.{}", meta.schema, meta.table);
                    self.execute(
                        "DELETE FROM public.rooq_audit WHERE table_name = $1 AND at < now() - $2::text::interval",
                        &[&name, &keep],
                    )
                    .await?
                } else {
                    let hist = qualified(meta.schema, &format!("{}_history", meta.table));
                    self.execute(
                        &format!("DELETE FROM {hist} WHERE upper(sys_period) < now() - $1::text::interval"),
                        &[&keep],
                    )
                    .await?
                };
            }
        }
        let Some(r) = meta.retention else {
            if meta.history.is_some_and(|h| h.retention.is_some()) {
                return Ok(history_deleted);
            }
            return Err(Error::Unsupported(format!(
                "{} has no retention(…) or history(retention = …)",
                meta.rust_name
            )));
        };
        if meta
            .managed_partitions
            .is_some_and(|mp| mp.key == r.by && mp.retention.is_some())
        {
            let report = self
                .maintain_partitions_meta(meta, calendar::today())
                .await?;
            return Ok(history_deleted + report.detached.len() as u64);
        }
        let pk = meta.primary_key();
        if pk.is_empty() {
            return Err(Error::Unsupported(format!(
                "{} needs a primary key for chunked retention",
                meta.rust_name
            )));
        }
        let keys = pk
            .iter()
            .map(|k| quote_ident(k))
            .collect::<Vec<_>>()
            .join(", ");
        let t = meta.qualified_name();
        let sql = format!(
            "DELETE FROM {t} WHERE ({keys}) IN (SELECT {keys} FROM {t} WHERE {} < now() - $1::text::interval
             ORDER BY {keys} LIMIT $2 FOR UPDATE SKIP LOCKED)",
            quote_ident(r.by)
        );
        let keep = r.keep.to_string();
        let mut total = history_deleted;
        loop {
            let n = self.execute(&sql, &[&keep, &chunk]).await?;
            total += n;
            if n < chunk as u64 || self.in_transaction() {
                return Ok(total);
            }
            self.pause_while_replicas_lag().await?;
        }
    }

    /// The replay lag, in milliseconds, of the most-behind standby: the
    /// larger of `pg_stat_replication.replay_lag` on this server and the lag
    /// last polled from the replicas configured with
    /// [`with_replicas`](Self::with_replicas).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// if ctx.replica_lag().await? > 10_000 {
    ///     eprintln!("replicas are more than 10 s behind");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn replica_lag(&self) -> Result<u64> {
        let rows = self
            .query(
                "SELECT COALESCE(max((EXTRACT(EPOCH FROM replay_lag) * 1000)::bigint), 0) FROM pg_stat_replication",
                &[],
            )
            .await?;
        let server: i64 = rows[0].get(0);
        let polled = self
            .replica_status()
            .iter()
            .map(|(_, lag, _)| *lag)
            .max()
            .unwrap_or(0);
        Ok((server.max(0) as u64).max(polled))
    }

    /// Between retention chunks, waits while replicas are further
    /// behind than the limit (`with_retention_lag_limit`, 5 s by default),
    /// so bulk deletes don't run away from the standbys. Gives up waiting
    /// after a minute.
    async fn pause_while_replicas_lag(&self) -> Result<()> {
        let limit = self.retention_lag_limit.unwrap_or(Duration::from_secs(5));
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while self.replica_lag().await? > limit.as_millis() as u64 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }

    /// Sets the replica lag above which
    /// [`enforce_retention`](Self::enforce_retention) pauses between chunks
    /// (5 seconds by default). It waits at most a minute per pause.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "page_views", retention(keep = "30 days", by = viewed_at))]
    /// # pub struct PageView {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub viewed_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Analytics; pg_version = 18; entities = [PageView]; }
    /// use std::time::Duration;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let careful = ctx.with_retention_lag_limit(Duration::from_secs(1));
    /// careful.enforce_retention(PAGE_VIEW, 1_000).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub fn with_retention_lag_limit(&self, limit: Duration) -> DslContext {
        let mut c = self.clone();
        c.retention_lag_limit = Some(limit);
        c
    }
}

// ---------------------------------------------------------------------------
// Queues
// ---------------------------------------------------------------------------

/// A claimed job: the row, and how many times it has been claimed.
///
/// A queue is an entity declared with `#[rooq(queue(…))]`. Rooq adds the
/// bookkeeping columns (`run_at`, `attempts`, `locked_until`, `last_error`)
/// and a dead-letter table `<table>_dead`. Producers call
/// [`DslContext::enqueue`]; workers [`claim`](DslContext::claim) jobs, then
/// [`complete`](DslContext::complete) or [`fail`](DslContext::fail) each one.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(
///     table = "email_jobs",
///     queue(lease = "5 minutes", max_attempts = 5, backoff = "exponential(30s, 1h)")
/// )]
/// pub struct EmailJob {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub recipient: String,
/// }
/// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
/// # async fn send(_to: &str) -> Result<(), std::io::Error> { Ok(()) }
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for job in ctx.claim(EMAIL_JOB, 10).await? {
///     match send(&job.row.recipient).await {
///         Ok(()) => ctx.complete(&job).await?,
///         Err(e) => ctx.fail(&job, &e.to_string()).await?,
///     };
/// }
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Clone, Debug)]
pub struct Job<E> {
    /// The job's row.
    pub row: E,
    /// How many times the job has been claimed, this claim included.
    pub attempts: i32,
}

fn queue_of(meta: &'static EntityMeta) -> Result<crate::meta::QueueMeta> {
    meta.queue
        .ok_or_else(|| Error::Unsupported(format!("{} is not a queue(…) entity", meta.rust_name)))
}

impl DslContext {
    /// Inserts a job into a `#[rooq(queue(…))]` entity's table, due now.
    ///
    /// With `queue(notify = "<channel>")` it also runs
    /// `pg_notify(<channel>, '')` in the same transaction, so listeners
    /// ([`listen_queue`](Self::listen_queue)) wake only if it commits.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity is not
    /// a queue.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "email_jobs", queue(notify = "email_jobs"))]
    /// # pub struct EmailJob {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub recipient: String,
    /// # }
    /// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let job = ctx.enqueue(NewEmailJob { recipient: "ada@example.com".into() }).await?;
    /// println!("queued job {}", job.id);
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn enqueue<N: NewRow>(&self, new: N) -> Result<<N::Entity as Entity>::Record> {
        let meta = <N::Entity as Entity>::META;
        let q = queue_of(meta)?;
        match q.notify {
            None => self.insert_new(new).await,
            Some(channel) => {
                self.transaction(async |tx: DslContext| {
                    let r = tx.insert_new(new).await?;
                    tx.execute("SELECT pg_notify($1, '')", &[&channel]).await?;
                    Ok(r)
                })
                .await
            }
        }
    }

    /// Claims up to `n` due jobs, oldest `run_at` first, leasing them for
    /// `queue(lease = …)`.
    ///
    /// One statement selects due, unleased jobs with `FOR UPDATE SKIP LOCKED`
    /// (so concurrent workers never claim the same job), sets `locked_until`
    /// and increments `attempts`. A job whose lease runs out before it is
    /// completed or failed becomes due again.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity is not
    /// a queue.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "email_jobs", queue(lease = "5 minutes"))]
    /// # pub struct EmailJob {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub recipient: String,
    /// # }
    /// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let jobs = ctx.claim(EMAIL_JOB, 10).await?;
    /// for job in &jobs {
    ///     println!("{} (attempt {})", job.row.recipient, job.attempts);
    /// }
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn claim<T: Table>(&self, _table: T, n: i64) -> Result<Vec<Job<T::Entity>>> {
        type E<T> = <T as Table>::Entity;
        let meta = E::<T>::META;
        let q = queue_of(meta)?;
        let pk = meta.primary_key();
        let t = meta.qualified_name();
        let keys = pk
            .iter()
            .map(|k| quote_ident(k))
            .collect::<Vec<_>>()
            .join(", ");
        let join = pk
            .iter()
            .map(|k| format!("j.{0} = c.{0}", quote_ident(k)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let ret = meta
            .columns
            .iter()
            .map(|c| format!("j.{}", quote_ident(c.name)))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE {t} AS j SET locked_until = now() + $2::text::interval, attempts = j.attempts + 1
             FROM (SELECT {keys} FROM {t}
                   WHERE run_at <= now() AND (locked_until IS NULL OR locked_until < now())
                   ORDER BY run_at LIMIT $1 FOR UPDATE SKIP LOCKED) AS c
             WHERE {join}
             RETURNING {ret}, j.attempts"
        );
        let lease = q.lease.to_string();
        let rows = self.query(&sql, &[&n, &lease]).await?;
        let width = meta.columns.len();
        rows.iter()
            .map(|r| {
                Ok(Job {
                    row: E::<T>::from_row(r, 0)?,
                    attempts: r.get(width),
                })
            })
            .collect()
    }

    /// Finishes a job: deletes its row. Returns the number of rows deleted.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "email_jobs", queue)]
    /// # pub struct EmailJob {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub recipient: String,
    /// # }
    /// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// for job in ctx.claim(EMAIL_JOB, 10).await? {
    ///     // ... send the email ...
    ///     ctx.complete(&job).await?;
    /// }
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn complete<E: Entity>(&self, job: &Job<E>) -> Result<u64> {
        let key = job.row.key();
        let (cond, params) = Self::key_condition::<E>(&key, 1);
        self.execute(
            &format!("DELETE FROM {} WHERE {cond}", E::META.qualified_name()),
            &params,
        )
        .await
    }

    /// Fails a job: it runs again after the exponential backoff, or moves to
    /// `<table>_dead` after `max_attempts` (one statement either way).
    ///
    /// The next attempt is due at
    /// `now() + least(<first> * 2^(attempts - 1), <max>)`, from
    /// `queue(backoff = "exponential(<first>, <max>)")`. `error` is stored in
    /// `last_error`. Returns the number of rows changed.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the entity is not
    /// a queue.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "email_jobs", queue(max_attempts = 5))]
    /// # pub struct EmailJob {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub recipient: String,
    /// # }
    /// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// for job in ctx.claim(EMAIL_JOB, 10).await? {
    ///     ctx.fail(&job, "smtp: connection refused").await?;
    /// }
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn fail<E: Entity>(&self, job: &Job<E>, error: &str) -> Result<u64> {
        let meta = E::META;
        let q = queue_of(meta)?;
        let key = job.row.key();
        let (cond, mut params) = Self::key_condition::<E>(&key, 2);
        let error = error.to_string();
        params.insert(0, &error);
        let t = meta.qualified_name();
        if job.attempts >= q.max_attempts {
            let cols: Vec<String> = meta.columns.iter().map(|c| quote_ident(c.name)).collect();
            let all = format!("{}, run_at, attempts, locked_until", cols.join(", "));
            let dead = qualified(meta.schema, &format!("{}_dead", meta.table));
            let sql = format!(
                "WITH d AS (DELETE FROM {t} WHERE {cond} RETURNING {all})
                 INSERT INTO {dead} ({all}, last_error) SELECT {all}, $1 FROM d"
            );
            self.execute(&sql, &params).await
        } else {
            let (base, max) = (q.backoff_base.to_string(), q.backoff_max.to_string());
            let n = params.len();
            params.push(&base);
            params.push(&max);
            let sql = format!(
                "UPDATE {t} SET run_at = now() + least(${}::text::interval * power(2, greatest(attempts - 1, 0)), ${}::text::interval),
                                locked_until = NULL, last_error = $1
                 WHERE {cond}",
                n + 1,
                n + 2
            );
            self.execute(&sql, &params).await
        }
    }
}

// ---------------------------------------------------------------------------
// Transactional outbox
// ---------------------------------------------------------------------------

/// An event published through the transactional outbox with
/// [`DslContext::publish`].
///
/// Derive it with `#[derive(DomainEvent, Serialize)]` and
/// `#[rooq(topic = "…", key = "<field>")]` (`key` is optional). The payload
/// written to the outbox is the event serialized to JSON.
///
/// # Examples
///
/// ```
/// use rooq::DomainEvent;
///
/// #[derive(DomainEvent, serde::Serialize)]
/// #[rooq(topic = "store.book_published", key = "book_id")]
/// struct BookPublished {
///     book_id: i64,
/// }
///
/// assert_eq!(BookPublished::TOPIC, "store.book_published");
/// assert_eq!(BookPublished { book_id: 42 }.event_key(), Some("42".to_string()));
/// ```
pub trait DomainEvent: serde::Serialize {
    /// The topic written to the outbox row.
    ///
    /// # Examples
    ///
    /// ```
    /// #[derive(rooq::DomainEvent, serde::Serialize)]
    /// #[rooq(topic = "store.author_renamed")]
    /// struct AuthorRenamed { author_id: i64 }
    ///
    /// use rooq::DomainEvent;
    /// assert_eq!(AuthorRenamed::TOPIC, "store.author_renamed");
    /// ```
    const TOPIC: &'static str;

    /// The ordering and partitioning key: relays publish messages with the
    /// same key in order. `None`, the default, means no ordering.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::DomainEvent;
    ///
    /// #[derive(serde::Serialize)]
    /// struct PriceChanged { isbn: String, cents: i64 }
    ///
    /// impl DomainEvent for PriceChanged {
    ///     const TOPIC: &'static str = "store.price_changed";
    ///     fn event_key(&self) -> Option<String> {
    ///         Some(self.isbn.clone())
    ///     }
    /// }
    ///
    /// let e = PriceChanged { isbn: "978-0-00-000000-0".into(), cents: 1999 };
    /// assert_eq!(e.event_key().as_deref(), Some("978-0-00-000000-0"));
    /// ```
    fn event_key(&self) -> Option<String> {
        None
    }
}

/// A claimed outbox row, from [`DslContext::claim_outbox`] or handed to the
/// publisher of [`DslContext::relay_outbox`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// use std::time::Duration;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for m in ctx.claim_outbox(100, Duration::from_secs(30)).await? {
///     println!("{} {} key={:?}: {}", m.id, m.topic, m.key, m.payload);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct OutboxMessage {
    /// A UUIDv7: time-ordered, so id order is publication order.
    pub id: uuid::Uuid,
    /// The event's [`DomainEvent::TOPIC`].
    pub topic: String,
    /// The event's [`DomainEvent::event_key`].
    pub key: Option<String>,
    /// The event as JSON.
    pub payload: serde_json::Value,
    /// Message headers, a JSON object.
    pub headers: serde_json::Value,
    /// When the event was written.
    pub created_at: DateTime<Utc>,
}

const OUTBOX: &str = "public.rooq_outbox";

impl DslContext {
    /// Writes the event to `rooq_outbox` in the current transaction: it exists
    /// exactly when the transaction commits. Needs `schema! { outbox = true }`.
    ///
    /// Renders `INSERT INTO public.rooq_outbox (topic, key, payload) VALUES ($1, $2, $3)`.
    /// A relay ([`relay_outbox`](Self::relay_outbox), or
    /// [`claim_outbox`](Self::claim_outbox) and [`ack_outbox`](Self::ack_outbox))
    /// then delivers it to a broker.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the event fails to
    /// serialize; a database error when the outbox table is missing.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// #[derive(DomainEvent, serde::Serialize)]
    /// #[rooq(topic = "store.book_published", key = "book_id")]
    /// struct BookPublished {
    ///     book_id: i64,
    /// }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     let mut book = tx.fetch_by_pk(BOOK, 42).await?;
    ///     book.set_status(BookStatus::Published);
    ///     book.store().await?;
    ///     tx.publish(&BookPublished { book_id: 42 }).await?;
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn publish<Ev: DomainEvent>(&self, event: &Ev) -> Result<u64> {
        let payload = serde_json::to_value(event)
            .map_err(|e| Error::Unsupported(format!("event payload: {e}")))?;
        let (topic, key) = (Ev::TOPIC.to_string(), event.event_key());
        self.execute(
            &format!("INSERT INTO {OUTBOX} (topic, key, payload) VALUES ($1, $2, $3)"),
            &[&topic, &key, &postgres_types::Json(&payload)],
        )
        .await
    }

    /// Claims up to `n` outbox messages in id order, leasing them for `lease`
    /// (relay side). Delete them with [`ack_outbox`](Self::ack_outbox) once
    /// published; unacknowledged messages are claimed again after the lease.
    ///
    /// Uses `FOR UPDATE SKIP LOCKED`, so concurrent relays claim different
    /// messages. [`relay_outbox`](Self::relay_outbox) also keeps messages of
    /// one key in order.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use std::time::Duration;
    ///
    /// # async fn send_to_broker(_m: &rooq::OutboxMessage) {}
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let batch = ctx.claim_outbox(100, Duration::from_secs(30)).await?;
    /// for m in &batch {
    ///     send_to_broker(m).await;
    /// }
    /// let ids: Vec<Uuid> = batch.iter().map(|m| m.id).collect();
    /// ctx.ack_outbox(&ids).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn claim_outbox(&self, n: i64, lease: Duration) -> Result<Vec<OutboxMessage>> {
        let lease = millis(lease);
        let rows = self
            .query(
                &format!(
                    "UPDATE {OUTBOX} AS o SET locked_until = now() + $2::text::interval, attempts = o.attempts + 1
                     FROM (SELECT id FROM {OUTBOX} WHERE locked_until IS NULL OR locked_until < now()
                           ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED) AS c
                     WHERE o.id = c.id
                     RETURNING o.id, o.topic, o.key, o.payload, o.headers, o.created_at"
                ),
                &[&n, &lease],
            )
            .await?;
        let mut out: Vec<OutboxMessage> = rows
            .iter()
            .map(|r| OutboxMessage {
                id: r.get(0),
                topic: r.get(1),
                key: r.get(2),
                payload: r.get(3),
                headers: r.get(4),
                created_at: r.get(5),
            })
            .collect();
        out.sort_by_key(|m| m.id);
        Ok(out)
    }

    /// Deletes published outbox messages by id. Returns how many were deleted.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::time::Duration;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let batch = ctx.claim_outbox(100, Duration::from_secs(30)).await?;
    /// let ids: Vec<Uuid> = batch.iter().map(|m| m.id).collect();
    /// let deleted = ctx.ack_outbox(&ids).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn ack_outbox(&self, ids: &[uuid::Uuid]) -> Result<u64> {
        let ids = ids.to_vec();
        self.execute(&format!("DELETE FROM {OUTBOX} WHERE id = ANY($1)"), &[&ids])
            .await
    }
}

// ---------------------------------------------------------------------------
// Advisory locks
// ---------------------------------------------------------------------------

/// A typed advisory lock: `#[derive(AdvisoryLock)]` on a type of your own,
/// or an [`EntityLock`] on one entity key.
///
/// The lock key is hashed with `hashtextextended(key, 0)` into PostgreSQL's
/// 64-bit advisory lock space. Take it with [`DslContext::lock`] or
/// [`DslContext::try_lock`] (transaction scope) or
/// [`DslContext::lock_session`] (session scope). The derive uses
/// `#[rooq(key = "…")]`, or `<module path>::<type name>` without it.
///
/// # Examples
///
/// ```
/// use rooq::AdvisoryLock;
///
/// #[derive(AdvisoryLock)]
/// #[rooq(key = "jobs.nightly_billing")]
/// struct NightlyBilling;
///
/// assert_eq!(NightlyBilling.lock_key(), "jobs.nightly_billing");
/// ```
pub trait AdvisoryLock {
    /// The text hashed with `hashtextextended(…, 0)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::AdvisoryLock;
    ///
    /// struct Import { source: String }
    ///
    /// impl AdvisoryLock for Import {
    ///     fn lock_key(&self) -> String {
    ///         format!("import:{}", self.source)
    ///     }
    /// }
    ///
    /// assert_eq!(Import { source: "feed".into() }.lock_key(), "import:feed");
    /// ```
    fn lock_key(&self) -> String;
}

/// An advisory lock on one entity key, with the lock key
/// `'<schema>.<table>:<key>'`.
///
/// Every entity has a `lock(key)` function that builds one.
///
/// # Examples
///
/// ```
/// use rooq::AdvisoryLock;
/// # use rooq_doc_schema::*;
///
/// assert_eq!(Book::lock(42).lock_key(), "public.books:42");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityLock(pub String);

impl EntityLock {
    /// The lock on `key` of the entity described by `meta`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{Entity, EntityLock};
    /// # use rooq_doc_schema::*;
    ///
    /// let lock = EntityLock::new(<Author as Entity>::META, 7);
    /// assert_eq!(lock, EntityLock("public.authors:7".into()));
    /// ```
    pub fn new(meta: &EntityMeta, key: impl std::fmt::Display) -> Self {
        EntityLock(format!("{}.{}:{key}", meta.schema, meta.table))
    }
}

impl AdvisoryLock for EntityLock {
    fn lock_key(&self) -> String {
        self.0.clone()
    }
}

impl DslContext {
    fn require_tx(&self, what: &str) -> Result<()> {
        if self.in_transaction() {
            Ok(())
        } else {
            Err(Error::Unsupported(format!(
                "{what} takes a transaction-scoped lock; call it inside ctx.transaction(…)"
            )))
        }
    }

    /// Takes a transaction-scoped advisory lock with `pg_advisory_xact_lock`,
    /// waiting until it is free. It is released at commit or rollback.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] outside a transaction.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(AdvisoryLock)]
    /// struct NightlyBilling;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     tx.lock(&NightlyBilling).await?;
    ///     // ... only one instance runs this at a time ...
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn lock(&self, lock: &impl AdvisoryLock) -> Result<()> {
        self.require_tx("lock")?;
        self.query(
            &format!("SELECT pg_advisory_xact_lock({})", lock_hash_sql()),
            &[&lock.lock_key()],
        )
        .await?;
        Ok(())
    }

    /// Tries to take a transaction-scoped advisory lock with
    /// `pg_try_advisory_xact_lock`: `false` when another transaction holds it.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] outside a transaction.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     if !tx.try_lock(&Book::lock(42)).await? {
    ///         return Ok(()); // someone else is working on this book
    ///     }
    ///     // ...
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn try_lock(&self, lock: &impl AdvisoryLock) -> Result<bool> {
        self.require_tx("try_lock")?;
        let rows = self
            .query(
                &format!("SELECT pg_try_advisory_xact_lock({})", lock_hash_sql()),
                &[&lock.lock_key()],
            )
            .await?;
        Ok(rows[0].get(0))
    }

    /// Fetches a row by primary key with `SELECT … FOR UPDATE`, locking it
    /// until the transaction ends, and returns it as a record.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] outside a transaction;
    /// [`Error::NotFound`] when no row has the key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.transaction(async |tx: DslContext| {
    ///     let mut book = tx.fetch_for_update(BOOK, 42).await?;
    ///     book.set_title("Second edition");
    ///     book.store().await?;
    ///     Ok(())
    /// })
    /// .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_for_update<T: Table>(
        &self,
        table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<<T::Entity as Entity>::Record> {
        self.require_tx("fetch_for_update")?;
        let meta = <T::Entity as Entity>::META;
        let key = key.into();
        let (cond, params) = Self::key_condition::<T::Entity>(&key, 1);
        let rows = self
            .query(
                &format!(
                    "SELECT {} FROM {} WHERE {cond} FOR UPDATE",
                    Self::column_list::<T::Entity>(),
                    meta.qualified_name()
                ),
                &params,
            )
            .await?;
        let _ = table;
        match rows.first() {
            Some(r) => Ok(crate::record::into_record(crate::record::RecordState::new(
                <T::Entity as Entity>::from_row(r, 0)?,
                self.clone(),
            ))),
            None => Err(Error::NotFound {
                table: meta.table.to_string(),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Role check, doctor, index advice
// ---------------------------------------------------------------------------

/// How serious a [`Finding`] is. Ordered from `Info` to `Error`.
///
/// # Examples
///
/// ```
/// use rooq::Severity;
///
/// assert!(Severity::Error > Severity::Warning);
/// assert!(Severity::Warning > Severity::Info);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Worth knowing; no action needed.
    Info,
    /// Should be looked at.
    Warning,
    /// Needs fixing.
    Error,
}

/// One result of [`DslContext::doctor`], [`DslContext::advise_indexes`],
/// [`DslContext::advise_queries`] or [`DslContext::check_runtime_role`].
///
/// It displays as `<severity> [<check>] <message>`.
///
/// # Examples
///
/// ```
/// use rooq::{Finding, Severity};
///
/// let f = Finding {
///     check: "unused-index",
///     severity: Severity::Info,
///     message: "public.books: books_title_idx has 0 scans".into(),
/// };
/// assert_eq!(f.to_string(), "info [unused-index] public.books: books_title_idx has 0 scans");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The check that produced it, such as `fk-without-index` or `runtime-role`.
    pub check: &'static str,
    /// How serious it is.
    pub severity: Severity,
    /// What was found and, where there is one, the fix.
    pub message: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self.severity {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        };
        write!(f, "{s} [{}] {}", self.check, self.message)
    }
}

const USER_SCHEMAS: &str =
    "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'";

impl DslContext {
    /// Checks the role this context connects as: an application's runtime
    /// role must not bypass row-level security (superuser, `BYPASSRLS`), own
    /// tables, or be able to create objects. Returns the problems found, all
    /// of [`Severity::Error`] (empty: fine).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// for problem in ctx.check_runtime_role().await? {
    ///     eprintln!("{problem}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn check_runtime_role(&self) -> Result<Vec<Finding>> {
        let mut out = Vec::new();
        let r = self.query("SELECT current_user::text, rolsuper, rolbypassrls FROM pg_roles WHERE rolname = current_user", &[]).await?;
        let (user, sup, bypass): (String, bool, bool) = (r[0].get(0), r[0].get(1), r[0].get(2));
        let mut push = |check, message: String| {
            out.push(Finding {
                check,
                severity: Severity::Error,
                message,
            })
        };
        if sup {
            push(
                "runtime-role",
                format!("{user} is a superuser: row-level security and every grant are bypassed"),
            );
        }
        if bypass {
            push(
                "runtime-role",
                format!("{user} has BYPASSRLS: tenant isolation is bypassed"),
            );
        }
        for row in self
            .query(
                &format!(
                    "SELECT n.nspname::text FROM pg_namespace n
                     WHERE {USER_SCHEMAS} AND has_schema_privilege(current_user, n.oid, 'CREATE') ORDER BY 1"
                ),
                &[],
            )
            .await?
        {
            push("runtime-role", format!("{user} can CREATE in schema {}", row.get::<_, String>(0)));
        }
        let owned: i64 = self
            .query(
                &format!(
                    "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE {USER_SCHEMAS} AND c.relkind IN ('r', 'p') AND pg_get_userbyid(c.relowner) = current_user"
                ),
                &[],
            )
            .await?[0]
            .get(0);
        if owned > 0 {
            push(
                "runtime-role",
                format!(
                    "{user} owns {owned} table(s): owners bypass row-level security unless it is forced"
                ),
            );
        }
        Ok(out)
    }

    /// [`check_runtime_role`](Self::check_runtime_role) as an error, for
    /// application startup.
    ///
    /// # Errors
    ///
    /// [`Error::SchemaMismatch`] listing the
    /// problems, when there are any.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://rooq_app@localhost/app")?;
    /// ctx.verify_runtime_role().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn verify_runtime_role(&self) -> Result<()> {
        let problems = self.check_runtime_role().await?;
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::SchemaMismatch(
                problems
                    .iter()
                    .map(|p| p.message.clone())
                    .collect::<Vec<_>>()
                    .join("; "),
            ))
        }
    }

    /// A health report from the catalog and statistics views, most severe
    /// first (`rooq doctor`).
    ///
    /// It reports sequences past 75% of their range, tables nearing
    /// transaction-id wraparound, invalid indexes, the findings of
    /// [`advise_indexes`](Self::advise_indexes), sessions idle in a
    /// transaction or running a statement for more than five minutes, and
    /// replication slots that are inactive or retain more than 1 GB of WAL.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let findings = ctx.doctor().await?;
    /// print!("{}", rooq::ops::render_findings(&findings));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn doctor(&self) -> Result<Vec<Finding>> {
        let mut out = Vec::new();
        let q = async |sql: &str| self.query(sql, &[]).await;
        for r in q("SELECT schemaname || '.' || sequencename, last_value::float8 / max_value::float8
                    FROM pg_sequences WHERE last_value IS NOT NULL AND last_value::float8 / max_value::float8 > 0.75")
            .await?
        {
            let (name, used): (String, f64) = (r.get(0), r.get(1));
            out.push(Finding {
                check: "sequence-near-max",
                severity: if used > 0.9 { Severity::Error } else { Severity::Warning },
                message: format!("{name} has used {:.0}% of its range", used * 100.0),
            });
        }
        for r in q("SELECT n.nspname || '.' || c.relname, age(c.relfrozenxid)::int8 FROM pg_class c
                    JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE c.relkind IN ('r', 'm', 't') AND age(c.relfrozenxid) > 1000000000 ORDER BY 2 DESC")
        .await?
        {
            let (name, age): (String, i64) = (r.get(0), r.get(1));
            out.push(Finding { check: "xid-wraparound", severity: Severity::Error, message: format!("{name}: relfrozenxid age {age}") });
        }
        for r in
            q("SELECT i.indexrelid::regclass::text FROM pg_index i WHERE NOT i.indisvalid").await?
        {
            out.push(Finding {
                check: "invalid-index",
                severity: Severity::Error,
                message: format!(
                    "{} is invalid (a failed CREATE INDEX CONCURRENTLY?): drop and rebuild it",
                    r.get::<_, String>(0)
                ),
            });
        }
        out.extend(self.advise_indexes().await?);
        for r in q("SELECT pid, coalesce(application_name, ''), state, extract(epoch FROM now() - coalesce(xact_start, query_start))::int8
                    FROM pg_stat_activity
                    WHERE pid <> pg_backend_pid() AND backend_type = 'client backend'
                      AND ((state = 'idle in transaction' AND now() - state_change > interval '5 minutes')
                        OR (state = 'active' AND now() - query_start > interval '5 minutes'))")
            .await?
        {
            let (pid, app, state, secs): (i32, String, String, i64) = (r.get(0), r.get(1), r.get(2), r.get(3));
            out.push(Finding {
                check: "long-session",
                severity: Severity::Warning,
                message: format!("pid {pid} ({app}) {state} for {secs}s"),
            });
        }
        for r in q("SELECT slot_name::text, active, coalesce(pg_wal_lsn_diff(pg_current_wal_lsn(), restart_lsn), 0)::int8
                    FROM pg_replication_slots")
            .await?
        {
            let (name, active, lag): (String, bool, i64) = (r.get(0), r.get(1), r.get(2));
            if !active || lag > 1 << 30 {
                out.push(Finding {
                    check: "replication-slot",
                    severity: Severity::Warning,
                    message: format!("slot {name}: {}, retaining {} MB of WAL", if active { "active" } else { "inactive" }, lag >> 20),
                });
            }
        }
        out.sort_by_key(|f| std::cmp::Reverse(f.severity));
        Ok(out)
    }

    /// Index advice from the catalog: foreign keys without an index (with the
    /// `#[rooq(index(columns(…)))]` to add), indexes never scanned since the
    /// statistics were reset, and duplicate indexes.
    ///
    /// For advice from the statements an application runs, see
    /// [`advise_queries`](Self::advise_queries).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let missing: Vec<_> = ctx
    ///     .advise_indexes()
    ///     .await?
    ///     .into_iter()
    ///     .filter(|f| f.check == "fk-without-index")
    ///     .collect();
    /// # Ok(())
    /// # }
    /// ```
    pub async fn advise_indexes(&self) -> Result<Vec<Finding>> {
        let mut out = Vec::new();
        for r in self
            .query(
                &format!(
                    "SELECT n.nspname::text, c.relname::text, con.conname::text,
                            ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY k(attnum, ord)
                                  JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum ORDER BY k.ord)
                     FROM pg_constraint con
                     JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                     WHERE con.contype = 'f' AND {USER_SCHEMAS} AND c.relkind = 'r'
                       AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = con.conrelid
                                       AND (i.indkey::int2[])[0:array_length(con.conkey, 1) - 1] @> con.conkey
                                       AND (i.indkey::int2[])[0:array_length(con.conkey, 1) - 1] <@ con.conkey)
                     ORDER BY 1, 2, 3"
                ),
                &[],
            )
            .await?
        {
            let (schema, table, fk, cols): (String, String, String, Vec<String>) = (r.get(0), r.get(1), r.get(2), r.get(3));
            out.push(Finding {
                check: "fk-without-index",
                severity: Severity::Warning,
                message: format!(
                    "{schema}.{table}: foreign key {fk} has no index; add #[rooq(index(columns({})))]",
                    cols.join(", ")
                ),
            });
        }
        for r in self
            .query(
                "SELECT s.schemaname::text, s.relname::text, s.indexrelname::text
                 FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid
                 WHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary
                 ORDER BY 1, 2, 3",
                &[],
            )
            .await?
        {
            let (schema, table, index): (String, String, String) = (r.get(0), r.get(1), r.get(2));
            out.push(Finding {
                check: "unused-index",
                severity: Severity::Info,
                message: format!(
                    "{schema}.{table}: {index} has 0 scans since statistics were reset on this server (check replicas before dropping it)"
                ),
            });
        }
        for r in self
            .query(
                "SELECT i.indrelid::regclass::text, array_agg(i.indexrelid::regclass::text ORDER BY i.indexrelid)
                 FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%'
                 GROUP BY i.indrelid, i.indkey::text, i.indclass::text, coalesce(pg_get_expr(i.indexprs, i.indrelid), ''),
                          coalesce(pg_get_expr(i.indpred, i.indrelid), '')
                 HAVING count(*) > 1",
                &[],
            )
            .await?
        {
            let (table, idx): (String, Vec<String>) = (r.get(0), r.get(1));
            out.push(Finding {
                check: "duplicate-index",
                severity: Severity::Warning,
                message: format!("{table}: indexes {} are identical; keep one", idx.join(", ")),
            });
        }
        Ok(out)
    }
}

/// Renders a report, one finding per line, or `no findings`.
///
/// # Examples
///
/// ```
/// use rooq::ops::render_findings;
/// use rooq::{Finding, Severity};
///
/// assert_eq!(render_findings(&[]), "no findings\n");
/// let f = Finding { check: "invalid-index", severity: Severity::Error, message: "books_isbn_idx is invalid".into() };
/// assert_eq!(render_findings(&[f]), "error [invalid-index] books_isbn_idx is invalid\n");
/// ```
pub fn render_findings(findings: &[Finding]) -> String {
    let mut s = String::new();
    if findings.is_empty() {
        s.push_str("no findings\n");
    }
    for f in findings {
        let _ = writeln!(s, "{f}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::calendar::*;

    #[test]
    fn calendar_round_trips() {
        for d in [-1000, 0, 59, 18_000, 20_000, 20_797] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        let dec10 = days_from_civil(2026, 12, 10);
        assert_eq!(ymd(interval_start("1 months", dec10, 0)), "2026-12-01");
        assert_eq!(ymd(interval_start("1 months", dec10, 1)), "2027-01-01");
        assert_eq!(ymd(interval_start("3 months", dec10, 0)), "2026-10-01");
        assert_eq!(ymd(interval_start("1 years", dec10, 1)), "2027-01-01");
        assert_eq!(ymd(interval_start("1 weeks", dec10, 0)), "2026-12-07");
        assert_eq!(
            ymd(shift(days_from_civil(2026, 3, 31), "1 months", -1)),
            "2026-02-28"
        );
        let p = initial_partitions("events", "1 months", 2, dec10);
        assert_eq!(
            p[0],
            (
                "events_p20261201".into(),
                "FOR VALUES FROM ('2026-12-01') TO ('2027-01-01')".into()
            )
        );
        assert_eq!(p.len(), 3);
        assert_eq!(
            lower_from_name("events_p20261201"),
            Some(days_from_civil(2026, 12, 1))
        );
    }
}

// ---------------------------------------------------------------------------
// `rooq analyze layout`
// ---------------------------------------------------------------------------

/// Alignment padding in one table's rows, from [`DslContext::analyze_layout`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for r in ctx.analyze_layout().await? {
///     println!("{}: {} -> {} bytes of padding; order: {:?}", r.table, r.padding_now, r.padding_packed, r.suggested);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutReport {
    /// The table, as `schema.table`.
    pub table: String,
    /// Padding bytes per row among the leading fixed-width columns, as the
    /// columns are ordered now.
    pub padding_now: i64,
    /// The same with the packed order.
    pub padding_packed: i64,
    /// Fixed-width columns that follow a variable-length one, whose alignment
    /// then depends on the data.
    pub fixed_after_variable: usize,
    /// The packed order: primary key, then 8-, 4-, 2- and 1-byte aligned
    /// fixed-width columns, then variable-length ones.
    pub suggested: Vec<String>,
}

/// One column for [`layout_padding`] and [`packed_order`]:
/// `(name, typlen, typalign, in primary key)`, from `pg_type` and
/// `pg_index`. A negative `typlen` marks a variable-length type.
///
/// # Examples
///
/// ```
/// use rooq::ops::LayoutColumn;
///
/// let id: LayoutColumn = ("id".into(), 8, 'd', true);
/// let title: LayoutColumn = ("title".into(), -1, 'i', false);
/// ```
pub type LayoutColumn = (String, i16, char, bool);

/// The padding bytes among the leading fixed-width columns, and the number of
/// fixed-width columns after the first variable-length one, for columns in
/// the given order.
///
/// # Examples
///
/// ```
/// use rooq::ops::{layout_padding, LayoutColumn};
///
/// let col = |n: &str, len: i16, align: char| -> LayoutColumn { (n.into(), len, align, false) };
/// // boolean, bigint, boolean, integer: 7 + 3 bytes of padding.
/// let cols = [col("a", 1, 'c'), col("b", 8, 'd'), col("c", 1, 'c'), col("d", 4, 'i')];
/// assert_eq!(layout_padding(&cols), (10, 0));
/// ```
pub fn layout_padding(cols: &[LayoutColumn]) -> (i64, usize) {
    let mut offset: i64 = 0;
    let mut padding = 0;
    let mut variable = false;
    let mut after = 0;
    for (_, len, align, _) in cols {
        if *len < 0 {
            variable = true;
            continue;
        }
        if variable {
            after += 1;
            continue;
        }
        let a = match align {
            'd' => 8,
            'i' => 4,
            's' => 2,
            _ => 1,
        };
        let pad = (a - offset % a) % a;
        padding += pad;
        offset += pad + i64::from(*len);
    }
    (padding, after)
}

/// The packed order of [`LayoutReport::suggested`]: primary key columns
/// first, then fixed-width columns from the widest alignment down, then
/// variable-length ones. The sort is stable.
///
/// # Examples
///
/// ```
/// use rooq::ops::{layout_padding, packed_order, LayoutColumn};
///
/// let col = |n: &str, len: i16, align: char| -> LayoutColumn { (n.into(), len, align, false) };
/// let cols = [col("a", 1, 'c'), col("b", 8, 'd'), col("c", 1, 'c'), col("d", 4, 'i')];
/// let packed = packed_order(&cols);
/// let names: Vec<&str> = packed.iter().map(|c| c.0.as_str()).collect();
/// assert_eq!(names, ["b", "d", "a", "c"]);
/// assert_eq!(layout_padding(&packed), (0, 0));
/// ```
pub fn packed_order(cols: &[LayoutColumn]) -> Vec<LayoutColumn> {
    let rank = |c: &LayoutColumn| -> (u8, u8) {
        let size = if c.1 < 0 {
            9
        } else {
            match c.2 {
                'd' => 1,
                'i' => 2,
                's' => 3,
                _ => 4,
            }
        };
        (u8::from(!c.3), size)
    };
    let mut out = cols.to_vec();
    out.sort_by_key(rank);
    out
}

impl DslContext {
    /// Reports the tables whose rows would shrink with the packed column
    /// order (`rooq analyze layout`).
    ///
    /// New tables get the packed order with `#[rooq(layout = "packed")]`;
    /// existing ones need a rewrite, so this only reports.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let reports = ctx.analyze_layout().await?;
    /// let saved: i64 = reports.iter().map(|r| r.padding_now - r.padding_packed).sum();
    /// println!("{saved} bytes of padding per row could go");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn analyze_layout(&self) -> Result<Vec<LayoutReport>> {
        let rows = self
            .query(
                "SELECT format('%I.%I', n.nspname, c.relname), a.attname::text, t.typlen, t.typalign::text,
                        COALESCE(a.attnum = ANY (i.indkey::int2[]), false)
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                 JOIN pg_type t ON t.oid = a.atttypid
                 LEFT JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary
                 WHERE c.relkind IN ('r', 'p')
                   AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                   AND n.nspname NOT LIKE 'pg_toast%'
                 ORDER BY 1, a.attnum",
                &[],
            )
            .await?;
        let mut tables: Vec<(String, Vec<LayoutColumn>)> = Vec::new();
        for r in &rows {
            let table: String = r.get(0);
            let align: String = r.get(3);
            let col = (
                r.get::<_, String>(1),
                r.get::<_, i16>(2),
                align.chars().next().unwrap_or('c'),
                r.get::<_, bool>(4),
            );
            match tables.last_mut() {
                Some((t, cols)) if *t == table => cols.push(col),
                _ => tables.push((table, vec![col])),
            }
        }
        let mut out = Vec::new();
        for (table, cols) in tables {
            let (now, after) = layout_padding(&cols);
            let packed = packed_order(&cols);
            let (packed_pad, _) = layout_padding(&packed);
            if now > packed_pad || after > 0 {
                out.push(LayoutReport {
                    table,
                    padding_now: now,
                    padding_packed: packed_pad,
                    fixed_after_variable: after,
                    suggested: packed.into_iter().map(|c| c.0).collect(),
                });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn padding() {
        let c = |n: &str, l: i16, a: char| (n.to_string(), l, a, false);
        // bool, bigint, bool, int: 7 + 3 bytes of padding.
        let cols = vec![c("a", 1, 'c'), c("b", 8, 'd'), c("c", 1, 'c'), c("d", 4, 'i')];
        assert_eq!(layout_padding(&cols), (10, 0));
        let packed = packed_order(&cols);
        assert_eq!(
            packed.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            ["b", "d", "a", "c"]
        );
        assert_eq!(layout_padding(&packed), (0, 0));
        let v = vec![c("t", -1, 'i'), c("n", 8, 'd')];
        assert_eq!(layout_padding(&v), (0, 1));
    }
}
