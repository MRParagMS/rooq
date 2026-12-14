//! Select lists: what a `SELECT` returns and how each row decodes.
//!
//! A select list is one expression, a tuple of up to twelve
//! ([`SelectList`]), or a whole entity row. Each row decodes into the
//! matching Rust value: `select((BOOK.title, BOOK.price))` yields
//! `(String, Decimal)` rows.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//!
//! let (sql, _binds) = rooq::dsl::select((BOOK.title, BOOK.price.as_("cost"))).from(BOOK).render();
//! assert_eq!(sql, "SELECT books.title, books.price AS cost FROM public.books");
//! ```


use tokio_postgres::Row;

use super::expr::{Column, Expr, Field, Render, RenderCtx};
use crate::error::{Error, Result};
use crate::ident::quote_ident;
use crate::types::PgType;

/// A single selectable expression: a [`Column`], a [`Field`] or an
/// [`Aliased`] expression. Tuples of items form a [`SelectList`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::SelectItem;
/// # use rooq_doc_schema::*;
///
/// assert_eq!(BOOK.title.key(), Some("title"));
/// assert_eq!(BOOK.price.as_("cost").alias(), Some("cost"));
/// ```
pub trait SelectItem: Render + Clone {
    /// The Rust type of the item's value.
    type Out: PgType;

    /// The output name given with `.as_("…")`: rendered as `AS "…"`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::SelectItem;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.title.alias(), None);
    /// assert_eq!(BOOK.title.as_("book_title").alias(), Some("book_title"));
    /// ```
    fn alias(&self) -> Option<&'static str> {
        None
    }

    /// The item's key in JSON objects (`fetch_json`, `fetch_as`, multiset
    /// conversions): the alias, else the column's name. `None` for an
    /// unaliased computed field, which is then keyed by position
    /// (`column1`, …).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::SelectItem;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.price.key(), Some("price"));
    /// assert_eq!(BOOK.price.as_("cost").key(), Some("cost"));
    /// assert_eq!(count().key(), None);
    /// ```
    fn key(&self) -> Option<&'static str> {
        self.alias()
    }
}

impl<T: PgType> SelectItem for Column<T> {
    type Out = T;
    fn key(&self) -> Option<&'static str> {
        Some(self.name())
    }
}

impl<T: PgType> SelectItem for Field<T> {
    type Out = T;
}

/// An expression with an output name: `BOOK.title.as_("book_title")` renders
/// `books.title AS book_title` in a select list, and names the JSON key.
///
/// Created by [`Column::as_`] and [`Field::as_`]. Outside a select list it
/// renders as the bare expression, so it can also be ordered by or compared.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::{count, select};
/// # use rooq_doc_schema::*;
///
/// let n = count().as_("n");
/// let (sql, _binds) = select((BOOK.status, n.clone()))
///     .from(BOOK)
///     .group_by(BOOK.status)
///     .order_by(n.desc())
///     .render();
/// assert_eq!(
///     sql,
///     "SELECT books.status, count(*) AS n FROM public.books GROUP BY books.status ORDER BY count(*) DESC"
/// );
/// ```
pub struct Aliased<E> {
    inner: E,
    alias: &'static str,
}

impl<E: Clone> Clone for Aliased<E> {
    fn clone(&self) -> Self {
        Aliased {
            inner: self.inner.clone(),
            alias: self.alias,
        }
    }
}

impl<E: SelectItem> Aliased<E> {
    /// The output name.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.title.as_("book_title").alias_name(), "book_title");
    /// ```
    pub fn alias_name(&self) -> &'static str {
        self.alias
    }
}

/// Only the expression: `AS` belongs to the select list, so an aliased item
/// can also be used in `ORDER BY` or inside a JSON object.
impl<E: SelectItem> Render for Aliased<E> {
    fn render(&self, ctx: &mut RenderCtx) {
        self.inner.render(ctx);
    }
}

/// Usable as an expression (`login.desc()`, `login.eq(…)`): renders the
/// aliased expression itself.
impl<E: SelectItem> Expr for Aliased<E> {
    type Type = E::Out;
}

impl<E: SelectItem> SelectItem for Aliased<E> {
    type Out = E::Out;
    fn alias(&self) -> Option<&'static str> {
        Some(self.alias)
    }
}

impl<E: SelectItem + Send + Sync + 'static> SelectList for Aliased<E> {
    type Row = E::Out;
    fn render_list(&self, ctx: &mut RenderCtx) {
        self.render(ctx);
        ctx.push(" AS ");
        ctx.push(&quote_ident(self.alias));
    }
    fn decode(row: &Row) -> Result<E::Out> {
        get(row, 0)
    }
}

impl<T: PgType> Column<T> {
    /// `column AS "alias"`: names the output column and its JSON key.
    ///
    /// The alias is quoted when needed, like any identifier.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select((BOOK.id, BOOK.title.as_("Title"))).from(BOOK).render();
    /// assert_eq!(sql, "SELECT books.id, books.title AS \"Title\" FROM public.books");
    /// ```
    pub fn as_(&self, alias: &str) -> Aliased<Self> {
        Aliased {
            inner: *self,
            alias: super::source::intern_str(alias),
        }
    }
}

impl<T: PgType> Field<T> {
    /// `expr AS "alias"`: names the output column and its JSON key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::lower;
    /// # use rooq_doc_schema::*;
    ///
    /// let (sql, _binds) = rooq::dsl::select(lower(BOOK.title).as_("t")).from(BOOK).render();
    /// assert_eq!(sql, "SELECT lower(books.title) AS t FROM public.books");
    /// ```
    pub fn as_(&self, alias: &str) -> Aliased<Self> {
        Aliased {
            inner: self.clone(),
            alias: super::source::intern_str(alias),
        }
    }
}

/// What a `SELECT` returns: a single expression, a tuple of expressions, or a
/// whole entity row.
///
/// Implemented for [`Column`], [`Field`], [`Aliased`], tuples of up to
/// twelve [`SelectItem`]s, and by generated table types for whole-row
/// selects.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// // `(Column<String>, Column<Decimal>)` decodes each row as `(String, Decimal)`.
/// let rows: Vec<(String, Decimal)> = ctx.select((BOOK.title, BOOK.price)).from(BOOK).fetch().await?;
/// # Ok(())
/// # }
/// ```
pub trait SelectList: Send + Sync + 'static {
    /// The Rust value each row decodes into.
    type Row: Send;
    /// Renders the select list (with `AS` aliases) into `ctx`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::{RenderCtx, SelectList};
    /// # use rooq_doc_schema::*;
    ///
    /// let mut ctx = RenderCtx::new();
    /// (BOOK.title, BOOK.price.as_("cost")).render_list(&mut ctx);
    /// assert_eq!(ctx.sql, "books.title, books.price AS cost");
    /// ```
    fn render_list(&self, ctx: &mut RenderCtx);
    /// Decodes one result row.
    ///
    /// # Errors
    ///
    /// `Error::Decode` when a column doesn't hold the expected type.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq::dsl::{Column, SelectList};
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rows = ctx.query("SELECT 'Dune'::text, 9.99::numeric", &[]).await?;
    /// let (title, price) = <(Column<String>, Column<Decimal>)>::decode(&rows[0])?;
    /// # Ok(())
    /// # }
    /// ```
    fn decode(row: &Row) -> Result<Self::Row>;
}

fn get<T: PgType>(row: &Row, idx: usize) -> Result<T> {
    row.try_get::<_, T>(idx)
        .map_err(|e| Error::decode(row, idx, e))
}

impl<T: PgType> SelectList for Column<T> {
    type Row = T;
    fn render_list(&self, ctx: &mut RenderCtx) {
        self.render(ctx);
    }
    fn decode(row: &Row) -> Result<T> {
        get(row, 0)
    }
}

impl<T: PgType> SelectList for Field<T> {
    type Row = T;
    fn render_list(&self, ctx: &mut RenderCtx) {
        self.render(ctx);
    }
    fn decode(row: &Row) -> Result<T> {
        get(row, 0)
    }
}

macro_rules! tuple_list {
    ($($name:ident $idx:tt),+) => {
        impl<$($name: SelectItem),+> SelectList for ($($name,)+) {
            type Row = ($($name::Out,)+);
            fn render_list(&self, ctx: &mut RenderCtx) {
                $(
                    if $idx > 0 { ctx.push(", "); }
                    self.$idx.render(ctx);
                    if let Some(a) = self.$idx.alias() {
                        ctx.push(" AS ");
                        ctx.push(&quote_ident(a));
                    }
                )+
            }
            fn decode(row: &Row) -> Result<Self::Row> {
                Ok(($(get::<$name::Out>(row, $idx)?,)+))
            }
        }
    };
}

tuple_list!(A 0);
tuple_list!(A 0, B 1);
tuple_list!(A 0, B 1, C 2);
tuple_list!(A 0, B 1, C 2, D 3);
tuple_list!(A 0, B 1, C 2, D 3, E 4);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10);
tuple_list!(A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11);
