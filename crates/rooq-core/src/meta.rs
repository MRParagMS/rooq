//! Static entity metadata emitted by `#[derive(Entity)]`.
//!
//! The macro emits data only; DDL rendering, diffing and execution live in
//! generic runtime code. Everything here is `&'static` and const-built,
//! except SQL type names, which come from `PgType` trait calls and are stored as
//! `fn` pointers.
//!
//! Each entity exposes its metadata as [`Entity::META`](crate::Entity::META).
//! Most fields mirror an attribute of `#[rooq(…)]`; the field docs name it.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq_doc_schema::*;
//!
//! let meta = Book::META;
//! assert_eq!((meta.schema, meta.table), ("public", "books"));
//! let price = meta.column("price").unwrap();
//! assert_eq!((price.sql_type)().to_string(), "numeric(10,2)");
//! assert_eq!(price.default, Some("0"));
//! ```

use crate::types::{CustomTypeMeta, SqlType};

/// Everything Rooq knows about one entity's table.
///
/// Read it through [`Entity::META`](crate::Entity::META). Schema generation,
/// migrations, the executor and relation loading all work from it.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let meta = Book::META;
/// assert_eq!(meta.rust_name, "Book");
/// assert_eq!(meta.qualified_name(), "public.books");
/// assert_eq!(meta.primary_key(), &["id"]);
/// assert_eq!(meta.relations.len(), 2); // author, genres
/// assert!(!meta.is_view() && !meta.external);
/// ```
#[derive(Debug)]
pub struct EntityMeta {
    /// Rust type name, for messages.
    pub rust_name: &'static str,
    /// The PostgreSQL schema (`schema = "…"`, default `public`).
    pub schema: &'static str,
    /// The table (or view) name (`table = "…"`, default: the struct name in
    /// snake case).
    pub table: &'static str,
    /// `COMMENT ON TABLE`: `comment = "…"` or the struct's doc comment.
    pub comment: Option<&'static str>,
    /// The persisted columns, in declaration order. `from_row` reads them in
    /// this order.
    pub columns: &'static [ColumnMeta],
    /// Primary key, unique, check, foreign-key and exclusion constraints.
    pub constraints: &'static [ConstraintMeta],
    /// Indexes that aren't constraints.
    pub indexes: &'static [IndexMeta],
    /// `renamed_from = "old_name"`: migrations rename the table instead of
    /// dropping and creating it.
    pub renamed_from: Option<&'static str>,
    /// `external`: mapped, verified and queried, never migrated.
    pub external: bool,
    /// Tables this entity's relations own: managed join tables and element
    /// collection tables. `schema!` adds them to the model.
    pub join_tables: &'static [fn() -> &'static EntityMeta],
    /// The entity's relation fields.
    pub relations: &'static [&'static crate::rel::RelationMeta],
    /// `statistics(…)`: extended statistics objects.
    pub statistics: &'static [StatisticsMeta],
    /// `partition_by = "range (created_at)"`: `PARTITION BY …`.
    pub partition_by: Option<&'static str>,
    /// `partition(name = "…", values = "…")`: partitions created with the table.
    pub partitions: &'static [PartitionMeta],
    /// `rls(enable)`: `ENABLE ROW LEVEL SECURITY`.
    pub rls: bool,
    /// `rls(enable, force)`: `FORCE ROW LEVEL SECURITY` (applies to the
    /// table owner too).
    pub rls_force: bool,
    /// `policy(…)`: row-level security policies.
    pub policies: &'static [PolicyMeta],
    /// `unlogged`: `CREATE UNLOGGED TABLE`.
    pub unlogged: bool,
    /// Table storage parameters (`WITH (fillfactor = 90, …)`), from
    /// `profile = "…"`, `storage(…)` and `with_(…)`.
    pub storage_params: &'static [(&'static str, &'static str)],
    /// The view definition, for `#[derive(View)]`; `None` for tables.
    pub view: Option<ViewMeta>,
    /// Column privileges from `grant(…)` field attributes.
    pub grants: &'static [GrantMeta],
    /// `layout = "packed"`: columns ordered by alignment in `CREATE TABLE`.
    pub layout_packed: bool,
    /// `durability = "relaxed"`: commits that write only relaxed entities may skip the WAL flush.
    pub relaxed_durability: bool,
    /// `partitions(interval = …, premake = …, retention = …)`: partitions
    /// created ahead and expired by Rooq.
    pub managed_partitions: Option<ManagedPartitionsMeta>,
    /// `queue(…)`: the table is a job queue.
    pub queue: Option<QueueMeta>,
    /// `tenant_scoped`: the column marked `#[rooq(tenant)]`.
    pub tenant_column: Option<&'static str>,
    /// `global`: opted out of tenancy.
    pub global: bool,
    /// `history(…)`: changes are recorded in a history table.
    pub history: Option<HistoryMeta>,
    /// `soft_delete(column = "deleted_at")`: the soft-delete column; deletes
    /// set it and queries skip rows where it is set.
    pub soft_delete: Option<&'static str>,
    /// `erase = "delete" | "anonymize"`: what `erase_subject` does with the
    /// subject's own row.
    pub erase: Option<&'static str>,
    /// `retention(keep = "90 days", by = created_at)`: rows older than the
    /// retention are removed by `enforce_retention`.
    pub retention: Option<RetentionMeta>,
    /// `grants(readonly = "none")`: hidden from the readonly role.
    pub readonly_hidden: bool,
    /// `replica_identity = "full" | "nothing" | "index(name)"`: rendered as
    /// `REPLICA IDENTITY …` (`FULL`, `NOTHING`, `USING INDEX name`).
    pub replica_identity: Option<&'static str>,
    /// `foreign_table(server, options)`: a foreign table.
    pub foreign_table: Option<ForeignTableMeta>,
    /// `soft_delete(cascade = [User::sessions, …])`: relation names (`"User::sessions"`).
    pub soft_delete_cascade: &'static [&'static str],
    /// `soft_delete(mode = "archive")`: deleted rows move to `<table>_archive`.
    pub archive: bool,
    /// `emit_changes(…)`: every write emits a change event.
    pub emit_changes: Option<EmitChangesMeta>,
    /// `publication = "…"`: publications listing this table.
    pub publications: &'static [&'static str],
    /// `warm`: CRUD statements prepared on new connections.
    pub warm: bool,
    /// `lock_timeout = "1s"`: applied to every statement that writes the table.
    pub lock_timeout: Option<&'static str>,
    /// `read_from = "primary"`: reads never go to a replica.
    pub read_from: Option<&'static str>,
    /// `partitions(require_key_filter)`: the partition key column every query
    /// must constrain (`Error::MissingPartitionKey` otherwise).
    pub require_partition_key: Option<&'static str>,
}

/// Change events for every write of the entity: `emit_changes(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "orders", emit_changes(topic = "orders", via = "trigger"))]
/// pub struct Order {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(pii)]
///     pub email: String,
/// }
/// # rooq::schema! { pub struct Shop; pg_version = 18; outbox = true; entities = [Order]; }
///
/// # fn main() {
/// let ec = Order::META.emit_changes.unwrap();
/// assert_eq!(ec.topic, "orders");
/// assert!(ec.via_trigger);
/// assert_eq!(ec.excluded(Order::META), ["email"]); // pii is left out
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct EmitChangesMeta {
    /// The topic events are published under (`topic = "…"`).
    pub topic: &'static str,
    /// `via = "trigger"`: statement triggers write the outbox rows (catches raw SQL too).
    pub via_trigger: bool,
    /// `via = "logical"`: the app path writes transactional logical decoding
    /// messages (`pg_logical_emit_message`, prefix `rooq.outbox`) instead of
    /// outbox rows; relayed from a slot by `relay_logical_messages`.
    pub via_logical: bool,
    /// Columns of `pii` / `encrypted` fields that are included anyway.
    pub include_pii: &'static [&'static str],
}

impl EmitChangesMeta {
    /// Columns left out of the event payload: `pii` and `encrypted` columns
    /// and blind indexes, except those listed in `include_pii(…)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "orders", emit_changes(topic = "orders", include_pii(email)))]
    /// pub struct Order {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(pii)]
    ///     pub email: String,
    ///     #[rooq(pii)]
    ///     pub phone: String,
    /// }
    /// # rooq::schema! { pub struct Shop; pg_version = 18; outbox = true; entities = [Order]; }
    ///
    /// # fn main() {
    /// let ec = Order::META.emit_changes.unwrap();
    /// assert_eq!(ec.excluded(Order::META), ["phone"]);
    /// # }
    /// ```
    pub fn excluded(&self, meta: &EntityMeta) -> Vec<&'static str> {
        meta.columns
            .iter()
            .filter(|c| {
                let bidx = meta.columns.iter().any(|o| o.blind_index == Some(c.name));
                (c.pii || c.encrypted || bidx) && !self.include_pii.contains(&c.name)
            })
            .map(|c| c.name)
            .collect()
    }
}

/// `CREATE FOREIGN TABLE … SERVER s OPTIONS (…)`: `foreign_table(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(
///     table = "remote_users",
///     no_primary_key,
///     foreign_table(server = "legacy", options(schema_name = "public", table_name = "users"))
/// )]
/// pub struct RemoteUser {
///     pub id: i64,
///     pub name: String,
/// }
/// # rooq::schema! { pub struct Legacy; pg_version = 18; entities = [RemoteUser]; }
///
/// # fn main() {
/// let ft = RemoteUser::META.foreign_table.unwrap();
/// assert_eq!(ft.server, "legacy");
/// assert_eq!(ft.options, &[("schema_name", "public"), ("table_name", "users")]);
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ForeignTableMeta {
    /// The foreign server (`SERVER …`).
    pub server: &'static str,
    /// Table-level `OPTIONS (key 'value', …)`.
    pub options: &'static [(&'static str, &'static str)],
}

/// Partitions created ahead and expired automatically:
/// `partitions(interval = …, premake = …, retention = …)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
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
/// }
/// # rooq::schema! { pub struct Events; pg_version = 18; entities = [Event]; }
///
/// # fn main() {
/// let p = Event::META.managed_partitions.unwrap();
/// assert_eq!((p.key, p.interval, p.premake), ("created_at", "1 months", 2));
/// assert_eq!(p.retention, Some("12 months"));
/// assert!(p.drop_expired);
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ManagedPartitionsMeta {
    /// The range partition key column.
    pub key: &'static str,
    /// `1 days`, `1 weeks`, `1 months`, `1 years` (or `N months` …): the
    /// span of one partition, an `interval` literal.
    pub interval: &'static str,
    /// How many future partitions are kept created ahead of time.
    pub premake: u32,
    /// Partitions entirely older than this are expired.
    pub retention: Option<&'static str>,
    /// `on_expire = "drop"` (default: detach only).
    pub drop_expired: bool,
    /// A default partition exists.
    pub default_partition: bool,
    /// `external`: partitions are managed outside Rooq (pg_partman, scripts).
    pub external: bool,
}

/// A job queue table: `queue(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "emails", queue(lease = "2 minutes", max_attempts = 5, backoff = "exponential(10s, 1h)"))]
/// pub struct EmailJob {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub recipient: String,
/// }
/// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
///
/// # fn main() {
/// let q = EmailJob::META.queue.unwrap();
/// assert_eq!((q.lease, q.max_attempts), ("2 minutes", 5));
/// assert_eq!((q.backoff_base, q.backoff_max), ("10 seconds", "1 hours"));
/// assert_eq!(q.notify, None);
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct QueueMeta {
    /// Lease length, an `interval` literal (`5 minutes`): how long a claimed
    /// job stays invisible to other workers.
    pub lease: &'static str,
    /// Attempts before a job is given up (default 8).
    pub max_attempts: i32,
    /// Exponential backoff: the first delay, an `interval` literal.
    pub backoff_base: &'static str,
    /// Exponential backoff: the longest delay, an `interval` literal.
    pub backoff_max: &'static str,
    /// `NOTIFY` channel on enqueue.
    pub notify: Option<&'static str>,
}

/// System-versioned history: `history(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "contracts", history(mode = "changes", retention = "7 years"))]
/// pub struct Contract {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub terms: String,
/// }
/// # rooq::schema! { pub struct Legal; pg_version = 18; entities = [Contract]; }
///
/// # fn main() {
/// let h = Contract::META.history.unwrap();
/// assert_eq!(h.actor_setting, "app.actor");
/// assert!(h.changes);
/// assert_eq!(h.retention, Some("7 years"));
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct HistoryMeta {
    /// The setting holding the actor (`app.actor`).
    pub actor_setting: &'static str,
    /// `mode = "changes"`: rows of the shared `rooq_audit` table, changed columns only.
    pub changes: bool,
    /// `retention = "7 years"`: history older than this is removed by `enforce_retention`.
    pub retention: Option<&'static str>,
}

/// Row retention: `retention(keep = "…", by = field)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "access_logs", retention(keep = "90 days", by = created_at))]
/// pub struct AccessLog {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(default = "now()")]
///     pub created_at: DateTime<Utc>,
/// }
/// # rooq::schema! { pub struct Logs; pg_version = 18; entities = [AccessLog]; }
///
/// # fn main() {
/// let r = AccessLog::META.retention.unwrap();
/// assert_eq!((r.keep, r.by), ("90 days", "created_at"));
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct RetentionMeta {
    /// An `interval` literal (`90 days`).
    pub keep: &'static str,
    /// The timestamp column compared with `now() - keep`.
    pub by: &'static str,
}

impl EntityMeta {
    /// Base for generated metadata: everything empty, schema `public`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::EntityMeta;
    ///
    /// const LEGACY: EntityMeta = EntityMeta { rust_name: "Legacy", table: "legacy", ..EntityMeta::DEFAULT };
    /// assert_eq!(LEGACY.schema, "public");
    /// assert!(LEGACY.columns.is_empty());
    /// ```
    pub const DEFAULT: EntityMeta = EntityMeta {
        rust_name: "",
        schema: "public",
        table: "",
        comment: None,
        columns: &[],
        constraints: &[],
        indexes: &[],
        renamed_from: None,
        external: false,
        join_tables: &[],
        relations: &[],
        statistics: &[],
        partition_by: None,
        partitions: &[],
        rls: false,
        rls_force: false,
        policies: &[],
        unlogged: false,
        storage_params: &[],
        view: None,
        grants: &[],
        layout_packed: false,
        relaxed_durability: false,
        managed_partitions: None,
        queue: None,
        tenant_column: None,
        global: false,
        history: None,
        soft_delete: None,
        erase: None,
        retention: None,
        readonly_hidden: false,
        replica_identity: None,
        foreign_table: None,
        soft_delete_cascade: &[],
        archive: false,
        emit_changes: None,
        publications: &[],
        warm: false,
        lock_timeout: None,
        read_from: None,
        require_partition_key: None,
    };

    /// Whether this is a view (`#[derive(View)]`): read-only, no constraints.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert!(!Book::META.is_view());
    /// ```
    pub fn is_view(&self) -> bool {
        self.view.is_some()
    }
}

/// `CREATE STATISTICS name (kinds) ON columns/exprs FROM table`:
/// `statistics(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "addresses", statistics(name = "addresses_city_zip", kinds(dependencies), columns(city, zip)))]
/// pub struct Address {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub city: String,
///     pub zip: String,
/// }
/// # rooq::schema! { pub struct Geo; pg_version = 18; entities = [Address]; }
///
/// # fn main() {
/// let s = &Address::META.statistics[0];
/// assert_eq!(s.name, "addresses_city_zip");
/// assert_eq!(s.kinds, &["dependencies"]);
/// assert_eq!(s.columns, &["city", "zip"]);
/// # }
/// ```
#[derive(Debug)]
pub struct StatisticsMeta {
    /// The statistics object's name.
    pub name: &'static str,
    /// `ndistinct`, `dependencies`, `mcv`; empty means all.
    pub kinds: &'static [&'static str],
    /// The columns the statistics cover.
    pub columns: &'static [&'static str],
    /// SQL expressions the statistics cover.
    pub exprs: &'static [&'static str],
}

/// A partition created with its partitioned table:
/// `partition(name = "…", values = "…")`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(
///     table = "measurements",
///     partition_by = "list (region)",
///     partition(name = "measurements_eu", values = "IN ('eu')"),
///     partition(name = "measurements_other", default)
/// )]
/// pub struct Measurement {
///     #[rooq(primary_key)]
///     pub id: i64,
///     #[rooq(primary_key)]
///     pub region: String,
/// }
/// # rooq::schema! { pub struct Metrics; pg_version = 18; entities = [Measurement]; }
///
/// # fn main() {
/// let p = &Measurement::META.partitions;
/// assert_eq!((p[0].name, p[0].bound), ("measurements_eu", "FOR VALUES IN ('eu')"));
/// assert_eq!(p[1].bound, "DEFAULT");
/// # }
/// ```
#[derive(Debug)]
pub struct PartitionMeta {
    /// The partition's table name.
    pub name: &'static str,
    /// `FOR VALUES FROM (…) TO (…)`, `FOR VALUES IN (…)`, `DEFAULT` …
    pub bound: &'static str,
}

/// `CREATE POLICY`: a row-level security policy, `policy(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(
///     table = "documents",
///     rls(enable),
///     policy(name = "owner_reads", for_ = "select", to = "app", using = "owner = current_user")
/// )]
/// pub struct Document {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub owner: String,
/// }
/// # rooq::schema! { pub struct Docs; pg_version = 18; entities = [Document]; }
///
/// # fn main() {
/// let p = &Document::META.policies[0];
/// assert_eq!((p.name, p.command), ("owner_reads", Some("select")));
/// assert_eq!(p.roles, &["app"]);
/// assert_eq!(p.using, Some("owner = current_user"));
/// assert!(p.permissive && p.with_check.is_none());
/// # }
/// ```
#[derive(Debug)]
pub struct PolicyMeta {
    /// The policy name.
    pub name: &'static str,
    /// `select`, `insert`, `update`, `delete` or `None` for `ALL`.
    pub command: Option<&'static str>,
    /// Empty means `PUBLIC`.
    pub roles: &'static [&'static str],
    /// The `USING (…)` expression: which existing rows are visible.
    pub using: Option<&'static str>,
    /// The `WITH CHECK (…)` expression: which new rows may be written.
    pub with_check: Option<&'static str>,
    /// `AS PERMISSIVE` (the default) or `AS RESTRICTIVE` when `false`.
    pub permissive: bool,
}

/// A view's definition, from `#[derive(View)]`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(View, Debug, Clone)]
/// #[rooq(view = "active_users", sql = "SELECT id, name FROM users WHERE active")]
/// pub struct ActiveUser {
///     pub id: i64,
///     pub name: String,
/// }
/// # rooq::schema! { pub struct Users; pg_version = 18; views = [ActiveUser]; }
///
/// # fn main() {
/// let view = ActiveUser::META.view.unwrap();
/// assert_eq!((view.sql)(), "SELECT id, name FROM users WHERE active");
/// assert!(!view.materialized);
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ViewMeta {
    /// The `SELECT` text: raw SQL, or the DSL query rendered with literals.
    pub sql: fn() -> String,
    /// `materialized`: `CREATE MATERIALIZED VIEW`.
    pub materialized: bool,
}

/// `GRANT privileges ON table TO role`. `columns` empty means the table.
///
/// Column privileges come from the `grant(…)` field attribute.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "employees")]
/// pub struct Employee {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(grant(select("reporting")))]
///     pub name: String,
/// }
/// # rooq::schema! { pub struct Hr; pg_version = 18; entities = [Employee]; }
///
/// # fn main() {
/// let g = &Employee::META.grants[0];
/// assert_eq!((g.privilege, g.role, g.columns), ("SELECT", "reporting", &["name"][..]));
/// # }
/// ```
#[derive(Debug)]
pub struct GrantMeta {
    /// `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `REFERENCES`, `TRUNCATE`, `TRIGGER`.
    pub privilege: &'static str,
    /// The role receiving the privilege.
    pub role: &'static str,
    /// The columns the privilege covers; empty for the whole table.
    pub columns: &'static [&'static str],
}

impl EntityMeta {
    /// The column named `name`, if the entity has one.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let isbn = Book::META.column("isbn").unwrap();
    /// assert_eq!(isbn.field, "isbn");
    /// assert!(Book::META.column("missing").is_none());
    /// ```
    pub fn column(&self, name: &str) -> Option<&'static ColumnMeta> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The position of column `name` in [`columns`](EntityMeta::columns),
    /// the index [`Entity::column_value`](crate::Entity::column_value) takes.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(Book::META.column_index("id"), Some(0));
    /// ```
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Primary-key column names, in key order; empty without a primary key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(Author::META.primary_key(), &["id"]);
    /// ```
    pub fn primary_key(&self) -> &'static [&'static str] {
        self.constraints
            .iter()
            .find_map(|c| match &c.kind {
                ConstraintKind::PrimaryKey { columns, .. } => Some(*columns),
                _ => None,
            })
            .unwrap_or(&[])
    }

    /// The column marked `#[rooq(version)]` (or `#[rooq(timestamp)]`), if
    /// any.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(Book::META.version_column().map(|c| c.name), Some("version"));
    /// assert!(Author::META.version_column().is_none());
    /// ```
    pub fn version_column(&self) -> Option<&'static ColumnMeta> {
        self.columns.iter().find(|c| c.version)
    }

    /// `schema.table`, both parts quoted when needed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(Genre::META.qualified_name(), "public.genres");
    /// ```
    pub fn qualified_name(&self) -> String {
        crate::ident::qualified(self.schema, self.table)
    }
}

/// One persisted column.
///
/// Each persisted field of an entity becomes one column (an embedded field
/// becomes several, an encrypted `searchable` field adds its blind index).
/// `Rel` fields and `#[rooq(skip)]` fields have none.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let isbn = Book::META.column("isbn").unwrap();
/// assert_eq!((isbn.name, isbn.field), ("isbn", "isbn"));
/// assert_eq!((isbn.sql_type)().to_string(), "varchar(17)");
/// assert!(!isbn.nullable && isbn.default.is_none() && isbn.writable());
///
/// let author_id = Book::META.column("author_id").unwrap();
/// assert!(author_id.nullable);
/// ```
#[derive(Debug)]
pub struct ColumnMeta {
    /// The column name (`column = "…"`, default: the field name).
    pub name: &'static str,
    /// The Rust field the column comes from.
    pub field: &'static str,
    /// The column's SQL type, from the field type's `PgType` impl and the
    /// type attributes (`len`, `numeric`, `sql_type`, …).
    pub sql_type: fn() -> SqlType,
    /// The custom type (enum, composite, domain, range) the column uses, so
    /// migrations create it first.
    pub custom_type: fn() -> Option<CustomTypeMeta>,
    /// Whether the column accepts `NULL` (an `Option<…>` field, or
    /// `nullable_in_db`).
    pub nullable: bool,
    /// `default = "SQL"`: the column's `DEFAULT` expression.
    pub default: Option<&'static str>,
    /// `identity = …`: `GENERATED … AS IDENTITY`.
    pub identity: Option<IdentityMeta>,
    /// `generated = "SQL"`: `GENERATED ALWAYS AS (…)`.
    pub generated: Option<GeneratedMeta>,
    /// `collate = "…"`: the column's collation.
    pub collate: Option<&'static str>,
    /// `COMMENT ON COLUMN`: `comment = "…"` or the field's doc comment.
    pub comment: Option<&'static str>,
    /// `renamed_from = "old_name"`: migrations rename the column instead of
    /// dropping and adding it.
    pub renamed_from: Option<&'static str>,
    /// Optimistic-locking column (`#[rooq(version)]`).
    pub version: bool,
    /// `backfill = "SQL"`: the value for existing rows when the column is added NOT NULL.
    pub backfill: Option<&'static str>,
    /// Name of the `NOT NULL` constraint, from `not_null(name = "…")`.
    pub not_null_name: Option<&'static str>,
    /// `not_null(not_valid)`: the NOT NULL constraint may stay unvalidated.
    pub not_null_not_valid: bool,
    /// `not_null(no_inherit)`: `NOT NULL NO INHERIT` (PG18+).
    pub not_null_no_inherit: bool,
    /// `STORAGE …`, upper case.
    pub storage: Option<&'static str>,
    /// `COMPRESSION …`.
    pub compression: Option<&'static str>,
    /// `SET STATISTICS n`.
    pub statistics: Option<i32>,
    /// Attribute options: `n_distinct`, `n_distinct_inherited`.
    pub options: &'static [(&'static str, &'static str)],
    /// `pii`: personal data, redacted in logs and marked in the catalog.
    pub pii: bool,
    /// `skewed`: queries filtering on it use custom plans.
    pub skewed: bool,
    /// `timestamp`: the optimistic-locking column is a timestamp set to
    /// `clock_timestamp()` on every write instead of a counter.
    pub version_timestamp: bool,
    /// `security_label(provider, label)`.
    pub security_labels: &'static [(&'static str, &'static str)],
    /// `using = "SQL"`: conversion for type changes.
    pub using: Option<&'static str>,
    /// `numbered(within = …)`: a per-parent sequence number.
    pub numbered: Option<NumberedMeta>,
    /// `key_allocation = "…"`: how new keys are obtained before an insert.
    pub key_allocation: Option<KeyAllocation>,
    /// `encrypted`: stored as `bytea` ciphertext.
    pub encrypted: bool,
    /// `searchable`: the column of the blind index kept next to an encrypted column.
    pub blind_index: Option<&'static str>,
    /// `pii(erase = "null" | "redact" | "hash")`: how `erase_subject` clears it.
    pub erase: Option<&'static str>,
    /// `erase = "delete" | "anonymize" | "keep"` on a foreign-key field: what
    /// `erase_subject` does with rows pointing at an erased subject.
    pub erase_relation: Option<&'static str>,
    /// `encrypted(key = "…")`: the key name.
    pub encryption_key: Option<&'static str>,
    /// `encrypted(key = per_subject(Entity::…))`: the subject entity.
    pub per_subject: Option<fn() -> &'static EntityMeta>,
    /// Embedded column: `(embedded field, attribute of the embeddable)`.
    pub embedded: Option<(&'static str, &'static str)>,
    /// Typed JSON (`jsonb(…)` / `json(…)`): shape check, update mode.
    pub json: Option<JsonColumnMeta>,
    /// Foreign-table column options (`fdw_options(column_name = "…")`).
    pub fdw_options: &'static [(&'static str, &'static str)],
}

/// A per-parent sequence number: `numbered(within = …, counter = "table.column")`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "invoice_lines")]
/// pub struct InvoiceLine {
///     #[rooq(primary_key)]
///     pub invoice_id: i64,
///     #[rooq(primary_key, numbered(within = invoice_id))]
///     pub line_no: i32,
///     pub text: String,
/// }
/// # rooq::schema! { pub struct Billing; pg_version = 18; entities = [InvoiceLine]; }
///
/// # fn main() {
/// let n = InvoiceLine::META.column("line_no").unwrap().numbered.unwrap();
/// assert_eq!(n.within, &["invoice_id"]);
/// assert!(n.counter.is_none());
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct NumberedMeta {
    /// The parent columns the number restarts within.
    pub within: &'static [&'static str],
    /// `(schema, table, column)` of a counter on the parent.
    pub counter: Option<(&'static str, &'static str, &'static str)>,
}

/// How new keys are obtained before an insert: `key_allocation = "…"`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::KeyAllocation;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "tickets")]
/// pub struct Ticket {
///     #[rooq(primary_key, identity(by_default, increment = 50), key_allocation = "pooled")]
///     pub id: i64,
///     pub subject: String,
/// }
/// # rooq::schema! { pub struct Support; pg_version = 18; entities = [Ticket]; }
///
/// # fn main() {
/// let id = Ticket::META.column("id").unwrap();
/// assert_eq!(id.key_allocation, Some(KeyAllocation::Pooled));
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAllocation {
    /// One `nextval` per key, in one round trip.
    Batched,
    /// Blocks of `increment` keys per `nextval` (`identity(increment = 50)`).
    Pooled,
    /// UUIDv7 generated in the client.
    ClientGenerated,
}

/// A typed JSON column: `#[rooq(jsonb(…))]` / `#[rooq(json(…))]`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "events")]
/// pub struct Event {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(jsonb(object))]
///     pub payload: JsonValue,
/// }
/// # rooq::schema! { pub struct Events; pg_version = 18; entities = [Event]; }
///
/// # fn main() {
/// let j = Event::META.column("payload").unwrap().json.unwrap();
/// assert!(j.binary);
/// assert_eq!(j.require, Some("object"));
/// assert!(!j.update_paths);
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct JsonColumnMeta {
    /// `false` for `json` (text).
    pub binary: bool,
    /// `object` / `array` for dynamic documents.
    pub require: Option<&'static str>,
    /// `none`, `keys`, `types`: how strictly a `CHECK` constraint enforces
    /// the document's shape.
    pub shape_check: &'static str,
    /// How many levels of nested objects the shape check descends (`depth`,
    /// default 2).
    pub depth: u32,
    /// The struct's shape, when it derives `JsonFields`.
    pub shape: fn() -> Option<&'static crate::json::JsonShape>,
    /// `update = "paths"`.
    pub update_paths: bool,
    /// `json_schema`: `CHECK (jsonb_matches_schema(…))` (needs `pg_jsonschema`).
    pub json_schema: bool,
}

impl ColumnMeta {
    /// Base for generated metadata: a non-null `text` column without
    /// options.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::ColumnMeta;
    ///
    /// const NOTE: ColumnMeta = ColumnMeta { name: "note", field: "note", nullable: true, ..ColumnMeta::DEFAULT };
    /// assert_eq!((NOTE.sql_type)().to_string(), "text");
    /// ```
    pub const DEFAULT: ColumnMeta = ColumnMeta {
        name: "",
        field: "",
        sql_type: default_sql_type,
        custom_type: no_custom_type,
        nullable: false,
        default: None,
        identity: None,
        generated: None,
        collate: None,
        comment: None,
        renamed_from: None,
        version: false,
        backfill: None,
        not_null_name: None,
        not_null_not_valid: false,
        not_null_no_inherit: false,
        storage: None,
        compression: None,
        statistics: None,
        options: &[],
        pii: false,
        skewed: false,
        version_timestamp: false,
        security_labels: &[],
        using: None,
        numbered: None,
        key_allocation: None,
        encrypted: false,
        blind_index: None,
        erase: None,
        erase_relation: None,
        encryption_key: None,
        per_subject: None,
        embedded: None,
        json: None,
        fdw_options: &[],
    };
}

fn default_sql_type() -> SqlType {
    SqlType::new("text")
}

fn no_custom_type() -> Option<CustomTypeMeta> {
    None
}

impl ColumnMeta {
    /// A column the application may write (not identity-always, not generated).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert!(!Book::META.column("id").unwrap().writable()); // identity always
    /// assert!(Book::META.column("title").unwrap().writable());
    /// ```
    pub fn writable(&self) -> bool {
        self.generated.is_none()
            && !matches!(self.identity, Some(IdentityMeta { always: true, .. }))
    }

    /// The effective default: explicit `default`, or `0` (`now()` for a
    /// timestamp) for version columns.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(Book::META.column("version").unwrap().effective_default(), Some("0"));
    /// assert_eq!(Book::META.column("created_at").unwrap().effective_default(), Some("now()"));
    /// ```
    pub fn effective_default(&self) -> Option<&'static str> {
        self.default.or(match (self.version, self.version_timestamp) {
            (true, true) => Some("now()"),
            (true, false) => Some("0"),
            _ => None,
        })
    }

    /// `SET` expression that bumps an optimistic-locking column:
    /// `version = version + 1`, or `= clock_timestamp()` for a timestamp.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let version = Book::META.version_column().unwrap();
    /// assert_eq!(version.version_bump(), "version = version + 1");
    /// ```
    pub fn version_bump(&self) -> String {
        let v = crate::ident::quote_ident(self.name);
        if self.version_timestamp {
            format!("{v} = clock_timestamp()")
        } else {
            format!("{v} = {v} + 1")
        }
    }
}

/// `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [ ( sequence_options ) ]`:
/// `identity = "…"` or `identity(…)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let id = Book::META.column("id").unwrap().identity.unwrap();
/// assert!(id.always);
/// assert_eq!(id.start, None);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IdentityMeta {
    /// `ALWAYS` (the database always assigns the value) rather than
    /// `BY DEFAULT` (an explicit value is accepted).
    pub always: bool,
    /// `START WITH n`.
    pub start: Option<i64>,
    /// `INCREMENT BY n`.
    pub increment: Option<i64>,
    /// `MINVALUE n`.
    pub min_value: Option<i64>,
    /// `MAXVALUE n`.
    pub max_value: Option<i64>,
    /// `CACHE n`.
    pub cache: Option<i64>,
    /// `CYCLE`: wrap around at the limit.
    pub cycle: bool,
    /// `SEQUENCE NAME …`.
    pub sequence_name: Option<&'static str>,
}

/// `GENERATED ALWAYS AS ( expr ) { STORED | VIRTUAL }`: `generated = "…"`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "people")]
/// pub struct Person {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub first_name: String,
///     pub last_name: String,
///     #[rooq(generated = "first_name || ' ' || last_name", stored)]
///     pub full_name: String,
/// }
/// # rooq::schema! { pub struct People; pg_version = 18; entities = [Person]; }
///
/// # fn main() {
/// let g = Person::META.column("full_name").unwrap().generated.unwrap();
/// assert_eq!(g.expr, "first_name || ' ' || last_name");
/// assert!(g.stored);
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeneratedMeta {
    /// The generation expression.
    pub expr: &'static str,
    /// `STORED` (computed on write) rather than `VIRTUAL` (computed on read,
    /// PG18+).
    pub stored: bool,
}

/// A table constraint. `name: None` means PostgreSQL's default name, which
/// the schema model renders explicitly.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::ConstraintKind;
/// use rooq_doc_schema::*;
///
/// let check = Book::META
///     .constraints
///     .iter()
///     .find(|c| c.name == Some("books_price_non_negative"))
///     .unwrap();
/// assert!(matches!(check.kind, ConstraintKind::Check { sql: "price >= 0", .. }));
/// assert!(!check.deferrable && !check.not_valid);
/// ```
#[derive(Debug)]
pub struct ConstraintMeta {
    /// The constraint name (`name = "…"`); `None` for PostgreSQL's default.
    pub name: Option<&'static str>,
    /// The constraint's kind and columns.
    pub kind: ConstraintKind,
    /// `DEFERRABLE`.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`: checked at commit unless set otherwise.
    pub initially_deferred: bool,
    /// Tolerated unvalidated state; added to existing tables `NOT VALID`.
    pub not_valid: bool,
    /// `NOT ENFORCED` (PG18+, CHECK and FK).
    pub not_enforced: bool,
    /// `NO INHERIT` (CHECK).
    pub no_inherit: bool,
    /// Index parameters of a PRIMARY KEY / UNIQUE: `WITH (…)`.
    pub with_: Option<&'static str>,
    /// `USING INDEX TABLESPACE …`.
    pub tablespace: Option<&'static str>,
}

/// The kind of a [`ConstraintMeta`], with its columns.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::ConstraintKind;
/// use rooq_doc_schema::*;
///
/// let fk = Book::META.constraints.iter().find_map(|c| match &c.kind {
///     ConstraintKind::ForeignKey { columns, target, on_delete, .. } => Some((*columns, target().table, *on_delete)),
///     _ => None,
/// });
/// assert_eq!(fk, Some((&["author_id"][..], "authors", Some("set null"))));
/// ```
#[derive(Debug)]
pub enum ConstraintKind {
    /// `PRIMARY KEY (columns) [INCLUDE (…)]`.
    PrimaryKey {
        /// The key columns, in key order.
        columns: &'static [&'static str],
        /// `INCLUDE (…)`: non-key columns stored in the index.
        include: &'static [&'static str],
        /// The last column is `WITHOUT OVERLAPS` (temporal key, PG18+).
        without_overlaps: bool,
    },
    /// `UNIQUE [NULLS NOT DISTINCT] (columns) [INCLUDE (…)]`.
    Unique {
        /// The unique columns.
        columns: &'static [&'static str],
        /// `NULLS NOT DISTINCT`: two `NULL`s conflict.
        nulls_not_distinct: bool,
        /// `INCLUDE (…)`: non-key columns stored in the index.
        include: &'static [&'static str],
        /// The last column is `WITHOUT OVERLAPS` (temporal key, PG18+).
        without_overlaps: bool,
    },
    /// `CHECK (sql)`.
    Check {
        /// The check expression.
        sql: &'static str,
        /// The column a field-level check belongs to (drives the default name).
        column: Option<&'static str>,
    },
    /// `FOREIGN KEY (columns) REFERENCES target (ref_columns) …`.
    ForeignKey {
        /// The referencing columns.
        columns: &'static [&'static str],
        /// The referenced entity.
        target: fn() -> &'static EntityMeta,
        /// Empty means "the target's primary key".
        ref_columns: &'static [&'static str],
        /// `ON DELETE …`: `no action`, `restrict`, `cascade`, `set null` or
        /// `set default`.
        on_delete: Option<&'static str>,
        /// `ON UPDATE …`, same actions.
        on_update: Option<&'static str>,
        /// `MATCH FULL` rather than `MATCH SIMPLE`.
        match_full: bool,
        /// `ON DELETE SET NULL (cols)` / `SET DEFAULT (cols)` (PG15+).
        on_delete_columns: &'static [&'static str],
        /// The last column pair is `PERIOD` (temporal FK, PG18+).
        period: bool,
    },
    /// `EXCLUDE USING method (element WITH op, …) [INCLUDE (…)] [WHERE (…)]`.
    Exclusion {
        /// The index method (`gist` by default).
        using: &'static str,
        /// `"column WITH operator"` elements.
        elements: &'static [&'static str],
        /// `INCLUDE (…)`: non-key columns stored in the index.
        include: &'static [&'static str],
        /// `WHERE (…)`: a partial exclusion constraint.
        where_: Option<&'static str>,
    },
}

/// `CREATE [UNIQUE] INDEX …`: `index(…)` on the entity or a field.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// // #[rooq(index(columns(author_id)))] on Book
/// let idx = Book::META.indexes.iter().find(|i| i.columns == ["author_id"]).unwrap();
/// assert!(!idx.unique && idx.method.is_none() && idx.where_.is_none());
/// ```
#[derive(Debug)]
pub struct IndexMeta {
    /// The index name (`name = "…"`); `None` for a generated name.
    pub name: Option<&'static str>,
    /// The key columns; empty for an expression index.
    pub columns: &'static [&'static str],
    /// `expr = "SQL"`: the indexed expression.
    pub expr: Option<&'static str>,
    /// `method = "…"`: `btree` (default), `hash`, `gin`, `gist`, `spgist`
    /// or `brin`.
    pub method: Option<&'static str>,
    /// `CREATE UNIQUE INDEX`.
    pub unique: bool,
    /// `where_ = "SQL"`: a partial index.
    pub where_: Option<&'static str>,
    /// `INCLUDE (…)`: non-key columns stored in the index.
    pub include: &'static [&'static str],
    /// `NULLS NOT DISTINCT` (unique indexes).
    pub nulls_not_distinct: bool,
    /// Operator class applied to every key column (`jsonb_path_ops`, `gin_trgm_ops` …).
    pub opclass: Option<&'static str>,
    /// Index storage parameters: `fillfactor = 90, deduplicate_items = off`.
    pub with_: Option<&'static str>,
    /// `TABLESPACE …`.
    pub tablespace: Option<&'static str>,
    /// `json_path(field, key, …)`: the expression is the typed path.
    pub json_path: Option<JsonPathIndexMeta>,
}

/// A B-tree index on a typed JSON path, rendered like the DSL renders the
/// path: `index(json_path(field, key, …))`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(JsonFields, serde::Serialize, serde::Deserialize, Debug, Clone)]
/// pub struct Specs {
///     pub weight_g: i32,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "products", index(json_path(specs, weight_g)))]
/// pub struct Product {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(jsonb)]
///     pub specs: Specs,
/// }
/// # rooq::schema! { pub struct Catalog; pg_version = 18; entities = [Product]; }
///
/// # fn main() {
/// let jp = Product::META.indexes[0].json_path.unwrap();
/// assert_eq!((jp.column, jp.fields), ("specs", &["weight_g"][..]));
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct JsonPathIndexMeta {
    /// The JSON column.
    pub column: &'static str,
    /// Rust field names inside the document.
    pub fields: &'static [&'static str],
    /// The document's shape, used to render the path with the JSON keys and
    /// cast `serde` writes.
    pub shape: fn() -> Option<&'static crate::json::JsonShape>,
}
