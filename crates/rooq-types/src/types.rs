//! Rust ⇄ PostgreSQL type mapping.
//!
//! Every value that can live in a column implements [`PgType`]. Nullability, the
//! SQL type name and a few compile-time properties (`BUILT_IN`, `COLLATABLE`) are
//! resolved through this trait, so the macros never need to inspect types
//! syntactically: aliases, newtypes and generics all work.
//!
//! | Rust | PostgreSQL |
//! |------|------------|
//! | `bool` | `boolean` |
//! | `i16`, `i32`, `i64` | `smallint`, `integer`, `bigint` |
//! | `f32`, `f64` | `real`, `double precision` |
//! | `String` | `text` (`varchar(n)` with `len = n`) |
//! | `Vec<u8>` | `bytea` |
//! | `Decimal` | `numeric` |
//! | `Uuid` | `uuid` |
//! | `NaiveDate`, `NaiveTime`, `NaiveDateTime`, `DateTime<Utc>` | `date`, `time`, `timestamp`, `timestamptz` |
//! | `JsonValue`, `Json<T>` | `jsonb` |
//! | `Vec<T>` | `T[]` |
//! | `Option<T>` | `T`, nullable |
//!
//! The value types of [`pgtypes`](crate::pgtypes) add ranges, `interval`,
//! bit strings, `money`, `point`, `json`, `inet` (`IpAddr`) and `oid` (`u32`).
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//!
//! assert_eq!(<DateTime<Utc> as PgType>::sql_type().as_str(), "timestamptz");
//! assert_eq!(<Option<Decimal> as PgType>::sql_type().as_str(), "numeric");
//! assert!(<Option<Decimal> as PgType>::NULLABLE);
//! ```

use std::fmt;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use postgres_types::{FromSql, Json, ToSql};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;


/// A PostgreSQL type name as rendered in DDL (`bigint`, `varchar(17)`,
/// `public.book_status`, `text[]` …).
///
/// Returned by [`PgType::sql_type`]; displays as the name itself.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::SqlType;
///
/// let ty = <Vec<String> as PgType>::sql_type();
/// assert_eq!(ty, SqlType::new("text[]"));
/// assert_eq!(ty.to_string(), "text[]");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SqlType(String);

impl SqlType {
    /// A type name, taken as written.
    ///
    /// # Examples
    ///
    /// ```
    /// let ty = rooq::SqlType::new("varchar(17)");
    /// assert_eq!(ty.as_str(), "varchar(17)");
    /// ```
    pub fn new(name: impl Into<String>) -> Self {
        SqlType(name.into())
    }

    /// The type name.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert_eq!(<Uuid as PgType>::sql_type().as_str(), "uuid");
    /// ```
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is an array type (the name ends in `[]`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert!(<Vec<String> as PgType>::sql_type().is_array());
    /// assert!(!<Vec<u8> as PgType>::sql_type().is_array()); // bytea
    /// ```
    pub fn is_array(&self) -> bool {
        self.0.ends_with("[]")
    }

    /// The element type of an array type (all dimensions removed), or the
    /// type itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::SqlType;
    ///
    /// assert_eq!(SqlType::new("integer[][]").element(), SqlType::new("integer"));
    /// assert_eq!(SqlType::new("text").element(), SqlType::new("text"));
    /// ```
    pub fn element(&self) -> SqlType {
        SqlType(self.0.trim_end_matches("[]").to_string())
    }

    fn map_element(&self, f: impl FnOnce(&str) -> String) -> SqlType {
        let dims = (self.0.len() - self.0.trim_end_matches("[]").len()) / 2;
        let base = f(self.0.trim_end_matches("[]"));
        SqlType(format!("{base}{}", "[]".repeat(dims)))
    }

    /// Applies a type modifier written as an entity attribute (`len = 17`,
    /// `numeric(10, 2)`, `precision = 3`, …). On an array type the modifier
    /// applies to the element type.
    ///
    /// No validation happens here: invalid combinations are reported by
    /// PostgreSQL when the migration runs in the shadow database.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{Refinement, SqlType};
    ///
    /// assert_eq!(SqlType::new("text").refine(Refinement::Len(17)).as_str(), "varchar(17)");
    /// assert_eq!(SqlType::new("text[]").refine(Refinement::Len(17)).as_str(), "varchar(17)[]");
    /// let interval = SqlType::new("interval")
    ///     .refine(Refinement::Precision(3))
    ///     .refine(Refinement::Fields("day to second"));
    /// assert_eq!(interval.as_str(), "interval day to second(3)");
    /// ```
    pub fn refine(self, refinement: Refinement) -> SqlType {
        match refinement {
            Refinement::Len(n) => self.map_element(|_| format!("varchar({n})")),
            Refinement::CharLen(n) => self.map_element(|_| format!("char({n})")),
            Refinement::Numeric(p, None) => self.map_element(|_| format!("numeric({p})")),
            Refinement::Numeric(p, Some(s)) => self.map_element(|_| format!("numeric({p},{s})")),
            Refinement::Precision(p) => self.map_element(|base| match base {
                "timestamptz" => format!("timestamptz({p})"),
                "timestamp" => format!("timestamp({p})"),
                "time" => format!("time({p})"),
                "timetz" => format!("timetz({p})"),
                "interval" => format!("interval({p})"),
                other => format!("{other}({p})"),
            }),
            Refinement::Bits(n, varying) => self.map_element(|_| {
                if varying {
                    format!("bit varying({n})")
                } else {
                    format!("bit({n})")
                }
            }),
            Refinement::Dims(n) => self.map_element(|base| format!("{base}({n})")),
            Refinement::Fields(f) => self.map_element(|base| match base.strip_prefix("interval") {
                // `interval(3)` + fields → `interval day to second(3)`.
                Some(rest) => format!("interval {f}{rest}"),
                None => format!("{base} {f}"),
            }),
            Refinement::ArrayDims(n) => {
                let base = self.0.trim_end_matches("[]").to_string();
                SqlType(format!("{base}{}", "[]".repeat(n as usize)))
            }
        }
    }
}

impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Type modifiers that entity attributes can add to the Rust-derived type,
/// applied with [`SqlType::refine`].
///
/// # Examples
///
/// ```
/// use rooq::{Refinement, SqlType};
///
/// // `#[rooq(numeric(10, 2))] pub price: Decimal`
/// let ty = SqlType::new("numeric").refine(Refinement::Numeric(10, Some(2)));
/// assert_eq!(ty.as_str(), "numeric(10,2)");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refinement {
    /// `len = n` → `varchar(n)`
    Len(u32),
    /// `char_len = n` → `char(n)`
    CharLen(u32),
    /// `numeric(p, s)` / `numeric(p)`
    Numeric(u32, Option<i32>),
    /// `precision = p` on time types
    Precision(u32),
    /// `bits = n` / `bits(n, varying)`
    Bits(u32, bool),
    /// `dims = n` on extension types such as `vector(n)`
    Dims(u32),
    /// `fields = "day to second"` on `interval`
    Fields(&'static str),
    /// `array_dims = n`: the declared number of array dimensions
    ArrayDims(u32),
}

/// A user-defined PostgreSQL type that an entity column depends on: enums,
/// composites, domains and ranges.
///
/// Generated by `#[derive(PgEnum)]`, `#[derive(PgComposite)]`,
/// `#[derive(PgDomain)]` and `#[derive(PgRange)]`, returned by
/// [`PgType::custom_type`], and collected by `schema!` to create the types
/// before the tables that use them.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::CustomTypeKind;
/// # use rooq_doc_schema::*;
///
/// let meta = <BookStatus as PgType>::custom_type().unwrap();
/// assert_eq!(meta.qualified_name(), "public.book_status");
/// assert!(matches!(
///     meta.kind,
///     CustomTypeKind::Enum { labels: ["draft", "published", "out_of_print"], .. }
/// ));
/// ```
#[derive(Clone, Debug)]
pub struct CustomTypeMeta {
    /// The schema the type lives in (`public` unless declared otherwise).
    pub schema: &'static str,
    /// The type's unqualified name.
    pub name: &'static str,
    /// What kind of type it is, with its definition.
    pub kind: CustomTypeKind,
    /// Custom types this one is built from (composite attributes, a domain's
    /// base), registered first by `schema!`.
    pub deps: fn() -> Vec<CustomTypeMeta>,
}

/// The [`CustomTypeMeta::deps`] of types without dependencies: an empty list.
///
/// # Examples
///
/// ```
/// assert!(rooq_types::types::no_deps().is_empty());
/// ```
pub fn no_deps() -> Vec<CustomTypeMeta> {
    Vec::new()
}

/// The kind and definition of a [`CustomTypeMeta`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::CustomTypeKind;
/// # use rooq_doc_schema::*;
///
/// match <BookStatus as PgType>::custom_type().unwrap().kind {
///     CustomTypeKind::Enum { labels, .. } => assert_eq!(labels.len(), 3),
///     other => panic!("not an enum: {other:?}"),
/// }
/// ```
#[derive(Clone, Debug)]
pub enum CustomTypeKind {
    /// `CREATE TYPE name AS ENUM (…)`, from `#[derive(PgEnum)]`.
    Enum {
        /// The labels, in declaration order.
        labels: &'static [&'static str],
        /// `(old, new)` label renames from `#[rooq(renamed_from = "…")]` on variants.
        renamed_labels: &'static [(&'static str, &'static str)],
        /// The type's previous name, from `#[rooq(renamed_from = "…")]` on the enum.
        renamed_from: Option<&'static str>,
    },
    /// `CREATE TYPE name AS (…)`, from `#[derive(PgComposite)]`.
    Composite {
        /// `(attribute, SQL type)` in field order.
        attributes: fn() -> Vec<(&'static str, SqlType)>,
    },
    /// `CREATE DOMAIN name AS base …`, from `#[derive(PgDomain)]`.
    Domain {
        /// The base type.
        base: fn() -> SqlType,
        /// Whether the domain is `NOT NULL`.
        not_null: bool,
        /// The `DEFAULT` expression, as SQL.
        default: Option<&'static str>,
        /// The `COLLATE` collation.
        collate: Option<&'static str>,
        /// `(constraint name, expression)`.
        checks: &'static [(&'static str, &'static str)],
    },
    /// `CREATE TYPE name AS RANGE (SUBTYPE = …)`, from `#[derive(PgRange)]`.
    Range {
        /// The element type, as SQL.
        subtype: &'static str,
        /// The `MULTIRANGE_TYPE_NAME`, when declared.
        multirange: Option<&'static str>,
    },
}

impl CustomTypeMeta {
    /// `schema.name`, each part quoted when needed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let meta = <BookStatus as PgType>::custom_type().unwrap();
    /// assert_eq!(meta.qualified_name(), "public.book_status");
    /// ```
    pub fn qualified_name(&self) -> String {
        crate::ident::qualified(self.schema, self.name)
    }
}

/// A Rust type that maps to a PostgreSQL column type.
///
/// Implemented for the built-in scalars (see the [module table](self)),
/// `Option<T>`, `Vec<T>` arrays, `Json<T>`, the value types of
/// [`pgtypes`](crate::pgtypes), and by the `PgEnum`, `PgComposite`,
/// `PgDomain` and `PgRange` derives. Entity fields, query results and bound
/// values all go through it.
///
/// PostgreSQL has no unsigned integers, so `u8`, `u16` and `u64` are not
/// mapped (`u32` is `oid`); store them with a
/// [`Converter`](crate::Converter).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// fn describe<T: PgType>() -> String {
///     let null = if T::NULLABLE { "NULL" } else { "NOT NULL" };
///     format!("{} {null}", T::sql_type())
/// }
/// assert_eq!(describe::<i64>(), "bigint NOT NULL");
/// assert_eq!(describe::<Option<String>>(), "text NULL");
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no PostgreSQL mapping",
    label = "unsupported column type",
    note = "PostgreSQL has no unsigned integers; use i16/i32/i64, or implement `rooq::PgType` for your own type",
    note = "enums need `#[derive(PgEnum)]`"
)]
pub trait PgType: ToSql + for<'a> FromSql<'a> + Send + Sync + 'static {
    /// The non-null form of the type (`Option<T>` → `T`). Comparison
    /// operators take values of this type.
    type Base: PgType;
    /// The nullable form of the type (`T` → `Option<T>`, `Option<T>` → itself).
    type Nullable: PgType;
    /// The nullability of a to-one path through a foreign key of this type:
    /// `Nullable` for `Option<T>`, the parent's `N` otherwise.
    type PathNullability<N: Nullability>: Nullability;
    /// The key value this column holds as a foreign key: `Self` for plain
    /// types, `T::FkKey` for `Option<T>`, the target's key for `Ref<T>`.
    type FkKey: 'static;
    /// The column value holding foreign key `k`, used by generated relation
    /// setters.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// // `author_id: Option<i64>` set from the author's key.
    /// assert_eq!(<Option<i64> as PgType>::from_fk_key(7), Some(7));
    /// ```
    fn from_fk_key(k: Self::FkKey) -> Self;
    /// Whether the column allows NULL. Only `Option<T>` sets this.
    const NULLABLE: bool = false;
    /// Whether the type is built into PostgreSQL (virtual generated columns require it).
    const BUILT_IN: bool = true;
    /// Whether `COLLATE` (and `len` / `char_len`) may be applied.
    const COLLATABLE: bool = false;
    /// Whether the type is one of `smallint`, `integer`, `bigint` (identity columns).
    const INTEGER: bool = false;

    /// The default SQL type for this Rust type, before attribute
    /// refinements such as `len = …`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(<NaiveDate as PgType>::sql_type().as_str(), "date");
    /// assert_eq!(<BookStatus as PgType>::sql_type().as_str(), "public.book_status");
    /// ```
    fn sql_type() -> SqlType;

    /// The user-defined type the column depends on, collected by `schema!`:
    /// `None` for built-in types.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert!(<String as PgType>::custom_type().is_none());
    /// assert_eq!(<Vec<BookStatus> as PgType>::custom_type().unwrap().name, "book_status");
    /// ```
    fn custom_type() -> Option<CustomTypeMeta> {
        None
    }
}

macro_rules! builtin {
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
    )*};
}

builtin! {
    bool => "boolean";
    i16 => "smallint", INTEGER;
    i32 => "integer", INTEGER;
    i64 => "bigint", INTEGER;
    f32 => "real";
    f64 => "double precision";
    String => "text", COLLATABLE;
    Vec<u8> => "bytea";
    Decimal => "numeric";
    Uuid => "uuid";
    NaiveDate => "date";
    NaiveTime => "time";
    NaiveDateTime => "timestamp";
    DateTime<Utc> => "timestamptz";
    serde_json::Value => "jsonb";
}

impl<T: PgType> PgType for Option<T> {
    type Base = T::Base;
    type FkKey = T::FkKey;
    fn from_fk_key(k: T::FkKey) -> Self {
        Some(T::from_fk_key(k))
    }
    type Nullable = Option<T::Base>;
    type PathNullability<N: Nullability> = Nullable;
    const NULLABLE: bool = true;
    const BUILT_IN: bool = T::BUILT_IN;
    const COLLATABLE: bool = T::COLLATABLE;
    const INTEGER: bool = T::INTEGER;
    fn sql_type() -> SqlType {
        T::sql_type()
    }
    fn custom_type() -> Option<CustomTypeMeta> {
        T::custom_type()
    }
}

/// Arrays: `Vec<T>` → `T[]`. `Vec<u8>` is `bytea` and therefore excluded by the
/// [`ArrayElement`] bound. For more than one dimension use
/// [`PgArray`](crate::PgArray).
impl<T: ArrayElement> PgType for Vec<T> {
    type Base = Vec<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<Vec<T>>;
    type PathNullability<N: Nullability> = N;
    const BUILT_IN: bool = T::BUILT_IN;
    const COLLATABLE: bool = T::COLLATABLE;
    fn sql_type() -> SqlType {
        SqlType::new(format!("{}[]", T::sql_type()))
    }
    fn custom_type() -> Option<CustomTypeMeta> {
        T::custom_type()
    }
}

/// Types that may appear as array elements (every non-null scalar except `u8`).
///
/// `Vec<T>` maps to `T[]` for these types, and the array operators
/// (`ArrayOps`) use the bound to find the element type. Derived enums,
/// composites and domains implement it too.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::ArrayElement;
/// # use rooq_doc_schema::*;
///
/// fn array_type<T: ArrayElement>() -> String {
///     <Vec<T> as PgType>::sql_type().to_string()
/// }
/// assert_eq!(array_type::<String>(), "text[]");
/// assert_eq!(array_type::<BookStatus>(), "public.book_status[]");
/// ```
pub trait ArrayElement: PgType {}
macro_rules! array_element { ($($t:ty),*) => { $(impl ArrayElement for $t {})* }; }
array_element!(
    bool,
    i16,
    i32,
    i64,
    f32,
    f64,
    String,
    Decimal,
    Uuid,
    NaiveDate,
    NaiveTime,
    NaiveDateTime,
    DateTime<Utc>,
    serde_json::Value
);

/// Typed JSON documents stored as `jsonb`.
impl<T> PgType for Json<T>
where
    T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
{
    type Base = Json<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<Json<T>>;
    type PathNullability<N: Nullability> = N;
    fn sql_type() -> SqlType {
        SqlType::new("jsonb")
    }
}

/// Marker for the integer types allowed as identity columns: `i16`, `i32`
/// and `i64`, not null.
///
/// The `Entity` derive checks `identity` columns against it, so a wrong type
/// is a compile error.
///
/// # Examples
///
/// ```
/// use rooq::IdentityType;
///
/// fn identity_ok<T: IdentityType>() {}
/// identity_ok::<i64>();
/// // identity_ok::<Option<i64>>(); // error: identity columns must be NOT NULL
/// ```
#[diagnostic::on_unimplemented(
    message = "identity columns must be i16, i32 or i64 and NOT NULL, found `{Self}`"
)]
pub trait IdentityType {}
impl IdentityType for i16 {}
impl IdentityType for i32 {}
impl IdentityType for i64 {}

/// The nullability parameter of a table type: a table reached through an
/// optional path has nullable columns (`BOOK.author().name` is `Option<String>`).
///
/// Implemented by [`NotNull`] and [`Nullable`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::Nullability;
///
/// let _: <NotNull as Nullability>::Apply<String> = String::from("Dune");
/// let _: <Nullable as Nullability>::Apply<String> = None::<String>;
/// ```
pub trait Nullability: Copy + Send + Sync + 'static {
    /// Column type `T` under this nullability.
    type Apply<T: PgType>: PgType;
}

/// Columns keep their declared types: the nullability of tables queried
/// directly.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let title: rooq::Column<String> = BOOK.title;
/// # let _ = title;
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct NotNull;

/// Every column becomes nullable: the nullability of tables reached through
/// an optional to-one path, which may produce no row.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// // `books.author_id` is nullable, so the author's columns are too.
/// let name: rooq::Column<Option<String>> = BOOK.author().name;
/// # let _ = name;
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Nullable;

impl Nullability for NotNull {
    type Apply<T: PgType> = T;
}

impl Nullability for Nullable {
    type Apply<T: PgType> = T::Nullable;
}
