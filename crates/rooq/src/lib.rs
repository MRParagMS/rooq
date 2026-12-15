//! Entity-first PostgreSQL for Rust.
//!
//! Rooq turns plain Rust structs into a database layer. You declare each table
//! as a struct with `#[derive(Entity)]` and list the entities in a
//! [`schema!`](macro@schema) block. The macros generate a typed query DSL
//! (`BOOK.title`, `BOOK.author().name`), insert and patch shapes (`NewBook`,
//! `BookPatch`), updatable records with change tracking (`BookRecord`) and a
//! path for every relationship. From the same entities Rooq derives the
//! PostgreSQL schema: the [`cli`] writes reviewed SQL migrations, and
//! [`VerifySchema`] checks a live database against the entities at startup.
//! There is no separate code-generation step, no lazy loading and no identity
//! map: every statement is one you wrote.
//!
//! # Quick start
//!
//! ```no_run
//! use rooq::prelude::*;
//!
//! #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
//! #[rooq(name = "book_status", rename_all = "snake_case")]
//! pub enum BookStatus { Draft, Published, OutOfPrint }
//!
//! #[derive(Entity, Debug, Clone, PartialEq)]
//! #[rooq(table = "authors")]
//! pub struct Author {
//!     #[rooq(primary_key, identity = "always")]
//!     pub id: i64,
//!     pub name: String,
//! }
//!
//! #[derive(Entity, Debug, Clone, PartialEq)]
//! #[rooq(table = "books")]
//! pub struct Book {
//!     #[rooq(primary_key, identity = "always")]
//!     pub id: i64,
//!     pub title: String,
//!     #[rooq(references = Author, on_delete = "set null")]
//!     pub author_id: Option<i64>,
//!     #[rooq(numeric(10, 2), default = "0")]
//!     pub price: Decimal,
//!     #[rooq(default = "'draft'")]
//!     pub status: BookStatus,
//!     #[rooq(version)]
//!     pub version: i32,
//!     #[rooq(many_to_one(join_column = author_id))]
//!     pub author: Rel<Option<Author>>,
//! }
//!
//! // Every entity and type of the application, and the PostgreSQL version
//! // to generate SQL for.
//! rooq::schema! {
//!     pub struct AppSchema;
//!     pg_version = 18;
//!     types      = [BookStatus];
//!     entities   = [Author, Book];
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let ctx = DslContext::connect(&std::env::var("DATABASE_URL")?)?;
//!
//!     // Fail fast if the database doesn't match the entities.
//!     ctx.verify_schema_or_fail::<AppSchema>(VerifyMode::Compatible).await?;
//!
//!     // A typed query. `BOOK.author()` is an implicit LEFT JOIN (the foreign key
//!     // is nullable), so the author's name comes back as `Option<String>`.
//!     let cheap: Vec<(String, Option<String>)> = ctx
//!         .select((BOOK.title, BOOK.author().name))
//!         .from(BOOK)
//!         .where_(BOOK.price.lt(Decimal::new(10_00, 2)))
//!         .order_by(BOOK.title.asc())
//!         .fetch()
//!         .await?;
//!     println!("{cheap:?}");
//!
//!     // A record: `store()` writes only the changed columns, and checks
//!     // `version` (optimistic locking).
//!     let mut book = ctx.fetch_by_pk(BOOK, 1).await?;
//!     book.set_status(BookStatus::Published);
//!     book.store().await?;
//!     Ok(())
//! }
//! ```
//!
//! The query renders as:
//!
//! ```sql
//! SELECT books.title, books_author.name FROM public.books
//!   LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id
//!   WHERE books.price < $1 ORDER BY books.title
//! ```
//!
//! Start with the [`prelude`]: `use rooq::prelude::*;` brings in the derive
//! macros, [`DslContext`], the expression traits and the common value types
//! (`Decimal`, `Uuid`, the `chrono` date and time types).
//!
//! # Migrations
//!
//! With the default `cli` feature, a two-line binary in your crate is the
//! migration and maintenance tool:
//!
//! ```no_run
//! # mod my_app { pub use rooq_doc_schema::AppSchema; }
//! // src/bin/rooq.rs
//! fn main() {
//!     rooq::cli::run::<my_app::AppSchema>();
//! }
//! ```
//!
//! ```text
//! cargo run --bin rooq -- migrate diff --name init   # writes migrations/<version>_init.up.sql / .down.sql
//! cargo run --bin rooq -- migrate apply              # applies pending files to DATABASE_URL
//! cargo run --bin rooq -- migrate check              # CI gate: entities and migrations agree
//! ```
//!
//! `migrate diff` builds the schema the migration files produce and the schema
//! the entities describe in throwaway shadow databases, diffs them and writes
//! plain `.sql` files with safe recipes (`NOT VALID` then `VALIDATE`,
//! `CREATE INDEX CONCURRENTLY`); destructive steps are commented out for
//! review. The full command list is in [`cli`].
//!
//! # Feature flags
//!
//! | Feature | Default | What it adds |
//! |---|---|---|
//! | `cli` | yes | [`cli`], [`config`], [`dev`] and [`migrate`]: the migration and maintenance CLI you run from your own binary, `rooq.toml` parsing, and [`dev::fresh_db`] for tests |
//! | `dev-sync` | no | `dev::SyncSchema`: `ctx.sync_schema::<AppSchema>(SyncPolicy::AdditiveOnly)`, additive schema sync for tests and prototypes (implies `cli`) |
//!
//! A crate that only defines entities can turn the CLI off with
//! `rooq = { version = "0.0.1-dev.6", default-features = false }`.
//!
//! # Crates
//!
//! Applications depend on `rooq` only; it re-exports everything below. The
//! runtime crates are layered, each depending only on the ones before it:
//! `rooq-types` → `rooq-dsl` → `rooq-core` → `rooq-exec`.
//!
//! | Crate | Contents |
//! |---|---|
//! | [`rooq-types`](https://docs.rs/rooq-types) | `PgType`/`SqlType` mapping, PostgreSQL value types, converters, identifiers, the `Error` type |
//! | [`rooq-dsl`](https://docs.rs/rooq-dsl) | The expression language: fields, columns, conditions, operators, functions, select lists, `Multiset`, SQL rendering |
//! | [`rooq-core`](https://docs.rs/rooq-core) | The entity model: `Entity` and `Table` traits, metadata, relationships (`Rel`, `Ref`), table paths |
//! | [`rooq-exec`](https://docs.rs/rooq-exec) | Execution: `DslContext`, statements, records, relation loading, upserts, replicas, observers, operational features |
//! | [`rooq-entity`](https://docs.rs/rooq-entity) | The derive macros (`Entity`, `PgEnum`, `PgComposite`, `PgDomain`, `PgRange`, `Embeddable`, `View`, …) and `schema!` |
//! | [`rooq-schema`](https://docs.rs/rooq-schema) | The schema model, DDL renderer, catalog introspection, diff engine and entity-source generator ([`rooq::schema`](mod@schema)) |
//! | [`rooq-migrate`](https://docs.rs/rooq-migrate) | Migration files, shadow databases, the diff pipeline, the runner and safety lints ([`rooq::migrate`](mod@migrate)) |
//! | [`rooq-codegen`](https://docs.rs/rooq-codegen) | The standalone database-first generator: `cargo install rooq-codegen --version 0.0.1-dev.6` |
//!
//! # Guides
//!
//! - [Getting started](https://github.com/MRParagMS/rooq/blob/main/docs/getting-started.md): installation, a first schema, the first migration, connecting, the first queries.
//! - [Entities](https://github.com/MRParagMS/rooq/blob/main/docs/entities.md): `#[derive(Entity)]` and `schema!`, every attribute.
//! - [Types](https://github.com/MRParagMS/rooq/blob/main/docs/types.md): Rust ⇄ PostgreSQL type mapping, enums, composites, domains, ranges, JSON, converters.
//! - [Relationships](https://github.com/MRParagMS/rooq/blob/main/docs/relationships.md): relationship kinds, `Rel<T>` and loading, `Ref<T>`, paths and implicit joins.
//! - [Queries](https://github.com/MRParagMS/rooq/blob/main/docs/queries.md): `select`, conditions, functions, joins, subqueries, `multiset`, JSON output.
//! - [Writing data](https://github.com/MRParagMS/rooq/blob/main/docs/writing-data.md): inserts, records, updates, deletes, upserts, transactions, errors.
//! - [Migrations](https://github.com/MRParagMS/rooq/blob/main/docs/migrations.md): the CLI, `migrate diff`, lints, CI checks, runtime schema verification.
//! - [Database-first](https://github.com/MRParagMS/rooq/blob/main/docs/database-first.md): `rooq-codegen`, `rooq.toml`, scaffold and managed modes.
//! - [Runtime](https://github.com/MRParagMS/rooq/blob/main/docs/runtime.md): `DslContext`, pools, transactions, replicas, observers, multi-tenancy.
//! - [Operations](https://github.com/MRParagMS/rooq/blob/main/docs/operations.md): soft delete, history, outbox, job queues, retention, partitions, health checks.
//! - [Security](https://github.com/MRParagMS/rooq/blob/main/docs/security.md): PII, column encryption, erasure, row-level security, roles and grants.
//! - [Architecture](https://github.com/MRParagMS/rooq/blob/main/docs/architecture.md): how the crates fit together, what the macros generate, how migrations are computed.
//! - [Development](https://github.com/MRParagMS/rooq/blob/main/docs/development.md): building, the test database, running and blessing tests.

pub use rooq_exec::dsl;
pub use rooq_exec::json;
pub use rooq_exec::json::{JsonFieldsOps, JsonLenient};
pub use rooq_exec::builder;
pub use rooq_exec::ops;
pub use rooq_exec::__private::ToSql;
pub use rooq_exec::{
    AdvisoryLock, ClassSettings, Count, CountResult, DomainEvent, Durability, EntityLock, Finding,
    AuditEntry, HistoryEntry, Job, OutboxMessage, PartitionReport, PlanMode, QueryClass, ReadFrom, Severity,
};
pub use rooq_exec::{
    ArrayElement, ArrayOps, Column, ColumnMeta, Condition, ConstraintKind, ConstraintMeta,
    CustomTypeKind, CustomTypeMeta, Defaultable, DslContext, Entity, EntityMeta, Error, Expr,
    EmitChangesMeta, ExprOps, Field, FkCompatible, GeneratedMeta, GrantMeta, HistoryMeta, IdentityMeta,
    IdentityType, IndexMeta, IntoExpr, JsonColumnMeta, JsonPathIndexMeta, KeyAllocation, KeyValue,
    ForeignTableMeta, ManagedPartitionsMeta, ManyPath, NewRow, NotNull, NumberedMeta,
    Nullability, Nullable, OrderItem, PartitionMeta, PatchRow, PgType, PolicyMeta, QueueMeta,
    RecordState, Refinement, Registered, Result, RetentionMeta, Select, SelectFrom, SqlType,
    StatisticsMeta, Table, TableSource, TextOps, ViewMeta, select, FunctionOps, SubqueryOps,
    Multiset,
};
pub use rooq_exec::{
    ElemTarget, ElementHandle, ElementRef, Insert, JoinPath, LinkHandle, Load, LoadSpec, MapHandle,
    LoadStrategy, MapKeyFn, PendingLinks, RecordOf, RecursiveSpec, Ref, Rel, RelKind, RelTarget, RelationMeta, RelationRef,
    Save, SaveElements, SaveRelation,
};
pub use rooq_exec::{
    JsonCmp, JsonFilter, JsonOps, JsonText, PgArray, PgBits, PgInterval, PgMoney, PgPoint, PgRange,
    RangeOps, RangeSubtype, RangeType,
};
pub use rooq_exec::{SoftDelete, Timestamps, Versioned};
pub use rooq_exec::{BoxError, Converter, Embeddable, OptionConverter};
pub use rooq_exec::crypto;
pub use rooq_exec::exec;
pub use rooq_exec::replica;
pub use rooq_exec::runtime;
pub use rooq_exec::observe;
pub use rooq_exec::logging;
pub use rooq_exec::{ConnectOptions, LogConfig, SqlLogging};
pub use rooq_exec::privacy;
pub use rooq_exec::deadpool_postgres;
pub use rooq_exec::upsert;
pub use rooq_exec::{ConflictTarget, Upsert};
pub use rooq_exec::{LockInfo, LogicalMessage, LogicalRelayReport, Notification, PgListener, PoolerMode, RelayReport, RetryPolicy, SessionLock, TenantPools};
pub use rooq_exec::{Metrics, QueryEvent, QueryObserver, QueryRecorder, QueryShape};
pub use rooq_exec::{impl_key_value, impl_value_expr};
pub use rooq_entity::{
    AdvisoryLock, DomainEvent, Embeddable, Entity, EntityKey, JsonFields, PgComposite, PgDomain,
    PgEnum, PgRange, View, schema,
};
pub use rooq_schema::SchemaDef;

/// A typed `jsonb`/`json` document: a field of type `Json<T>` stores `T` through serde.
///
/// Re-exported from `postgres-types`. Use [`JsonValue`] for documents without a
/// fixed shape, and `#[derive(JsonFields)]` on `T` for typed paths into it.
pub use postgres_types::Json;
/// A dynamic JSON document (`serde_json::Value`), mapped to `jsonb`.
pub use serde_json::Value as JsonValue;
/// A dynamic JSON object (`serde_json::Map<String, Value>`), mapped to `jsonb`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let mut attrs = JsonMap::new();
/// attrs.insert("pages".into(), JsonValue::from(412));
/// assert_eq!(JsonValue::Object(attrs).to_string(), r#"{"pages":412}"#);
/// ```
pub type JsonMap = serde_json::Map<String, serde_json::Value>;

/// The schema model, DDL renderer, introspector and diff engine (the `rooq-schema` crate).
///
/// Most applications use this module indirectly, through the [`cli`] and
/// [`VerifySchema`]. Use it directly to render DDL, inspect the model the
/// entities produce, or build tooling on the diff engine.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let model = AppSchema::model();
/// let ddl = rooq::schema::ddl::render_schema(&model, false);
/// assert!(ddl.contains("CREATE TABLE public.books"));
/// ```
pub mod schema {
    pub use rooq_schema::*;
}

/// Migration files, shadow databases, lints and the runner (the `rooq-migrate` crate).
///
/// The [`cli`] drives all of it; use this module to build your own migration
/// tooling, or to apply migrations from application code.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let migrations = rooq::migrate::load_dir("migrations".as_ref())?;
/// let applied = rooq::migrate::runner::apply(client, &migrations, None).await?;
/// println!("applied {} migration(s)", applied.len());
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "cli")]
pub mod migrate {
    pub use rooq_migrate::*;
}

#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "cli")]
pub mod config;

#[cfg(feature = "cli")]
pub mod dev;

mod verify;
pub use verify::VerifySchema;

pub mod prelude {
    //! The items most modules need: `use rooq::prelude::*;`.
    //!
    //! The prelude brings in:
    //!
    //! - the derive macros: [`Entity`](macro@crate::Entity), [`PgEnum`](macro@crate::PgEnum),
    //!   [`PgComposite`](macro@crate::PgComposite), [`PgDomain`](macro@crate::PgDomain),
    //!   [`PgRange`](macro@crate::PgRange), [`Embeddable`](macro@crate::Embeddable),
    //!   [`EntityKey`](macro@crate::EntityKey), [`JsonFields`](macro@crate::JsonFields),
    //!   [`View`](macro@crate::View), [`AdvisoryLock`](macro@crate::AdvisoryLock) and
    //!   [`DomainEvent`](macro@crate::DomainEvent), together with the traits of the same names;
    //! - the context and model: [`DslContext`], [`Table`], [`Rel`], [`Ref`], [`Defaultable`],
    //!   [`SchemaDef`], and schema verification ([`VerifySchema`], [`VerifyMode`],
    //!   [`VerifyReport`]);
    //! - the expression traits that provide the operator methods on columns:
    //!   [`ExprOps`], [`TextOps`], [`ArrayOps`], [`JsonOps`], [`RangeOps`], [`FunctionOps`],
    //!   [`SubqueryOps`], [`JsonFieldsOps`], plus [`Condition`], [`Multiset`] and the helper
    //!   functions [`count`], [`count_of`], [`lit`], [`lower`], [`upper`] and [`raw_field`];
    //! - PostgreSQL value types: [`Json`], [`JsonValue`], [`JsonMap`], [`JsonText`],
    //!   [`JsonLenient`], [`JsonFilter`], [`PgArray`], [`PgBits`], [`PgInterval`], [`PgMoney`],
    //!   [`PgPoint`], the [`PgType`] mapping trait, [`Converter`] and [`BoxError`];
    //! - nullability markers [`NotNull`] and [`Nullable`];
    //! - entity features: [`SoftDelete`], [`Timestamps`], [`Versioned`], and the query class
    //!   settings [`QueryClass`], [`ClassSettings`], [`Durability`], [`PlanMode`], [`Count`] and
    //!   [`CountResult`];
    //! - common value types from other crates: [`Decimal`] (`rust_decimal`), [`Uuid`] (`uuid`),
    //!   and [`DateTime`], [`Utc`], [`NaiveDate`], [`NaiveDateTime`], [`NaiveTime`] (`chrono`).
    //!
    //! Everything else is reachable from the crate root: `rooq::Select`, `rooq::upsert`, …
    //!
    //! # Examples
    //!
    //! ```
    //! use rooq::prelude::*;
    //! # use rooq_doc_schema::*;
    //!
    //! let (sql, binds) = rooq::dsl::select(BOOK.title)
    //!     .from(BOOK)
    //!     .where_(BOOK.price.gt(Decimal::new(10_00, 2)).and(BOOK.status.eq(BookStatus::Published)))
    //!     .render();
    //! assert_eq!(
    //!     sql,
    //!     "SELECT books.title FROM public.books WHERE (books.price > $1 AND books.status = $2)"
    //! );
    //! assert_eq!(binds.len(), 2);
    //! ```
    pub use crate::dsl::{count, count_of, lit, lower, raw_field, upper};
    pub use crate::schema::{VerifyMode, VerifyReport};
    pub use crate::{
        AdvisoryLock, ClassSettings, Count, CountResult, DomainEvent, Durability, PlanMode,
        QueryClass,
    };
    pub use crate::{
        ArrayOps, BoxError, Condition, Converter, Defaultable, DslContext, Embeddable, Entity, EntityKey,
        ExprOps, Json, JsonFields,
        JsonFieldsOps, JsonFilter, JsonLenient, JsonMap, JsonOps, JsonText, JsonValue, NotNull,
        Nullable, PgArray, PgBits, PgComposite, PgDomain, PgEnum, PgInterval,
        PgMoney, PgPoint, PgRange, PgType, RangeOps, Ref, Rel, SchemaDef, SoftDelete, Table,
        TextOps, Timestamps, Versioned, VerifySchema, View, FunctionOps, SubqueryOps, Multiset,
    };
    pub use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
    pub use rust_decimal::Decimal;
    pub use uuid::Uuid;
}

/// Used by generated code. Not part of the public API.
#[doc(hidden)]
pub mod __private {
    pub use rooq_exec::__private::*;
    pub use rooq_entity::{__embed_step as embed_step, __entity_resolved as entity_resolved};
}

/// The README's example, compiled as a doctest.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
pub struct ReadmeDoctests;
