//! Rooq's type layer: how Rust values map to PostgreSQL columns.
//!
//! This crate holds the bottom layer of Rooq's runtime:
//!
//! - [`PgType`] and [`SqlType`]: the PostgreSQL type of every Rust type that
//!   can live in a column, its nullability and a few compile-time properties;
//! - the value types PostgreSQL has and the standard library doesn't:
//!   [`PgRange`], [`PgInterval`], [`PgBits`], [`PgMoney`], [`PgPoint`],
//!   [`PgArray`] and [`JsonText`];
//! - [`Converter`] for columns stored in a different type than the Rust field,
//!   and the [`Embeddable`] trait;
//! - identifier quoting and PostgreSQL's default object names ([`ident`]);
//! - the runtime [`Error`] type and its [`Result`] alias.
//!
//! It renders no SQL and opens no connection.
//!
//! Most users depend on the `rooq` facade crate instead, which re-exports
//! everything here (`rooq::PgType`, `rooq::Error`, and the value types through
//! `use rooq::prelude::*;`).
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//!
//! // Every column type knows its PostgreSQL type...
//! assert_eq!(<Option<i64> as PgType>::sql_type().as_str(), "bigint");
//! assert_eq!(<Vec<String> as PgType>::sql_type().as_str(), "text[]");
//! assert!(<Option<i64> as PgType>::NULLABLE);
//!
//! // ...including the types PostgreSQL has and Rust doesn't.
//! let seats = PgRange::closed_open(1, 50); // int4range '[1,50)'
//! assert!(!seats.empty);
//! assert_eq!(<PgRange<i32> as PgType>::sql_type().as_str(), "int4range");
//! ```

pub mod convert;
pub mod error;
pub mod ident;
pub mod pgtypes;
pub mod types;

pub use convert::{BoxError, Converter, Embeddable, OptionConverter};
pub use error::{Error, Result};
pub use pgtypes::{
    JsonText, PgArray, PgBits, PgInterval, PgMoney, PgPoint, PgRange, RangeSubtype, RangeType,
};
pub use types::{
    ArrayElement, CustomTypeKind, CustomTypeMeta, IdentityType, NotNull, Nullability, Nullable,
    PgType, Refinement, SqlType,
};
