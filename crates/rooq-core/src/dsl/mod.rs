//! The expression language of `rooq-dsl`, plus the [`Table`] trait and
//! relationship paths ([`ManyPath`], [`JoinPath`]), which need entities.
//!
//! The facade re-exports this module as `rooq::dsl`, with the query
//! builders of `rooq-exec` added.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq_doc_schema::*;
//!
//! // Authors with at least one published book: a semi-join, no duplicates.
//! let (sql, _binds) = rooq::dsl::select(AUTHOR.name)
//!     .from(AUTHOR)
//!     .where_(AUTHOR.books().exists(|b| b.status.eq(BookStatus::Published)))
//!     .render();
//! assert_eq!(
//!     sql,
//!     "SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.status = $1)"
//! );
//! ```

pub use rooq_dsl::dsl::*;

mod table;

pub use table::*;
