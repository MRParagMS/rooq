//! Rooq's expression language: typed columns and fields, conditions,
//! functions, select lists, JSON and array operators, and their SQL rendering
//! with bind parameters. No entities, no connection.
//!
//! - [`dsl`]: [`Column`](dsl::Column), [`Field`](dsl::Field),
//!   [`Condition`](dsl::Condition), the operator traits
//!   ([`ExprOps`](dsl::ExprOps), [`TextOps`](dsl::TextOps),
//!   [`ArrayOps`](dsl::ArrayOps), [`RangeOps`](dsl::RangeOps),
//!   [`JsonOps`](dsl::JsonOps), [`FunctionOps`](dsl::FunctionOps)), SQL
//!   functions ([`coalesce`](dsl::coalesce), [`case_when`](dsl::case_when),
//!   [`jsonb_agg`](dsl::jsonb_agg), …), select lists and
//!   [`Multiset`](dsl::Multiset);
//! - [`json`]: typed JSON documents (`#[derive(JsonFields)]` shapes and
//!   paths), shape checks, path-level updates and lenient decoding;
//! - [`array`](mod@array): owned array parameters and raw column values.
//!
//! It also re-exports `rooq-types`.
//!
//! Most users depend on the `rooq` facade crate instead: the items here are
//! reached as `rooq::dsl::…`, `rooq::json::…` and through
//! `use rooq::prelude::*;`. Statements (`select`, `update`, `delete`) and
//! the generated table constants such as `BOOK` come from the crates above
//! this one.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//!
//! let cheap_rust_books = BOOK.price.lt(Decimal::new(20_00, 2)) & BOOK.tags.contains(["rust"]);
//! let (sql, binds) = rooq::dsl::select(BOOK.title)
//!     .from(BOOK)
//!     .where_(cheap_rust_books)
//!     .order_by(BOOK.title.asc())
//!     .render();
//! assert_eq!(
//!     sql,
//!     "SELECT books.title FROM public.books \
//!      WHERE (books.price < $1 AND books.tags @> $2) ORDER BY books.title"
//! );
//! assert_eq!(binds.len(), 2);
//! ```

pub use rooq_types::*;

pub mod array;
pub mod dsl;
pub mod json;
