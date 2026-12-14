//! PostgreSQL value types without a standard Rust equivalent: ranges,
//! intervals, bit strings, money, points, multi-dimensional arrays and `json`
//! text, plus the `inet` (`std::net::IpAddr`) and `oid` (`u32`) mappings.
//!
//! All of them implement [`PgType`], so they can be entity fields, query
//! results and bound values. The `rooq` prelude re-exports them.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//!
//! let seats = PgRange::closed_open(1, 50);         // int4range '[1,50)'
//! let grace = PgInterval::days(14);                // interval '14 days'
//! let flags = PgBits::parse("1010").unwrap();      // varbit B'1010'
//! assert_eq!(<PgRange<i32> as PgType>::sql_type().as_str(), "int4range");
//! assert_eq!(<PgInterval as PgType>::sql_type().as_str(), "interval");
//! # let _ = (seats, grace, flags);
//! ```

use std::error::Error as StdError;
use std::fmt;
use std::net::IpAddr;
use std::ops::Bound;

use bytes::{BufMut, BytesMut};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use postgres_types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};

use crate::types::Nullability;
use crate::types::{ArrayElement, PgType, SqlType};

type BoxErr = Box<dyn StdError + Sync + Send>;

fn read_i32(raw: &[u8], at: usize) -> Result<i32, BoxErr> {
    raw.get(at..at + 4)
        .map(|b| i32::from_be_bytes(b.try_into().unwrap()))
        .ok_or_else(|| "truncated value".into())
}

/// Writes `value` as a length-prefixed element (`int4 length` + bytes).
fn write_element<T: ToSql>(value: &T, ty: &Type, out: &mut BytesMut) -> Result<(), BoxErr> {
    let at = out.len();
    out.put_i32(0);
    match value.to_sql(ty, out)? {
        IsNull::No => {
            let len = (out.len() - at - 4) as i32;
            out[at..at + 4].copy_from_slice(&len.to_be_bytes());
        }
        IsNull::Yes => out[at..at + 4].copy_from_slice(&(-1i32).to_be_bytes()),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ranges
// ---------------------------------------------------------------------------

/// A PostgreSQL range (`int4range`, `tstzrange`, a `#[derive(PgRange)]` type …).
/// Bounds follow `std::ops::Bound`; `[a, b)` is `PgRange::new(Included(a), Excluded(b))`.
///
/// The column type comes from the element type ([`RangeSubtype`]):
/// `PgRange<i32>` is `int4range`, `PgRange<DateTime<Utc>>` is `tstzrange`.
/// PostgreSQL normalizes discrete ranges to `[lower, upper)` when it stores
/// them, so `[1, 9]` reads back as `[1, 10)`. Query ranges with the
/// `RangeOps` operators (`contains_value`, `overlaps_range`, …).
///
/// # Examples
///
/// ```
/// use std::ops::Bound;
/// use rooq::prelude::*;
///
/// let open_ended = PgRange::new(Bound::Excluded(0), Bound::Unbounded); // (0,)
/// assert_eq!(open_ended.lower, Bound::Excluded(0));
/// assert_eq!(PgRange::closed_open(1, 10), PgRange::new(Bound::Included(1), Bound::Excluded(10)));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PgRange<T> {
    /// The lower bound; `Unbounded` for minus infinity.
    pub lower: Bound<T>,
    /// The upper bound; `Unbounded` for infinity.
    pub upper: Bound<T>,
    /// Whether this is the empty range (`'empty'`); the bounds are then
    /// ignored.
    pub empty: bool,
}

impl<T> PgRange<T> {
    /// A non-empty range with the given bounds.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::ops::Bound;
    /// use rooq::prelude::*;
    ///
    /// let r = PgRange::new(Bound::Included(1), Bound::Unbounded); // [1,)
    /// assert!(!r.empty);
    /// ```
    pub fn new(lower: Bound<T>, upper: Bound<T>) -> Self {
        PgRange {
            lower,
            upper,
            empty: false,
        }
    }

    /// `[lower, upper)`, PostgreSQL's canonical form for discrete ranges.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::ops::Bound;
    /// use rooq::prelude::*;
    ///
    /// let seats = PgRange::closed_open(1, 50);
    /// assert_eq!(seats.upper, Bound::Excluded(50));
    /// ```
    pub fn closed_open(lower: T, upper: T) -> Self {
        PgRange::new(Bound::Included(lower), Bound::Excluded(upper))
    }

    /// `[lower, upper]`: both bounds included.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::ops::Bound;
    /// use rooq::prelude::*;
    ///
    /// let price_band = PgRange::closed(Decimal::new(500, 2), Decimal::new(2000, 2));
    /// assert_eq!(price_band.upper, Bound::Included(Decimal::new(2000, 2)));
    /// ```
    pub fn closed(lower: T, upper: T) -> Self {
        PgRange::new(Bound::Included(lower), Bound::Included(upper))
    }

    /// `[lower, ∞)`: from `lower`, unbounded above.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::ops::Bound;
    /// use rooq::prelude::*;
    ///
    /// let since = PgRange::from(NaiveDate::from_ymd_opt(2024, 1, 1).unwrap());
    /// assert_eq!(since.upper, Bound::Unbounded);
    /// ```
    pub fn from(lower: T) -> Self {
        PgRange::new(Bound::Included(lower), Bound::Unbounded)
    }

    /// The empty range (`'empty'`), which contains no value.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let none: PgRange<i32> = PgRange::empty();
    /// assert!(none.empty);
    /// ```
    pub fn empty() -> Self {
        PgRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            empty: true,
        }
    }
}

const RANGE_EMPTY: u8 = 0x01;
const RANGE_LB_INC: u8 = 0x02;
const RANGE_UB_INC: u8 = 0x04;
const RANGE_LB_INF: u8 = 0x08;
const RANGE_UB_INF: u8 = 0x10;

/// The element type of a range type (through domains).
fn range_subtype(ty: &Type) -> Option<&Type> {
    match ty.kind() {
        Kind::Range(sub) => Some(sub),
        Kind::Domain(base) => range_subtype(base),
        _ => None,
    }
}

impl<T: ToSql + fmt::Debug> ToSql for PgRange<T> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        let sub = range_subtype(ty).ok_or("not a range type")?;
        if self.empty {
            out.put_u8(RANGE_EMPTY);
            return Ok(IsNull::No);
        }
        let mut flags = 0u8;
        match &self.lower {
            Bound::Included(_) => flags |= RANGE_LB_INC,
            Bound::Excluded(_) => {}
            Bound::Unbounded => flags |= RANGE_LB_INF,
        }
        match &self.upper {
            Bound::Included(_) => flags |= RANGE_UB_INC,
            Bound::Excluded(_) => {}
            Bound::Unbounded => flags |= RANGE_UB_INF,
        }
        out.put_u8(flags);
        for b in [&self.lower, &self.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = b {
                write_element(v, sub, out)?;
            }
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        range_subtype(ty).is_some_and(T::accepts)
    }

    to_sql_checked!();
}

impl<'a, T: FromSql<'a>> FromSql<'a> for PgRange<T> {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        let sub = range_subtype(ty).ok_or("not a range type")?;
        let flags = *raw.first().ok_or("empty range value")?;
        if flags & RANGE_EMPTY != 0 {
            return Ok(PgRange::empty());
        }
        let mut at = 1;
        let mut read = |inf: bool, inc: bool| -> Result<Bound<T>, BoxErr> {
            if inf {
                return Ok(Bound::Unbounded);
            }
            let len = read_i32(raw, at)? as usize;
            let v = T::from_sql(sub, raw.get(at + 4..at + 4 + len).ok_or("truncated range")?)?;
            at += 4 + len;
            Ok(if inc {
                Bound::Included(v)
            } else {
                Bound::Excluded(v)
            })
        };
        let lower = read(flags & RANGE_LB_INF != 0, flags & RANGE_LB_INC != 0)?;
        let upper = read(flags & RANGE_UB_INF != 0, flags & RANGE_UB_INC != 0)?;
        Ok(PgRange {
            lower,
            upper,
            empty: false,
        })
    }

    fn accepts(ty: &Type) -> bool {
        range_subtype(ty).is_some_and(T::accepts)
    }
}

/// Element types with a built-in range type: `i32` (`int4range`), `i64`
/// (`int8range`), `Decimal` (`numrange`), `NaiveDate` (`daterange`),
/// `NaiveDateTime` (`tsrange`) and `DateTime<Utc>` (`tstzrange`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::RangeSubtype;
///
/// assert_eq!(<DateTime<Utc> as RangeSubtype>::RANGE, "tstzrange");
/// assert_eq!(<PgRange<NaiveDate> as PgType>::sql_type().as_str(), "daterange");
/// ```
pub trait RangeSubtype: PgType + ToSql + for<'a> FromSql<'a> + fmt::Debug + Clone {
    /// The range type's name: `int4range`, `tstzrange` …
    const RANGE: &'static str;
}
impl RangeSubtype for i32 {
    const RANGE: &'static str = "int4range";
}
impl RangeSubtype for i64 {
    const RANGE: &'static str = "int8range";
}
impl RangeSubtype for Decimal {
    const RANGE: &'static str = "numrange";
}
impl RangeSubtype for NaiveDate {
    const RANGE: &'static str = "daterange";
}
impl RangeSubtype for NaiveDateTime {
    const RANGE: &'static str = "tsrange";
}
impl RangeSubtype for DateTime<Utc> {
    const RANGE: &'static str = "tstzrange";
}

impl<T: RangeSubtype> PgType for PgRange<T> {
    type Base = PgRange<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<PgRange<T>>;
    type PathNullability<N: Nullability> = N;
    fn sql_type() -> SqlType {
        SqlType::new(T::RANGE)
    }
}
impl<T: RangeSubtype> ArrayElement for PgRange<T> {}

/// Range and multirange columns: what `without_overlaps` and `period` need.
///
/// The `Entity` derive checks those columns against it, so using a non-range
/// column there is a compile error.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::RangeType;
///
/// fn needs_range<T: RangeType>() {}
/// needs_range::<PgRange<DateTime<Utc>>>();
/// needs_range::<Option<PgRange<i32>>>();
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a range type; WITHOUT OVERLAPS and PERIOD need a range column"
)]
pub trait RangeType {}
impl<T: RangeSubtype> RangeType for PgRange<T> {}
impl<T: RangeType> RangeType for Option<T> {}

#[doc(hidden)]
pub const fn assert_range<T: RangeType>() {}


// ---------------------------------------------------------------------------
// interval, bit strings, money, point
// ---------------------------------------------------------------------------

/// `interval`: months, days and microseconds, kept apart as PostgreSQL does.
///
/// A month is not a fixed number of days, nor a day a fixed number of
/// seconds (daylight saving), so the three parts are not normalized into one
/// another.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let one_month_and_a_day = PgInterval::new(1, 1, 0);
/// assert_eq!(one_month_and_a_day.months, 1);
/// assert_eq!(PgInterval::seconds(90).microseconds, 90_000_000);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PgInterval {
    /// Whole months.
    pub months: i32,
    /// Whole days.
    pub days: i32,
    /// The time part, in microseconds.
    pub microseconds: i64,
}

impl PgInterval {
    /// An interval of `months`, `days` and `microseconds`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let quarter = PgInterval::new(3, 0, 0); // interval '3 mons'
    /// assert_eq!(quarter.days, 0);
    /// ```
    pub fn new(months: i32, days: i32, microseconds: i64) -> Self {
        PgInterval {
            months,
            days,
            microseconds,
        }
    }
    /// An interval of whole days.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert_eq!(PgInterval::days(14), PgInterval::new(0, 14, 0));
    /// ```
    pub fn days(days: i32) -> Self {
        PgInterval {
            days,
            ..Default::default()
        }
    }
    /// An interval of `s` seconds, held in the time part.
    ///
    /// # Panics
    ///
    /// Overflows (panicking in debug builds) when `s * 1_000_000` doesn't
    /// fit in an `i64`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert_eq!(PgInterval::seconds(30), PgInterval::new(0, 0, 30_000_000));
    /// ```
    pub fn seconds(s: i64) -> Self {
        PgInterval {
            microseconds: s * 1_000_000,
            ..Default::default()
        }
    }
}

impl ToSql for PgInterval {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        out.put_i64(self.microseconds);
        out.put_i32(self.days);
        out.put_i32(self.months);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::INTERVAL
    }
    to_sql_checked!();
}

impl<'a> FromSql<'a> for PgInterval {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        if raw.len() != 16 {
            return Err("invalid interval".into());
        }
        Ok(PgInterval {
            microseconds: i64::from_be_bytes(raw[0..8].try_into().unwrap()),
            days: read_i32(raw, 8)?,
            months: read_i32(raw, 12)?,
        })
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::INTERVAL
    }
}

/// `bit(n)` / `bit varying(n)`: `len` bits, most significant bit first.
///
/// The column type defaults to `varbit`; declare a fixed width with
/// `#[rooq(bits = n)]`. Displays as a string of `0` and `1`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let mut flags = PgBits::parse("101").unwrap();
/// flags.push(true);
/// assert_eq!(flags.to_string(), "1011");
/// assert_eq!(flags.get(1), Some(false));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PgBits {
    /// The number of bits.
    pub len: usize,
    /// The bits, packed eight to a byte from the most significant bit; unused
    /// trailing bits are zero.
    pub bytes: Vec<u8>,
}

impl PgBits {
    /// From a string of `0` and `1`; `None` if it contains any other
    /// character.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert_eq!(PgBits::parse("1010").unwrap().len, 4);
    /// assert!(PgBits::parse("10x").is_none());
    /// ```
    pub fn parse(bits: &str) -> Option<Self> {
        let mut out = PgBits {
            len: 0,
            bytes: Vec::new(),
        };
        for c in bits.chars() {
            out.push(match c {
                '0' => false,
                '1' => true,
                _ => return None,
            });
        }
        Some(out)
    }

    /// Appends one bit.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let mut bits = PgBits::default();
    /// bits.push(true);
    /// bits.push(false);
    /// assert_eq!(bits.to_string(), "10");
    /// ```
    pub fn push(&mut self, bit: bool) {
        if self.len % 8 == 0 {
            self.bytes.push(0);
        }
        if bit {
            *self.bytes.last_mut().unwrap() |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }

    /// Bit `i`, counting from the first (most significant) bit; `None` past
    /// the end.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let bits = PgBits::parse("01").unwrap();
    /// assert_eq!(bits.get(1), Some(true));
    /// assert_eq!(bits.get(2), None);
    /// ```
    pub fn get(&self, i: usize) -> Option<bool> {
        (i < self.len).then(|| self.bytes[i / 8] & (0x80 >> (i % 8)) != 0)
    }
}

impl fmt::Display for PgBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for i in 0..self.len {
            f.write_str(if self.get(i) == Some(true) { "1" } else { "0" })?;
        }
        Ok(())
    }
}

impl ToSql for PgBits {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        out.put_i32(self.len as i32);
        out.extend_from_slice(&self.bytes[..self.len.div_ceil(8)]);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::BIT || *ty == Type::VARBIT
    }
    to_sql_checked!();
}

impl<'a> FromSql<'a> for PgBits {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        let len = read_i32(raw, 0)? as usize;
        Ok(PgBits {
            len,
            bytes: raw
                .get(4..4 + len.div_ceil(8))
                .ok_or("truncated bit string")?
                .to_vec(),
        })
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::BIT || *ty == Type::VARBIT
    }
}

/// `money`, in the currency's smallest unit (cents for `lc_monetary` = en_US).
///
/// The scale depends on the server's `lc_monetary` setting; prefer
/// `numeric` (`Decimal`) for new schemas.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let price = PgMoney(1999); // $19.99 with lc_monetary = en_US
/// assert!(price < PgMoney(2000));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PgMoney(pub i64);

impl ToSql for PgMoney {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        out.put_i64(self.0);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::MONEY
    }
    to_sql_checked!();
}

impl<'a> FromSql<'a> for PgMoney {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        Ok(PgMoney(i64::from_be_bytes(
            raw.try_into().map_err(|_| "invalid money")?,
        )))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::MONEY
    }
}

/// `point`: a location on a plane.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let shelf = PgPoint { x: 3.0, y: 12.5 };
/// assert_eq!(<PgPoint as PgType>::sql_type().as_str(), "point");
/// # let _ = shelf;
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PgPoint {
    /// The x coordinate.
    pub x: f64,
    /// The y coordinate.
    pub y: f64,
}

impl ToSql for PgPoint {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        out.put_f64(self.x);
        out.put_f64(self.y);
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::POINT
    }
    to_sql_checked!();
}

impl<'a> FromSql<'a> for PgPoint {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        if raw.len() != 16 {
            return Err("invalid point".into());
        }
        Ok(PgPoint {
            x: f64::from_be_bytes(raw[0..8].try_into().unwrap()),
            y: f64::from_be_bytes(raw[8..16].try_into().unwrap()),
        })
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::POINT
    }
}

/// A typed document stored as `json` rather than `jsonb`: the server keeps
/// the text as written, with key order, duplicate keys and whitespace.
///
/// Use it when the exact text matters (signed payloads, audit copies);
/// `Json<T>` and `JsonValue` (`jsonb`) are better for querying.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "webhooks")]
/// pub struct Webhook {
///     #[rooq(primary_key)]
///     pub id: i64,
///     pub payload: JsonText<JsonValue>,
/// }
/// # rooq::schema! { pub struct AppSchema; pg_version = 18; entities = [Webhook]; }
///
/// assert_eq!(<JsonText<JsonValue> as PgType>::sql_type().as_str(), "json");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct JsonText<T>(pub T);

impl<T: Serialize + fmt::Debug> ToSql for JsonText<T> {
    fn to_sql(&self, _ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        serde_json::to_writer(out.writer(), &self.0)?;
        Ok(IsNull::No)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSON
    }
    to_sql_checked!();
}

impl<'a, T: DeserializeOwned> FromSql<'a> for JsonText<T> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        Ok(JsonText(serde_json::from_slice(raw)?))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSON
    }
}

macro_rules! simple_pg_type {
    ($($t:ty => $name:literal $(, $flag:ident)*;)*) => {$(
        impl PgType for $t {
            type Base = $t;
            type FkKey = Self;
            fn from_fk_key(k: Self) -> Self {
                k
            }
            type Nullable = Option<$t>;
            type PathNullability<N: Nullability> = N;
            $(const $flag: bool = true;)*
            fn sql_type() -> SqlType { SqlType::new($name) }
        }
        impl ArrayElement for $t {}
    )*};
}

simple_pg_type! {
    PgInterval => "interval";
    PgBits => "varbit";
    PgMoney => "money";
    PgPoint => "point";
    IpAddr => "inet";
    u32 => "oid";
}

impl<T> PgType for JsonText<T>
where
    T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
{
    type Base = JsonText<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<JsonText<T>>;
    type PathNullability<N: Nullability> = N;
    fn sql_type() -> SqlType {
        SqlType::new("json")
    }
}



// ---------------------------------------------------------------------------
// Helpers for #[derive(PgComposite)] and #[derive(PgDomain)]
// ---------------------------------------------------------------------------

/// The attributes of a composite type (through domains).
#[doc(hidden)]
pub fn composite_fields(ty: &Type) -> Option<&[postgres_types::Field]> {
    match ty.kind() {
        Kind::Composite(fields) => Some(fields),
        Kind::Domain(base) => composite_fields(base),
        _ => None,
    }
}

/// Writes one composite attribute (`oid`, length, value). Attributes are
/// written in the type's order; `index` is the attribute's position.
#[doc(hidden)]
pub fn composite_put<T: ToSql>(
    fields: &[postgres_types::Field],
    name: &str,
    value: &T,
    out: &mut BytesMut,
) -> Result<(), BoxErr> {
    let f = fields
        .iter()
        .find(|f| f.name() == name)
        .ok_or_else(|| format!("composite has no attribute `{name}`"))?;
    out.put_u32(f.type_().oid());
    write_element(value, f.type_(), out)
}

/// Splits a binary composite value into its attribute values.
#[doc(hidden)]
pub fn composite_values(raw: &[u8]) -> Result<Vec<Option<&[u8]>>, BoxErr> {
    let n = read_i32(raw, 0)?;
    let mut at = 4;
    let mut out = Vec::with_capacity(n.max(0) as usize);
    for _ in 0..n {
        let len = read_i32(raw, at + 4)?;
        at += 8;
        if len < 0 {
            out.push(None);
        } else {
            let len = len as usize;
            out.push(Some(raw.get(at..at + len).ok_or("truncated composite")?));
            at += len;
        }
    }
    Ok(out)
}

/// Decodes attribute `name`. A NULL in a non-`Option` field is an error, as
/// PostgreSQL can't enforce NOT NULL inside a composite.
#[doc(hidden)]
pub fn composite_get<'a, T: FromSql<'a>>(
    fields: &[postgres_types::Field],
    values: &[Option<&'a [u8]>],
    name: &str,
) -> Result<T, BoxErr> {
    let i = fields
        .iter()
        .position(|f| f.name() == name)
        .ok_or_else(|| format!("composite has no attribute `{name}`"))?;
    let raw = values
        .get(i)
        .copied()
        .ok_or("composite value is missing attributes")?;
    T::from_sql_nullable(fields[i].type_(), raw)
        .map_err(|e| format!("attribute `{name}`: {e}").into())
}

/// The base type of a domain (or the type itself).
#[doc(hidden)]
pub fn domain_base(ty: &Type) -> &Type {
    match ty.kind() {
        Kind::Domain(base) => domain_base(base),
        _ => ty,
    }
}

/// A multi-dimensional array (`integer[][]`): dimension lengths plus the
/// elements in row-major order. `Vec<T>` covers one dimension.
///
/// Declare the number of dimensions on the field with
/// `#[rooq(array_dims = n)]`; PostgreSQL itself doesn't enforce it unless
/// `enforce_dims` is also given.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let grid = PgArray::from_rows(vec![vec![1, 2, 3], vec![4, 5, 6]]);
/// assert_eq!(grid.dims, [2, 3]);
/// assert_eq!(grid.data, [1, 2, 3, 4, 5, 6]);
/// assert_eq!(<PgArray<i32> as PgType>::sql_type().as_str(), "integer[][]");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PgArray<T> {
    /// The length of each dimension; empty for an empty array.
    pub dims: Vec<usize>,
    /// The elements in row-major order; `dims` multiplied together gives
    /// their number.
    pub data: Vec<T>,
}

impl<T: Clone> PgArray<T> {
    /// A 2-D array from rows of equal length. No rows give an empty array.
    ///
    /// # Panics
    ///
    /// When the rows don't all have the same length.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let m = PgArray::from_rows(vec![vec!["a", "b"], vec!["c", "d"]]);
    /// assert_eq!(m.dims, [2, 2]);
    /// ```
    pub fn from_rows(rows: Vec<Vec<T>>) -> Self {
        let cols = rows.first().map_or(0, Vec::len);
        assert!(
            rows.iter().all(|r| r.len() == cols),
            "PgArray::from_rows: rows must have the same length"
        );
        PgArray {
            dims: if rows.is_empty() { Vec::new() } else { vec![rows.len(), cols] },
            data: rows.into_iter().flatten().collect(),
        }
    }

    /// The rows of a 2-D array. A 1-D array gives one row, an empty array
    /// none.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let m = PgArray::from_rows(vec![vec![1, 2], vec![3, 4]]);
    /// assert_eq!(m.rows(), vec![vec![1, 2], vec![3, 4]]);
    /// ```
    pub fn rows(&self) -> Vec<Vec<T>> {
        match self.dims.as_slice() {
            [_, cols] if *cols > 0 => self.data.chunks(*cols).map(<[T]>::to_vec).collect(),
            [] => Vec::new(),
            _ => vec![self.data.clone()],
        }
    }
}

impl<T: ToSql> ToSql for PgArray<T> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, BoxErr> {
        let elem = match ty.kind() {
            Kind::Array(e) => e,
            _ => return Err(format!("PgArray bound to non-array type {ty}").into()),
        };
        let expected: usize = self.dims.iter().product();
        if expected != self.data.len() && !self.dims.is_empty() {
            return Err("PgArray: dims don't match the number of elements".into());
        }
        out.put_i32(i32::try_from(self.dims.len())?);
        out.put_i32(0); // has nulls
        out.put_u32(elem.oid());
        for d in &self.dims {
            out.put_i32(i32::try_from(*d)?);
            out.put_i32(1);
        }
        for v in &self.data {
            write_element(v, elem, out)?;
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Array(e) if T::accepts(e))
    }

    to_sql_checked!();
}

impl<'a, T: FromSql<'a>> FromSql<'a> for PgArray<T> {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxErr> {
        let elem = match ty.kind() {
            Kind::Array(e) => e,
            _ => return Err(format!("PgArray read from non-array type {ty}").into()),
        };
        let ndim = read_i32(raw, 0)? as usize;
        let mut at = 12;
        let mut dims = Vec::with_capacity(ndim);
        for _ in 0..ndim {
            dims.push(read_i32(raw, at)? as usize);
            at += 8;
        }
        let n: usize = if ndim == 0 { 0 } else { dims.iter().product() };
        let mut data = Vec::with_capacity(n);
        for _ in 0..n {
            let len = read_i32(raw, at)?;
            at += 4;
            if len < 0 {
                data.push(T::from_sql_null(elem)?);
            } else {
                let len = len as usize;
                let bytes = raw.get(at..at + len).ok_or("truncated array element")?;
                data.push(T::from_sql(elem, bytes)?);
                at += len;
            }
        }
        Ok(PgArray { dims, data })
    }

    fn accepts(ty: &Type) -> bool {
        matches!(ty.kind(), Kind::Array(e) if T::accepts(e))
    }
}

impl<T: ArrayElement + Clone + fmt::Debug> PgType for PgArray<T> {
    type Base = PgArray<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<PgArray<T>>;
    type PathNullability<N: Nullability> = N;
    const BUILT_IN: bool = T::BUILT_IN;
    fn sql_type() -> SqlType {
        SqlType::new(format!("{}[][]", T::sql_type()))
    }
    fn custom_type() -> Option<crate::types::CustomTypeMeta> {
        T::custom_type()
    }
}

