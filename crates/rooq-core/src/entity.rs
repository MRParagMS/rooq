//! The traits `#[derive(Entity)]` implements, and the compile-time checks it
//! emits.
//!
//! You rarely implement these traits by hand: `#[derive(Entity)]` generates
//! [`Entity`] for your struct, plus the insert shape ([`NewRow`]), the patch
//! shape ([`PatchRow`]) and, for composite keys, the key type ([`KeyValue`]).
//! `rooq::schema!` implements [`Registered`] for every entity it lists.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq_doc_schema::*;
//!
//! // The derive fills in the associated items.
//! assert_eq!(Book::META.table, "books");
//! let key: <Book as Entity>::Key = 42_i64;
//! assert_eq!(*Book::reference(key).key(), 42);
//! ```

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use postgres_types::ToSql;
use rust_decimal::Decimal;
use tokio_postgres::Row;
use uuid::Uuid;


use crate::dsl::{Bind, Nullability, Table};
use crate::error::Result;
use crate::meta::EntityMeta;
use crate::types::{IdentityType, PgType};

/// A Rust struct that maps a table.
///
/// Implemented by `#[derive(Entity)]` (and `#[derive(View)]`); your struct is
/// the row type, so a fetched row is a plain value of it. Besides this impl,
/// the derive generates the typed table (`BookTable`, with the constant
/// `BOOK`), the updatable record (`BookRecord`), the insert shape (`NewBook`)
/// and the patch shape (`BookPatch`), which the associated types below name.
///
/// Every entity must also be listed in a `rooq::schema!`; otherwise the
/// derive's [`Registered`] check fails to compile.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// fn table_name<E: Entity>() -> &'static str {
///     E::META.table
/// }
///
/// assert_eq!(table_name::<Author>(), "authors");
/// assert_eq!(table_name::<Book>(), "books");
/// ```
pub trait Entity: Sized + Send + Sync + 'static {
    /// The generated table type (`BookTable<N>`).
    ///
    /// `N` is the nullability of the table's columns: [`NotNull`] for the
    /// table itself, `Nullable` when it is reached through an optional path
    /// (a nullable foreign key or a to-many join).
    ///
    /// [`NotNull`]: crate::dsl::NotNull
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// // `BOOK` is the table constant; its type is `<Book as Entity>::TableOf<NotNull>`.
    /// let books: <Book as Entity>::TableOf<NotNull> = BOOK;
    /// let (sql, _) = rooq::dsl::select(books.title).from(books).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books");
    /// ```
    type TableOf<N: Nullability>: Table<Entity = Self>;
    /// The generated updatable record (`BookRecord`): the row plus change
    /// tracking, with `store()`, `delete()` and `refresh()`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book: <Book as Entity>::Record = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_title("Dune Messiah");
    /// book.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    type Record: Send + 'static;
    /// The primary-key type: the field type for a single-column key, a
    /// generated `BookKey` struct (or the `#[derive(EntityKey)]` type) for a
    /// composite key, or `()` for an entity without a primary key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let key: <Book as Entity>::Key = 42_i64;
    /// let r: Ref<Book> = Ref::new(key);
    /// assert_eq!(*r.key(), 42);
    /// ```
    type Key: KeyValue;
    /// The generated insert shape (`NewBook`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let columns = <<Book as Entity>::New as rooq::NewRow>::insert_columns();
    /// assert!(columns.contains(&"title"));
    /// assert!(!columns.contains(&"id")); // identity always: never written
    /// ```
    type New: NewRow<Entity = Self>;
    /// The generated partial-update shape (`BookPatch`).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let patch = <Book as Entity>::Patch::default();
    /// assert!(rooq::PatchRow::changes(&patch).is_empty());
    /// ```
    type Patch: PatchRow<Entity = Self>;

    /// The entity's static metadata: table, columns, constraints, indexes,
    /// relations and table options. Migrations, DDL rendering and the query
    /// executor all read it.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let meta = Book::META;
    /// assert_eq!(meta.qualified_name(), "public.books");
    /// assert_eq!(meta.primary_key(), &["id"]);
    /// assert_eq!(meta.version_column().map(|c| c.name), Some("version"));
    /// ```
    const META: &'static EntityMeta;

    /// The oldest PostgreSQL major version that supports every feature the
    /// entity uses. `schema!` checks it against its `pg_version` at compile
    /// time.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert!(Book::MIN_PG_VERSION <= 18);
    /// ```
    const MIN_PG_VERSION: u32;

    /// Decodes the entity from `row`, reading the columns of `META.columns`
    /// in order, starting at column index `start`.
    ///
    /// `Rel` fields come back not loaded.
    ///
    /// # Errors
    ///
    /// Returns an error when a column can't be decoded into its field type
    /// (wrong type, unexpected `NULL`, failed conversion or decryption).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// /// Decodes a row whose first columns are `books.*`.
    /// fn decode(row: &tokio_postgres::Row) -> rooq::Result<Book> {
    ///     Book::from_row(row, 0)
    /// }
    /// ```
    fn from_row(row: &Row, start: usize) -> Result<Self>;

    /// The value of the `idx`-th column of `META.columns`, borrowed from the
    /// struct.
    ///
    /// # Panics
    ///
    /// Panics if `idx` is out of range.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    /// # let book = Book {
    /// #     id: 7, isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Decimal::new(999, 2), status: BookStatus::Published, tags: vec![],
    /// #     version: 0, created_at: Utc::now(), author: Rel::new(), genres: Rel::new(),
    /// # };
    ///
    /// let idx = Book::META.column_index("title").unwrap();
    /// assert_eq!(format!("{:?}", book.column_value(idx)), r#""Dune""#);
    /// ```
    fn column_value(&self, idx: usize) -> &(dyn ToSql + Sync);

    /// The primary key of this row.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    /// # let book = Book {
    /// #     id: 7, isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Decimal::new(999, 2), status: BookStatus::Published, tags: vec![],
    /// #     version: 0, created_at: Utc::now(), author: Rel::new(), genres: Rel::new(),
    /// # };
    ///
    /// assert_eq!(book.key(), 7);
    /// ```
    fn key(&self) -> Self::Key;

    /// An owned copy of the `idx`-th column's value, as a bind parameter.
    ///
    /// Encrypted columns are encrypted here, so the bind holds ciphertext.
    ///
    /// # Panics
    ///
    /// Panics if `idx` is out of range, or if encrypting the value fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    /// # let book = Book {
    /// #     id: 7, isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Decimal::new(999, 2), status: BookStatus::Published, tags: vec![],
    /// #     version: 0, created_at: Utc::now(), author: Rel::new(), genres: Rel::new(),
    /// # };
    ///
    /// let idx = Book::META.column_index("isbn").unwrap();
    /// let bind = book.column_bind(idx);
    /// assert_eq!(format!("{bind:?}"), r#""978-0441013593""#);
    /// ```
    fn column_bind(&self, idx: usize) -> Bind;

    /// The `idx`-th column serialised as JSON, for `jsonb(update = "paths")`
    /// columns, whose updates are computed per JSON path; `None` for every
    /// other column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    /// # let book = Book {
    /// #     id: 7, isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Decimal::new(999, 2), status: BookStatus::Published, tags: vec![],
    /// #     version: 0, created_at: Utc::now(), author: Rel::new(), genres: Rel::new(),
    /// # };
    ///
    /// // `books` has no jsonb columns.
    /// assert!(book.column_json(0).is_none());
    /// ```
    fn column_json(&self, _idx: usize) -> Option<serde_json::Value> {
        None
    }

    /// Moves the `Rel` fields from `old` to `new`, leaving `old`'s not
    /// loaded. Used after a refresh re-reads the column values, so loaded
    /// relations survive it. Generated; entities without relations do
    /// nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    /// # let book = Book {
    /// #     id: 7, isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Decimal::new(999, 2), status: BookStatus::Published, tags: vec![],
    /// #     version: 0, created_at: Utc::now(), author: Rel::new(), genres: Rel::new(),
    /// # };
    ///
    /// let mut old = book.clone();
    /// old.author.set(None); // loaded: the book has no author
    /// let mut fresh = book.clone();
    /// Book::carry_relations(&mut old, &mut fresh);
    /// assert!(fresh.author.is_loaded());
    /// assert!(!old.author.is_loaded());
    /// ```
    fn carry_relations(_old: &mut Self, _new: &mut Self) {}

    /// The relations marked `fetch = "always"`, each an
    /// `Arc<dyn rooq_exec::Load<Self>>`. Generated; `rooq-exec` reads them
    /// back, so this crate doesn't need the executor's types.
    #[doc(hidden)]
    fn __eager_loads() -> Vec<Box<dyn std::any::Any + Send + Sync>> {
        Vec::new()
    }

    /// Wraps a `rooq_exec::RecordState<Self>` in [`Entity::Record`]. Generated
    /// (`rooq_exec::__private::record_from`).
    #[doc(hidden)]
    fn __record(state: Box<dyn std::any::Any + Send>) -> Self::Record;
}

/// A primary-key value: one bind per key column, in key order.
///
/// Implemented for the built-in scalar types that can be keys (`i16`, `i32`,
/// `i64`, `String`, `Uuid`, `Decimal`, dates and times, …), for `()` (no
/// key), for `#[derive(PgEnum)]` and `#[derive(PgDomain)]` types, and for the
/// composite key types `#[derive(Entity)]` and `#[derive(EntityKey)]`
/// generate. Implement it for your own single-column key type with
/// [`impl_key_value!`](crate::impl_key_value).
///
/// # Examples
///
/// ```
/// use rooq::KeyValue;
///
/// let key = 42_i64;
/// assert_eq!(key.key_values().len(), 1);
/// assert_eq!(key.into_parts(), (42,));
/// ```
pub trait KeyValue: Clone + std::fmt::Debug + Send + Sync + 'static {
    /// The key's column values, borrowed, one per key column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::KeyValue;
    ///
    /// let values = "ISBN-1".to_string().key_values().len();
    /// assert_eq!(values, 1);
    /// assert!(().key_values().is_empty());
    /// ```
    fn key_values(&self) -> Vec<&(dyn ToSql + Sync)>;
    /// Owned binds, one per key column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::KeyValue;
    ///
    /// let binds = 42_i64.key_binds();
    /// assert_eq!(format!("{:?}", binds[0]), "42");
    /// ```
    fn key_binds(&self) -> Vec<Bind>;
    /// The key columns as a tuple (`(i64,)`, `(i64, i32)`), for setting
    /// foreign-key fields.
    type Parts;
    /// Splits the key into [`Parts`](KeyValue::Parts).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::KeyValue;
    ///
    /// let (id,) = 42_i64.into_parts();
    /// assert_eq!(id, 42);
    /// ```
    fn into_parts(self) -> Self::Parts;
}

impl KeyValue for () {
    type Parts = ();
    fn key_values(&self) -> Vec<&(dyn ToSql + Sync)> {
        Vec::new()
    }
    fn key_binds(&self) -> Vec<Bind> {
        Vec::new()
    }
    fn into_parts(self) {}
}

/// Implements [`KeyValue`] for single-column key types.
///
/// Used for the built-in types and by `#[derive(PgEnum)]` and
/// `#[derive(PgDomain)]`. Call it for a custom column type (one that
/// implements `ToSql`, `Clone` and `Debug`) that should be usable as a
/// primary key; the type's [`Parts`](KeyValue::Parts) is the one-element
/// tuple `(T,)`.
///
/// # Examples
///
/// ```
/// use rooq::KeyValue;
///
/// #[derive(Clone, Debug, PartialEq)]
/// pub struct Sku(String);
/// # impl rooq::ToSql for Sku {
/// #     fn to_sql(
/// #         &self,
/// #         ty: &postgres_types::Type,
/// #         out: &mut bytes::BytesMut,
/// #     ) -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
/// #         self.0.to_sql(ty, out)
/// #     }
/// #     fn accepts(ty: &postgres_types::Type) -> bool {
/// #         <String as rooq::ToSql>::accepts(ty)
/// #     }
/// #     postgres_types::to_sql_checked!();
/// # }
/// // (`impl ToSql for Sku` hidden)
///
/// rooq::impl_key_value!(Sku);
///
/// assert_eq!(Sku("A-1".into()).into_parts(), (Sku("A-1".into()),));
/// ```
#[macro_export]
macro_rules! impl_key_value {
    ($($t:ty),* $(,)?) => {$(
        impl $crate::entity::KeyValue for $t {
            fn key_values(&self) -> ::std::vec::Vec<&(dyn $crate::__private::ToSql + ::std::marker::Sync)> {
                ::std::vec![self]
            }
            fn key_binds(&self) -> ::std::vec::Vec<$crate::dsl::Bind> {
                ::std::vec![::std::sync::Arc::new(::core::clone::Clone::clone(self))]
            }
            type Parts = ($t,);
            fn into_parts(self) -> ($t,) {
                (self,)
            }
        }
    )*};
}

impl_key_value!(
    bool,
    i16,
    i32,
    i64,
    String,
    Decimal,
    Uuid,
    NaiveDate,
    NaiveTime,
    NaiveDateTime,
    DateTime<Utc>
);

/// A value that may be left to the column's `DEFAULT` on insert.
///
/// The generated insert shape (`NewBook`) uses it for every column that has a
/// default, an identity or a version counter: [`Default`](Defaultable::Default)
/// renders `DEFAULT` in the `INSERT`, [`Value`](Defaultable::Value) binds the
/// value. `From<T>` makes `value.into()` work.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// let price: Defaultable<Decimal> = Decimal::new(1999, 2).into();
/// assert_eq!(price, Defaultable::Value(Decimal::new(1999, 2)));
/// assert_eq!(Defaultable::<Decimal>::default(), Defaultable::Default);
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Defaultable<T> {
    /// Leave the column to its `DEFAULT` expression.
    #[default]
    Default,
    /// Insert this value.
    Value(T),
}

impl<T> From<T> for Defaultable<T> {
    fn from(v: T) -> Self {
        Defaultable::Value(v)
    }
}

impl<T: ToSql + Sync> Defaultable<T> {
    /// The value as a bind parameter; `None` for
    /// [`Default`](Defaultable::Default), which renders `DEFAULT`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// assert!(Defaultable::<i32>::Default.as_bind().is_none());
    /// assert!(Defaultable::Value(3).as_bind().is_some());
    /// ```
    pub fn as_bind(&self) -> Option<&(dyn ToSql + Sync)> {
        match self {
            Defaultable::Default => None,
            Defaultable::Value(v) => Some(v),
        }
    }
}

/// The generated insert shape (`NewBook`).
///
/// `#[derive(Entity)]` generates a `New<Entity>` struct with one field per
/// writable column (identity-always and generated columns are left out).
/// Columns with a default, an identity or a version counter are
/// [`Defaultable`] fields, which can be left to the database. Pass it to
/// `ctx.insert_new(…)`.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext, new_genre: NewGenre) -> rooq::Result<()> {
/// let genre = ctx.insert_new(new_genre).await?; // INSERT … RETURNING
/// println!("inserted genre {}", genre.id);
/// # Ok(())
/// # }
/// ```
pub trait NewRow: Send + Sync {
    /// The entity this shape inserts.
    type Entity: Entity;
    /// The columns an insert may write, in `META.columns` order.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::NewRow;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(NewGenre::insert_columns(), &["name"]);
    /// ```
    fn insert_columns() -> &'static [&'static str];
    /// One value per insert column; `None` means `DEFAULT`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::NewRow;
    /// use rooq_doc_schema::*;
    ///
    /// let new = NewGenre { name: "Science fiction".into() };
    /// assert_eq!(new.values().len(), NewGenre::insert_columns().len());
    /// ```
    fn values(&self) -> Vec<Option<&(dyn ToSql + Sync)>>;
}

/// The generated partial-update shape (`BookPatch`).
///
/// `#[derive(Entity)]` generates a `<Entity>Patch` struct with an `Option`
/// field per writable column; the fields that are `Some` become the `SET`
/// list of an `UPDATE`.
///
/// # Examples
///
/// ```
/// use rooq::PatchRow;
/// use rooq_doc_schema::*;
///
/// let patch = BookPatch { title: Some("Dune Messiah".into()), ..Default::default() };
/// let columns: Vec<_> = patch.changes().into_iter().map(|(c, _)| c).collect();
/// assert_eq!(columns, ["title"]);
/// ```
pub trait PatchRow: Send + Sync {
    /// The entity this shape updates.
    type Entity: Entity;
    /// `(column, value)` for every field that is set.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::PatchRow;
    /// use rooq_doc_schema::*;
    ///
    /// assert!(GenrePatch::default().changes().is_empty());
    /// ```
    fn changes(&self) -> Vec<(&'static str, &(dyn ToSql + Sync))>;
}

/// Implemented by `schema!` for every listed entity.
///
/// `#[derive(Entity)]` asserts it, so an entity that no `rooq::schema!`
/// lists fails to compile: such an entity would silently lose its table in
/// migrations.
///
/// # Examples
///
/// ```
/// use rooq::Registered;
/// use rooq_doc_schema::*;
///
/// // `AppSchema` lists Author, Book and Genre.
/// let tables: Vec<_> = Book::schema_entities().iter().map(|m| m.table).collect();
/// assert!(tables.contains(&"authors"));
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not listed in any `rooq::schema!`",
    label = "add `{Self}` to `entities = [...]` in `rooq::schema!`",
    note = "an entity missing from schema! would silently lose its table in migrations"
)]
pub trait Registered {
    /// The entities of the schema that registers this one (generated by
    /// `schema!`), views included.
    fn schema_entities() -> Vec<&'static crate::meta::EntityMeta> {
        Vec::new()
    }
}

/// Checks a foreign-key column type against the referenced key type.
///
/// `#[derive(Entity)]` asserts it for every `references = …` field, so a
/// foreign key whose type can't hold the target's key is a compile error.
/// A column type `F` is compatible with key `K` when `F`'s `PgType::FkKey`
/// is `K`: `i64` and `Option<i64>` hold an `i64` key, and `Ref<Author>` and
/// `Option<Ref<Author>>` hold `Author`'s key.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::FkCompatible;
/// use rooq_doc_schema::*;
///
/// fn assert_fk<F: FkCompatible<K>, K>() {}
///
/// assert_fk::<Option<i64>, <Author as Entity>::Key>(); // Book::author_id
/// assert_fk::<Option<Ref<Author>>, <Author as Entity>::Key>();
/// ```
#[diagnostic::on_unimplemented(
    message = "foreign key column type `{Self}` must match the referenced key type `{K}`",
    label = "incompatible foreign key"
)]
pub trait FkCompatible<K> {}
/// `i64` and `Option<i64>` hold an `i64` key; `Option<Ref<Author>>` holds
/// `Author::Key`.
impl<F: PgType> FkCompatible<F::FkKey> for F {}

/// A `Ref<E>` or `Option<Ref<E>>` column type that names entity `E`.
///
/// `#[derive(Entity)]` asserts it for `Ref` foreign-key fields, so
/// `#[rooq(references = Author)] author_id: Ref<Genre>` doesn't compile.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// fn assert_ref<F: rooq_core::entity::RefOf<E>, E>() {}
///
/// assert_ref::<Ref<Author>, Author>();
/// assert_ref::<Option<Ref<Author>>, Author>();
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` doesn't reference `{E}`: a Ref field's target must be the `references = …` entity",
    label = "Ref to the wrong entity"
)]
pub trait RefOf<E> {}
impl<E: Entity> RefOf<E> for crate::rel::Ref<E> {}
impl<E: Entity> RefOf<E> for Option<crate::rel::Ref<E>> {}

#[doc(hidden)]
pub const fn assert_ref_target<F: RefOf<E>, E>() {}

#[doc(hidden)]
pub const fn assert_registered<T: Registered>() {}

#[doc(hidden)]
pub const fn assert_fk_compatible<F: FkCompatible<K>, K>() {}

#[doc(hidden)]
pub const fn assert_identity<T: IdentityType>() {}

#[doc(hidden)]
pub const fn assert_entity<T: Entity>() {}

#[doc(hidden)]
pub const fn assert_pg_type<T: PgType>() {}

/// Converts a referenced key into a foreign-key field value (`i64` into
/// `Option<i64>`, `Defaultable<i64>`, `Ref<Author>` …).
///
/// Used by the generated relation setters (`book.set_author(…)`), which
/// write the target's key into the foreign-key field.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_core::entity::FromKey;
///
/// let fk: Option<i64> = FromKey::from_key(42_i64);
/// assert_eq!(fk, Some(42));
/// let fk: Defaultable<i64> = FromKey::from_key(42_i64);
/// assert_eq!(fk, Defaultable::Value(42));
/// ```
pub trait FromKey<K> {
    /// Builds the field value from the referenced key.
    fn from_key(key: K) -> Self;
}
impl<F: PgType> FromKey<F::FkKey> for F {
    fn from_key(key: F::FkKey) -> Self {
        F::from_fk_key(key)
    }
}
impl<F: PgType> FromKey<F::FkKey> for Defaultable<F> {
    fn from_key(key: F::FkKey) -> Self {
        Defaultable::Value(F::from_fk_key(key))
    }
}

#[doc(hidden)]
pub const fn field_nullable<C, F: PgType>(_field: fn(&C) -> &F) -> bool {
    F::NULLABLE
}

/// `mapped_by = Book::author_id`: the field exists and can hold `P`'s key.
#[doc(hidden)]
pub const fn assert_mapped_by<C: Entity, P: Entity, F: FkCompatible<P::Key>>(_field: fn(&C) -> &F) {
}

/// The `Rel` cardinality agrees with the join column's nullability.
#[doc(hidden)]
pub const fn rel_optional<T: crate::rel::RelTarget>() -> bool {
    T::OPTIONAL
}

// Keys of the `rooq-types` value types.
use crate::pgtypes::{PgInterval, PgMoney, PgRange, RangeSubtype};
use std::net::IpAddr;

crate::impl_key_value!(PgInterval, PgMoney, IpAddr, u32);

impl<T: RangeSubtype + Send + Sync + 'static> crate::entity::KeyValue for PgRange<T> {
    fn key_values(&self) -> Vec<&(dyn ToSql + Sync)> {
        vec![self]
    }
    fn key_binds(&self) -> Vec<crate::dsl::Bind> {
        vec![std::sync::Arc::new(self.clone())]
    }
    type Parts = (PgRange<T>,);
    fn into_parts(self) -> (PgRange<T>,) {
        (self,)
    }
}
