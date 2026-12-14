//! `multiset(query)`: nested collections in one query, as jOOQ's
//! `MULTISET`. This is the part that needs a [`Select`]; the value type is
//! [`Multiset`].

use std::fmt;
use std::sync::Arc;

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::select::Select;
use crate::dsl::{Field, Multiset, MultisetList, MultisetSource, Render, RenderCtx, SelectList};

/// `COALESCE((SELECT jsonb_agg(j) FROM (<query with list>) AS m(j)), '[]')`.
struct MultisetExpr<L: SelectList> {
    query: Arc<Select<L>>,
    /// The per-row JSON: an array/value, or a keyed object.
    list: Arc<dyn Render>,
}

impl<L: SelectList> Render for MultisetExpr<L> {
    fn render(&self, ctx: &mut RenderCtx) {
        // Its own scope: paths the subquery uses are joined inside it.
        let (sql, _) = ctx.scope(|c| self.query.render_into_list(c, Some(&self.list)));
        ctx.push("COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (");
        ctx.push(&sql);
        ctx.push(") AS rooq_m(j)), '[]'::jsonb)");
    }
}


struct Source<L: SelectList>(Arc<Select<L>>);

impl<L: MultisetList> MultisetSource for Source<L> {
    fn keyed(&self) -> Arc<dyn Render> {
        Arc::new(MultisetExpr {
            list: self.0.list_json_object(),
            query: self.0.clone(),
        })
    }
}

/// `MULTISET (subquery)`: the subquery's rows as a [`Multiset`] in each row
/// of the outer query; empty (never NULL) when there are none. The subquery
/// is usually correlated with the outer query (`.where_(BOOK.author_id.eq(AUTHOR.id))`
/// or `.from(AUTHOR.books())`).
///
/// The elements are the subquery's row type, by position: a tuple, or a
/// single value. For elements by name, convert the field (as jOOQ's
/// `intoMaps`, `into(Class)` and `formatJSON`):
/// [`into_maps`](Field::into_maps), [`into_structs`](Field::into_structs)
/// and [`into_json`](Field::into_json).
///
/// Values inside a multiset go through JSON: the row type must be
/// `Serialize + DeserializeOwned` (tuples of the built-in types are, and
/// `#[derive(PgEnum)]` types are when they derive serde too). `numeric`
/// values are sent as text, so `Decimal` keeps its precision. `bytea`
/// columns don't round-trip; select them outside the multiset.
///
/// Renders `COALESCE((SELECT jsonb_agg(…) FROM (<subquery>) …), '[]'::jsonb)`.
///
/// # Examples
///
/// Each author with the titles and prices of their books:
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{multiset, select};
///
/// let books = multiset(select((AUTHOR.books().title, AUTHOR.books().price)).from(AUTHOR.books()));
/// let query = select((AUTHOR.name, books)).from(AUTHOR);
/// let (sql, _) = query.render();
/// assert!(sql.starts_with("SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM ("));
/// ```
///
/// Run with a context, each row holds a `Multiset<(String, Decimal)>`:
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{multiset, select};
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// // `rows()`: the path's columns with their declared, non-null types.
/// let b = AUTHOR.books().rows();
/// let rows: Vec<(String, Multiset<(String, Decimal)>)> = ctx
///     .select((AUTHOR.name, multiset(select((b.title, b.price)).from(AUTHOR.books()))))
///     .from(AUTHOR)
///     .fetch()
///     .await?;
/// for (author, books) in &rows {
///     println!("{author}: {} books", books.len());
/// }
/// # Ok(())
/// # }
/// ```
pub fn multiset<L>(query: Select<L>) -> Field<Multiset<L::Row>>
where
    L: MultisetList,
    L::Row: Serialize + DeserializeOwned + fmt::Debug + Sync + 'static,
{
    let list = query.list_json();
    let query = Arc::new(query);
    Field::from_render(Arc::new(MultisetExpr {
        query: query.clone(),
        list,
    }))
    .with_origin(Arc::new(Source(query)))
}

/// A multiset whose elements are keyed objects decoded into `T` with serde.
///
/// Deprecated: write `multiset(query).into_structs::<T>()` instead, which
/// does the same.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::dsl::{multiset, select};
///
/// #[derive(Debug, serde::Serialize, serde::Deserialize)]
/// struct Title {
///     title: String,
/// }
///
/// // Instead of `multiset_as::<Title, _>(query)`:
/// let titles = multiset(select(AUTHOR.books().title).from(AUTHOR.books())).into_structs::<Title>();
/// let query = select((AUTHOR.name, titles)).from(AUTHOR);
/// ```
#[deprecated(note = "use `multiset(…).into_structs::<T>()` (or `.into_maps()`, `.into_json()`)")]
pub fn multiset_as<T, L>(query: Select<L>) -> Field<Multiset<T>>
where
    L: MultisetList,
    T: Serialize + DeserializeOwned + fmt::Debug + Send + Sync + 'static,
{
    Field::from_render(Source(Arc::new(query)).keyed())
}

