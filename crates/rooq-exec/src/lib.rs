//! Rooq execution: [`DslContext`] (pool, transactions, savepoints), the
//! statements that run ([`Select`], [`SelectFrom`], [`Update`](dsl::Update),
//! [`Delete`](dsl::Delete), [`multiset`](dsl::multiset)), updatable records,
//! relation loading and links, upserts, and the operational features (read
//! replicas, observers, tenancy, queues, history, retention, …).
//!
//! It re-exports `rooq-types`, `rooq-dsl` and `rooq-core`, so `rooq_exec::…`
//! reaches every runtime item. Most users depend on the `rooq` facade crate,
//! which adds the derive macros, the schema model and the CLI, and use
//! `rooq::prelude::*`.
//!
//! # Overview
//!
//! - [`DslContext`] wraps a connection pool; every statement goes through it.
//!   [`DslContext::transaction`] runs a closure in a transaction (savepoints
//!   when nested).
//! - [`DslContext::select`] runs typed queries over columns, expressions and
//!   relationship paths; [`DslContext::select_from`] fetches whole entities.
//! - Records ([`record`]) track changed columns and write only those, with
//!   optimistic locking on a `#[rooq(version)]` column.
//! - Relations ([`rel`], [`links`]) load in one query per relation and are
//!   written as differences.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example() -> rooq::Result<()> {
//! let ctx = DslContext::connect("postgres://app@localhost/bookstore")?;
//!
//! // A typed query through a to-one path (a LEFT JOIN: author_id is nullable).
//! let rows: Vec<(String, Option<String>)> = ctx
//!     .select((BOOK.title, BOOK.author().name))
//!     .from(BOOK)
//!     .where_(BOOK.price.lt(Decimal::new(1000, 2)))
//!     .fetch()
//!     .await?;
//!
//! // A record: only the changed column is written, the version is checked.
//! let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
//! book.set_status(BookStatus::Published);
//! book.store().await?;
//!
//! // Entities with a relation loaded, in two queries.
//! let authors = ctx.select_from(AUTHOR).load(Author::books).fetch_into().await?;
//! # Ok(())
//! # }
//! ```
//!
//! Queries render without a database, which makes them easy to test:
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! let (sql, binds) = rooq::dsl::select(BOOK.title)
//!     .from(BOOK)
//!     .where_(BOOK.price.gt(Decimal::new(1000, 2)))
//!     .render();
//! assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.price > $1");
//! assert_eq!(binds.len(), 1);
//! ```

pub use rooq_core::*;

mod changes;
mod connect;
pub mod dsl;
pub mod exec;
mod exec_rel;
pub mod json;
mod lifecycle;
pub mod links;
pub mod logging;
pub mod observe;
pub mod ops;
pub mod privacy;
pub mod record;
pub mod rel;
pub mod replica;
pub mod runtime;
pub mod upsert;

pub use dsl::{
    ArrayOps, Column, Condition, Expr, ExprOps, Field, FunctionOps, IntoExpr, JoinPath, JsonCmp,
    JsonFilter, JsonOps, ManyPath, Multiset, NotNull, Nullability, Nullable, OrderItem, RangeOps,
    Select, SelectFrom, SubqueryOps, Table, TableSource, TextOps, select,
};
pub use connect::ConnectOptions;
pub use exec::DslContext;
pub use exec_rel::{Insert, Save, SaveElements, SaveRelation};
pub use links::{ElementHandle, LinkHandle, MapHandle, PendingLinks};
pub use logging::{LogConfig, SqlLogging};
pub use observe::{Metrics, QueryEvent, QueryObserver, QueryRecorder, QueryShape};
pub use ops::{
    AdvisoryLock, AuditEntry, ClassSettings, Count, CountResult, DomainEvent, Durability,
    EntityLock, Finding, HistoryEntry, Job, OutboxMessage, PartitionReport, PlanMode, QueryClass,
    ReadFrom, Severity,
};
pub use record::{RecordOf, RecordState};
pub use rel::{
    ElemTarget, ElementRef, Load, LoadSpec, LoadStrategy, MapKeyFn, RecursiveSpec, Ref, Rel,
    RelKind, RelTarget, RelationMeta, RelationRef,
};
pub use runtime::{
    LockInfo, LogicalMessage, LogicalRelayReport, Notification, PgListener, PoolerMode,
    RelayReport, RetryPolicy, SessionLock, TenantPools,
};
pub use upsert::{ConflictTarget, Upsert};

/// The connection pool crate behind [`DslContext`], re-exported so that
/// [`DslContext::new`] and the other functions taking a `Pool` can be called
/// without adding a matching dependency.
pub use deadpool_postgres;

/// Re-exports used by generated code. Not part of the public API.
#[doc(hidden)]
pub mod __private {
    pub use rooq_core::__private::*;

    pub use crate::dsl::{view_row, view_sql};
    pub use crate::record::{erase_load, record_from};
}
