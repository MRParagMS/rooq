//! Relationships: the model of `rooq-core` (`Rel`, `Ref`, `RelationMeta`) and
//! loading ([`RelationRef`], [`Load`], [`LoadSpec`], [`RecursiveSpec`],
//! [`ElementRef`]).
//!
//! `#[derive(Entity)]` generates a relation constant per `Rel` field
//! (`Book::genres`, `Author::books`). Pass it to
//! [`SelectFrom::load`](crate::SelectFrom::load) or
//! [`DslContext::load`](crate::DslContext::load) to fill the field, with one
//! query per relation for all parents:
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let authors = ctx
//!     .select_from(AUTHOR)
//!     .load(Author::books.then(Book::genres))
//!     .fetch_into()
//!     .await?;
//! # Ok(())
//! # }
//! ```

pub use rooq_core::rel::*;

mod load;

pub use load::*;
