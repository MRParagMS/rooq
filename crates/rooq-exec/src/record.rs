//! Updatable records with change tracking.
//!
//! The generated `BookRecord` wraps a [`RecordState<Book>`]: the row plus the
//! set of changed columns and the context that loaded it. `store()` writes only
//! the changed columns and applies optimistic locking when the entity has a
//! `#[rooq(version)]` column.
//!
//! Records come from [`DslContext::fetch_by_pk`], [`DslContext::insert_new`],
//! [`SelectFrom::fetch`](crate::SelectFrom::fetch) and similar methods. They
//! dereference to the entity struct for reading; the generated `set_<field>`
//! methods change a value and mark its column.
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
//! println!("{} costs {}", book.title, book.price);
//! book.set_price(Decimal::new(799, 2));
//! assert_eq!(book.changed_columns(), ["price"]);
//! // UPDATE public.books SET price = $1, version = version + 1
//! //   WHERE id = $2 AND version = $3 RETURNING …
//! book.store().await?;
//! # Ok(())
//! # }
//! ```

use postgres_types::ToSql;

use crate::entity::{Entity, KeyValue};
use crate::error::{Error, Result};
use crate::privacy::reference_error;
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::links::PendingLinks;
use crate::rel::RelationMeta;

/// The state behind a generated record: the row, which columns changed,
/// pending link changes, and the context that loaded it.
///
/// Generated records (`BookRecord`) wrap one and forward `store`, `delete`,
/// `refresh` and the change queries to it; [`RecordOf::state`] reaches it
/// from generic code. Most code never names this type.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// use rooq::RecordState;
///
/// let book = ctx.fetch_by_pk(BOOK, 42).await?;
/// let state: &RecordState<Book> = book.state();
/// assert!(!state.is_dirty());
/// assert_eq!(state.row().id, 42);
/// # Ok(())
/// # }
/// ```
pub struct RecordState<E: Entity> {
    row: E,
    changed: Vec<bool>,
    ctx: DslContext,
    /// Pending link changes, one entry per touched relation.
    links: Vec<PendingLinks>,
    /// `jsonb(update = "paths")`: the documents as loaded, taken before the
    /// first change.
    json_before: Vec<Option<serde_json::Value>>,
}

impl<E: Entity + std::fmt::Debug> std::fmt::Debug for RecordState<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("row", &self.row)
            .field("changed", &self.changed_columns())
            .finish()
    }
}

impl<E: Entity> RecordState<E> {
    /// A clean state for `row`, which will be written through `ctx`.
    ///
    /// Rooq creates states itself when it returns records. Building one by
    /// hand is useful for a row obtained some other way (for example,
    /// decoded from a raw query) that should be updatable.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// use rooq::RecordState;
    ///
    /// let rows = ctx.query("SELECT * FROM books WHERE id = $1", &[&42_i64]).await?;
    /// let book = <Book as Entity>::from_row(&rows[0], 0)?;
    /// let mut state = RecordState::new(book, ctx.clone());
    /// assert!(!state.is_dirty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(row: E, ctx: DslContext) -> Self {
        RecordState {
            row,
            changed: vec![false; E::META.columns.len()],
            ctx,
            links: Vec::new(),
            json_before: vec![None; E::META.columns.len()],
        }
    }

    /// Keeps the document of column `idx` as loaded, before a generated setter
    /// changes it (`update = "paths"`).
    #[doc(hidden)]
    pub fn snapshot_json(&mut self, idx: usize) {
        if self.json_before[idx].is_none() && !self.changed[idx] {
            self.json_before[idx] = self.row.column_json(idx);
        }
    }

    /// The pending link changes of one relation (created on first use).
    #[doc(hidden)]
    pub fn links_mut(&mut self, meta: &'static RelationMeta) -> &mut PendingLinks {
        let pos = match self.links.iter().position(|l| std::ptr::eq(l.meta, meta)) {
            Some(p) => p,
            None => {
                self.links.push(PendingLinks::new(meta));
                self.links.len() - 1
            }
        };
        &mut self.links[pos]
    }

    /// Whether [`store`](Self::store) has anything to write: a changed column
    /// or a pending link change.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// assert!(!book.state().is_dirty());
    /// book.set_title("Dune Messiah".to_string());
    /// assert!(book.state().is_dirty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn is_dirty(&self) -> bool {
        self.changed.iter().any(|c| *c) || self.links.iter().any(|l| !l.is_empty())
    }

    /// The row's current values, including unsaved changes.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// let row: &Book = book.state().row();
    /// assert_eq!(row.id, 42);
    /// # Ok(())
    /// # }
    /// ```
    pub fn row(&self) -> &E {
        &self.row
    }

    /// The row, dropping the change tracking (pending changes are not
    /// written).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// let book: Book = book.into_row();
    /// # Ok(())
    /// # }
    /// ```
    pub fn into_row(self) -> E {
        self.row
    }

    /// The context the record writes through: the one that fetched or
    /// inserted it (a transaction's context when it was loaded inside one).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// assert!(!book.state().context().in_transaction());
    /// # Ok(())
    /// # }
    /// ```
    pub fn context(&self) -> &DslContext {
        &self.ctx
    }

    /// Mutable access for generated setters; they call [`mark`](Self::mark).
    #[doc(hidden)]
    pub fn row_mut(&mut self) -> &mut E {
        &mut self.row
    }

    #[doc(hidden)]
    pub fn mark(&mut self, column_index: usize) {
        self.changed[column_index] = true;
    }

    /// Whether `column` (a SQL column name) was changed since the record was
    /// loaded or stored. Unknown names are `false`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_price(Decimal::new(1299, 2));
    /// assert!(book.is_changed("price"));
    /// assert!(!book.is_changed("title"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn is_changed(&self, column: &str) -> bool {
        E::META
            .column_index(column)
            .is_some_and(|i| self.changed[i])
    }

    /// The SQL names of the columns changed since the record was loaded or
    /// stored, in declaration order.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_status(BookStatus::Published);
    /// book.set_title("Dune".to_string());
    /// assert_eq!(book.changed_columns(), ["title", "status"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn changed_columns(&self) -> Vec<&'static str> {
        E::META
            .columns
            .iter()
            .zip(&self.changed)
            .filter(|(_, c)| **c)
            .map(|(m, _)| m.name)
            .collect()
    }

    /// Forgets which columns changed; the in-memory values stay, so a later
    /// [`store`](Self::store) won't write them. Pending link changes are kept.
    /// To go back to the stored values, use [`refresh`](Self::refresh).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// use rooq::{RecordOf, RecordState};
    ///
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_title("Draft title".to_string());
    /// let state: &mut RecordState<Book> = book.state_mut();
    /// state.reset_changes();
    /// assert!(state.changed_columns().is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub fn reset_changes(&mut self) {
        self.changed.iter_mut().for_each(|c| *c = false);
        self.json_before.iter_mut().for_each(|j| *j = None);
    }

    fn key_clause<'a>(&'a self, params: &mut Vec<&'a (dyn ToSql + Sync)>) -> Result<String> {
        let pk = E::META.primary_key();
        if pk.is_empty() {
            return Err(Error::Unsupported(format!(
                "{} has no primary key",
                E::META.rust_name
            )));
        }
        let key = self.row.key();
        let n = key.key_values().len();
        debug_assert_eq!(n, pk.len());
        let mut parts = Vec::new();
        for c in pk {
            let idx = E::META.column_index(c).expect("primary key column in META");
            params.push(self.row.column_value(idx));
            parts.push(format!("{} = ${}", quote_ident(c), params.len()));
        }
        if let Some(version) = E::META.version_column() {
            let idx = E::META
                .column_index(version.name)
                .expect("version column in META");
            params.push(self.row.column_value(idx));
            parts.push(format!("{} = ${}", quote_ident(version.name), params.len()));
        }
        Ok(parts.join(" AND "))
    }

    fn returning() -> String {
        E::META
            .columns
            .iter()
            .map(|c| quote_ident(c.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Writes the changed columns:
    /// `UPDATE … SET <changed> [, version = version + 1] WHERE <key> [AND version = $n] RETURNING …`.
    ///
    /// The returned row replaces the in-memory values (so triggers, generated
    /// columns and the new version are visible) and the change set is
    /// cleared; loaded relations are kept. Pending link changes
    /// (`book.genres().add(…)`) are written in the same transaction, after
    /// the row. On a JSON column declared with `update = "paths"`, only the
    /// changed paths are written.
    ///
    /// Returns the number of rows written (0 when nothing changed).
    ///
    /// # Errors
    ///
    /// With a version column, `Error::StaleRecord` when the row was changed
    /// or deleted since it was loaded; without one, `Error::NoRowsAffected`
    /// when it was deleted. Pending link changes are kept when the store
    /// fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_price(Decimal::new(1499, 2));
    /// match book.store().await {
    ///     Ok(_) => println!("now version {}", book.version),
    ///     Err(rooq::Error::StaleRecord { .. }) => println!("changed by someone else; reload"),
    ///     Err(e) => return Err(e),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn store(&mut self) -> Result<u64> {
        if !self.links.iter().any(|l| !l.is_empty()) {
            let ctx = self.ctx.clone();
            return self.store_row(&ctx).await;
        }
        let ctx = self.ctx.clone();
        let links = std::mem::take(&mut self.links);
        let result = ctx
            .transaction(async |tx: DslContext| {
                let n = self.store_row(&tx).await?;
                for l in &links {
                    let key = crate::links::owner_key(l.meta, &self.row)?;
                    crate::links::apply(&tx, l, &key).await?;
                }
                Ok(n.max(1))
            })
            .await;
        if result.is_err() {
            self.links = links;
        }
        result
    }

    async fn store_row(&mut self, ctx: &DslContext) -> Result<u64> {
        if !self.changed.iter().any(|c| *c) {
            return Ok(0);
        }
        // Path-level JSON updates: the operations and their owned binds.
        let mut json_ops: Vec<Option<Vec<crate::json::JsonOp>>> = vec![None; E::META.columns.len()];
        let mut arena: Vec<Vec<Box<dyn ToSql + Sync + Send>>> = Vec::new();
        for (i, col) in E::META.columns.iter().enumerate() {
            let paths = col.json.is_some_and(|j| j.update_paths);
            if !self.changed[i] || !paths {
                arena.push(Vec::new());
                continue;
            }
            let ops = match (&self.json_before[i], self.row.column_json(i)) {
                (Some(old), Some(new)) => crate::json::json_diff(old, &new),
                _ => None,
            };
            let mut binds = Vec::new();
            if let Some(ops) = &ops {
                crate::json::update_expr(&quote_ident(col.name), ops, &mut binds, 1);
            }
            json_ops[i] = ops;
            arena.push(binds);
        }
        let fresh = {
            let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
            let mut sets = Vec::new();
            for (i, col) in E::META.columns.iter().enumerate() {
                if !self.changed[i] {
                    continue;
                }
                match &json_ops[i] {
                    Some(ops) if ops.is_empty() => {}
                    Some(ops) => {
                        let first = params.len() + 1;
                        let expr = crate::json::update_expr(
                            &quote_ident(col.name),
                            ops,
                            &mut Vec::new(),
                            first,
                        );
                        for b in &arena[i] {
                            params.push(b.as_ref() as &(dyn ToSql + Sync));
                        }
                        sets.push(format!("{} = {expr}", quote_ident(col.name)));
                    }
                    None => {
                        params.push(self.row.column_value(i));
                        sets.push(format!("{} = ${}", quote_ident(col.name), params.len()));
                    }
                }
            }
            if sets.is_empty() {
                self.reset_changes();
                return Ok(0);
            }
            if let Some(version) = E::META.version_column() {
                sets.push(version.version_bump());
            }
            let cond = self.key_clause(&mut params)?;
            let t = E::META.qualified_name();
            let dml = format!("UPDATE {t} SET {} WHERE {cond}", sets.join(", "));
            let ret = Self::returning();
            let sql = crate::changes::Write {
                meta: E::META,
                op: crate::changes::WriteOp::Update,
                ctes: "",
                dml: &dml,
                before: Some((&t, &cond)),
                returning: Some(&ret),
            }
            .sql();
            let rows = ctx
                .writer(E::META)
                .await?
                .query(&sql, &params)
                .await
                .map_err(|e| reference_error(e, &[E::META]))?;
            match rows.first() {
                Some(row) => E::from_row(row, 0)?,
                None => return Err(self.missing()),
            }
        };
        // Loaded relations survive the refresh of the column values.
        let mut fresh = fresh;
        E::carry_relations(&mut self.row, &mut fresh);
        self.row = fresh;
        self.reset_changes();
        Ok(1)
    }

    /// Deletes the row, checking the version when there is one; returns 1.
    ///
    /// On a `soft_delete` entity this sets the deletion column to `now()`
    /// instead (and refreshes the record); [`hard_delete`](Self::hard_delete)
    /// removes the row.
    ///
    /// # Errors
    ///
    /// `Error::StaleRecord` (with a version column) or
    /// `Error::NoRowsAffected` when the row is gone or was changed
    /// concurrently; `Error::Unsupported` when the entity has no primary key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.delete().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn delete(&mut self) -> Result<u64> {
        match E::META.soft_delete {
            Some(_) => self.set_deleted(true).await,
            None => self.hard_delete().await,
        }
    }

    /// Restores a soft-deleted row, with the children its cascade deleted;
    /// in archive mode, moves the row back from `<table>_archive`. The record
    /// is refreshed from the restored row.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when the entity has no `soft_delete`;
    /// `Error::StaleRecord` / `Error::NoRowsAffected` when the row is gone.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "reviews", soft_delete)]
    /// pub struct Review {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub body: String,
    ///     pub deleted_at: Option<DateTime<Utc>>,
    /// }
    /// # rooq::schema! { pub struct ReviewSchema; pg_version = 18; entities = [Review]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut review = ctx.fetch_by_pk(REVIEW, 7).await?;
    /// review.delete().await?; // deleted_at = now()
    /// review.restore().await?; // deleted_at = NULL
    /// assert!(review.deleted_at.is_none());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn restore(&mut self) -> Result<u64> {
        if E::META.archive {
            let rows = {
                let pk = E::META.primary_key();
                let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
                let mut parts = Vec::new();
                for c in pk {
                    let idx = E::META.column_index(c).expect("primary key column");
                    params.push(self.row.column_value(idx));
                    parts.push(format!("{} = ${}", quote_ident(c), params.len()));
                }
                self.ctx
                    .unarchive_rows(E::META, &parts.join(" AND "), &params)
                    .await?
            };
            let Some(row) = rows.first() else {
                return Err(self.missing());
            };
            let mut fresh = E::from_row(row, 0)?;
            E::carry_relations(&mut self.row, &mut fresh);
            self.row = fresh;
            self.reset_changes();
            return Ok(1);
        }
        if E::META.soft_delete.is_none() {
            return Err(Error::Unsupported(format!(
                "{} has no soft_delete(…)",
                E::META.rust_name
            )));
        }
        self.set_deleted(false).await
    }

    async fn set_deleted(&mut self, deleted: bool) -> Result<u64> {
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
        let cond = self.key_clause(&mut params)?;
        let rows = self
            .ctx
            .set_deleted_rows(E::META, deleted, &cond, &params)
            .await?;
        let Some(row) = rows.first() else {
            return Err(self.missing());
        };
        let mut fresh = E::from_row(row, 0)?;
        E::carry_relations(&mut self.row, &mut fresh);
        self.row = fresh;
        self.reset_changes();
        Ok(1)
    }

    /// A real `DELETE`, also on `soft_delete` entities; returns 1. The
    /// version is checked when there is one.
    ///
    /// # Errors
    ///
    /// `Error::StaleRecord` (with a version column) or
    /// `Error::NoRowsAffected` when the row is gone or was changed
    /// concurrently.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "reviews", soft_delete)]
    /// pub struct Review {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub body: String,
    ///     pub deleted_at: Option<DateTime<Utc>>,
    /// }
    /// # rooq::schema! { pub struct ReviewSchema; pg_version = 18; entities = [Review]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut review = ctx.fetch_by_pk(REVIEW, 7).await?;
    /// review.hard_delete().await?; // DELETE FROM public.reviews WHERE id = $1
    /// # Ok(())
    /// # }
    /// ```
    pub async fn hard_delete(&mut self) -> Result<u64> {
        let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
        let cond = self.key_clause(&mut params)?;
        let dml = format!("DELETE FROM {} WHERE {cond}", E::META.qualified_name());
        let sql = crate::changes::Write {
            meta: E::META,
            op: crate::changes::WriteOp::Delete,
            ctes: "",
            dml: &dml,
            before: None,
            returning: None,
        }
        .sql();
        let n = self.ctx.writer(E::META).await?.execute(&sql, &params).await?;
        if n == 0 { Err(self.missing()) } else { Ok(n) }
    }

    /// Reloads the row from the database, discarding pending column changes.
    ///
    /// Loaded relations are not reloaded: they are reset to not loaded.
    ///
    /// # Errors
    ///
    /// `Error::NoRowsAffected` when the row no longer exists.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_title("Typo".to_string());
    /// book.refresh().await?;
    /// assert!(book.changed_columns().is_empty());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn refresh(&mut self) -> Result<()> {
        let fresh = {
            let pk = E::META.primary_key();
            let key = self.row.key();
            let params = key.key_values();
            let cond = pk
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{} = ${}", quote_ident(c), i + 1))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT {} FROM {} WHERE {cond}",
                Self::returning(),
                E::META.qualified_name()
            );
            let rows = self.ctx.query(&sql, &params).await?;
            match rows.first() {
                Some(row) => E::from_row(row, 0)?,
                None => {
                    return Err(Error::NoRowsAffected {
                        table: E::META.table.to_string(),
                    });
                }
            }
        };
        self.row = fresh;
        self.reset_changes();
        Ok(())
    }

    fn missing(&self) -> Error {
        let table = E::META.table.to_string();
        if E::META.version_column().is_some() {
            Error::StaleRecord { table }
        } else {
            Error::NoRowsAffected { table }
        }
    }
}

/// Implemented by generated records (`BookRecord`): access to the state.
///
/// Write generic code over records with it, as
/// [`DslContext::load_records`] does.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::RecordOf;
///
/// fn dirty<R: RecordOf>(records: &[R]) -> usize {
///     records.iter().filter(|r| r.state().is_dirty()).count()
/// }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let books = ctx.select_from(BOOK).fetch().await?;
/// assert_eq!(dirty(&books), 0);
/// # Ok(())
/// # }
/// ```
pub trait RecordOf: Send {
    /// The entity the record holds.
    type Entity: Entity;
    /// The record's state.
    fn state(&self) -> &RecordState<Self::Entity>;
    /// The record's state, mutably.
    fn state_mut(&mut self) -> &mut RecordState<Self::Entity>;
}

/// `E::Record` from its state, through the conversion `#[derive(Entity)]`
/// generates (`Entity::__record`).
pub(crate) fn into_record<E: Entity>(state: RecordState<E>) -> E::Record {
    E::__record(Box::new(state))
}

/// The body of a generated `Entity::__record`.
#[doc(hidden)]
pub fn record_from<E: Entity, R: From<RecordState<E>>>(state: Box<dyn std::any::Any + Send>) -> R {
    match state.downcast::<RecordState<E>>() {
        Ok(state) => R::from(*state),
        Err(_) => unreachable!("rooq: a record state of another entity"),
    }
}

/// One element of a generated `Entity::__eager_loads`.
#[doc(hidden)]
pub fn erase_load<E: Entity>(
    load: std::sync::Arc<dyn crate::rel::Load<E>>,
) -> Box<dyn std::any::Any + Send + Sync> {
    Box::new(load)
}
