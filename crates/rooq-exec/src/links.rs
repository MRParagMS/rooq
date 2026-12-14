//! Writing relations: link changes on records, and `ctx.link` & co.
//!
//! Only the difference is written. `add` / `remove` are blind, idempotent
//! deltas that don't need the collection loaded; `set` replaces the whole set
//! in one statement; `clear` removes every link.
//!
//! A record's generated relation method (`book.genres()`) returns a
//! [`LinkHandle`] (an [`ElementHandle`] or [`MapHandle`] for element
//! collections). Changes made through it wait in the record and are written
//! by the next `store()`, in the same transaction as the row. Without a
//! record, [`DslContext::link`], [`DslContext::unlink`] and
//! [`DslContext::set_links`] change links by key.
//!
//! What a change writes depends on the relation:
//! - many-to-many with a join table: rows of the join table are inserted
//!   (`ON CONFLICT DO NOTHING`) or deleted;
//! - one-to-many (`mapped_by`): the child's foreign key is set, or set to
//!   NULL on removal (the child is deleted with `orphan_removal`);
//! - element collections: rows of the collection table.
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
//! book.genres().add(Genre::reference(3)).remove(Genre::reference(5));
//! book.store().await?; // one INSERT and one DELETE on book_genres
//! # Ok(())
//! # }
//! ```

use std::marker::PhantomData;
use std::sync::Arc;

use crate::array::BindArray;
use crate::dsl::{Bind, RenderCtx};
use crate::entity::Entity;
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::meta::EntityMeta;
use crate::rel::{Ref, RelationMeta, Shape, q, sql_type_of};

/// One pending change set for one relation of one record: additions,
/// removals, or a complete replacement.
///
/// Records keep one per touched relation and write it on `store()`;
/// [`SaveRelation::pending`](crate::SaveRelation::pending) builds one from a
/// loaded collection. Opposite changes cancel out: adding a value and then
/// removing it leaves nothing to write.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// use rooq::SaveRelation;
///
/// let mut book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_one().await?;
/// let pending = Book::genres.pending(book.row())?;
/// assert!(!pending.is_empty());
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct PendingLinks {
    pub(crate) meta: &'static RelationMeta,
    /// `(fingerprint, binds)`: target keys, element values, or `[key, value]` for maps.
    pub(crate) adds: Vec<(String, Vec<Bind>)>,
    pub(crate) removes: Vec<(String, Vec<Bind>)>,
    pub(crate) set: Option<Vec<Vec<Bind>>>,
}

fn fingerprint(binds: &[Bind]) -> String {
    format!("{binds:?}")
}

impl PendingLinks {
    pub(crate) fn new(meta: &'static RelationMeta) -> Self {
        PendingLinks {
            meta,
            adds: Vec::new(),
            removes: Vec::new(),
            set: None,
        }
    }

    /// Whether there is nothing to write.
    ///
    /// A replacement with an empty set (from `clear()`) is not empty: it
    /// removes every link.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// use rooq::SaveRelation;
    ///
    /// let book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_one().await?;
    /// // Saving a loaded collection always replaces the whole set.
    /// assert!(!Book::genres.pending(book.row())?.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn is_empty(&self) -> bool {
        self.adds.is_empty() && self.removes.is_empty() && self.set.is_none()
    }

    /// `add` cancels a pending `remove` of the same value and vice versa.
    fn add(&mut self, binds: Vec<Bind>) {
        let fp = fingerprint(&binds);
        if let Some(set) = &mut self.set {
            if !set.iter().any(|b| fingerprint(b) == fp) {
                set.push(binds);
            }
            return;
        }
        self.removes.retain(|(f, _)| *f != fp);
        if !self.adds.iter().any(|(f, _)| *f == fp) {
            self.adds.push((fp, binds));
        }
    }

    fn add_keyed(&mut self, key_fp: String, binds: Vec<Bind>) {
        if let Some(set) = &mut self.set {
            set.retain(|b| fingerprint(&b[..1]) != key_fp);
            set.push(binds);
            return;
        }
        self.removes.retain(|(f, _)| *f != key_fp);
        self.adds.retain(|(f, _)| *f != key_fp);
        self.adds.push((key_fp, binds));
    }

    fn remove(&mut self, binds: Vec<Bind>) {
        let fp = fingerprint(&binds);
        if let Some(set) = &mut self.set {
            set.retain(|b| fingerprint(b) != fp && fingerprint(&b[..1]) != fp);
            return;
        }
        let before = self.adds.len();
        self.adds.retain(|(f, _)| *f != fp);
        if self.adds.len() == before && !self.removes.iter().any(|(f, _)| *f == fp) {
            self.removes.push((fp, binds));
        }
    }

    fn set_all(&mut self, all: Vec<Vec<Bind>>) {
        self.adds.clear();
        self.removes.clear();
        self.set = Some(all);
    }
}

/// Link changes to a to-many relation of a record, written by the next
/// `store()`: what `book.genres()` returns.
///
/// The methods chain and need neither the collection loaded nor the targets
/// fetched: a target is anything convertible into a [`Ref`] (a record, a
/// `&Entity`, or `Genre::reference(id)`).
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
/// let fantasy = ctx.fetch_by_pk(GENRE, 2).await?;
/// book.genres().add(&fantasy).add(Genre::reference(3));
/// book.store().await?;
/// # Ok(())
/// # }
/// ```
pub struct LinkHandle<'a, T: Entity> {
    ops: &'a mut PendingLinks,
    _t: PhantomData<fn() -> T>,
}

impl<'a, T: Entity> LinkHandle<'a, T> {
    #[doc(hidden)]
    pub fn new(ops: &'a mut PendingLinks) -> Self {
        LinkHandle {
            ops,
            _t: PhantomData,
        }
    }

    /// Links `target` (no-op if already linked).
    ///
    /// For a one-to-many relation, this points the child's foreign key at
    /// the record.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.genres().add(Genre::reference(3));
    /// book.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn add(&mut self, target: impl Into<Ref<T>>) -> &mut Self {
        self.ops.add(target.into().binds());
        self
    }

    /// Unlinks `target` (no-op if not linked).
    ///
    /// For a one-to-many relation, the child's foreign key is set to NULL;
    /// with `orphan_removal`, the child row is deleted.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut author = ctx.fetch_by_pk(AUTHOR, 7).await?;
    /// // UPDATE public.books SET author_id = NULL WHERE books.author_id = $1 AND …
    /// author.books().remove(Book::reference(42));
    /// author.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn remove(&mut self, target: impl Into<Ref<T>>) -> &mut Self {
        self.ops.remove(target.into().binds());
        self
    }

    /// Replaces the whole set, without loading it: links not in `targets`
    /// are removed, missing ones added. Earlier `add` / `remove` calls on
    /// this handle are dropped; later ones change the new set.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.genres().set([Genre::reference(1), Genre::reference(4)]);
    /// book.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set<R: Into<Ref<T>>>(&mut self, targets: impl IntoIterator<Item = R>) -> &mut Self {
        self.ops
            .set_all(targets.into_iter().map(|r| r.into().binds()).collect());
        self
    }

    /// Removes every link (the same as `set` with no targets).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.genres().clear();
    /// book.store().await?; // DELETE FROM public.book_genres WHERE …
    /// # Ok(())
    /// # }
    /// ```
    pub fn clear(&mut self) -> &mut Self {
        self.ops.set_all(Vec::new());
        self
    }
}

/// Changes to an element collection (`Rel<Vec<V>>` of plain values) of a
/// record, written by the next `store()`.
///
/// Returned by the record's generated method for an `element_collection`
/// field. Like [`LinkHandle`], it needs nothing loaded.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use std::collections::BTreeMap;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     #[rooq(element_collection)]
/// #     pub tags: Rel<Vec<String>>,
/// #     #[rooq(element_collection(map_key(column = "lang")))]
/// #     pub names: Rel<BTreeMap<String, String>>,
/// # }
/// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
/// product.tags().push("sale").remove("new");
/// product.store().await?;
/// # Ok(())
/// # }
/// ```
pub struct ElementHandle<'a, V> {
    ops: &'a mut PendingLinks,
    _v: PhantomData<fn() -> V>,
}

impl<'a, V: crate::types::PgType + Clone> ElementHandle<'a, V> {
    #[doc(hidden)]
    pub fn new(ops: &'a mut PendingLinks) -> Self {
        ElementHandle {
            ops,
            _v: PhantomData,
        }
    }

    /// Appends `value` (ordered collections, with a position column) or
    /// inserts it (set semantics); a value already present is not added
    /// twice.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.tags().push("sale");
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn push(&mut self, value: impl Into<V>) -> &mut Self {
        let b: Bind = Arc::new(value.into());
        self.ops.add(vec![b]);
        self
    }

    /// Removes `value` (no-op if absent).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.tags().remove("new");
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn remove(&mut self, value: impl Into<V>) -> &mut Self {
        let b: Bind = Arc::new(value.into());
        self.ops.remove(vec![b]);
        self
    }

    /// Replaces the whole collection with `values`, in this order.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.tags().set(["sale", "featured"]);
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set<I: Into<V>>(&mut self, values: impl IntoIterator<Item = I>) -> &mut Self {
        self.ops.set_all(
            values
                .into_iter()
                .map(|v| vec![Arc::new(v.into()) as Bind])
                .collect(),
        );
        self
    }

    /// Removes every element.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.tags().clear();
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn clear(&mut self) -> &mut Self {
        self.ops.set_all(Vec::new());
        self
    }
}

/// Changes to a map collection (`Rel<BTreeMap<K, V>>`) of a record, written
/// by the next `store()`.
///
/// Returned by the record's generated method for an `element_collection`
/// field with `map_key(…)`. Inserts are upserts on `(owner, key)`.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use std::collections::BTreeMap;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "products")]
/// # pub struct Product {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     #[rooq(element_collection)]
/// #     pub tags: Rel<Vec<String>>,
/// #     #[rooq(element_collection(map_key(column = "lang")))]
/// #     pub names: Rel<BTreeMap<String, String>>,
/// # }
/// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
/// product.names().insert("en", "Teapot").insert("fr", "Théière");
/// product.store().await?;
/// # Ok(())
/// # }
/// ```
pub struct MapHandle<'a, K, V> {
    ops: &'a mut PendingLinks,
    _kv: PhantomData<fn() -> (K, V)>,
}

impl<'a, K: crate::types::PgType + Clone, V: crate::types::PgType + Clone> MapHandle<'a, K, V> {
    #[doc(hidden)]
    pub fn new(ops: &'a mut PendingLinks) -> Self {
        MapHandle {
            ops,
            _kv: PhantomData,
        }
    }

    /// Inserts or replaces the value for `key`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.names().insert("de", "Teekanne");
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn insert(&mut self, key: impl Into<K>, value: impl Into<V>) -> &mut Self {
        let k: Bind = Arc::new(key.into());
        let fp = fingerprint(std::slice::from_ref(&k));
        self.ops.add_keyed(fp, vec![k, Arc::new(value.into())]);
        self
    }

    /// Removes the entry for `key` (no-op if absent).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.names().remove("fr");
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn remove(&mut self, key: impl Into<K>) -> &mut Self {
        let k: Bind = Arc::new(key.into());
        self.ops.remove(vec![k]);
        self
    }

    /// Replaces the whole map with `entries`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.names().set([("en", "Teapot"), ("fr", "Théière")]);
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set<KK: Into<K>, VV: Into<V>>(
        &mut self,
        entries: impl IntoIterator<Item = (KK, VV)>,
    ) -> &mut Self {
        self.ops.set_all(
            entries
                .into_iter()
                .map(|(k, v)| vec![Arc::new(k.into()) as Bind, Arc::new(v.into()) as Bind])
                .collect(),
        );
        self
    }

    /// Removes every entry.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use std::collections::BTreeMap;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "products")]
    /// # pub struct Product {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(element_collection)]
    /// #     pub tags: Rel<Vec<String>>,
    /// #     #[rooq(element_collection(map_key(column = "lang")))]
    /// #     pub names: Rel<BTreeMap<String, String>>,
    /// # }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Product]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut product = ctx.fetch_by_pk(PRODUCT, 1).await?;
    /// product.names().clear();
    /// product.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn clear(&mut self) -> &mut Self {
        self.ops.set_all(Vec::new());
        self
    }
}

// ---------------------------------------------------------------------------
// Applying changes
// ---------------------------------------------------------------------------

/// Columns of `binds` as unnest arrays: one array per column, one element per entry.
fn columns_of(entries: &[Vec<Bind>], width: usize) -> Vec<BindArray> {
    (0..width)
        .map(|i| BindArray(entries.iter().map(|e| e[i].clone()).collect()))
        .collect()
}

struct Sql {
    rc: RenderCtx,
}

impl Sql {
    fn new() -> Self {
        Sql {
            rc: RenderCtx::new(),
        }
    }
    fn push(&mut self, s: &str) -> &mut Self {
        self.rc.push(s);
        self
    }
    /// `$n::type`
    fn bind(&mut self, b: Bind, ty: &str) -> &mut Self {
        self.rc.bind(b);
        self.rc.push(&format!("::{ty}"));
        self
    }
    /// `col1 = $1::t AND col2 = $2::t` against the owner key.
    fn owner_eq(&mut self, qual: &str, cols: &[&str], key: &[Bind], types: &[String]) -> &mut Self {
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                self.push(" AND ");
            }
            self.push(&format!("{} = ", q(qual, c)));
            self.bind(key[i].clone(), &types[i]);
        }
        self
    }
    /// `SELECT * FROM unnest($n::t[], …)` as a row source.
    fn unnest(&mut self, arrays: Vec<BindArray>, types: &[String], ordinality: bool) -> &mut Self {
        self.push("unnest(");
        for (i, (a, t)) in arrays.into_iter().zip(types).enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.rc.bind(Arc::new(a));
            self.push(&format!("::{t}[]"));
        }
        self.push(")");
        if ordinality {
            self.push(" WITH ORDINALITY");
        }
        self
    }
    async fn run(self, ctx: &DslContext) -> Result<u64> {
        ctx.execute_binds(&self.rc.sql, &self.rc.binds).await
    }
}

fn list(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

fn types(meta: &'static EntityMeta, cols: &[&str]) -> Vec<String> {
    cols.iter().map(|c| sql_type_of(meta, c)).collect()
}

/// `(a, b) IN (SELECT * FROM unnest(…))`, or `NOT IN`.
fn in_set(
    s: &mut Sql,
    qual: &str,
    cols: &[&str],
    entries: &[Vec<Bind>],
    tys: &[String],
    negate: bool,
) {
    let lhs = cols
        .iter()
        .map(|c| q(qual, c))
        .collect::<Vec<_>>()
        .join(", ");
    s.push(&format!(
        "({lhs}) {}IN (SELECT * FROM ",
        if negate { "NOT " } else { "" }
    ));
    s.unnest(columns_of(entries, cols.len()), tys, false);
    s.push(")");
}

/// Applies `ops` for the owner whose key columns hold `owner_key` (in
/// `Shape::owner_key_columns` order, i.e. the owner's referenced columns).
pub(crate) async fn apply(ctx: &DslContext, ops: &PendingLinks, owner_key: &[Bind]) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let rel = ops.meta;
    let owner = (rel.owner)();
    let result = match Shape::resolve(rel)? {
        Shape::Join {
            table,
            near,
            near_refs,
            far,
            position,
            ..
        } => {
            apply_join(
                ctx, ops, owner, owner_key, table, &near, &near_refs, &far, position,
            )
            .await
        }
        Shape::ToMany {
            child,
            parent,
            orphan_removal,
            order_column,
        } => {
            apply_to_many(
                ctx,
                ops,
                owner,
                owner_key,
                (rel.target)(),
                &child,
                &parent,
                orphan_removal,
                order_column,
            )
            .await
        }
        Shape::Elements {
            table,
            owner_columns,
            owner_refs,
            value,
            key,
            position,
        } => {
            let mut cols: Vec<&'static str> = key.into_iter().collect();
            cols.push(value);
            if key.is_some() {
                apply_map(
                    ctx,
                    ops,
                    owner,
                    owner_key,
                    table,
                    &owner_columns,
                    &owner_refs,
                    &cols,
                )
                .await
            } else {
                apply_join(
                    ctx,
                    ops,
                    owner,
                    owner_key,
                    table,
                    &owner_columns,
                    &owner_refs,
                    &cols,
                    position,
                )
                .await
            }
        }
        Shape::ToOne { .. } => Err(Error::Unsupported(format!(
            "{}: a to-one relation is changed through its FK column (set_…)",
            rel.name
        ))),
    };
    result.map_err(|e| crate::privacy::reference_error(e, &[(rel.target)(), owner]))
}

#[allow(clippy::too_many_arguments)]
async fn apply_join(
    ctx: &DslContext,
    ops: &PendingLinks,
    owner: &'static EntityMeta,
    key: &[Bind],
    table: &'static EntityMeta,
    near: &[&'static str],
    near_refs: &[&'static str],
    far: &[&'static str],
    position: Option<&'static str>,
) -> Result<()> {
    let jt = table.qualified_name();
    let jq = table.table;
    let key_types = types(owner, near_refs);
    let far_types = types(table, far);
    let delete = |s: &mut Sql| {
        s.push(&format!("DELETE FROM {jt} WHERE "));
        s.owner_eq(jq, near, key, &key_types);
    };
    // `join_table(shared(col))`: far columns that are also near columns.
    let shared: Vec<(usize, usize)> = far
        .iter()
        .enumerate()
        .filter_map(|(fi, f)| near.iter().position(|n| n == f).map(|ni| (fi, ni)))
        .collect();
    // A target whose shared column differs from the owner's can't be linked.
    let check_shared = async |entries: &[Vec<Bind>]| -> Result<()> {
        if shared.is_empty() || entries.is_empty() {
            return Ok(());
        }
        let mut s = Sql::new();
        s.push("SELECT EXISTS (SELECT 1 FROM ");
        s.unnest(columns_of(entries, far.len()), &far_types, false);
        let vs: Vec<String> = (1..=far.len()).map(|i| format!("rooq_v{i}")).collect();
        s.push(&format!(" AS rooq_u({}) WHERE ", vs.join(", ")));
        for (j, (fi, ni)) in shared.iter().enumerate() {
            if j > 0 {
                s.push(" OR ");
            }
            s.push(&format!("rooq_u.rooq_v{} IS DISTINCT FROM ", fi + 1));
            s.bind(key[*ni].clone(), &key_types[*ni]);
        }
        s.push(")");
        let rows = ctx.query_binds(&s.rc.sql, &s.rc.binds).await?;
        if rows.first().map(|r| r.get::<_, bool>(0)).unwrap_or(false) {
            let cols: Vec<&str> = shared.iter().map(|(fi, _)| far[*fi]).collect();
            return Err(Error::KeyConflict(format!(
                "{}: the linked row's {} differs from the owner's",
                table.qualified_name(),
                cols.join(", ")
            )));
        }
        Ok(())
    };
    // Inserts `entries` (positions appended after the current maximum).
    let insert = |entries: &[Vec<Bind>]| -> Sql {
        let mut s = Sql::new();
        let mut cols: Vec<&str> = near.to_vec();
        cols.extend(
            far.iter()
                .enumerate()
                .filter(|(fi, _)| !shared.iter().any(|(s, _)| s == fi))
                .map(|(_, f)| *f),
        );
        if let Some(p) = position {
            cols.push(p);
        }
        s.push(&format!("INSERT INTO {jt} ({}) SELECT ", list(&cols)));
        for (i, (k, t)) in key.iter().zip(&key_types).enumerate() {
            if i > 0 {
                s.push(", ");
            }
            s.bind(k.clone(), t);
        }
        for i in 1..=far.len() {
            if shared.iter().any(|(s, _)| *s == i - 1) {
                continue;
            }
            s.push(&format!(", rooq_u.rooq_v{i}"));
        }
        if let Some(p) = position {
            s.push(&format!(
                ", (SELECT coalesce(max({}) + 1, 0) FROM {jt} WHERE ",
                quote_ident(p)
            ));
            s.owner_eq(jq, near, key, &key_types);
            s.push(") + rooq_u.rooq_n - 1");
        }
        s.push(" FROM ");
        s.unnest(columns_of(entries, far.len()), &far_types, true);
        let vs: Vec<String> = (1..=far.len()).map(|i| format!("rooq_v{i}")).collect();
        s.push(&format!(
            " AS rooq_u({}, rooq_n) ON CONFLICT DO NOTHING",
            vs.join(", ")
        ));
        s
    };
    if let Some(all) = &ops.set {
        let mut s = Sql::new();
        delete(&mut s);
        if position.is_none() && !all.is_empty() {
            s.push(" AND NOT ");
            in_set(&mut s, jq, far, all, &far_types, false);
        }
        check_shared(all).await?;
        s.run(ctx).await?;
        if !all.is_empty() {
            insert(all).run(ctx).await?;
        }
        return Ok(());
    }
    if !ops.removes.is_empty() {
        let entries: Vec<Vec<Bind>> = ops.removes.iter().map(|(_, b)| b.clone()).collect();
        let mut s = Sql::new();
        delete(&mut s);
        s.push(" AND ");
        in_set(&mut s, jq, far, &entries, &far_types, false);
        s.run(ctx).await?;
        if let Some(p) = position {
            renumber_positions(ctx, table, near, key, &key_types, p).await?;
        }
    }
    if !ops.adds.is_empty() {
        let entries: Vec<Vec<Bind>> = ops.adds.iter().map(|(_, b)| b.clone()).collect();
        check_shared(&entries).await?;
        insert(&entries).run(ctx).await?;
    }
    Ok(())
}

/// Closes gaps in a position column after removals: `0, 1, 2, …` in current order.
async fn renumber_positions(
    ctx: &DslContext,
    table: &'static EntityMeta,
    owner_cols: &[&str],
    key: &[Bind],
    key_types: &[String],
    position: &str,
) -> Result<()> {
    let t = table.qualified_name();
    let tq = table.table;
    let pq = quote_ident(position);
    // Negative first, so a (owner, position) key never collides midway.
    for target in ["-rooq_s.rooq_rn", "rooq_s.rooq_rn - 1"] {
        let mut s = Sql::new();
        s.push(&format!(
            "UPDATE {t} SET {pq} = {target} FROM (SELECT ctid AS rooq_ctid, row_number() OVER (ORDER BY abs({pq})) AS rooq_rn FROM {t} WHERE "
        ));
        s.owner_eq(tq, owner_cols, key, key_types);
        s.push(&format!(
            ") AS rooq_s WHERE {tq}.ctid = rooq_s.rooq_ctid",
            tq = quote_ident(tq)
        ));
        s.run(ctx).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_map(
    ctx: &DslContext,
    ops: &PendingLinks,
    owner: &'static EntityMeta,
    key: &[Bind],
    table: &'static EntityMeta,
    owner_cols: &[&'static str],
    owner_refs: &[&'static str],
    kv: &[&'static str],
) -> Result<()> {
    let t = table.qualified_name();
    let tq = table.table;
    let key_types = types(owner, owner_refs);
    let kv_types = types(table, kv);
    let upsert = |entries: &[Vec<Bind>]| -> Sql {
        let mut s = Sql::new();
        let mut cols: Vec<&str> = owner_cols.to_vec();
        cols.extend(kv);
        s.push(&format!("INSERT INTO {t} ({}) SELECT ", list(&cols)));
        for (i, (k, ty)) in key.iter().zip(&key_types).enumerate() {
            if i > 0 {
                s.push(", ");
            }
            s.bind(k.clone(), ty);
        }
        s.push(", rooq_u.rooq_k, rooq_u.rooq_v FROM ");
        s.unnest(columns_of(entries, 2), &kv_types, false);
        let mut conflict: Vec<&str> = owner_cols.to_vec();
        conflict.push(kv[0]);
        s.push(&format!(
            " AS rooq_u(rooq_k, rooq_v) ON CONFLICT ({}) DO UPDATE SET {} = EXCLUDED.{}",
            list(&conflict),
            quote_ident(kv[1]),
            quote_ident(kv[1])
        ));
        s
    };
    let delete_keys = |entries: &[Vec<Bind>], negate: bool| -> Sql {
        let mut s = Sql::new();
        s.push(&format!("DELETE FROM {t} WHERE "));
        s.owner_eq(tq, owner_cols, key, &key_types);
        if negate && entries.is_empty() {
            return s;
        }
        s.push(" AND ");
        let keys: Vec<Vec<Bind>> = entries.iter().map(|e| vec![e[0].clone()]).collect();
        in_set(&mut s, tq, &kv[..1], &keys, &kv_types[..1], negate);
        s
    };
    if let Some(all) = &ops.set {
        delete_keys(all, true).run(ctx).await?;
        if !all.is_empty() {
            upsert(all).run(ctx).await?;
        }
        return Ok(());
    }
    if !ops.removes.is_empty() {
        let entries: Vec<Vec<Bind>> = ops.removes.iter().map(|(_, b)| b.clone()).collect();
        delete_keys(&entries, false).run(ctx).await?;
    }
    if !ops.adds.is_empty() {
        let entries: Vec<Vec<Bind>> = ops.adds.iter().map(|(_, b)| b.clone()).collect();
        upsert(&entries).run(ctx).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_to_many(
    ctx: &DslContext,
    ops: &PendingLinks,
    owner: &'static EntityMeta,
    key: &[Bind],
    child: &'static EntityMeta,
    fk: &[&'static str],
    parent_cols: &[&'static str],
    orphan_removal: bool,
    order_column: Option<&'static str>,
) -> Result<()> {
    let t = child.qualified_name();
    let tq = child.table;
    let pk = child.primary_key();
    let pk_types = types(child, pk);
    let key_types = types(owner, parent_cols);
    // Detach (SET NULL) or delete children of this owner, optionally limited.
    let detach = |entries: Option<(&[Vec<Bind>], bool)>| -> Sql {
        let mut s = Sql::new();
        if orphan_removal {
            s.push(&format!("DELETE FROM {t} WHERE "));
        } else {
            let sets = fk
                .iter()
                .map(|c| format!("{} = NULL", quote_ident(c)))
                .collect::<Vec<_>>()
                .join(", ");
            s.push(&format!("UPDATE {t} SET {sets} WHERE "));
        }
        s.owner_eq(tq, fk, key, &key_types);
        if let Some((entries, negate)) = entries {
            if !(negate && entries.is_empty()) {
                s.push(" AND ");
                in_set(&mut s, tq, pk, entries, &pk_types, negate);
            }
        }
        s
    };
    let attach = |entries: &[Vec<Bind>]| -> Sql {
        let mut s = Sql::new();
        s.push(&format!("UPDATE {t} SET "));
        for (i, (c, (k, ty))) in fk.iter().zip(key.iter().zip(&key_types)).enumerate() {
            if i > 0 {
                s.push(", ");
            }
            s.push(&format!("{} = ", quote_ident(c)));
            s.bind(k.clone(), ty);
        }
        if let Some(p) = order_column {
            s.push(&format!(
                ", {} = (SELECT coalesce(max({}) + 1, 0) FROM {t} AS rooq_o WHERE ",
                quote_ident(p),
                quote_ident(p)
            ));
            s.owner_eq("rooq_o", fk, key, &key_types);
            s.push(") + rooq_u.rooq_n - 1");
        }
        s.push(" FROM ");
        s.unnest(columns_of(entries, pk.len()), &pk_types, true);
        let vs: Vec<String> = (1..=pk.len()).map(|i| format!("rooq_v{i}")).collect();
        let on = pk
            .iter()
            .zip(&vs)
            .map(|(c, v)| format!("{} = rooq_u.{v}", q(tq, c)))
            .collect::<Vec<_>>()
            .join(" AND ");
        s.push(&format!(" AS rooq_u({}, rooq_n) WHERE {on}", vs.join(", ")));
        s
    };
    if let Some(all) = &ops.set {
        detach(Some((all, true))).run(ctx).await?;
        if !all.is_empty() {
            attach(all).run(ctx).await?;
        }
    } else {
        if !ops.removes.is_empty() {
            let entries: Vec<Vec<Bind>> = ops.removes.iter().map(|(_, b)| b.clone()).collect();
            detach(Some((&entries, false))).run(ctx).await?;
        }
        if !ops.adds.is_empty() {
            let entries: Vec<Vec<Bind>> = ops.adds.iter().map(|(_, b)| b.clone()).collect();
            attach(&entries).run(ctx).await?;
        }
    }
    if let Some(p) = order_column {
        if ops.set.is_some() || !ops.removes.is_empty() {
            renumber_positions(ctx, child, fk, key, &key_types, p).await?;
        }
    }
    Ok(())
}

/// Owner key values in the order the relation's shape references them.
pub(crate) fn owner_key<P: Entity>(rel: &'static RelationMeta, owner: &P) -> Result<Vec<Bind>> {
    let shape = Shape::resolve(rel)?;
    Ok(shape
        .owner_key_columns()
        .iter()
        .map(|c| owner.column_bind(P::META.column_index(c).expect("owner key column")))
        .collect())
}

impl PendingLinks {
    #[doc(hidden)]
    pub fn for_relation(meta: &'static RelationMeta) -> Self {
        PendingLinks::new(meta)
    }

    #[doc(hidden)]
    pub fn add_binds(&mut self, binds: Vec<Bind>) {
        self.add(binds);
    }

    #[doc(hidden)]
    pub fn remove_binds(&mut self, binds: Vec<Bind>) {
        self.remove(binds);
    }

    #[doc(hidden)]
    pub fn set_binds(&mut self, all: Vec<Vec<Bind>>) {
        self.set_all(all);
    }
}

/// Executes link changes for an owner identified by key.
pub(crate) async fn apply_for_key<P: Entity>(
    ctx: &DslContext,
    ops: &PendingLinks,
    owner: &Ref<P>,
) -> Result<()> {
    let shape = Shape::resolve(ops.meta)?;
    let cols = shape.owner_key_columns();
    let pk = P::META.primary_key();
    if cols != pk {
        return Err(Error::Unsupported(format!(
            "{}: linking by key needs the relation to reference {}'s primary key",
            ops.meta.name,
            P::META.rust_name
        )));
    }
    apply(ctx, ops, &owner.key().key_binds()).await
}

use crate::entity::KeyValue;
