//! Upserts: `INSERT … ON CONFLICT (target) DO UPDATE / DO NOTHING`.
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # fn new_book(isbn: &str, title: &str) -> NewBook {
//! #     NewBook {
//! #         isbn: isbn.into(), title: title.into(), author_id: None,
//! #         price: Defaultable::Default, status: Defaultable::Default, tags: Defaultable::Default,
//! #         version: Defaultable::Default, created_at: Defaultable::Default,
//! #     }
//! # }
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! // Insert, or update the existing book with the same ISBN.
//! ctx.upsert(vec![new_book("978-0441013593", "Dune")]).on(BOOK.isbn).execute().await?;
//! // Insert the genres that don't exist yet.
//! let genres = vec![NewGenre { name: "Fantasy".into() }, NewGenre { name: "Horror".into() }];
//! ctx.upsert(genres).on(GENRE.name).do_nothing().execute().await?;
//! # Ok(())
//! # }
//! ```
//!
//! The target must be the primary key, a unique constraint or a unique
//! index; anything else is `Error::Unsupported` before a statement is sent.
//! On a `soft_delete` entity the conflict target carries the partial
//! index's predicate (`ON CONFLICT (email) WHERE deleted_at IS NULL`), so
//! PostgreSQL picks the partial unique index; a unique index declared with
//! `where_` carries its own predicate the same way.

use crate::dsl::{Column, Table};
use crate::entity::{Entity, NewRow};
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::meta::{ConstraintKind, EntityMeta};
use crate::record::RecordState;

/// A conflict target for [`Upsert::on`] and [`Upsert::update_only`]: a
/// column, a tuple of up to three columns, or a slice of column names.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::ConflictTarget;
///
/// assert_eq!(BOOK.isbn.conflict_columns(), ["isbn"]);
/// assert_eq!((BOOK.title, BOOK.price).conflict_columns(), ["title", "price"]);
/// assert_eq!((&["isbn"][..]).conflict_columns(), ["isbn"]);
/// ```
pub trait ConflictTarget {
    /// The SQL names of the target's columns.
    fn conflict_columns(&self) -> Vec<&'static str>;
}

impl<T> ConflictTarget for Column<T> {
    fn conflict_columns(&self) -> Vec<&'static str> {
        vec![self.name()]
    }
}

impl<A, B> ConflictTarget for (Column<A>, Column<B>) {
    fn conflict_columns(&self) -> Vec<&'static str> {
        vec![self.0.name(), self.1.name()]
    }
}

impl<A, B, C> ConflictTarget for (Column<A>, Column<B>, Column<C>) {
    fn conflict_columns(&self) -> Vec<&'static str> {
        vec![self.0.name(), self.1.name(), self.2.name()]
    }
}

impl ConflictTarget for &[&'static str] {
    fn conflict_columns(&self) -> Vec<&'static str> {
        self.to_vec()
    }
}

enum Action {
    /// `DO UPDATE SET` these columns (`None`: every inserted column but the target).
    Update(Option<Vec<&'static str>>),
    Nothing,
}

/// An `INSERT … ON CONFLICT` builder from [`DslContext::upsert`]; finish it
/// with [`execute`](Self::execute).
///
/// By default a conflicting row is updated with every inserted column except
/// the target's; a version column is incremented.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
/// let genres = vec![NewGenre { name: "Fantasy".into() }];
/// let upsert = ctx.upsert(genres).on(GENRE.name).do_nothing();
/// assert_eq!(upsert.conflict_clause()?, "ON CONFLICT (name) DO NOTHING");
/// # Ok::<(), rooq::Error>(())
/// ```
pub struct Upsert<N: NewRow> {
    ctx: DslContext,
    rows: Vec<N>,
    target: Vec<&'static str>,
    action: Action,
}

impl DslContext {
    /// Inserts `rows`, updating those that conflict on the target given with
    /// [`Upsert::on`] (the primary key when `on` isn't called).
    ///
    /// Returns an [`Upsert`] to configure, then
    /// [`execute`](Upsert::execute). All rows go in one statement (or one per
    /// 60,000 parameters).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let genres = vec![NewGenre { name: "Fantasy".into() }, NewGenre { name: "Horror".into() }];
    /// let stored = ctx.upsert(genres).on(GENRE.name).execute().await?;
    /// assert_eq!(stored.len(), 2); // inserted or updated, with their ids
    /// # Ok(())
    /// # }
    /// ```
    pub fn upsert<N: NewRow>(&self, rows: Vec<N>) -> Upsert<N> {
        Upsert {
            ctx: self.clone(),
            rows,
            target: <N::Entity as Entity>::META.primary_key().to_vec(),
            action: Action::Update(None),
        }
    }
}

/// The partial-index predicate a conflict target needs, or `Err` when no
/// unique key matches it.
///
/// `Ok(None)` for a primary key or unique constraint; `Ok(Some(…))` for a
/// unique index declared with `where_`, or a unique key of a `soft_delete`
/// entity (`deleted_at IS NULL`), so PostgreSQL can infer the partial
/// index.
///
/// # Errors
///
/// `Error::Unsupported` when no primary key, unique constraint or unique
/// index has exactly the target's columns.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::upsert::conflict_predicate;
///
/// assert_eq!(conflict_predicate(Book::META, &["isbn"])?, None);
/// assert!(conflict_predicate(Book::META, &["title"]).is_err());
/// # Ok::<(), rooq::Error>(())
/// ```
pub fn conflict_predicate(meta: &EntityMeta, target: &[&'static str]) -> Result<Option<String>> {
    let same = |cols: &[&str]| cols.len() == target.len() && cols.iter().all(|c| target.contains(c));
    let pk = meta.primary_key();
    let contains_pk = !pk.is_empty() && pk.iter().all(|k| target.contains(k));
    let unique_constraint = meta.constraints.iter().any(|c| match &c.kind {
        ConstraintKind::PrimaryKey { columns, .. } => same(columns),
        ConstraintKind::Unique { columns, .. } => same(columns),
        _ => false,
    }) || same(pk);
    let index = meta
        .indexes
        .iter()
        .find(|i| i.unique && i.expr.is_none() && same(i.columns));
    if !unique_constraint && index.is_none() {
        return Err(Error::Unsupported(format!(
            "{}: no primary key, unique constraint or unique index on ({}) to upsert on",
            meta.rust_name,
            target.join(", ")
        )));
    }
    if let Some(i) = index.filter(|_| !unique_constraint) {
        if let Some(w) = i.where_ {
            return Ok(Some(w.to_string()));
        }
    }
    // Unique keys of a soft-delete entity are partial indexes over live rows.
    Ok(match meta.soft_delete {
        Some(sd) if !contains_pk => Some(format!("{} IS NULL", quote_ident(sd))),
        _ => None,
    })
}

impl<N: NewRow> Upsert<N> {
    /// The conflict target: a unique column or tuple of columns. Without it,
    /// the target is the primary key.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let genres = vec![NewGenre { name: "Fantasy".into() }];
    /// assert_eq!(
    ///     ctx.upsert(genres).on(GENRE.name).conflict_clause()?,
    ///     "ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn on(mut self, target: impl ConflictTarget) -> Self {
        self.target = target.conflict_columns();
        self
    }

    /// `DO NOTHING`: conflicting rows are skipped and not returned.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let genres = vec![NewGenre { name: "Fantasy".into() }];
    /// let clause = ctx.upsert(genres).on(GENRE.name).do_nothing().conflict_clause()?;
    /// assert_eq!(clause, "ON CONFLICT (name) DO NOTHING");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn do_nothing(mut self) -> Self {
        self.action = Action::Nothing;
        self
    }

    /// `DO UPDATE SET` only these columns (each from `EXCLUDED`); the others
    /// keep their stored values. A version column is still incremented.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// # let book = NewBook {
    /// #     isbn: "978-0441013593".into(), title: "Dune".into(), author_id: None,
    /// #     price: Defaultable::Value(Decimal::new(999, 2)), status: Defaultable::Default,
    /// #     tags: Defaultable::Default, version: Defaultable::Default, created_at: Defaultable::Default,
    /// # };
    /// let clause = ctx.upsert(vec![book]).on(BOOK.isbn).update_only(BOOK.price).conflict_clause()?;
    /// assert_eq!(
    ///     clause,
    ///     "ON CONFLICT (isbn) DO UPDATE SET price = EXCLUDED.price, version = books.version + 1"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn update_only(mut self, columns: impl ConflictTarget) -> Self {
        self.action = Action::Update(Some(columns.conflict_columns()));
        self
    }

    /// The `ON CONFLICT …` clause the statement will end with.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when no primary key, unique constraint or unique
    /// index matches the target.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let genres = vec![NewGenre { name: "Fantasy".into() }];
    /// // No `on(…)`: the primary key is the target.
    /// assert_eq!(
    ///     ctx.upsert(genres).conflict_clause()?,
    ///     "ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn conflict_clause(&self) -> Result<String> {
        let meta = <N::Entity as Entity>::META;
        let pred = conflict_predicate(meta, &self.target)?;
        let mut sql = format!(
            "ON CONFLICT ({})",
            self.target
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if let Some(p) = pred {
            sql.push_str(&format!(" WHERE {p}"));
        }
        match &self.action {
            Action::Nothing => sql.push_str(" DO NOTHING"),
            Action::Update(only) => {
                let table = quote_ident(meta.table);
                let mut sets: Vec<String> = match only {
                    Some(cols) => cols.clone(),
                    None => N::insert_columns()
                        .iter()
                        .copied()
                        .filter(|c| !self.target.contains(c))
                        .collect(),
                }
                .into_iter()
                .filter(|c| !meta.columns.iter().any(|m| m.name == *c && m.version))
                .map(|c| format!("{} = EXCLUDED.{}", quote_ident(c), quote_ident(c)))
                .collect();
                for v in meta.columns.iter().filter(|c| c.version) {
                    let q = quote_ident(v.name);
                    sets.push(if v.version_timestamp {
                        format!("{q} = clock_timestamp()")
                    } else {
                        format!("{q} = {table}.{q} + 1")
                    });
                }
                if sets.is_empty() {
                    // Nothing to change: still return the row.
                    let k = quote_ident(self.target[0]);
                    sets.push(format!("{k} = EXCLUDED.{k}"));
                }
                sql.push_str(&format!(" DO UPDATE SET {}", sets.join(", ")));
            }
        }
        Ok(sql)
    }

    /// Runs the statement; returns the inserted and updated rows as records
    /// (not the skipped ones under `do_nothing`).
    ///
    /// # Errors
    ///
    /// As for [`conflict_clause`](Self::conflict_clause), before anything is
    /// sent; `Error::Unsupported` on an entity with a `numbered` column;
    /// database errors (PostgreSQL rejects a statement that touches the same
    /// row twice).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let genres = vec![NewGenre { name: "Fantasy".into() }];
    /// let inserted = ctx.upsert(genres).on(GENRE.name).do_nothing().execute().await?;
    /// if inserted.is_empty() {
    ///     println!("already there");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(self) -> Result<Vec<<N::Entity as Entity>::Record>> {
        let clause = self.conflict_clause()?;
        if let Some(o) = self.ctx.observer() {
            o.on_batch(<N::Entity as Entity>::META.rust_name, self.rows.len());
        }
        let entities = self
            .ctx
            .insert_rows_conflict(&self.rows, &[], Some(&clause))
            .await?;
        Ok(entities
            .into_iter()
            .map(|e| crate::record::into_record(RecordState::new(e, self.ctx.clone())))
            .collect())
    }
}

/// The SQL names of a table's primary-key columns.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// assert_eq!(rooq::upsert::pk_of(BOOK), ["id"]);
/// ```
pub fn pk_of<T: Table>(_table: T) -> Vec<&'static str> {
    <T::Entity as Entity>::META.primary_key().to_vec()
}
