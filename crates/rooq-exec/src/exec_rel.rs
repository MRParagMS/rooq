//! `DslContext` operations for relations and references: loading, typed
//! references, links, and saving or inserting an entity with its relations.

use std::future::{Future, IntoFuture};
use std::sync::Arc;

use crate::array::BindArray;
use crate::dsl::{Bind, RenderCtx, TableSource};
use crate::entity::{Entity, KeyValue, NewRow};
use crate::error::{Error, Result};
use crate::privacy::reference_error;
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::links::{self, PendingLinks};
use crate::record::{RecordOf, RecordState};
use crate::rel::{
    BoxFuture, ElemTarget, ElementRef, Load, Ref, RelTarget, RelationRef, Shape, q, render_unnest,
    run_loads, sql_type_of,
};

fn key_arrays<E: Entity>(refs: &[Ref<E>]) -> Vec<(BindArray, String)> {
    let pk = E::META.primary_key();
    let binds: Vec<Vec<Bind>> = refs.iter().map(|r| r.key().key_binds()).collect();
    pk.iter()
        .enumerate()
        .map(|(i, c)| {
            (
                BindArray(binds.iter().map(|b| b[i].clone()).collect()),
                sql_type_of(E::META, c),
            )
        })
        .collect()
}

impl DslContext {
    // ---- loading ------------------------------------------------------------

    /// Loads a relation into every item, in one batched query.
    ///
    /// `spec` is a relation constant (`Book::genres`), possibly with options:
    /// `Author::books.then(Book::genres)` also loads the next level (one more
    /// query, for all items at once), `Author::books.filter(cond)` loads only
    /// matching rows and marks the `Rel` partial. The parents' keys are bound
    /// as arrays, so the number of queries doesn't grow with the number of
    /// items. Relations marked `fetch = "always"` on the loaded rows are
    /// loaded too.
    ///
    /// # Errors
    ///
    /// Database errors; `Error::Cardinality` when a to-one relation finds
    /// more than one row.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut authors = ctx.select_from(AUTHOR).fetch_into().await?;
    /// ctx.load(&mut authors, Author::books.then(Book::genres)).await?;
    /// for author in &authors {
    ///     println!("{}: {} books", author.name, author.books.get()?.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn load<E: Entity>(&self, items: &mut [E], spec: impl Load<E>) -> Result<()> {
        spec.load(self, items.iter_mut().collect(), &[]).await
    }

    /// Like [`load`](Self::load), for records: loads a relation into every
    /// record in one batched query, without touching their change tracking.
    ///
    /// # Errors
    ///
    /// As for [`load`](Self::load).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut books = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Draft)).fetch().await?;
    /// ctx.load_records(&mut books, Book::author).await?;
    /// for book in &books {
    ///     let author = book.author.get()?.as_ref().map(|a| a.name.as_str());
    ///     println!("{} by {}", book.title, author.unwrap_or("unknown"));
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn load_records<R: RecordOf>(
        &self,
        records: &mut [R],
        spec: impl Load<R::Entity>,
    ) -> Result<()> {
        let rows: Vec<&mut R::Entity> = records
            .iter_mut()
            .map(|r| r.state_mut().row_mut())
            .collect();
        spec.load(self, rows, &[]).await
    }

    // ---- references -----------------------------------------------------------

    /// Fetches the row a typed reference points to, as a record.
    ///
    /// # Errors
    ///
    /// `Error::NotFound` when the row doesn't exist.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let author: Ref<Author> = Author::reference(7);
    /// let author = ctx.fetch_ref(author).await?;
    /// println!("{}", author.name);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_ref<E: Entity>(&self, r: Ref<E>) -> Result<E::Record> {
        let mut found = self.fetch_refs(std::slice::from_ref(&r)).await?;
        if found.is_empty() {
            return Err(Error::NotFound {
                table: E::META.table.to_string(),
            });
        }
        Ok(found.remove(0))
    }

    /// Fetches the rows of many references in one query, as records in the
    /// order given; missing rows are skipped.
    ///
    /// The keys are bound as arrays (`unnest(…) WITH ORDINALITY` joined to
    /// the table), so this is one round trip for any number of references.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let refs = [Genre::reference(3), Genre::reference(1)];
    /// let genres = ctx.fetch_refs(&refs).await?;
    /// assert!(genres.len() <= 2);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn fetch_refs<E: Entity>(&self, refs: &[Ref<E>]) -> Result<Vec<E::Record>> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let meta = E::META;
        let tq = meta.table;
        let cols = meta
            .columns
            .iter()
            .map(|c| q(tq, c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let mut rc = RenderCtx::new();
        rc.push(&format!("SELECT {cols} FROM "));
        render_unnest(&mut rc, key_arrays(refs));
        let on = meta
            .primary_key()
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} = rooq_k.rooq_k{}", q(tq, c), i + 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        rc.push(&format!(
            " JOIN {} ON {on} ORDER BY rooq_k.rooq_ord",
            TableSource::new(meta.schema, meta.table).render_from()
        ));
        let rows = self.query_binds(&rc.sql, &rc.binds).await?;
        let mut items = rows
            .iter()
            .map(|r| E::from_row(r, 0))
            .collect::<Result<Vec<E>>>()?;
        run_loads(self, &mut items, &[]).await?;
        Ok(items
            .into_iter()
            .map(|e| crate::record::into_record(RecordState::new(e, self.clone())))
            .collect())
    }

    /// The references whose rows don't exist, in one query, in the order
    /// given.
    ///
    /// Useful to validate ids from a request before writing anything.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let wanted = [Genre::reference(1), Genre::reference(999)];
    /// let missing = ctx.check_refs(&wanted).await?;
    /// if !missing.is_empty() {
    ///     println!("{} unknown genres", missing.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn check_refs<E: Entity>(&self, refs: &[Ref<E>]) -> Result<Vec<Ref<E>>> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let meta = E::META;
        let tq = meta.table;
        let mut rc = RenderCtx::new();
        rc.push("SELECT rooq_k.rooq_ord FROM ");
        render_unnest(&mut rc, key_arrays(refs));
        let on = meta
            .primary_key()
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} = rooq_k.rooq_k{}", q(tq, c), i + 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        rc.push(&format!(
            " WHERE NOT EXISTS (SELECT 1 FROM {} WHERE {on}) ORDER BY rooq_k.rooq_ord",
            TableSource::new(meta.schema, meta.table).render_from()
        ));
        let rows = self.query_binds(&rc.sql, &rc.binds).await?;
        rows.iter()
            .map(|r| Ok(refs[(r.try_get::<_, i64>(0)? - 1) as usize].clone()))
            .collect()
    }

    // ---- links ------------------------------------------------------------------

    async fn run_links<P: Entity>(&self, owner: &Ref<P>, ops: PendingLinks) -> Result<()> {
        self.transaction(async |tx: DslContext| links::apply_for_key(&tx, &ops, owner).await)
            .await
    }

    /// Links `targets` to `owner` by key, in a transaction; existing links
    /// are kept and duplicates are ignored.
    ///
    /// Neither row is fetched. For a join-table relation this inserts join
    /// rows; for a one-to-many relation it points the children's foreign key
    /// at the owner. Use a record's `book.genres().add(…)` to combine link
    /// changes with column changes in one `store()`.
    ///
    /// # Errors
    ///
    /// `Error::ReferenceNotFound` when a key doesn't exist;
    /// `Error::Unsupported` for a to-one relation (set its foreign key
    /// instead), or a relation that doesn't reference the owner's primary key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.link(Book::genres, Book::reference(42), [Genre::reference(1), Genre::reference(3)])
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn link<P: Entity, T: RelTarget, R: Into<Ref<T::Item>>>(
        &self,
        rel: RelationRef<P, T>,
        owner: impl Into<Ref<P>>,
        targets: impl IntoIterator<Item = R>,
    ) -> Result<()> {
        let mut ops = PendingLinks::for_relation(rel.meta());
        for t in targets {
            ops.add_binds(t.into().into_key().key_binds());
        }
        self.run_links(&owner.into(), ops).await
    }

    /// Removes the links between `owner` and `targets`, by key; links that
    /// don't exist are ignored.
    ///
    /// For a one-to-many relation the children's foreign key is set to NULL,
    /// or the children are deleted with `orphan_removal`.
    ///
    /// # Errors
    ///
    /// As for [`link`](Self::link).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.unlink(Book::genres, Book::reference(42), [Genre::reference(3)]).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn unlink<P: Entity, T: RelTarget, R: Into<Ref<T::Item>>>(
        &self,
        rel: RelationRef<P, T>,
        owner: impl Into<Ref<P>>,
        targets: impl IntoIterator<Item = R>,
    ) -> Result<()> {
        let mut ops = PendingLinks::for_relation(rel.meta());
        for t in targets {
            ops.remove_binds(t.into().into_key().key_binds());
        }
        self.run_links(&owner.into(), ops).await
    }

    /// Makes `targets` the complete set of links of `owner`, by key: links
    /// not in `targets` are removed, missing ones added. An empty `targets`
    /// removes every link.
    ///
    /// # Errors
    ///
    /// As for [`link`](Self::link).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let genre_ids = [1_i64, 4];
    /// ctx.set_links(Book::genres, Book::reference(42), genre_ids.map(Genre::reference))
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_links<P: Entity, T: RelTarget, R: Into<Ref<T::Item>>>(
        &self,
        rel: RelationRef<P, T>,
        owner: impl Into<Ref<P>>,
        targets: impl IntoIterator<Item = R>,
    ) -> Result<()> {
        let mut ops = PendingLinks::for_relation(rel.meta());
        ops.set_binds(
            targets
                .into_iter()
                .map(|t| t.into().into_key().key_binds())
                .collect(),
        );
        self.run_links(&owner.into(), ops).await
    }

    /// Inserts many `(owner, target)` links in one statement, for join-table
    /// relations; pairs that are already linked are skipped.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the relation has no join table;
    /// `Error::ReferenceNotFound` when a key doesn't exist;
    /// `Error::KeyConflict` when a pair disagrees on a `shared(…)` join-table
    /// column (nothing is inserted then).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let pairs = [
    ///     (Book::reference(1), Genre::reference(2)),
    ///     (Book::reference(1), Genre::reference(3)),
    ///     (Book::reference(2), Genre::reference(2)),
    /// ];
    /// ctx.link_pairs(Book::genres, &pairs).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn link_pairs<
        P: Entity,
        T: RelTarget,
        A: Into<Ref<P>> + Clone,
        B: Into<Ref<T::Item>> + Clone,
    >(
        &self,
        rel: RelationRef<P, T>,
        pairs: &[(A, B)],
    ) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let Shape::Join {
            table, near, far, ..
        } = Shape::resolve(rel.meta())?
        else {
            return Err(Error::Unsupported(format!(
                "{}: link_pairs needs a join-table relation",
                rel.name()
            )));
        };
        let owners: Vec<Vec<Bind>> = pairs
            .iter()
            .map(|(a, _)| a.clone().into().into_key().key_binds())
            .collect();
        let targets: Vec<Vec<Bind>> = pairs
            .iter()
            .map(|(_, b)| b.clone().into().into_key().key_binds())
            .collect();
        let mut cols: Vec<&str> = near.clone();
        cols.extend(&far);
        // `join_table(shared(col))`: a column on both sides is written once,
        // and both sides must agree on it.
        let mut picked: Vec<String> = Vec::new();
        let mut agree: Vec<String> = Vec::new();
        for (i, c) in cols.iter().enumerate() {
            match cols[..i].iter().position(|p| p == c) {
                Some(first) => agree.push(format!(
                    "rooq_u.rooq_v{} IS DISTINCT FROM rooq_u.rooq_v{}",
                    first + 1,
                    i + 1
                )),
                None => picked.push(format!("rooq_u.rooq_v{}", i + 1)),
            }
        }
        let mut distinct: Vec<&str> = Vec::new();
        for c in &cols {
            if !distinct.contains(c) {
                distinct.push(c);
            }
        }
        let vs: Vec<String> = (1..=cols.len()).map(|i| format!("rooq_v{i}")).collect();
        let mut rc = RenderCtx::new();
        rc.push("WITH rooq_u AS MATERIALIZED (SELECT * FROM unnest(");
        let mut first = true;
        for (entries, names) in [(&owners, &near), (&targets, &far)] {
            for (i, c) in names.iter().enumerate() {
                if !first {
                    rc.push(", ");
                }
                first = false;
                rc.bind(Arc::new(BindArray(
                    entries.iter().map(|e| e[i].clone()).collect(),
                )));
                rc.push(&format!("::{}[]", sql_type_of(table, c)));
            }
        }
        rc.push(&format!(") AS rooq_u({}))", vs.join(", ")));
        if agree.is_empty() {
            rc.push(&format!(
                " INSERT INTO {} ({}) SELECT {} FROM rooq_u ON CONFLICT DO NOTHING",
                table.qualified_name(),
                list_idents(&distinct),
                picked.join(", ")
            ));
            self.execute_binds(&rc.sql, &rc.binds)
                .await
                .map_err(|e| reference_error(e, &[(rel.meta().owner)()]))?;
            return Ok(());
        }
        // `rooq_bad`: pairs whose shared columns differ; nothing is inserted then.
        rc.push(&format!(
            ", rooq_bad AS (SELECT count(*) AS n FROM rooq_u WHERE {}), \
             rooq_ins AS (INSERT INTO {} ({}) SELECT {} FROM rooq_u WHERE (SELECT n FROM rooq_bad) = 0 ON CONFLICT DO NOTHING) \
             SELECT n FROM rooq_bad",
            agree.join(" OR "),
            table.qualified_name(),
            list_idents(&distinct),
            picked.join(", ")
        ));
        let rows = self
            .query_binds(&rc.sql, &rc.binds)
            .await
            .map_err(|e| reference_error(e, &[(rel.meta().owner)()]))?;
        let bad: i64 = rows.first().map(|r| r.get(0)).unwrap_or(0);
        if bad > 0 {
            return Err(Error::KeyConflict(format!(
                "{}: {bad} pair(s) disagree on a shared join-table column",
                table.qualified_name()
            )));
        }
        Ok(())
    }

    // ---- save and insert ----------------------------------------------------------

    /// Saves an entity struct's columns and, with
    /// [`.relations(…)`](Save::relations), its loaded collections as the
    /// complete sets, like JPA's `merge`.
    ///
    /// Returns a [`Save`] to `.await`. The row is written with
    /// `UPDATE … SET <every writable non-key column> WHERE <key> [AND version = $n]`,
    /// and each listed relation is replaced by its loaded contents, all in
    /// one transaction. Unlike a record's `store()`, every column is written,
    /// changed or not.
    ///
    /// # Errors
    ///
    /// `Error::StaleRecord` (with a version column) or `Error::NoRowsAffected`
    /// when the row is gone; `Error::PartialRelation` when a listed relation
    /// isn't loaded, or was loaded with a filter.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_into().await?.remove(0);
    /// book.title = "Dune (Deluxe Edition)".into();
    /// book.genres.get_mut()?.retain(|g| g.name != "Horror");
    /// ctx.save(&book).relations(Book::genres).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn save<'a, P: Entity>(&'a self, entity: &'a P) -> Save<'a, P> {
        Save {
            ctx: self,
            entity,
            rels: Vec::new(),
            columns: true,
        }
    }

    /// An insert that can also link existing rows and create children, in
    /// one transaction.
    ///
    /// Returns an [`Insert`]: chain [`link`](Insert::link) and
    /// [`with_children`](Insert::with_children), then `.await` it for the
    /// entity struct or call [`returning_record`](Insert::returning_record).
    /// For a plain insert, [`insert_new`](Self::insert_new) is enough.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # fn new_book(isbn: &str, title: &str) -> NewBook {
    /// #     NewBook {
    /// #         isbn: isbn.into(), title: title.into(), author_id: None,
    /// #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
    /// #         version: Defaultable::Default, created_at: Defaultable::Default,
    /// #     }
    /// # }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book: Book = ctx
    ///     .insert(new_book("978-0441013593", "Dune"))
    ///     .link(Book::genres, [Genre::reference(1), Genre::reference(4)])
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn insert<N: NewRow>(&self, new: N) -> Insert<N> {
        Insert {
            ctx: self.clone(),
            new,
            links: Vec::new(),
            children: Vec::new(),
        }
    }
}

// ---- save ----------------------------------------------------------------------

/// A relation [`Save::relations`] can sync: relation constants
/// ([`RelationRef`]) of to-many relations and element collections
/// ([`ElementRef`]).
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// use rooq::SaveRelation;
///
/// let book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_into().await?.remove(0);
/// let changes = Book::genres.pending(&book)?; // replace with the loaded set
/// assert!(!changes.is_empty());
/// # Ok(())
/// # }
/// ```
pub trait SaveRelation<P>: Send + Sync {
    /// The change that makes the stored relation match the loaded one on
    /// `owner`: a complete replacement.
    ///
    /// # Errors
    ///
    /// `Error::PartialRelation` when the relation isn't loaded on `owner`,
    /// or was loaded with a filter (saving it would delete the rows the
    /// filter left out).
    fn pending(&self, owner: &P) -> Result<PendingLinks>;
}

fn require_full<T>(name: &str, rel: &crate::rel::Rel<T>) -> Result<()> {
    if !rel.is_loaded() {
        return Err(Error::PartialRelation {
            relation: name.to_string(),
            state: "not loaded",
        });
    }
    if rel.is_partial() {
        return Err(Error::PartialRelation {
            relation: name.to_string(),
            state: "loaded with a filter",
        });
    }
    Ok(())
}

impl<P: Entity, T: RelTarget> SaveRelation<P> for RelationRef<P, T> {
    fn pending(&self, owner: &P) -> Result<PendingLinks> {
        let rel = self.get(owner);
        require_full(self.name(), rel)?;
        let mut ops = PendingLinks::for_relation(self.meta());
        let items = rel.loaded().map(|v| v.items()).unwrap_or_default();
        ops.set_binds(items.iter().map(|e| e.key().key_binds()).collect());
        Ok(ops)
    }
}

impl<P: Entity, T: ElemTarget + SaveElements> SaveRelation<P> for ElementRef<P, T> {
    fn pending(&self, owner: &P) -> Result<PendingLinks> {
        let rel = self.get(owner);
        require_full(self.meta().name, rel)?;
        let mut ops = PendingLinks::for_relation(self.meta());
        ops.set_binds(rel.loaded().map(|v| v.binds()).unwrap_or_default());
        Ok(ops)
    }
}

/// Element collections whose values can be written back: `Vec<V>` and
/// `BTreeMap<K, V>` of PostgreSQL types.
///
/// Rooq implements it for the collection types element-collection fields
/// use; it lets an [`ElementRef`] be passed to [`Save::relations`].
///
/// # Examples
///
/// ```
/// use rooq::SaveElements;
///
/// let tags = vec!["sale".to_string(), "new".to_string()];
/// assert_eq!(tags.binds().len(), 2); // one row per element
/// ```
pub trait SaveElements {
    /// One row of bind values per element: `[value]`, or `[key, value]` for
    /// maps.
    fn binds(&self) -> Vec<Vec<Bind>>;
}

impl<V: crate::types::PgType + Clone> SaveElements for Vec<V> {
    fn binds(&self) -> Vec<Vec<Bind>> {
        self.iter()
            .map(|v| vec![Arc::new(v.clone()) as Bind])
            .collect()
    }
}

impl<K: crate::types::PgType + Clone + Ord, V: crate::types::PgType + Clone> SaveElements
    for std::collections::BTreeMap<K, V>
{
    fn binds(&self) -> Vec<Vec<Bind>> {
        self.iter()
            .map(|(k, v)| vec![Arc::new(k.clone()) as Bind, Arc::new(v.clone()) as Bind])
            .collect()
    }
}

/// A pending save of an entity struct, from [`DslContext::save`]; `.await`
/// it to run. Resolves to the number of rows updated.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut author = ctx.select_from(AUTHOR).where_(AUTHOR.id.eq(7)).load(Author::books).fetch_into().await?.remove(0);
/// author.books.get_mut()?.retain(|b| b.status != BookStatus::OutOfPrint);
/// // The author's row, then the books no longer listed lose their author_id.
/// ctx.save(&author).relations(Author::books).await?;
/// # Ok(())
/// # }
/// ```
pub struct Save<'a, P: Entity> {
    ctx: &'a DslContext,
    entity: &'a P,
    rels: Vec<Box<dyn SaveRelation<P> + 'a>>,
    columns: bool,
}

impl<'a, P: Entity> Save<'a, P> {
    /// Also syncs this loaded, complete collection: the stored set becomes
    /// what the entity holds. Call it once per relation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_into().await?.remove(0);
    /// ctx.save(&book).relations(Book::genres).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn relations(mut self, rel: impl SaveRelation<P> + 'a) -> Self {
        self.rels.push(Box::new(rel));
        self
    }

    /// Writes only the relations; the row's columns are left alone (and its
    /// version isn't checked or bumped). The save then resolves to 0.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.select_from(BOOK).where_(BOOK.id.eq(42)).load(Book::genres).fetch_into().await?.remove(0);
    /// ctx.save(&book).relations(Book::genres).relations_only().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn relations_only(mut self) -> Self {
        self.columns = false;
        self
    }

    async fn run(self) -> Result<u64> {
        let pending = self
            .rels
            .iter()
            .map(|r| r.pending(self.entity))
            .collect::<Result<Vec<_>>>()?;
        let entity = self.entity;
        let columns = self.columns;
        self.ctx
            .transaction(async |tx: DslContext| {
                let n = if columns {
                    tx.update_entity(entity).await?
                } else {
                    0
                };
                for ops in &pending {
                    let key = links::owner_key(ops.meta, entity)?;
                    links::apply(&tx, ops, &key).await?;
                }
                Ok(n)
            })
            .await
    }
}

impl<'a, P: Entity> IntoFuture for Save<'a, P> {
    type Output = Result<u64>;
    type IntoFuture = BoxFuture<'a, Result<u64>>;
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

impl DslContext {
    /// `UPDATE … SET <every writable non-key column> WHERE <key> [AND version = …]`.
    async fn update_entity<P: Entity>(&self, e: &P) -> Result<u64> {
        let meta = P::META;
        let pk = meta.primary_key();
        let mut params: Vec<&(dyn postgres_types::ToSql + Sync)> = Vec::new();
        let mut sets = Vec::new();
        for (i, c) in meta.columns.iter().enumerate() {
            if c.writable() && !pk.contains(&c.name) && !c.version {
                params.push(e.column_value(i));
                sets.push(format!("{} = ${}", quote_ident(c.name), params.len()));
            }
        }
        let version = meta.version_column();
        if let Some(v) = version {
            sets.push(format!("{0} = {0} + 1", quote_ident(v.name)));
        }
        if sets.is_empty() {
            return Ok(0);
        }
        let mut conds = Vec::new();
        for c in pk.iter().copied().chain(version.map(|v| v.name)) {
            params.push(e.column_value(meta.column_index(c).expect("column")));
            conds.push(format!("{} = ${}", quote_ident(c), params.len()));
        }
        let t = meta.qualified_name();
        let cond = conds.join(" AND ");
        let dml = format!("UPDATE {t} SET {} WHERE {cond}", sets.join(", "));
        let sql = crate::changes::Write {
            meta,
            op: crate::changes::WriteOp::Update,
            ctes: "",
            dml: &dml,
            before: Some((&t, &cond)),
            returning: None,
        }
        .sql();
        let n = self
            .writer(meta)
            .await?
            .execute(&sql, &params)
            .await
            .map_err(|e| reference_error(e, &[meta]))?;
        if n == 0 {
            let table = meta.table.to_string();
            return Err(if version.is_some() {
                Error::StaleRecord { table }
            } else {
                Error::NoRowsAffected { table }
            });
        }
        Ok(n)
    }
}

// ---- insert with links and children ---------------------------------------------

type AfterInsert =
    Box<dyn for<'c> FnOnce(&'c DslContext, Vec<Bind>) -> BoxFuture<'c, Result<()>> + Send>;

/// A pending insert with links and children, from [`DslContext::insert`].
///
/// `.await` it for the inserted entity struct, or call
/// [`returning_record`](Self::returning_record) for an updatable record.
/// The row, its links and its children are written in one transaction.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # fn new_book(isbn: &str, title: &str) -> NewBook {
/// #     NewBook {
/// #         isbn: isbn.into(), title: title.into(), author_id: None,
/// #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
/// #         version: Defaultable::Default, created_at: Defaultable::Default,
/// #     }
/// # }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let author = ctx
///     .insert(NewAuthor { name: "Frank Herbert".into(), email: None })
///     .with_children(Author::books, vec![
///         new_book("978-0441013593", "Dune"),
///         new_book("978-0593098233", "Dune Messiah"),
///     ])
///     .returning_record()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct Insert<N: NewRow> {
    ctx: DslContext,
    new: N,
    links: Vec<PendingLinks>,
    children: Vec<(&'static crate::rel::RelationMeta, AfterInsert)>,
}

impl<N: NewRow + 'static> Insert<N> {
    /// Links existing rows to the new one, after it is inserted (like JPA's
    /// cascade `PERSIST` for links).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # fn new_book(isbn: &str, title: &str) -> NewBook {
    /// #     NewBook {
    /// #         isbn: isbn.into(), title: title.into(), author_id: None,
    /// #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
    /// #         version: Defaultable::Default, created_at: Defaultable::Default,
    /// #     }
    /// # }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx
    ///     .insert(new_book("978-0441013593", "Dune"))
    ///     .link(Book::genres, [Genre::reference(1)])
    ///     .returning_record()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn link<T: RelTarget, R: Into<Ref<T::Item>>>(
        mut self,
        rel: RelationRef<N::Entity, T>,
        targets: impl IntoIterator<Item = R>,
    ) -> Self {
        let mut ops = PendingLinks::for_relation(rel.meta());
        for t in targets {
            ops.add_binds(t.into().into_key().key_binds());
        }
        self.links.push(ops);
        self
    }

    /// Inserts new children pointing at the new row, through a one-to-many
    /// relation: the children's foreign key is filled from the new row's
    /// key, whatever the given rows hold.
    ///
    /// The insert fails with `Error::Unsupported` when `rel` is not a
    /// `one_to_many` relation.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # fn new_book(isbn: &str, title: &str) -> NewBook {
    /// #     NewBook {
    /// #         isbn: isbn.into(), title: title.into(), author_id: None,
    /// #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
    /// #         version: Defaultable::Default, created_at: Defaultable::Default,
    /// #     }
    /// # }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let author = ctx
    ///     .insert(NewAuthor { name: "Ursula K. Le Guin".into(), email: None })
    ///     .with_children(Author::books, vec![new_book("978-0441478125", "The Left Hand of Darkness")])
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_children<C: Entity>(
        mut self,
        rel: RelationRef<N::Entity, Vec<C>>,
        rows: Vec<C::New>,
    ) -> Self
    where
        C::New: 'static,
    {
        let meta = rel.meta();
        let f: AfterInsert = Box::new(move |ctx: &DslContext, owner_key: Vec<Bind>| {
            Box::pin(async move {
                let Shape::ToMany { child, .. } = Shape::resolve(meta)? else {
                    return Err(Error::Unsupported(format!(
                        "{}: with_children needs a one_to_many relation",
                        meta.name
                    )));
                };
                let overrides: Vec<(&'static str, Bind)> =
                    child.iter().copied().zip(owner_key).collect();
                ctx.insert_rows_with::<C::New>(&rows, &overrides).await?;
                Ok(())
            })
        });
        self.children.push((meta, f));
        self
    }

    /// Runs the insert and returns the new row as a record, with defaults
    /// and generated values filled in.
    ///
    /// # Errors
    ///
    /// Database errors of the insert, the links or the children; nothing is
    /// written then.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # fn new_book(isbn: &str, title: &str) -> NewBook {
    /// #     NewBook {
    /// #         isbn: isbn.into(), title: title.into(), author_id: None,
    /// #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
    /// #         version: Defaultable::Default, created_at: Defaultable::Default,
    /// #     }
    /// # }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.insert(new_book("978-0441013593", "Dune")).returning_record().await?;
    /// book.set_status(BookStatus::Published);
    /// book.store().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn returning_record(self) -> Result<<N::Entity as Entity>::Record> {
        let ctx = self.ctx.clone();
        let entity = self.run().await?;
        Ok(crate::record::into_record(RecordState::new(entity, ctx)))
    }

    async fn run(self) -> Result<N::Entity> {
        let Insert {
            ctx,
            new,
            links: pending,
            children,
        } = self;
        ctx.transaction(async |tx: DslContext| {
            let mut rows = tx
                .insert_rows_with::<N>(std::slice::from_ref(&new), &[])
                .await?;
            let entity = rows.remove(0);
            for ops in &pending {
                let key = links::owner_key(ops.meta, &entity)?;
                links::apply(&tx, ops, &key).await?;
            }
            for (meta, f) in children {
                let key = links::owner_key(meta, &entity)?;
                f(&tx, key).await?;
            }
            Ok(entity)
        })
        .await
    }
}

impl<N: NewRow + 'static> IntoFuture for Insert<N> {
    type Output = Result<N::Entity>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<N::Entity>> + Send>>;
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

use std::pin::Pin;

fn list_idents(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}
