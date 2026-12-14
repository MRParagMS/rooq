//! The statements that run: `SELECT` (plain and whole-entity), `UPDATE`,
//! `DELETE` and `multiset(…)` subqueries, on top of the expression language of
//! `rooq-dsl` and the table types of `rooq-core`, which this module
//! re-exports.
//!
//! Queries usually start from a [`DslContext`](crate::DslContext)
//! (`ctx.select(…)`, `ctx.select_from(…)`, `ctx.update(…)`,
//! `ctx.delete_from(…)`); the free function [`select`] builds subqueries.
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::dsl::{not_exists, select};
//!
//! let idle_authors = select(AUTHOR.name)
//!     .from(AUTHOR)
//!     .where_(not_exists(select(BOOK.id).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id))))
//!     .order_by(AUTHOR.name);
//! let (sql, _) = idle_authors.render();
//! assert!(sql.starts_with("SELECT authors.name FROM public.authors WHERE NOT EXISTS"));
//! ```

pub use rooq_core::dsl::*;

mod dml;
mod multiset;
mod select;

pub(crate) use select::sanitize_label;

pub use dml::{Delete, Update};
#[allow(deprecated)]
pub use multiset::{multiset, multiset_as};
pub use select::{
    EntityColumns, JoinBuilder, JoinKind, Select, SelectFrom, SubqueryOps, ViewQuery, exists,
    not_exists, select, view_row, view_sql,
};
