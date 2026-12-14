//! `UPDATE` and `DELETE` statements over many rows, from
//! [`DslContext::update`] and [`DslContext::delete_from`].
//!
//! For one row by key, [`DslContext::update_by_pk`],
//! [`DslContext::delete_by_pk`] and records are simpler. These statements
//! don't support relationship paths: filter with a subquery
//! ([`SubqueryOps::in_query`](crate::dsl::SubqueryOps::in_query),
//! [`exists`](crate::dsl::exists)) instead.
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
//! let (sql, binds) = ctx
//!     .update(BOOK)
//!     .set(BOOK.price, Decimal::new(999, 2))
//!     .where_(BOOK.id.eq(42))
//!     .render()?;
//! assert_eq!(sql, "UPDATE public.books SET price = $1 WHERE books.id = $2");
//! assert_eq!(binds.len(), 2);
//! # Ok::<(), rooq::Error>(())
//! ```

use std::sync::Arc;

use crate::dsl::{Bind, Column, Condition, IntoExpr, Render, RenderCtx, Table, TableSource};
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::types::PgType;

fn ensure_no_paths(ctx: &RenderCtx, stmt: &str) -> Result<()> {
    if ctx.paths.is_empty() {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "implicit-join paths are not supported in {stmt}; use a subquery or an explicit key condition"
        )))
    }
}

/// An `UPDATE table SET … WHERE …` statement, from [`DslContext::update`].
///
/// Unlike a record's `store()`, it doesn't check or bump a version column
/// unless you set it.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// # let cutoff: DateTime<Utc> = "2016-01-01T00:00:00Z".parse().unwrap();
/// let retired = ctx
///     .update(BOOK)
///     .set(BOOK.status, BookStatus::OutOfPrint)
///     .where_(BOOK.created_at.lt(cutoff))
///     .execute()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct Update<T: Table> {
    ctx: Option<DslContext>,
    table: T,
    sets: Vec<(&'static str, Arc<dyn Render>)>,
    where_: Option<Condition>,
}

impl<T: Table> Update<T> {
    pub(crate) fn new(ctx: Option<DslContext>, table: T) -> Self {
        Update {
            ctx,
            table,
            sets: Vec::new(),
            where_: None,
        }
    }

    /// `SET column = value`; call once per column. Values (bound as
    /// parameters) and same-typed expressions are accepted.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, _) = ctx
    ///     .update(BOOK)
    ///     .set(BOOK.status, BookStatus::Published)
    ///     .set(BOOK.price, Decimal::new(1299, 2))
    ///     .where_(BOOK.id.eq(42))
    ///     .render()?;
    /// assert_eq!(sql, "UPDATE public.books SET status = $1, price = $2 WHERE books.id = $3");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn set<V: PgType>(mut self, column: Column<V>, value: impl IntoExpr<V>) -> Self {
        self.sets.push((column.name(), value.into_render()));
        self
    }

    /// Sets the `WHERE` condition; calling it again ANDs the conditions.
    /// Without one, every row is updated.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, _) = ctx
    ///     .update(BOOK)
    ///     .set(BOOK.status, BookStatus::OutOfPrint)
    ///     .where_(BOOK.created_at.lt(Utc::now()))
    ///     .where_(BOOK.status.eq(BookStatus::Published))
    ///     .render()?;
    /// assert_eq!(
    ///     sql,
    ///     "UPDATE public.books SET status = $1 WHERE (books.created_at < $2 AND books.status = $3)"
    /// );
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn where_(mut self, cond: Condition) -> Self {
        self.where_ = Some(match self.where_.take() {
            Some(prev) => prev & cond,
            None => cond,
        });
        self
    }

    /// Renders the statement: SQL text with `$n` placeholders, and the binds.
    ///
    /// On entities with change events or a `lock_timeout`, the rendered SQL
    /// includes what those features add.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` without any [`set`](Self::set), or when a
    /// condition uses a relationship path.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let empty = ctx.update(BOOK).where_(BOOK.id.eq(1)).render();
    /// assert!(matches!(empty, Err(rooq::Error::Unsupported(_))));
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn render(&self) -> Result<(String, Vec<Bind>)> {
        if self.sets.is_empty() {
            return Err(Error::Unsupported("UPDATE without SET".into()));
        }
        let source: TableSource = self.table.source();
        let mut ctx = RenderCtx::new();
        ctx.push("UPDATE ");
        ctx.push(&source.render_from());
        ctx.push(" SET ");
        for (i, (col, value)) in self.sets.iter().enumerate() {
            if i > 0 {
                ctx.push(", ");
            }
            ctx.push(&quote_ident(col));
            ctx.push(" = ");
            value.render(&mut ctx);
        }
        let mut cond = String::from("TRUE");
        if let Some(w) = &self.where_ {
            ctx.push(" WHERE ");
            let at = ctx.sql.len();
            w.render(&mut ctx);
            cond = ctx.sql[at..].to_string();
        }
        ensure_no_paths(&ctx, "UPDATE")?;
        // App-mode events and lock_timeout floors.
        let meta = <T::Entity as crate::entity::Entity>::META;
        let from = source.render_from();
        let sql = crate::changes::Write {
            meta,
            op: crate::changes::WriteOp::Update,
            ctes: "",
            dml: &ctx.sql,
            before: Some((&from, &cond)),
            returning: None,
        }
        .sql();
        Ok((sql, ctx.binds))
    }

    /// Runs the statement; returns the number of rows updated.
    ///
    /// # Errors
    ///
    /// As for [`render`](Self::render); database errors. A new value that
    /// points at a row that doesn't exist is `Error::ReferenceNotFound`, and
    /// personal data is removed from error details (`Error::Redacted`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let n = ctx
    ///     .update(BOOK)
    ///     .set(BOOK.price, Decimal::new(500, 2))
    ///     .where_(BOOK.status.eq(BookStatus::OutOfPrint))
    ///     .execute()
    ///     .await?;
    /// println!("{n} books repriced");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(&self) -> Result<u64> {
        let (sql, binds) = self.render()?;
        let ctx = self.ctx.as_ref().ok_or(Error::NoContext)?;
        let meta = <T::Entity as crate::entity::Entity>::META;
        ctx.writer(meta)
            .await?
            .execute_binds(&sql, &binds)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[meta]))
    }
}

/// A `DELETE FROM table WHERE …` statement, from
/// [`DslContext::delete_from`].
///
/// It is always a real `DELETE`, also on `soft_delete` entities; use
/// [`DslContext::delete_by_pk`] or records to soft-delete.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let purged = ctx.delete_from(BOOK).where_(BOOK.status.eq(BookStatus::Draft)).execute().await?;
/// # Ok(())
/// # }
/// ```
pub struct Delete<T: Table> {
    ctx: Option<DslContext>,
    table: T,
    where_: Option<Condition>,
}

impl<T: Table> Delete<T> {
    pub(crate) fn new(ctx: Option<DslContext>, table: T) -> Self {
        Delete {
            ctx,
            table,
            where_: None,
        }
    }

    /// Sets the `WHERE` condition; calling it again ANDs the conditions.
    /// Without one, every row is deleted.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, _) = ctx.delete_from(BOOK).where_(BOOK.status.eq(BookStatus::Draft)).render()?;
    /// assert_eq!(sql, "DELETE FROM public.books WHERE books.status = $1");
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn where_(mut self, cond: Condition) -> Self {
        self.where_ = Some(match self.where_.take() {
            Some(prev) => prev & cond,
            None => cond,
        });
        self
    }

    /// Renders the statement: SQL text with `$n` placeholders, and the binds.
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` when a condition uses a relationship path.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # let ctx = DslContext::connect("postgres://localhost/bookstore")?;
    /// let (sql, binds) = ctx.delete_from(GENRE).render()?;
    /// assert_eq!(sql, "DELETE FROM public.genres");
    /// assert!(binds.is_empty());
    /// # Ok::<(), rooq::Error>(())
    /// ```
    pub fn render(&self) -> Result<(String, Vec<Bind>)> {
        let mut ctx = RenderCtx::new();
        ctx.push("DELETE FROM ");
        ctx.push(&self.table.source().render_from());
        if let Some(w) = &self.where_ {
            ctx.push(" WHERE ");
            w.render(&mut ctx);
        }
        ensure_no_paths(&ctx, "DELETE")?;
        let sql = crate::changes::Write {
            meta: <T::Entity as crate::entity::Entity>::META,
            op: crate::changes::WriteOp::Delete,
            ctes: "",
            dml: &ctx.sql,
            before: None,
            returning: None,
        }
        .sql();
        Ok((sql, ctx.binds))
    }

    /// Runs the statement; returns the number of rows deleted.
    ///
    /// # Errors
    ///
    /// As for [`render`](Self::render); database errors, such as a foreign
    /// key that still references a deleted row. Personal data is removed from
    /// error details (`Error::Redacted`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let n = ctx.delete_from(BOOK).where_(BOOK.author_id.is_null()).execute().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(&self) -> Result<u64> {
        let (sql, binds) = self.render()?;
        let ctx = self.ctx.as_ref().ok_or(Error::NoContext)?;
        let meta = <T::Entity as crate::entity::Entity>::META;
        ctx.writer(meta)
            .await?
            .execute_binds(&sql, &binds)
            .await
            .map_err(|e| crate::privacy::reference_error(e, &[meta]))
    }
}
