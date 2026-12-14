//! Converters, embeddables and computed binds.
//!
//! A [`Converter`] stores a Rust field as a different database type
//! (`#[rooq(convert = …)]`). An [`Embeddable`] struct is flattened into
//! several columns of the entities that embed it.
//!
//! The rest of this module serves generated code. A column whose value is
//! computed from the row (`convert = …`, `encrypted`, a blind index) is bound
//! through [`ByRow`], a transparent view of the whole row, so the computation
//! may read any field. Owned binds go through [`Deferred`].
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//!
//! /// PostgreSQL has no unsigned integers: `u32` is stored as `bigint`.
//! pub struct U32AsBigint;
//!
//! impl Converter for U32AsBigint {
//!     type Rust = u32;
//!     type Db = i64;
//!     fn to_db(v: &u32) -> Result<i64, BoxError> { Ok(i64::from(*v)) }
//!     fn from_db(v: i64) -> Result<u32, BoxError> { Ok(u32::try_from(v)?) }
//! }
//!
//! assert_eq!(U32AsBigint::to_db(&7).unwrap(), 7_i64);
//! assert!(U32AsBigint::from_db(-1).is_err());
//! ```

use std::error::Error as StdError;
use std::fmt;
use std::marker::PhantomData;

use bytes::BytesMut;
use postgres_types::{FromSql, IsNull, ToSql, Type, to_sql_checked};

use crate::error::{Error, Result};
use crate::types::PgType;

/// A boxed, thread-safe error: what [`Converter`] methods return on failure.
///
/// Any `std::error::Error + Send + Sync` converts into it with `?` or
/// `.into()`, and so does a `String` or `&str` message.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// fn parse_hits(v: i64) -> Result<u32, BoxError> {
///     if v < 0 {
///         return Err("negative hit count".into());
///     }
///     Ok(u32::try_from(v)?)
/// }
/// assert_eq!(parse_hits(3).unwrap(), 3);
/// assert_eq!(parse_hits(-1).unwrap_err().to_string(), "negative hit count");
/// ```
pub type BoxError = Box<dyn StdError + Sync + Send>;

/// Maps a Rust value to a database value and back.
///
/// Name the converter on a field with `#[rooq(convert = …)]`; the column gets
/// the SQL type of [`Db`](Converter::Db) unless `sql_type = "…"` says
/// otherwise. Rooq calls [`to_db`](Converter::to_db) when binding the field
/// and [`from_db`](Converter::from_db) when decoding it; a `from_db` error
/// surfaces as [`Error::Convert`].
///
/// An `Option<…>` field uses the converter of its inner type; NULL stays NULL
/// (see [`OptionConverter`]).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// /// PostgreSQL has no unsigned integers: `u32` is stored as `bigint`.
/// pub struct U32AsBigint;
///
/// impl Converter for U32AsBigint {
///     type Rust = u32;
///     type Db = i64;
///     fn to_db(v: &u32) -> Result<i64, BoxError> { Ok(i64::from(*v)) }
///     fn from_db(v: i64) -> Result<u32, BoxError> { Ok(u32::try_from(v)?) }
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "pages")]
/// pub struct Page {
///     #[rooq(primary_key)]
///     pub id: i64,
///     #[rooq(sql_type = "bigint", convert = U32AsBigint)]
///     pub hits: u32,
///     #[rooq(convert = U32AsBigint)]
///     pub unique_visitors: Option<u32>,
/// }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Page]; }
///
/// assert_eq!(U32AsBigint::from_db(42).unwrap(), 42_u32);
/// ```
pub trait Converter: 'static {
    /// The type of the entity field.
    type Rust;
    /// The type stored in the column.
    type Db: PgType;
    /// Converts a field value to its stored form.
    ///
    /// # Errors
    ///
    /// Returns an error when the value has no stored form; the statement then
    /// fails when it is sent.
    fn to_db(value: &Self::Rust) -> std::result::Result<Self::Db, BoxError>;
    /// Converts a stored value back to the field type.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored value is not a valid field value;
    /// decoding the row fails with [`Error::Convert`].
    fn from_db(value: Self::Db) -> std::result::Result<Self::Rust, BoxError>;
}

/// The converter of an `Option<…>` field whose inner type has converter `C`.
///
/// `None` is stored as NULL without calling `C`; `Some(v)` goes through `C`.
/// The derive picks it automatically for `Option<T>` fields with
/// `convert = C`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::OptionConverter;
///
/// pub struct U32AsBigint;
/// impl Converter for U32AsBigint {
///     type Rust = u32;
///     type Db = i64;
///     fn to_db(v: &u32) -> Result<i64, BoxError> { Ok(i64::from(*v)) }
///     fn from_db(v: i64) -> Result<u32, BoxError> { Ok(u32::try_from(v)?) }
/// }
///
/// type Opt = OptionConverter<U32AsBigint>;
/// assert_eq!(Opt::to_db(&Some(5)).unwrap(), Some(5_i64));
/// assert_eq!(Opt::from_db(None).unwrap(), None);
/// ```
pub struct OptionConverter<C>(PhantomData<fn() -> C>);

impl<C: Converter> Converter for OptionConverter<C>
where
    Option<C::Db>: PgType,
{
    type Rust = Option<C::Rust>;
    type Db = Option<C::Db>;
    fn to_db(value: &Option<C::Rust>) -> std::result::Result<Option<C::Db>, BoxError> {
        value.as_ref().map(C::to_db).transpose()
    }
    fn from_db(value: Option<C::Db>) -> std::result::Result<Option<C::Rust>, BoxError> {
        value.map(C::from_db).transpose()
    }
}

/// Decodes column `idx` of `row` through converter `C`. Used by the generated
/// `from_row` of entities with `convert = …` fields.
///
/// # Errors
///
/// [`Error::Decode`] when the column doesn't hold a `C::Db`, and
/// [`Error::Convert`] when [`Converter::from_db`] rejects the value.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # pub struct U32AsBigint;
/// # impl Converter for U32AsBigint {
/// #     type Rust = u32;
/// #     type Db = i64;
/// #     fn to_db(v: &u32) -> Result<i64, BoxError> { Ok(i64::from(*v)) }
/// #     fn from_db(v: i64) -> Result<u32, BoxError> { Ok(u32::try_from(v)?) }
/// # }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let rows = ctx.query("SELECT 42::bigint", &[]).await?;
/// let hits: u32 = rooq_types::convert::get_converted::<U32AsBigint>(&rows[0], 0)?;
/// # Ok(())
/// # }
/// ```
pub fn get_converted<C: Converter>(row: &tokio_postgres::Row, idx: usize) -> Result<C::Rust> {
    let db: C::Db = row
        .try_get(idx)
        .map_err(|e| Error::decode(row, idx, e))?;
    C::from_db(db).map_err(|e| Error::Convert {
        column: row.columns()[idx].name().to_string(),
        message: e.to_string(),
    })
}

/// Column `I` of a row type is computed from the whole row. Implemented by
/// generated code for converted, encrypted and blind-index columns.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_types::convert::{EncodeColumn, by_row};
///
/// struct PageRow { id: i64, hits: u32 }
///
/// // Column 1 (`hits`) is stored as `bigint`.
/// impl EncodeColumn<1> for PageRow {
///     type Db = i64;
///     fn encode(&self) -> Result<i64, BoxError> { Ok(i64::from(self.hits)) }
/// }
///
/// let row = PageRow { id: 1, hits: 7 };
/// assert_eq!(EncodeColumn::<1>::encode(&row).unwrap(), 7);
/// let _bind: &dyn rooq::ToSql = by_row::<_, 1>(&row);
/// ```
pub trait EncodeColumn<const I: usize>: Sync {
    /// The bound type of the column.
    type Db: ToSql + Sync + Send + 'static;
    /// Computes the column's value from the row.
    ///
    /// # Errors
    ///
    /// Returns an error when the value cannot be computed; the statement
    /// fails when it is sent.
    fn encode(&self) -> std::result::Result<Self::Db, BoxError>;
}

/// The row seen as the bind value of its computed column `I`: binding it calls
/// [`EncodeColumn::encode`] when the statement is sent. Obtained with
/// [`by_row`]. Its `Debug` output is `<computed>`, so row data never reaches
/// logs.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_types::convert::{EncodeColumn, by_row};
///
/// struct PageRow { hits: u32 }
/// impl EncodeColumn<0> for PageRow {
///     type Db = i64;
///     fn encode(&self) -> Result<i64, BoxError> { Ok(i64::from(self.hits)) }
/// }
///
/// let row = PageRow { hits: 7 };
/// assert_eq!(format!("{:?}", by_row::<_, 0>(&row)), "<computed>");
/// ```
#[repr(transparent)]
pub struct ByRow<R, const I: usize>(R);

/// Views `row` as the bind value of its computed column `I`, without copying
/// it.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_types::convert::{EncodeColumn, by_row};
///
/// struct PageRow { hits: u32 }
/// impl EncodeColumn<0> for PageRow {
///     type Db = i64;
///     fn encode(&self) -> Result<i64, BoxError> { Ok(i64::from(self.hits)) }
/// }
///
/// let row = PageRow { hits: 7 };
/// let params: Vec<&(dyn rooq::ToSql + Sync)> = vec![by_row::<_, 0>(&row)];
/// assert_eq!(params.len(), 1);
/// ```
pub fn by_row<R: EncodeColumn<I>, const I: usize>(row: &R) -> &ByRow<R, I> {
    // SAFETY: `ByRow` is `repr(transparent)` over `R`.
    unsafe { &*(row as *const R as *const ByRow<R, I>) }
}

impl<R, const I: usize> fmt::Debug for ByRow<R, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<computed>")
    }
}

impl<R: EncodeColumn<I>, const I: usize> ToSql for ByRow<R, I> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxError> {
        self.0.encode()?.to_sql(ty, out)
    }
    fn accepts(ty: &Type) -> bool {
        <R::Db as ToSql>::accepts(ty)
    }
    to_sql_checked!();
}

/// An owned computed bind: the value, or the error computing it, reported
/// when the statement is sent. Its `Debug` output is `<computed>`.
///
/// # Examples
///
/// ```
/// use rooq_types::convert::Deferred;
///
/// let ok = Deferred::new(Ok(42_i64));
/// let failed: Deferred<i64> = Deferred::new(Err("key not found".into()));
/// assert_eq!(format!("{ok:?}"), "<computed>");
/// # let _ = failed;
/// ```
pub struct Deferred<T>(std::result::Result<T, String>);

impl<T> Deferred<T> {
    /// Wraps a computed value; an error is kept as its message and returned
    /// by `to_sql`, so the statement fails when it is sent.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq_types::convert::Deferred;
    ///
    /// let bind = Deferred::new(Ok::<_, rooq::BoxError>("blind-index".to_string()));
    /// # let _ = bind;
    /// ```
    pub fn new(v: std::result::Result<T, BoxError>) -> Self {
        Deferred(v.map_err(|e| e.to_string()))
    }
}

impl<T> fmt::Debug for Deferred<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<computed>")
    }
}

impl<T: ToSql> ToSql for Deferred<T> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, BoxError> {
        match &self.0 {
            Ok(v) => v.to_sql(ty, out),
            Err(e) => Err(e.clone().into()),
        }
    }
    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }
    to_sql_checked!();
}

/// A struct flattened into columns of the entities that embed it, implemented
/// by `#[derive(Embeddable)]`.
///
/// Embed it in an entity with `#[rooq(embed)]` or
/// `#[rooq(embed(prefix = "…"))]`: each field becomes a column named
/// `<prefix><field>`. `#[derive(EntityKey)]` also implements it, for
/// composite primary keys declared with `embedded_id`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// /// An amount with its currency, stored as `<prefix>amount` and `<prefix>currency`.
/// #[derive(Embeddable, Debug, Clone, PartialEq)]
/// pub struct Money {
///     pub amount: Decimal,
///     #[rooq(len = 3)]
///     pub currency: String,
/// }
///
/// #[derive(Entity, Debug, Clone, PartialEq)]
/// #[rooq(table = "invoices")]
/// pub struct Invoice {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(embed(prefix = "total_"))] // total_amount, total_currency
///     pub total: Money,
/// }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Invoice]; }
///
/// assert_eq!(Money::FIELDS, ["amount", "currency"]);
/// ```
pub trait Embeddable: Clone + Send + Sync + 'static {
    /// The Rust field names, in column order.
    const FIELDS: &'static [&'static str];
}

/// The type of field `K` of an embeddable, implemented by
/// `#[derive(Embeddable)]` so that entities in other modules can name it.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_types::convert::EmbedField;
///
/// #[derive(Embeddable, Debug, Clone, PartialEq)]
/// pub struct Money {
///     pub amount: Decimal,
///     pub currency: String,
/// }
///
/// let currency: <Money as EmbedField<1>>::Ty = "EUR".to_string();
/// # let _ = currency;
/// ```
pub trait EmbedField<const K: usize> {
    /// The field's Rust type.
    type Ty;
}

/// Decodes column `idx` of `row` as `T`. A helper of generated code that keeps
/// `FromSql` lifetimes out of the macros.
///
/// # Errors
///
/// [`Error::Decode`] when the column doesn't hold a `T`.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let rows = ctx.query("SELECT 'Dune'::text", &[]).await?;
/// let title: String = rooq_types::convert::decode_owned(&rows[0], 0)?;
/// # Ok(())
/// # }
/// ```
pub fn decode_owned<T: for<'a> FromSql<'a>>(row: &tokio_postgres::Row, idx: usize) -> Result<T> {
    row.try_get(idx).map_err(|e| Error::decode(row, idx, e))
}
