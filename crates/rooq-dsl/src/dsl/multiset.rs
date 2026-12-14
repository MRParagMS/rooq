//! `MULTISET`: the rows of a subquery as a typed, nested collection in each
//! row of the outer query (as in jOOQ).
//!
//! `rooq::dsl::multiset(subquery)` makes a [`Field`] of type
//! `Multiset<Row>`, where `Row` is the subquery's row type: typed tuples (or
//! single values), decoded by position.
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq::dsl::{multiset, select};
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let authors: Vec<(String, Multiset<(String, Decimal)>)> = ctx
//!     .select((AUTHOR.name, multiset(
//!         select((BOOK.title, BOOK.price))
//!             .from(BOOK)
//!             .where_(BOOK.author_id.eq(AUTHOR.id))
//!             .order_by(BOOK.title.asc()),
//!     )))
//!     .from(AUTHOR)
//!     .fetch()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! The conversions [`into_maps`](Field::into_maps),
//! [`into_structs`](Field::into_structs) and [`into_json`](Field::into_json)
//! key each row by alias or column name instead (jOOQ's `intoMaps`,
//! `into(Class)` and `formatJSON`):
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq::dsl::{multiset, select};
//! # use rooq_doc_schema::*;
//! #[derive(Debug, serde::Serialize, serde::Deserialize)]
//! struct BookDto { title: String, cost: Decimal }
//!
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let books = multiset(
//!     select((BOOK.title, BOOK.price.as_("cost"))).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)),
//! );
//! let rows: Vec<(String, Multiset<BookDto>)> = ctx
//!     .select((AUTHOR.name, books.into_structs::<BookDto>()))
//!     .from(AUTHOR)
//!     .fetch()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! The subquery renders as `COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (SELECT
//! <json> …) AS rooq_m(j)), '[]'::jsonb)` and each element decodes with serde. Typed
//! multisets travel as arrays (`[title, price]`) and the conversions as
//! objects (`{"title": …, "cost": …}`), so positional decoding never depends
//! on the key order of a JSON object. `numeric` values travel as text, so
//! `Decimal` keeps its precision. A multiset can contain multisets.
//!
//! Order: the elements follow the subquery's `ORDER BY`. PostgreSQL feeds an
//! aggregate the rows of a sorted subquery in order (`jsonb_agg` can't run as
//! a parallel partial aggregate), which is what jOOQ relies on as well.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use bytes::BytesMut;
use postgres_types::{FromSql, IsNull, Json, ToSql, Type, to_sql_checked};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::expr::{Column, Field, Render, RenderCtx};
use super::list::{Aliased, SelectItem, SelectList};
use crate::dsl::Nullability;
use crate::types::{PgType, SqlType};

/// The rows of a `multiset(…)` subquery. Derefs to `Vec<T>`.
///
/// Stored and transferred as a `jsonb` array; a subquery without rows gives
/// an empty multiset, never NULL. Decode errors don't quote the offending
/// values, which may be personal data.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let books = Multiset(vec![("Dune".to_string(), Decimal::new(999, 2))]);
/// assert_eq!(books.len(), 1);
/// for (title, price) in &books {
///     println!("{title}: {price}");
/// }
/// let v: Vec<(String, Decimal)> = books.into_vec();
/// # let _ = v;
/// ```
#[derive(Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Multiset<T>(pub Vec<T>);

impl<T> Multiset<T> {
    /// The rows as a `Vec`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// let titles = Multiset(vec!["Dune".to_string(), "Emma".to_string()]);
    /// assert_eq!(titles.into_vec(), ["Dune", "Emma"]);
    /// ```
    pub fn into_vec(self) -> Vec<T> {
        self.0
    }
}

impl<T: fmt::Debug> fmt::Debug for Multiset<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T> Deref for Multiset<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T> DerefMut for Multiset<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T> From<Multiset<T>> for Vec<T> {
    fn from(m: Multiset<T>) -> Vec<T> {
        m.0
    }
}

impl<T> IntoIterator for Multiset<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a Multiset<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: PartialEq> PartialEq<Vec<T>> for Multiset<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        &self.0 == other
    }
}

impl<T: PartialEq, const N: usize> PartialEq<[T; N]> for Multiset<T> {
    fn eq(&self, other: &[T; N]) -> bool {
        self.0 == other
    }
}

impl<'a, T: DeserializeOwned> FromSql<'a> for Multiset<T> {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let value = Json::<serde_json::Value>::from_sql(ty, raw)?.0;
        Ok(Multiset(from_json_redacted(value)?))
    }

    fn accepts(ty: &Type) -> bool {
        <Json<Vec<T>> as FromSql>::accepts(ty)
    }
}

impl<T: Serialize + fmt::Debug> ToSql for Multiset<T> {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        Json(&self.0).to_sql(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        <Json<Vec<T>> as ToSql>::accepts(ty)
    }

    to_sql_checked!();
}

impl<T> PgType for Multiset<T>
where
    T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
{
    type Base = Multiset<T>;
    type FkKey = Self;
    fn from_fk_key(k: Self) -> Self {
        k
    }
    type Nullable = Option<Multiset<T>>;
    type PathNullability<N: Nullability> = N;
    fn sql_type() -> SqlType {
        SqlType::new("jsonb")
    }
}

/// A select list that a `multiset(…)` can carry: one expression, or a tuple
/// of expressions, whose row type round-trips through JSON.
///
/// `numeric` and `money` values are rendered as text inside the JSON, so
/// `Decimal` keeps its precision.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::{MultisetList, RenderCtx, Render};
/// # use rooq_doc_schema::*;
///
/// let mut ctx = RenderCtx::new();
/// (BOOK.title, BOOK.price).json().render(&mut ctx);
/// assert_eq!(ctx.sql, "jsonb_build_array(books.title, (books.price)::text)");
/// ```
pub trait MultisetList: SelectList {
    /// One JSON value per row: the expression, or `jsonb_build_array(…)`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{MultisetList, RenderCtx, Render};
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// BOOK.title.json().render(&mut ctx);
    /// assert_eq!(ctx.sql, "books.title");
    /// ```
    fn json(&self) -> Arc<dyn Render>;

    /// One JSON object per row, keyed by the items' aliases or column names:
    /// `jsonb_build_object('id', …, 'name', …)`. An item without alias or
    /// column name is keyed `column1`, `column2`, … by position.
    ///
    /// # Panics
    ///
    /// When two items have the same key (`BOOK.id` and `AUTHOR.id`): alias
    /// one of them with `.as_("…")`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{MultisetList, RenderCtx, Render};
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// (BOOK.title, BOOK.price.as_("cost")).json_object().render(&mut ctx);
    /// assert_eq!(ctx.sql, "jsonb_build_object('title', books.title, 'cost', (books.price)::text)");
    /// ```
    fn json_object(&self) -> Arc<dyn Render>;
}

/// An expression as a JSON-safe value: `numeric` and `money` as text, so
/// they keep their precision.
struct JsonItem {
    inner: Arc<dyn Render>,
    as_text: bool,
}

impl JsonItem {
    fn of<I: SelectItem>(item: &I) -> Arc<dyn Render> {
        let ty = <I::Out as PgType>::sql_type();
        let base = ty.as_str();
        let as_text = !ty.is_array() && (base.starts_with("numeric") || base == "money");
        Arc::new(JsonItem {
            inner: Arc::new(item.clone()),
            as_text,
        })
    }
}

impl Render for JsonItem {
    fn render(&self, ctx: &mut RenderCtx) {
        if self.as_text {
            ctx.push("(");
            self.inner.render(ctx);
            ctx.push(")::text");
        } else {
            self.inner.render(ctx);
        }
    }
}

impl<T: PgType> MultisetList for Column<T> {
    fn json(&self) -> Arc<dyn Render> {
        JsonItem::of(self)
    }
    fn json_object(&self) -> Arc<dyn Render> {
        build_object(vec![(self.key(), JsonItem::of(self))])
    }
}

impl<T: PgType> MultisetList for Field<T> {
    fn json(&self) -> Arc<dyn Render> {
        JsonItem::of(self)
    }
    fn json_object(&self) -> Arc<dyn Render> {
        build_object(vec![(self.key(), JsonItem::of(self))])
    }
}

impl<E: SelectItem + Send + Sync + 'static> MultisetList for Aliased<E> {
    fn json(&self) -> Arc<dyn Render> {
        JsonItem::of(self)
    }
    fn json_object(&self) -> Arc<dyn Render> {
        build_object(vec![(self.key(), JsonItem::of(self))])
    }
}

struct BuildObject(Vec<(String, Arc<dyn Render>)>);

impl Render for BuildObject {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("jsonb_build_object(");
        for (i, (key, item)) in self.0.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            ctx.push(&format!("'{}', ", key.replace('\'', "''")));
            item.render(ctx);
        }
        ctx.push(")");
    }
}

/// Keys: the alias or column name, else `column{n}` by position.
///
/// # Panics
/// When two items have the same key: one would silently replace the other.
fn build_object(items: Vec<(Option<&'static str>, Arc<dyn Render>)>) -> Arc<dyn Render> {
    let mut out: Vec<(String, Arc<dyn Render>)> = Vec::with_capacity(items.len());
    for (i, (key, item)) in items.into_iter().enumerate() {
        let key = key.map_or_else(|| format!("column{}", i + 1), String::from);
        assert!(
            !out.iter().any(|(k, _)| *k == key),
            "two selected items are both named `{key}` in a JSON object; give one a name with .as_(\"…\")"
        );
        out.push((key, item));
    }
    Arc::new(BuildObject(out))
}

struct BuildArray(Vec<Arc<dyn Render>>);

impl Render for BuildArray {
    fn render(&self, ctx: &mut RenderCtx) {
        ctx.push("jsonb_build_array(");
        for (i, item) in self.0.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            item.render(ctx);
        }
        ctx.push(")");
    }
}

macro_rules! tuple_multiset {
    ($($name:ident $idx:tt),+) => {
        impl<$($name: SelectItem),+> MultisetList for ($($name,)+) {
            fn json(&self) -> Arc<dyn Render> {
                Arc::new(BuildArray(vec![$(JsonItem::of(&self.$idx)),+]))
            }
            fn json_object(&self) -> Arc<dyn Render> {
                build_object(vec![$((self.$idx.key(), JsonItem::of(&self.$idx))),+])
            }
        }
    };
}

tuple_multiset!(A 0);
tuple_multiset!(A 0, B 1);
tuple_multiset!(A 0, B 1, C 2);
tuple_multiset!(A 0, B 1, C 2, D 3);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10);
tuple_multiset!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11);

/// The subquery behind a `multiset(…)` field: renders it again with each row
/// as a keyed JSON object, for the conversions.
#[doc(hidden)] pub trait MultisetSource: Send + Sync {
    fn keyed(&self) -> Arc<dyn Render>;
}

/// Conversions of a `multiset(…)` field: its rows by name, keyed by the
/// aliases (`.as_("…")`) or column names. An expression without an alias is
/// keyed `column1`, `column2`, … by position.
///
/// # Panics
///
/// On a field that `multiset(…)` didn't make, and when two selected items
/// have the same key (`BOOK.id` and `AUTHOR.id`): alias one of them.
impl<R> Field<Multiset<R>> {
    fn keyed(&self, what: &str) -> Arc<dyn Render> {
        self.origin()
            .unwrap_or_else(|| panic!("{what} converts a field made by multiset(…)"))
            .keyed()
    }

    /// Each row as a JSON object map, keyed by alias or column name: jOOQ's
    /// `intoMaps()`.
    ///
    /// # Panics
    ///
    /// On a field that `multiset(…)` didn't make, and when two selected items
    /// have the same key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{multiset, select};
    /// # use rooq_doc_schema::*;
    ///
    /// let books = multiset(
    ///     select((BOOK.title, BOOK.price.as_("cost"))).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)),
    /// );
    /// let (sql, _binds) = select((AUTHOR.name, books.into_maps())).from(AUTHOR).render();
    /// assert_eq!(
    ///     sql,
    ///     "SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM \
    ///      (SELECT jsonb_build_object('title', books.title, 'cost', (books.price)::text) \
    ///      FROM public.books WHERE books.author_id = authors.id) AS rooq_m(j)), '[]'::jsonb) \
    ///      FROM public.authors"
    /// );
    /// ```
    pub fn into_maps(&self) -> Field<Multiset<serde_json::Map<String, serde_json::Value>>> {
        Field::from_render(self.keyed("into_maps"))
    }

    /// Each row decoded into `T` by field name with serde: jOOQ's
    /// `into(Class)`. `T` must be `Serialize + Deserialize`.
    ///
    /// # Panics
    ///
    /// On a field that `multiset(…)` didn't make, and when two selected items
    /// have the same key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq::dsl::{multiset, select};
    /// # use rooq_doc_schema::*;
    /// #[derive(Debug, serde::Serialize, serde::Deserialize)]
    /// struct BookDto { title: String, cost: Decimal }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books = multiset(
    ///     select((BOOK.title, BOOK.price.as_("cost"))).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)),
    /// );
    /// let rows: Vec<(String, Multiset<BookDto>)> =
    ///     ctx.select((AUTHOR.name, books.into_structs())).from(AUTHOR).fetch().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn into_structs<T>(&self) -> Field<Multiset<T>>
    where
        T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
    {
        Field::from_render(self.keyed("into_structs"))
    }

    /// The rows as one JSON array of objects: jOOQ's `formatJSON()`, for
    /// `fetch_json` and API responses.
    ///
    /// # Panics
    ///
    /// On a field that `multiset(…)` didn't make, and when two selected items
    /// have the same key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq::dsl::{multiset, select};
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books = multiset(select(BOOK.title).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)));
    /// let rows: Vec<(String, JsonValue)> =
    ///     ctx.select((AUTHOR.name, books.into_json())).from(AUTHOR).fetch().await?;
    /// // [("Ann", [{"title": "Dune"}, …]), …]
    /// # Ok(())
    /// # }
    /// ```
    pub fn into_json(&self) -> Field<serde_json::Value> {
        Field::from_render(self.keyed("into_json"))
    }
}

/// Decodes `T` from a JSON value without row data in the error. serde's
/// messages quote the offending value (`invalid type: string "ann@…",
/// expected i64`), which may be personal or decrypted data, and decode errors
/// end up in logs. The kind of mismatch, the expected type and field
/// names are kept; values are replaced with `[redacted]`.
#[doc(hidden)] pub fn from_json_redacted<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, String> {
    T::deserialize(value).map_err(|e| redact_serde_message(&e.to_string()))
}

fn redact_serde_message(msg: &str) -> String {
    // `invalid type: <value>, expected <type>`: the value goes.
    for prefix in ["invalid type: ", "invalid value: ", "unknown variant "] {
        if let Some(rest) = msg.strip_prefix(prefix) {
            let expected = rest.find(", expected").map_or("", |i| &rest[i..]);
            return format!("{prefix}[redacted]{expected}");
        }
    }
    // Field names and lengths describe the shape, not the data.
    if ["missing field ", "unknown field ", "duplicate field ", "invalid length "]
        .iter()
        .any(|p| msg.starts_with(p))
    {
        return msg.to_string();
    }
    // Messages of custom `Deserialize` impls may quote the input too.
    "the JSON value does not match the target type (details redacted)".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, Debug)]
    #[allow(dead_code)]
    struct Dto {
        id: i64,
        kind: Kind,
    }

    #[derive(Deserialize, Debug)]
    enum Kind {
        A,
    }

    #[test]
    fn decode_errors_hide_values() {
        let err = from_json_redacted::<Dto>(json!({"id": "ann@example.com", "kind": "A"})).unwrap_err();
        assert_eq!(err, "invalid type: [redacted], expected i64");
        let err = from_json_redacted::<Dto>(json!({"id": 1, "kind": "secret-variant"})).unwrap_err();
        assert!(err.starts_with("unknown variant [redacted], expected"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        let err = from_json_redacted::<Dto>(json!({"id": 1})).unwrap_err();
        assert_eq!(err, "missing field `kind`");
        let err = from_json_redacted::<Vec<(i64,)>>(json!([["x@y.z"]])).unwrap_err();
        assert!(!err.contains("x@y.z"), "{err}");
        let err = from_json_redacted::<chrono::DateTime<chrono::Utc>>(json!("ann@example.com")).unwrap_err();
        assert!(!err.contains("ann"), "{err}");
    }
}
