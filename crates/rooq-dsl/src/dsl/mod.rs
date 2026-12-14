//! The typed expression language: columns, fields, conditions, functions,
//! select lists and rendering.
//!
//! Every expression has a Rust type parameter matching its PostgreSQL type,
//! so comparisons are checked at compile time: `BOOK.price.gt(…)` takes a
//! `Decimal`, `BOOK.title.like(…)` exists only on text columns. Values are
//! never spliced into the SQL text; they become `$n` bind parameters.
//!
//! - [`Column`] and [`Field`] are typed expressions; [`Condition`] is a
//!   boolean one, combined with `&`, `|` and `!`.
//! - Operators come from extension traits in the prelude: [`ExprOps`]
//!   (comparisons, `IN`, ordering), [`TextOps`], [`ArrayOps`], [`RangeOps`],
//!   [`JsonOps`] and [`FunctionOps`].
//! - Functions: [`count`], [`count_of`], [`lower`], [`upper`],
//!   [`coalesce`], [`case_when`], [`count_filter`], [`jsonb_agg`],
//!   [`jsonb_object`], [`sql_fn`], plus [`raw_field`] and [`lit`] for SQL
//!   the DSL doesn't cover.
//! - [`SelectList`] and [`SelectItem`] describe what a query returns;
//!   [`Multiset`] nests a subquery's rows in each row.
//!
//! Through the `rooq` facade this module is `rooq::dsl`, which also holds the
//! statement builders (`select`, `multiset`, …).
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq::dsl::{coalesce, select};
//! # use rooq_doc_schema::*;
//!
//! let (sql, _binds) = select((BOOK.title, coalesce(BOOK.author().name, "anonymous")))
//!     .from(BOOK)
//!     .where_(BOOK.status.eq(BookStatus::Published))
//!     .render();
//! assert_eq!(
//!     sql,
//!     "SELECT books.title, COALESCE(books_author.name, $1) FROM public.books \
//!      LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id \
//!      WHERE books.status = $2"
//! );
//! ```

mod expr;
mod functions;
mod list;
mod multiset;
mod source;
mod values;

pub use expr::*;
pub use functions::*;
pub use list::*;
pub use multiset::*;
pub use source::*;

pub use crate::types::{NotNull, Nullability, Nullable};
