//! Relationships: [`Rel<T>`](Rel) fields, [`Ref<T>`](Ref) references and
//! relation metadata ([`RelationMeta`]).
//!
//! Loading never happens on field access. A relation is filled by an explicit
//! `.load(Author::books)` on a query, by `ctx.load(&mut authors, Author::books)`,
//! or for `fetch = "always"` relations whenever the owner is fetched. Each
//! load is one statement for all parents: the parent keys are bound as arrays
//! and numbered with `unnest(…) WITH ORDINALITY`, so rows come back already
//! grouped by parent.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! // Two statements: the authors, then the books of all of them.
//! let authors = ctx.select_from(AUTHOR).load(Author::books).fetch().await?;
//! for author in &authors {
//!     println!("{}: {} books", author.name, author.books.get()?.len());
//! }
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::array::BindArray;
use crate::dsl::{Bind, RenderCtx};
use crate::entity::{Entity, KeyValue};
use crate::error::{Error, Result};
use crate::ident::quote_ident;
use crate::meta::{ConstraintKind, EntityMeta};

/// A boxed, `Send` future, as returned by object-safe async trait methods.
///
/// # Examples
///
/// ```
/// use rooq_core::rel::BoxFuture;
///
/// fn answer() -> BoxFuture<'static, u32> {
///     Box::pin(async { 42 })
/// }
/// # let _ = answer();
/// ```
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Rel<T>
// ---------------------------------------------------------------------------

/// Related data that is loaded only on request. Never a column.
///
/// A `Rel<T>` field carries a relation attribute (`many_to_one`,
/// `one_to_one`, `one_to_many`, `many_to_many` or `element_collection`); `T`
/// gives the cardinality: `E` (exactly one), `Option<E>` (zero or one),
/// `Vec<E>` (many) or `BTreeMap<K, E>` (many, keyed by `map_key`). See
/// [`RelTarget`].
///
/// Reading never runs a query: [`get`](Rel::get) returns an error naming the
/// relation when it wasn't loaded, [`loaded`](Rel::loaded) returns `None`.
/// A loaded value serializes as the value and a relation that isn't loaded
/// as `null`; deserializing `null` or a missing field gives a relation that
/// isn't loaded.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let mut books: Rel<Vec<Book>> = Rel::not_loaded("Author::books");
/// assert!(books.get().is_err());
///
/// books.set(Vec::new());
/// assert_eq!(books.get().unwrap().len(), 0);
/// ```
pub struct Rel<T> {
    value: Option<Box<T>>,
    partial: bool,
    name: &'static str,
}

impl<T> Rel<T> {
    /// A relation that isn't loaded. Same as `Rel::default()`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let author: Rel<Option<Author>> = Rel::new();
    /// assert!(!author.is_loaded());
    /// ```
    pub const fn new() -> Self {
        Rel {
            value: None,
            partial: false,
            name: "",
        }
    }

    /// A relation that isn't loaded, remembering the relation's name
    /// (`"Author::books"`) for error messages. Rows fetched by Rooq start
    /// in this state.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let books: Rel<Vec<Book>> = Rel::not_loaded("Author::books");
    /// let err = books.get().unwrap_err();
    /// assert!(err.to_string().contains("Author::books"));
    /// ```
    pub const fn not_loaded(name: &'static str) -> Self {
        Rel {
            value: None,
            partial: false,
            name,
        }
    }

    /// A loaded, complete value.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let books: Rel<Vec<Book>> = Rel::from_value(Vec::new());
    /// assert!(books.is_loaded() && !books.is_partial());
    /// ```
    pub fn from_value(value: T) -> Self {
        Rel {
            value: Some(Box::new(value)),
            partial: false,
            name: "",
        }
    }

    /// The loaded value.
    ///
    /// # Errors
    ///
    /// Returns `Error::NotLoaded`, naming the relation, when the relation
    /// wasn't loaded.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let books = ctx.select_from(BOOK).load(Book::author).fetch().await?;
    /// for book in &books {
    ///     let author = book.author.get()?.as_ref().map(|a| a.name.as_str());
    ///     println!("{}: {}", book.title, author.unwrap_or("anonymous"));
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn get(&self) -> Result<&T> {
        self.value.as_deref().ok_or_else(|| self.not_loaded_error())
    }

    /// The loaded value, mutably.
    ///
    /// # Errors
    ///
    /// Returns `Error::NotLoaded`, naming the relation, when the relation
    /// wasn't loaded.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let mut genres: Rel<Vec<Genre>> = Rel::from_value(Vec::new());
    /// genres.get_mut()?.push(Genre { id: 1, name: "Fantasy".into() });
    /// assert_eq!(genres.get()?.len(), 1);
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn get_mut(&mut self) -> Result<&mut T> {
        let err = self.not_loaded_error();
        self.value.as_deref_mut().ok_or(err)
    }

    /// The loaded value, if any.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let genres: Rel<Vec<Genre>> = Rel::new();
    /// assert!(genres.loaded().is_none());
    /// ```
    pub fn loaded(&self) -> Option<&T> {
        self.value.as_deref()
    }

    /// Whether a value is loaded (complete or partial).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let mut genres: Rel<Vec<Genre>> = Rel::new();
    /// assert!(!genres.is_loaded());
    /// genres.set(Vec::new());
    /// assert!(genres.is_loaded());
    /// ```
    pub fn is_loaded(&self) -> bool {
        self.value.is_some()
    }

    /// Whether the value was loaded with a filter
    /// (`.load(Author::books.filter(…))`): it is not the full set, so
    /// `ctx.save(…).relations(…)` refuses it.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let books: Rel<Vec<Book>> = Rel::from_value(Vec::new());
    /// assert!(!books.is_partial());
    /// ```
    pub fn is_partial(&self) -> bool {
        self.partial
    }

    /// Replaces the value and marks it complete.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let mut author: Rel<Option<Author>> = Rel::new();
    /// author.set(None); // loaded: the book has no author
    /// assert_eq!(author.get().unwrap(), &None);
    /// ```
    pub fn set(&mut self, value: T) {
        self.value = Some(Box::new(value));
        self.partial = false;
    }

    #[doc(hidden)] pub fn set_loaded(&mut self, value: T, partial: bool) {
        self.value = Some(Box::new(value));
        self.partial = partial;
    }

    /// Drops the value: the relation is no longer loaded.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let mut genres: Rel<Vec<Genre>> = Rel::from_value(Vec::new());
    /// genres.reset();
    /// assert!(!genres.is_loaded());
    /// ```
    pub fn reset(&mut self) {
        self.value = None;
        self.partial = false;
    }

    /// Takes the value out, leaving the relation not loaded.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let mut genres: Rel<Vec<Genre>> = Rel::from_value(vec![Genre { id: 1, name: "Fantasy".into() }]);
    /// let taken = genres.take().unwrap();
    /// assert_eq!(taken.len(), 1);
    /// assert!(!genres.is_loaded());
    /// ```
    pub fn take(&mut self) -> Option<T> {
        self.partial = false;
        self.value.take().map(|b| *b)
    }

    /// The value, if loaded, consuming the relation.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let genres: Rel<Vec<Genre>> = Rel::from_value(Vec::new());
    /// assert_eq!(genres.into_inner(), Some(Vec::new()));
    /// ```
    pub fn into_inner(self) -> Option<T> {
        self.value.map(|b| *b)
    }

    fn not_loaded_error(&self) -> Error {
        let relation = if self.name.is_empty() {
            std::any::type_name::<T>().to_string()
        } else {
            self.name.to_string()
        };
        Error::NotLoaded { relation }
    }
}

impl<T> Default for Rel<T> {
    fn default() -> Self {
        Rel::new()
    }
}

impl<T: Clone> Clone for Rel<T> {
    fn clone(&self) -> Self {
        Rel {
            value: self.value.clone(),
            partial: self.partial,
            name: self.name,
        }
    }
}

impl<T: PartialEq> PartialEq for Rel<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value && self.partial == other.partial
    }
}

impl<T: fmt::Debug> fmt::Debug for Rel<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.value, self.partial) {
            (None, _) => f.write_str("NotLoaded"),
            (Some(v), false) => f.debug_tuple("Loaded").field(v).finish(),
            (Some(v), true) => f.debug_tuple("Partial").field(v).finish(),
        }
    }
}

/// A loaded value serialises as the value, a relation that isn't loaded as
/// `null`.
impl<T: Serialize> Serialize for Rel<T> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.value.as_deref().serialize(s)
    }
}

/// A missing value or `null` becomes `NotLoaded`.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Rel<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(d)? {
            Some(v) => Rel::from_value(v),
            None => Rel::new(),
        })
    }
}

/// The cardinality of a `Rel<T>` field: `E`, `Option<E>`, `Vec<E>` or
/// `BTreeMap<K, E>`.
///
/// The derive checks the cardinality against the schema: a `many_to_one`
/// over a nullable foreign key must be `Rel<Option<E>>`, a to-many relation
/// `Rel<Vec<E>>` (or a `BTreeMap` with `map_key`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::RelTarget;
/// use rooq_doc_schema::*;
///
/// assert!(!<Option<Author> as RelTarget>::MANY);
/// assert!(<Option<Author> as RelTarget>::OPTIONAL);
/// assert!(<Vec<Book> as RelTarget>::MANY);
/// ```
pub trait RelTarget: Sized + Send + Sync + 'static {
    /// The related entity.
    type Item: Entity;
    /// Whether the relation holds any number of rows.
    const MANY: bool;
    /// Whether the relation may hold no row.
    const OPTIONAL: bool;
    /// Builds the value from the related rows.
    ///
    /// # Errors
    ///
    /// Returns `Err(n)` when the `n` rows don't fit the cardinality: not
    /// exactly one row for `E`, more than one for `Option<E>`, or two rows
    /// with the same map key for `BTreeMap<K, E>`.
    ///
    /// # Panics
    ///
    /// The `BTreeMap` impl panics if `rel` has no `map_key` extractor, or if
    /// the extractor returns another key type than `K`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::RelTarget;
    /// use rooq_doc_schema::*;
    ///
    /// let rel = Book::META.relations.iter().find(|r| r.name == "Book::author").unwrap();
    /// let none = <Option<Author> as RelTarget>::from_items(Vec::new(), rel);
    /// assert_eq!(none, Ok(None));
    /// ```
    fn from_items(
        items: Vec<Self::Item>,
        rel: &'static RelationMeta,
    ) -> std::result::Result<Self, usize>;
    /// The related rows, borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::RelTarget;
    /// use rooq_doc_schema::*;
    ///
    /// let genres = vec![Genre { id: 1, name: "Fantasy".into() }];
    /// assert_eq!(genres.items().len(), 1);
    /// ```
    fn items(&self) -> Vec<&Self::Item>;
    /// The related rows, mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::RelTarget;
    /// use rooq_doc_schema::*;
    ///
    /// let mut genres = vec![Genre { id: 1, name: "fantasy".into() }];
    /// for g in genres.items_mut() {
    ///     g.name = g.name.to_uppercase();
    /// }
    /// assert_eq!(genres[0].name, "FANTASY");
    /// ```
    fn items_mut(&mut self) -> Vec<&mut Self::Item>;
}

impl<E: Entity> RelTarget for E {
    type Item = E;
    const MANY: bool = false;
    const OPTIONAL: bool = false;
    fn from_items(mut items: Vec<E>, _: &'static RelationMeta) -> std::result::Result<Self, usize> {
        if items.len() == 1 {
            Ok(items.remove(0))
        } else {
            Err(items.len())
        }
    }
    fn items(&self) -> Vec<&E> {
        vec![self]
    }
    fn items_mut(&mut self) -> Vec<&mut E> {
        vec![self]
    }
}

impl<E: Entity> RelTarget for Option<E> {
    type Item = E;
    const MANY: bool = false;
    const OPTIONAL: bool = true;
    fn from_items(mut items: Vec<E>, _: &'static RelationMeta) -> std::result::Result<Self, usize> {
        match items.len() {
            0 => Ok(None),
            1 => Ok(Some(items.remove(0))),
            n => Err(n),
        }
    }
    fn items(&self) -> Vec<&E> {
        self.iter().collect()
    }
    fn items_mut(&mut self) -> Vec<&mut E> {
        self.iter_mut().collect()
    }
}

impl<E: Entity> RelTarget for Vec<E> {
    type Item = E;
    const MANY: bool = true;
    const OPTIONAL: bool = true;
    fn from_items(items: Vec<E>, _: &'static RelationMeta) -> std::result::Result<Self, usize> {
        Ok(items)
    }
    fn items(&self) -> Vec<&E> {
        self.iter().collect()
    }
    fn items_mut(&mut self) -> Vec<&mut E> {
        self.iter_mut().collect()
    }
}

/// `Rel<BTreeMap<K, E>>` with `map_key = E::field` (JPA's `@MapKey`).
impl<K, E> RelTarget for std::collections::BTreeMap<K, E>
where
    K: Ord + Send + Sync + 'static,
    E: Entity,
{
    type Item = E;
    const MANY: bool = true;
    const OPTIONAL: bool = true;
    fn from_items(items: Vec<E>, rel: &'static RelationMeta) -> std::result::Result<Self, usize> {
        let key_of = rel
            .map_key
            .expect("Rel<BTreeMap<…>> relations carry a map_key extractor");
        let n = items.len();
        let mut map = std::collections::BTreeMap::new();
        for e in items {
            let k = key_of(&e as &dyn std::any::Any)
                .downcast::<K>()
                .expect("map_key type matches the BTreeMap key");
            map.insert(*k, e);
        }
        // Two rows with the same map key can't both be represented.
        if map.len() == n { Ok(map) } else { Err(n) }
    }
    fn items(&self) -> Vec<&E> {
        self.values().collect()
    }
    fn items_mut(&mut self) -> Vec<&mut E> {
        self.values_mut().collect()
    }
}

// ---------------------------------------------------------------------------
// Ref<T>
// ---------------------------------------------------------------------------

/// A typed key that never runs a query: JPA's `getReference`.
///
/// A `Ref<Author>` is an `Author` primary key that remembers which entity it
/// belongs to. Use it to set relations without loading the target
/// (`book.set_author(Ref::new(7))`), and as a foreign-key field type:
/// `#[rooq(references = Author)] author_id: Option<Ref<Author>>` stores
/// the key column and keeps the two entities' key types in step. It binds,
/// decodes, serializes and compares as the key. `From<&Author>` takes the
/// key of a loaded row, and the derive adds `Author::reference(key)`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let r: Ref<Author> = Ref::new(7);
/// assert_eq!(*r.key(), 7);
/// assert_eq!(r, Author::reference(7));
/// assert_eq!(format!("{r:?}"), "Ref<Author>(7)");
/// ```
pub struct Ref<T: Entity> {
    key: T::Key,
    _t: PhantomData<fn() -> T>,
}

impl<T: Entity> Ref<T> {
    /// A reference to the row of `T` with primary key `key`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let r = Ref::<Book>::new(42);
    /// assert_eq!(r.into_key(), 42);
    /// ```
    pub fn new(key: impl Into<T::Key>) -> Self {
        Ref {
            key: key.into(),
            _t: PhantomData,
        }
    }

    /// The referenced primary key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(*Ref::<Genre>::new(3).key(), 3);
    /// ```
    pub fn key(&self) -> &T::Key {
        &self.key
    }

    /// The referenced primary key, consuming the reference.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let id: i64 = Ref::<Genre>::new(3).into_key();
    /// assert_eq!(id, 3);
    /// ```
    pub fn into_key(self) -> T::Key {
        self.key
    }

    #[doc(hidden)] pub fn binds(&self) -> Vec<Bind> {
        self.key.key_binds()
    }
}

impl<T: Entity> Clone for Ref<T> {
    fn clone(&self) -> Self {
        Ref {
            key: self.key.clone(),
            _t: PhantomData,
        }
    }
}

impl<T: Entity> Copy for Ref<T> where T::Key: Copy {}

impl<T: Entity> fmt::Debug for Ref<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ref<{}>({:?})", T::META.rust_name, self.key)
    }
}

impl<T: Entity> PartialEq for Ref<T>
where
    T::Key: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

// `Ref<T>` as a column type, bound and read as `T::Key`.
impl<T: Entity> postgres_types::ToSql for Ref<T>
where
    T::Key: postgres_types::ToSql,
{
    fn to_sql(
        &self,
        ty: &postgres_types::Type,
        out: &mut bytes::BytesMut,
    ) -> std::result::Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.key.to_sql(ty, out)
    }
    fn accepts(ty: &postgres_types::Type) -> bool {
        <T::Key as postgres_types::ToSql>::accepts(ty)
    }
    postgres_types::to_sql_checked!();
}

impl<'a, T: Entity> postgres_types::FromSql<'a> for Ref<T>
where
    T::Key: postgres_types::FromSql<'a>,
{
    fn from_sql(
        ty: &postgres_types::Type,
        raw: &'a [u8],
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Ref::new(<T::Key as postgres_types::FromSql>::from_sql(ty, raw)?))
    }
    fn accepts(ty: &postgres_types::Type) -> bool {
        <T::Key as postgres_types::FromSql>::accepts(ty)
    }
}

impl<T: Entity> crate::types::PgType for Ref<T>
where
    T::Key: crate::types::PgType,
{
    type Base = Ref<T>;
    type Nullable = Option<Ref<T>>;
    type PathNullability<N: crate::dsl::Nullability> = <T::Key as crate::types::PgType>::PathNullability<N>;
    type FkKey = T::Key;
    const INTEGER: bool = <T::Key as crate::types::PgType>::INTEGER;
    fn from_fk_key(k: T::Key) -> Self {
        Ref::new(k)
    }
    fn sql_type() -> crate::types::SqlType {
        <T::Key as crate::types::PgType>::sql_type()
    }
}

impl<T: Entity> crate::dsl::IntoExpr<Ref<T>> for Ref<T>
where
    T::Key: crate::types::PgType,
{
    fn into_render(self) -> Arc<dyn crate::dsl::Render> {
        crate::dsl::bind(self)
    }
}

impl<T: Entity> crate::dsl::IntoExpr<Option<Ref<T>>> for Ref<T>
where
    T::Key: crate::types::PgType,
{
    fn into_render(self) -> Arc<dyn crate::dsl::Render> {
        crate::dsl::bind(Some(self))
    }
}

impl<T: Entity> From<&T> for Ref<T> {
    fn from(e: &T) -> Self {
        Ref::new(e.key())
    }
}

impl<T: Entity> Serialize for Ref<T>
where
    T::Key: Serialize,
{
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.key.serialize(s)
    }
}

impl<'de, T: Entity> Deserialize<'de> for Ref<T>
where
    T::Key: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(Ref::new(T::Key::deserialize(d)?))
    }
}

// ---------------------------------------------------------------------------
// Relation metadata
// ---------------------------------------------------------------------------

/// One relation field, emitted by `#[derive(Entity)]`.
///
/// Every `Rel<…>` field gets one; [`EntityMeta::relations`] lists them, and
/// the relation constant (`Author::books`) points at it. Relation loading,
/// link writes and path joins resolve the columns from it.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::{LoadStrategy, RelKind};
/// use rooq_doc_schema::*;
///
/// let rel = Author::META.relations.iter().find(|r| r.name == "Author::books").unwrap();
/// assert_eq!((rel.owner)().table, "authors");
/// assert_eq!((rel.target)().table, "books");
/// assert_eq!(rel.order_by, Some("title"));
/// assert_eq!(rel.strategy, LoadStrategy::Auto);
/// assert!(matches!(rel.kind, RelKind::ToMany { .. }));
/// ```
#[derive(Debug)]
pub struct RelationMeta {
    /// `"Owner::field"`, such as `"Author::books"`; used in messages.
    pub name: &'static str,
    /// The entity that declares the relation field.
    pub owner: fn() -> &'static EntityMeta,
    /// The related entity (for element collections: the collection table).
    pub target: fn() -> &'static EntityMeta,
    /// How the two tables are linked: foreign key on either side, join
    /// table, junction entity or element collection.
    pub kind: RelKind,
    /// `order_by = "…"`: SQL over the target, applied when loading.
    pub order_by: Option<&'static str>,
    /// `strategy = "…"`: the shape of the loading statement.
    pub strategy: LoadStrategy,
    /// `map_key = Target::field`: extracts the map key of a `Rel<BTreeMap<K, T>>`.
    pub map_key: Option<MapKeyFn>,
}

/// Extracts a map key (`Box<K>`) from a related entity (`&T`).
///
/// Generated for `map_key = Target::field`; the `Any` types are the target
/// entity and the map key type.
///
/// # Examples
///
/// ```
/// use rooq::MapKeyFn;
/// use rooq_doc_schema::Genre;
///
/// let by_name: MapKeyFn = |g| {
///     let g = g.downcast_ref::<Genre>().unwrap();
///     Box::new(g.name.clone())
/// };
/// let genre = Genre { id: 1, name: "Fantasy".into() };
/// let key = by_name(&genre).downcast::<String>().unwrap();
/// assert_eq!(*key, "Fantasy");
/// ```
pub type MapKeyFn = fn(&dyn std::any::Any) -> Box<dyn std::any::Any + Send>;

/// How related rows are fetched: `strategy = "…"` on a relation attribute.
///
/// Every strategy is one statement per relation for the whole batch of
/// parents, and they return the same rows; they differ in the plan
/// PostgreSQL can choose.
///
/// # Examples
///
/// ```
/// use rooq::LoadStrategy;
///
/// assert_eq!(LoadStrategy::default(), LoadStrategy::Auto);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadStrategy {
    /// Rooq's choice (currently `Batch`).
    #[default]
    Auto,
    /// `unnest($keys) JOIN target`: one flat result.
    Batch,
    /// `unnest($keys) CROSS JOIN LATERAL (SELECT … FROM target WHERE …)`.
    Subquery,
    /// Join, then `array_agg(target ORDER BY …)` per parent, expanded again.
    JoinAggregate,
}

/// How a relation links its owner and target tables.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::RelKind;
/// use rooq_doc_schema::*;
///
/// let author = Book::META.relations.iter().find(|r| r.name == "Book::author").unwrap();
/// match &author.kind {
///     RelKind::ToOne { fk_columns, ref_columns } => {
///         assert_eq!(*fk_columns, ["author_id"]);
///         assert!(ref_columns.is_empty()); // the target's primary key
///     }
///     other => panic!("unexpected {other:?}"),
/// }
/// ```
#[derive(Debug)]
pub enum RelKind {
    /// FK columns on the owner (`many_to_one`, owning `one_to_one`).
    ToOne {
        /// The owner's foreign-key columns.
        fk_columns: &'static [&'static str],
        /// Empty: the target's primary key.
        ref_columns: &'static [&'static str],
    },
    /// FK on the target pointing at the owner (`one_to_many`, inverse `one_to_one`).
    ToMany {
        /// Fields of the target that hold the FK (`mapped_by = Book::author_id`).
        child_fields: &'static [&'static str],
        /// Owner columns the FK references; empty: the owner's primary key.
        parent_columns: &'static [&'static str],
        /// `orphan_removal`: children removed from the collection are
        /// deleted, not just unlinked, when the relation is saved.
        orphan_removal: bool,
        /// `order_column = "…"`: list position maintained by link writes.
        order_column: Option<&'static str>,
    },
    /// A join table: managed (`many_to_many`, `one_to_many(join_table)`).
    Join {
        /// The join table's generated entity metadata.
        table: fn() -> &'static EntityMeta,
        /// Join-table columns referencing the owner's key.
        near: &'static [&'static str],
        /// Join-table columns referencing the target's key.
        far: &'static [&'static str],
        /// `ordered(column = "…")`.
        position: Option<&'static str>,
    },
    /// Through a junction entity (`many_to_many(through = …)`); its two
    /// sides are found by the targets of its foreign keys.
    Through {
        /// The junction entity's metadata.
        junction: fn() -> &'static EntityMeta,
        /// `from = field`: the junction field referencing the owner.
        from_field: Option<&'static str>,
        /// `to = field`: the junction field referencing the target.
        to_field: Option<&'static str>,
    },
    /// The `mapped_by` side of a join-table relation.
    Inverse(&'static RelationMeta),
    /// An element collection table (`element_collection`): scalar values
    /// or embeddables stored in a table of their own.
    Elements {
        /// Collection-table columns referencing the owner's key.
        owner_columns: &'static [&'static str],
        /// The column holding each element's value.
        value_column: &'static str,
        /// The map-key column of a `BTreeMap` collection.
        key_column: Option<&'static str>,
        /// The list-position column of an `ordered(…)` collection.
        position: Option<&'static str>,
    },
}

/// A relation's columns, resolved against the entities' metadata.
#[derive(Debug, Clone)]
#[doc(hidden)] pub enum Shape {
    ToOne {
        fk: Vec<&'static str>,
        refs: Vec<&'static str>,
    },
    ToMany {
        child: Vec<&'static str>,
        parent: Vec<&'static str>,
        orphan_removal: bool,
        order_column: Option<&'static str>,
    },
    Join {
        table: &'static EntityMeta,
        near: Vec<&'static str>,
        near_refs: Vec<&'static str>,
        far: Vec<&'static str>,
        far_refs: Vec<&'static str>,
        position: Option<&'static str>,
    },
    Elements {
        table: &'static EntityMeta,
        owner_columns: Vec<&'static str>,
        owner_refs: Vec<&'static str>,
        value: &'static str,
        key: Option<&'static str>,
        position: Option<&'static str>,
    },
}

fn field_column(meta: &'static EntityMeta, field: &str) -> Result<&'static str> {
    meta.columns
        .iter()
        .find(|c| c.field == field)
        .map(|c| c.name)
        .ok_or_else(|| {
            Error::Unsupported(format!("{} has no column field `{field}`", meta.rust_name))
        })
}

/// Entity metadata is a `const`, so compare identity by table, not by address.
#[doc(hidden)] pub fn same_table(a: &EntityMeta, b: &EntityMeta) -> bool {
    a.schema == b.schema && a.table == b.table
}

/// FKs of `junction` that point at `target`: `(columns, referenced columns)`.
fn fks_to(
    junction: &'static EntityMeta,
    target: &'static EntityMeta,
) -> Vec<(Vec<&'static str>, Vec<&'static str>)> {
    junction
        .constraints
        .iter()
        .filter_map(|c| match &c.kind {
            ConstraintKind::ForeignKey {
                columns,
                target: t,
                ref_columns,
                ..
            } if same_table(t(), target) => {
                let refs = if ref_columns.is_empty() {
                    target.primary_key().to_vec()
                } else {
                    ref_columns.to_vec()
                };
                Some((columns.to_vec(), refs))
            }
            _ => None,
        })
        .collect()
}

impl Shape {
    #[doc(hidden)] pub fn resolve(rel: &'static RelationMeta) -> Result<Shape> {
        let owner = (rel.owner)();
        let target = (rel.target)();
        Ok(match &rel.kind {
            RelKind::ToOne {
                fk_columns,
                ref_columns,
            } => Shape::ToOne {
                fk: fk_columns.to_vec(),
                refs: if ref_columns.is_empty() {
                    target.primary_key().to_vec()
                } else {
                    ref_columns.to_vec()
                },
            },
            RelKind::ToMany {
                child_fields,
                parent_columns,
                orphan_removal,
                order_column,
            } => Shape::ToMany {
                child: child_fields
                    .iter()
                    .map(|f| field_column(target, f))
                    .collect::<Result<_>>()?,
                parent: if parent_columns.is_empty() {
                    owner.primary_key().to_vec()
                } else {
                    parent_columns.to_vec()
                },
                orphan_removal: *orphan_removal,
                order_column: *order_column,
            },
            RelKind::Join {
                table,
                near,
                far,
                position,
            } => Shape::Join {
                table: table(),
                near: near.to_vec(),
                near_refs: owner.primary_key().to_vec(),
                far: far.to_vec(),
                far_refs: target.primary_key().to_vec(),
                position: *position,
            },
            RelKind::Through {
                junction,
                from_field,
                to_field,
            } => {
                let j = junction();
                let pick = |field: &Option<&'static str>,
                            side: &'static EntityMeta,
                            exclude: Option<&Vec<&'static str>>|
                 -> Result<(Vec<&'static str>, Vec<&'static str>)> {
                    let mut fks = fks_to(j, side);
                    if let Some(f) = field {
                        let col = field_column(j, f)?;
                        fks.retain(|(cols, _)| cols.contains(&col));
                    } else if let Some(ex) = exclude {
                        fks.retain(|(cols, _)| cols != ex);
                    }
                    match fks.len() {
                        1 => Ok(fks.remove(0)),
                        0 => Err(Error::Unsupported(format!(
                            "{}: junction {} has no foreign key to {}",
                            rel.name, j.rust_name, side.rust_name
                        ))),
                        _ => Err(Error::Unsupported(format!(
                            "{}: junction {} has several foreign keys to {}; name them with through({}, from = …, to = …)",
                            rel.name, j.rust_name, side.rust_name, j.rust_name
                        ))),
                    }
                };
                let (near, near_refs) = pick(from_field, owner, None)?;
                let (far, far_refs) = pick(to_field, target, Some(&near))?;
                Shape::Join {
                    table: j,
                    near,
                    near_refs,
                    far,
                    far_refs,
                    position: None,
                }
            }
            RelKind::Inverse(other) => match Shape::resolve(other)? {
                Shape::Join {
                    table,
                    near,
                    near_refs,
                    far,
                    far_refs,
                    position,
                } => Shape::Join {
                    table,
                    near: far,
                    near_refs: far_refs,
                    far: near,
                    far_refs: near_refs,
                    position,
                },
                _ => {
                    return Err(Error::Unsupported(format!(
                        "{}: mapped_by must name a many_to_many relation",
                        rel.name
                    )));
                }
            },
            RelKind::Elements {
                owner_columns,
                value_column,
                key_column,
                position,
            } => Shape::Elements {
                table: target,
                owner_columns: owner_columns.to_vec(),
                owner_refs: owner.primary_key().to_vec(),
                value: value_column,
                key: *key_column,
                position: *position,
            },
        })
    }

    /// Owner columns whose values identify the related rows.
    #[doc(hidden)] pub fn owner_key_columns(&self) -> &[&'static str] {
        match self {
            Shape::ToOne { fk, .. } => fk,
            Shape::ToMany { parent, .. } => parent,
            Shape::Join { near_refs, .. } => near_refs,
            Shape::Elements { owner_refs, .. } => owner_refs,
        }
    }
}

#[doc(hidden)] pub fn sql_type_of(meta: &'static EntityMeta, column: &str) -> String {
    meta.column(column)
        .map(|c| (c.sql_type)().to_string())
        .unwrap_or_else(|| "text".into())
}

#[doc(hidden)] pub fn q(table: &str, col: &str) -> String {
    format!("{}.{}", quote_ident(table), quote_ident(col))
}

/// `unnest($1::t1[], $2::t2[]) WITH ORDINALITY AS rooq_k(rooq_k1, rooq_k2, rooq_ord)`.
#[doc(hidden)] pub fn render_unnest(rc: &mut RenderCtx, arrays: Vec<(BindArray, String)>) {
    let n = arrays.len();
    rc.push("unnest(");
    for (i, (arr, ty)) in arrays.into_iter().enumerate() {
        if i > 0 {
            rc.push(", ");
        }
        rc.bind(Arc::new(arr));
        rc.push(&format!("::{ty}[]"));
    }
    let cols: Vec<String> = (1..=n).map(|i| format!("rooq_k{i}")).collect();
    rc.push(&format!(
        ") WITH ORDINALITY AS rooq_k({}, rooq_ord)",
        cols.join(", ")
    ));
}

