//! Table types, the nullability parameter and relationship paths.
//!
//! `#[derive(Entity)]` generates a table type per entity (`BookTable<N>`) and
//! a constant for it (`BOOK`). Each relationship becomes a path method on the
//! table type: a to-one path (`BOOK.author()`) returns the target's table
//! type, joined implicitly; a to-many path returns a [`ManyPath`]
//! (`AUTHOR.books()`) or, through a join table, a [`JoinPath`]
//! (`BOOK.genres()`).
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! use rooq_doc_schema::*;
//!
//! // Columns of a to-one path are read through a LEFT JOIN.
//! let (sql, _) = rooq::dsl::select((BOOK.title, BOOK.author().name)).from(BOOK).render();
//! assert_eq!(sql, "SELECT books.title, books_author.name FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id");
//! ```

use std::marker::PhantomData;
use std::ops::Deref;

use rooq_dsl::dsl::{
    Condition, Nullability, Nullable, PathLink, PathSpec, Render, RenderCtx, TableSource,
    intern_path, intern_path_with, intern_str, render_joins,
};
use crate::rel::{RelationMeta, Shape};
use crate::entity::Entity;
use crate::ident::quote_ident;

/// A generated table type (`BookTable`).
///
/// `#[derive(Entity)]` implements it for the table type, whose public fields
/// are the entity's columns (`BOOK.title`) and whose methods are its
/// relationship paths (`BOOK.author()`). A table value is `Copy` and only
/// carries its [`TableSource`]: the table name, an optional alias, or the
/// path it was reached through.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// fn count_rows<T: Table>(table: T) -> String {
///     rooq::dsl::select(rooq::dsl::count()).from(table).render().0
/// }
///
/// assert_eq!(count_rows(BOOK), "SELECT count(*) FROM public.books");
/// ```
pub trait Table: Copy + Send + Sync + 'static {
    /// The entity whose table this is.
    type Entity: Entity;

    /// Where the table's columns come from: the table itself, an alias, or
    /// a relationship path.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.source().qualifier(), "books");
    /// assert_eq!(BOOK.as_("b").source().qualifier(), "b");
    /// ```
    fn source(&self) -> TableSource;

    /// Builds the table type over `source`. Generated code and path
    /// constructors use it; [`as_`](Table::as_) is the usual way to get a
    /// table under another source.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let archived: BookTable = BookTable::with_source(rooq::TableSource::new("archive", "books"));
    /// let (sql, _) = rooq::dsl::select(archived.title).from(archived).render();
    /// assert_eq!(sql, "SELECT books.title FROM archive.books");
    /// ```
    fn with_source(source: TableSource) -> Self;

    /// The same table under an alias: `BOOK.as_("b")` is still a
    /// `BookTable`, so its columns keep their types. Use it for self-joins
    /// and correlated subqueries.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let b = BOOK.as_("b");
    /// let (sql, _) = rooq::dsl::select(b.title).from(b).where_(b.price.gt(Decimal::new(20, 0))).render();
    /// assert_eq!(sql, "SELECT b.title FROM public.books AS b WHERE b.price > $1");
    /// ```
    fn as_(&self, alias: &str) -> Self {
        Self::with_source(self.source().with_alias(alias))
    }
}

/// Builds a to-one path from `parent` to entity `E` (`BOOK.author()`).
///
/// The generated path methods of `references = …` fields call it; you need
/// it only to build a path by hand. `name` identifies the step (paths with
/// the same parent and name are the same join), `fk_columns` are the
/// parent's foreign-key columns, and `ref_columns` the target's referenced
/// columns, empty for the target's primary key. `optional` makes the join a
/// `LEFT JOIN` (a nullable foreign key); `N` should then be `Nullable`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let author: AuthorTable<Nullable> =
///     rooq::dsl::to_one_path::<Author, Nullable>(BOOK.source(), "author", &["author_id"], &[], true);
/// let (by_hand, _) = rooq::dsl::select(author.name).from(BOOK).render();
/// let (generated, _) = rooq::dsl::select(BOOK.author().name).from(BOOK).render();
/// assert_eq!(by_hand, generated);
/// ```
pub fn to_one_path<E: Entity, N: Nullability>(
    parent: TableSource,
    name: &'static str,
    fk_columns: &'static [&'static str],
    ref_columns: &'static [&'static str],
    optional: bool,
) -> E::TableOf<N> {
    let meta = E::META;
    let link = intern_path(
        parent,
        name,
        (meta.schema, meta.table),
        || {
            let refs = if ref_columns.is_empty() {
                meta.primary_key()
            } else {
                ref_columns
            };
            fk_columns
                .iter()
                .copied()
                .zip(refs.iter().copied())
                .collect()
        },
        optional,
        meta.soft_delete,
    );
    <E::TableOf<N> as Table>::with_source(TableSource::of_path(link))
}

/// What `select(…).from(…)` accepts: a table, or a path. A path in `FROM`
/// reads the rows it leads to: in a subquery it is correlated with the outer
/// query's table (`multiset(select(…).from(AUTHOR.books()))`); at the top
/// level the query reads `FROM` the path's root table joined along the path.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// // FROM a table…
/// let (sql, _) = rooq::dsl::select(BOOK.title).from(BOOK).render();
/// assert_eq!(sql, "SELECT books.title FROM public.books");
///
/// // …or FROM a path: every row is a book of some author.
/// let b = AUTHOR.books().rows();
/// let (sql, _) = rooq::dsl::select((AUTHOR.name, b.title)).from(AUTHOR.books()).render();
/// assert_eq!(sql, "SELECT authors.name, authors_books.title FROM public.authors JOIN public.books AS authors_books ON authors_books.author_id = authors.id");
/// ```
pub trait FromTarget {
    /// The entity whose rows the query reads.
    type Entity: Entity;
    /// The source the query's `FROM` clause renders.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::dsl::FromTarget;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.query_source().qualifier(), "books");
    /// ```
    fn query_source(&self) -> TableSource;
}

impl<T: Table> FromTarget for T {
    type Entity = T::Entity;
    fn query_source(&self) -> TableSource {
        self.source()
    }
}

impl<C: Table> FromTarget for ManyPath<C> {
    type Entity = C::Entity;
    fn query_source(&self) -> TableSource {
        self.__rooq_join.source()
    }
}

impl<C: Table> FromTarget for JoinPath<C> {
    type Entity = C::Entity;
    fn query_source(&self) -> TableSource {
        self.__rooq_join.source()
    }
}

/// The table a to-many path joins: every column is nullable, since the parent
/// may have no child (`LEFT JOIN`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::dsl::Joined;
/// use rooq_doc_schema::*;
///
/// let books: Joined<BookTable> = AUTHOR.books().join();
/// // `books.title` is a `Column<Option<String>>`.
/// let (sql, _) = rooq::dsl::select((AUTHOR.name, books.title)).from(AUTHOR).render();
/// assert_eq!(sql, "SELECT authors.name, authors_books.title FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id");
/// ```
pub type Joined<C> = <<C as Table>::Entity as Entity>::TableOf<Nullable>;

fn joined<C: Table>(link: &'static PathLink) -> Joined<C> {
    <Joined<C> as Table>::with_source(TableSource::of_path(link))
}

/// A to-many path (`AUTHOR.books()`): a one-to-many relation, the inverse of a
/// foreign key, an element collection or a join table's rows.
///
/// Used as a table it is an implicit `LEFT JOIN` (`AUTHOR.books().title`): the
/// parent row repeats once per child, and a parent without children appears
/// once with NULL child columns. [`exists`](ManyPath::exists),
/// [`none`](ManyPath::none), [`is_empty`](ManyPath::is_empty) and
/// [`is_not_empty`](ManyPath::is_not_empty) make semi-joins instead, which
/// never repeat the parent. As the argument of `from(…)` it reads the child
/// rows (see [`rows`](ManyPath::rows)).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// // One row per (author, book); authors without books get a NULL title.
/// let (sql, _) = rooq::dsl::select((AUTHOR.name, AUTHOR.books().title)).from(AUTHOR).render();
/// assert_eq!(sql, "SELECT authors.name, authors_books.title FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id");
/// ```
pub struct ManyPath<C: Table> {
    __rooq_link: &'static PathLink,
    __rooq_join: Joined<C>,
    __rooq_c: PhantomData<fn() -> C>,
}

impl<C: Table> Clone for ManyPath<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C: Table> Copy for ManyPath<C> {}

impl<C: Table> Deref for ManyPath<C> {
    type Target = Joined<C>;

    fn deref(&self) -> &Joined<C> {
        &self.__rooq_join
    }
}

impl<C: Table> ManyPath<C> {
    /// A path from `parent` to the rows of `C` whose `child_columns` reference
    /// `parent_columns`.
    ///
    /// The generated path methods call it; you need it only to build a path
    /// that no relation declares. `name` identifies the step: paths with the
    /// same parent and name are the same join.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::ManyPath;
    /// use rooq_doc_schema::*;
    ///
    /// let books = ManyPath::<BookTable>::new(AUTHOR.source(), "books", &["author_id"], &["id"]);
    /// let (sql, _) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(books.is_empty()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE NOT EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id)");
    /// ```
    pub fn new(
        parent: TableSource,
        name: &'static str,
        child_columns: &'static [&'static str],
        parent_columns: &'static [&'static str],
    ) -> Self {
        let meta = <C::Entity as Entity>::META;
        let link = intern_path(
            parent,
            name,
            (meta.schema, meta.table),
            || {
                parent_columns
                    .iter()
                    .copied()
                    .zip(child_columns.iter().copied())
                    .collect()
            },
            true,
            meta.soft_delete,
        );
        Self::from_link(link)
    }

    /// The path of a `one_to_many(mapped_by = …)` relation or an element
    /// collection, resolved from its metadata on first use.
    #[doc(hidden)]
    pub fn from_rel(parent: TableSource, name: &'static str, rel: &'static RelationMeta) -> Self {
        let meta = <C::Entity as Entity>::META;
        let link = intern_path_with(parent, name, || PathSpec {
            target: (meta.schema, meta.table),
            on: match Shape::resolve(rel) {
                Ok(Shape::ToMany { child, parent, .. }) => parent.into_iter().zip(child).collect(),
                Ok(Shape::Elements {
                    owner_columns,
                    owner_refs,
                    ..
                }) => owner_refs.into_iter().zip(owner_columns).collect(),
                other => panic!("{}: not a to-many relation ({other:?})", rel.name),
            },
            optional: true,
            soft_delete: meta.soft_delete,
        });
        Self::from_link(link)
    }

    fn from_link(link: &'static PathLink) -> Self {
        ManyPath {
            __rooq_link: link,
            __rooq_join: joined::<C>(link),
            __rooq_c: PhantomData,
        }
    }

    /// The joined child table (`LEFT JOIN`), as a value: the same table the
    /// path derefs to, with every column nullable.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let books = AUTHOR.books().join();
    /// let (sql, _) = rooq::dsl::select((AUTHOR.name, books.title, books.price)).from(AUTHOR).render();
    /// assert_eq!(sql, "SELECT authors.name, authors_books.title, authors_books.price FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id");
    /// ```
    pub fn join(&self) -> Joined<C> {
        self.__rooq_join
    }

    /// The path's table with its declared (non-null) column types, for a
    /// query that reads `FROM` the path, where every row is a child row.
    /// In any other query, read the nullable columns through the path itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let b = AUTHOR.books().rows();
    /// // `b.title` is a `Column<String>`: no author without books appears.
    /// let (sql, _) = rooq::dsl::select((AUTHOR.name, b.title)).from(AUTHOR.books()).render();
    /// assert_eq!(sql, "SELECT authors.name, authors_books.title FROM public.authors JOIN public.books AS authors_books ON authors_books.author_id = authors.id");
    /// ```
    pub fn rows(&self) -> C {
        C::with_source(self.__rooq_join.source())
    }

    /// The child table under the path's alias (`authors_books`), for the
    /// filters of [`exists`](ManyPath::exists) and [`none`](ManyPath::none),
    /// which receive it as their argument.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(AUTHOR.books().target().source().qualifier(), "authors_books");
    /// ```
    pub fn target(&self) -> C {
        let meta = <C::Entity as Entity>::META;
        let l = self.__rooq_link;
        let alias = format!("{}_{}", l.parent.qualifier(), l.name);
        C::with_source(TableSource::new(meta.schema, meta.table).with_alias(&alias))
    }

    /// `EXISTS (SELECT 1 FROM child WHERE child.fk = parent.key AND …)`:
    /// the parent has at least one child matching `filter`.
    ///
    /// `filter` receives the child table (see [`target`](ManyPath::target)).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(AUTHOR.name)
    ///     .from(AUTHOR)
    ///     .where_(AUTHOR.books().exists(|b| b.price.gt(Decimal::new(50, 0))))
    ///     .render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.price > $1)");
    /// ```
    pub fn exists(&self, filter: impl FnOnce(C) -> Condition) -> Condition {
        self.semi(Some(filter(self.target())), false)
    }

    /// `EXISTS` without a filter: the parent has at least one child.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.books().is_not_empty()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id)");
    /// ```
    pub fn is_not_empty(&self) -> Condition {
        self.semi(None, false)
    }

    /// `NOT EXISTS` without a filter: the parent has no child.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.books().is_empty()).render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE NOT EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id)");
    /// ```
    pub fn is_empty(&self) -> Condition {
        self.semi(None, true)
    }

    /// `NOT EXISTS`: the parent has no child matching the filter.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// // Authors with nothing out of print.
    /// let (sql, _) = rooq::dsl::select(AUTHOR.name)
    ///     .from(AUTHOR)
    ///     .where_(AUTHOR.books().none(|b| b.status.eq(BookStatus::OutOfPrint)))
    ///     .render();
    /// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE NOT EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.status = $1)");
    /// ```
    pub fn none(&self, filter: impl FnOnce(C) -> Condition) -> Condition {
        self.semi(Some(filter(self.target())), true)
    }

    fn semi(&self, filter: Option<Condition>, negated: bool) -> Condition {
        Condition::from_render(Exists {
            link: self.__rooq_link,
            child: self.target().source(),
            filter,
            negated,
        })
    }
}

struct Exists {
    link: &'static PathLink,
    child: TableSource,
    filter: Option<Condition>,
    negated: bool,
}

impl Render for Exists {
    fn render(&self, ctx: &mut RenderCtx) {
        let parent = self.link.parent;
        let child_q = quote_ident(&self.child.qualifier());
        let parent_q = quote_ident(&parent.qualifier());
        let (filter_sql, paths) = ctx.scope(|c| {
            if let Some(f) = &self.filter {
                c.push(" AND ");
                f.render(c);
            }
        });
        // The parent reference belongs to the outer query and may need its joins.
        ctx.note_source(parent);
        let mut joins = String::new();
        render_joins(&paths, &mut joins);
        let on = self
            .link
            .on
            .iter()
            .map(|(p, c)| {
                format!(
                    "{child_q}.{} = {parent_q}.{}",
                    quote_ident(c),
                    quote_ident(p)
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        ctx.push(if self.negated {
            "NOT EXISTS (SELECT 1 FROM "
        } else {
            "EXISTS (SELECT 1 FROM "
        });
        ctx.push(&self.child.render_from());
        ctx.push(&joins);
        ctx.push(" WHERE ");
        ctx.push(&on);
        ctx.push(&filter_sql);
        ctx.push(")");
    }
}

/// A to-one path resolved from a relation's metadata, joined as optional.
///
/// The generated path of an inverse one-to-one (`USERS.profile()`, where the
/// foreign key is on `profiles`) calls it: the target is nullable, since a
/// user may have no profile. It also accepts the owning side of a
/// `many_to_one` or `one_to_one` relation.
///
/// # Panics
///
/// Panics when the path is first rendered if `rel` is not a to-one relation.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let rel = Book::META.relations.iter().find(|r| r.name == "Book::author").unwrap();
/// let author: AuthorTable<Nullable> = rooq::dsl::to_one_path_rel::<Author, Nullable>(BOOK.source(), "author", rel);
/// let (sql, _) = rooq::dsl::select((BOOK.title, author.name)).from(BOOK).render();
/// assert_eq!(sql, "SELECT books.title, books_author.name FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id");
/// ```
pub fn to_one_path_rel<E: Entity, N: Nullability>(
    parent: TableSource,
    name: &'static str,
    rel: &'static RelationMeta,
) -> E::TableOf<N> {
    to_one_path_via::<E, N>(parent, name, rel, true)
}

/// A to-one path for a `many_to_one` or `one_to_one` relation, either side,
/// resolved from its metadata (composite foreign keys included). `optional`:
/// the FK is nullable, or the relation is the inverse side.
#[doc(hidden)]
pub fn to_one_path_via<E: Entity, N: Nullability>(
    parent: TableSource,
    name: &'static str,
    rel: &'static RelationMeta,
    optional: bool,
) -> E::TableOf<N> {
    let meta = E::META;
    let link = intern_path_with(parent, name, || PathSpec {
        target: (meta.schema, meta.table),
        on: match Shape::resolve(rel) {
            Ok(Shape::ToOne { fk, refs }) => fk.into_iter().zip(refs).collect(),
            Ok(Shape::ToMany { child, parent, .. }) => parent.into_iter().zip(child).collect(),
            other => panic!("{}: not a to-one relation ({other:?})", rel.name),
        },
        optional,
        soft_delete: meta.soft_delete,
    });
    <E::TableOf<N> as Table>::with_source(TableSource::of_path(link))
}

/// A to-many path through a join table (`BOOK.genres()`): managed join
/// tables, `mapped_by` sides and `through` junctions. The join table is
/// skipped in the DSL: columns and conditions are written on the target.
///
/// Used as a table it joins both the join table and the target (`LEFT JOIN`),
/// one result row per linked target; [`exists`](JoinPath::exists),
/// [`none`](JoinPath::none), [`is_empty`](JoinPath::is_empty) and
/// [`is_not_empty`](JoinPath::is_not_empty) make semi-joins instead. The
/// join table's own rows are reachable through the generated `_link` path
/// (`BOOK.genres_link()`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::*;
///
/// let (sql, _) = rooq::dsl::select((BOOK.title, BOOK.genres().name)).from(BOOK).render();
/// assert_eq!(sql, "SELECT books.title, books_genres_link_genres.name FROM public.books LEFT JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id LEFT JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id");
/// ```
pub struct JoinPath<C: Table> {
    /// Parent → join table.
    __rooq_hop: &'static PathLink,
    /// Join table → target.
    __rooq_link: &'static PathLink,
    __rooq_join: Joined<C>,
    __rooq_c: PhantomData<fn() -> C>,
}

impl<C: Table> Clone for JoinPath<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C: Table> Copy for JoinPath<C> {}

impl<C: Table> Deref for JoinPath<C> {
    type Target = Joined<C>;

    fn deref(&self) -> &Joined<C> {
        &self.__rooq_join
    }
}

fn join_shape(rel: &'static RelationMeta) -> Shape {
    match Shape::resolve(rel) {
        Ok(s @ Shape::Join { .. }) => s,
        Ok(_) => panic!("{}: not a join-table relation", rel.name),
        Err(e) => panic!("{e}"),
    }
}

impl<C: Table> JoinPath<C> {
    #[doc(hidden)]
    pub fn new(parent: TableSource, name: &'static str, rel: &'static RelationMeta) -> Self {
        // Same step name as `USERS.roles_link()`: both reach the same rows.
        let hop_name = intern_str(&format!("{name}_link"));
        let hop = intern_path_with(parent, hop_name, || {
            let Shape::Join {
                table,
                near,
                near_refs,
                ..
            } = join_shape(rel)
            else {
                unreachable!()
            };
            PathSpec {
                target: (table.schema, table.table),
                on: near_refs.into_iter().zip(near).collect(),
                optional: true,
                soft_delete: table.soft_delete,
            }
        });
        let meta = <C::Entity as Entity>::META;
        let link = intern_path_with(TableSource::of_path(hop), name, || {
            let Shape::Join { far, far_refs, .. } = join_shape(rel) else {
                unreachable!()
            };
            PathSpec {
                target: (meta.schema, meta.table),
                on: far.into_iter().zip(far_refs).collect(),
                optional: true,
                soft_delete: meta.soft_delete,
            }
        });
        JoinPath {
            __rooq_hop: hop,
            __rooq_link: link,
            __rooq_join: joined::<C>(link),
            __rooq_c: PhantomData,
        }
    }

    /// The joined target table (`LEFT JOIN` through the join table), as a
    /// value: the same table the path derefs to, with every column nullable.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let genres = BOOK.genres().join();
    /// let (sql, _) = rooq::dsl::select((BOOK.title, genres.name)).from(BOOK).render();
    /// assert_eq!(sql, "SELECT books.title, books_genres_link_genres.name FROM public.books LEFT JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id LEFT JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id");
    /// ```
    pub fn join(&self) -> Joined<C> {
        self.__rooq_join
    }

    /// The path's table with its declared (non-null) column types, for a
    /// query that reads `FROM` the path, where every row is a linked target.
    /// In any other query, read the nullable columns through the path itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let g = BOOK.genres().rows();
    /// let (sql, _) = rooq::dsl::select((BOOK.title, g.name)).from(BOOK.genres()).render();
    /// assert_eq!(sql, "SELECT books.title, books_genres_link_genres.name FROM public.books JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id");
    /// ```
    pub fn rows(&self) -> C {
        C::with_source(self.__rooq_join.source())
    }

    /// The target table under the path's alias (`books_genres`), for the
    /// filters of [`exists`](JoinPath::exists) and [`none`](JoinPath::none),
    /// which receive it as their argument.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.genres().target().source().qualifier(), "books_genres");
    /// ```
    pub fn target(&self) -> C {
        let meta = <C::Entity as Entity>::META;
        let alias = format!(
            "{}_{}",
            self.__rooq_hop.parent.qualifier(),
            self.__rooq_link.name
        );
        C::with_source(TableSource::new(meta.schema, meta.table).with_alias(&alias))
    }

    /// `EXISTS (SELECT 1 FROM join JOIN target … WHERE join.near = parent.key AND …)`:
    /// the parent is linked to at least one target matching `filter`.
    ///
    /// `filter` receives the target table (see [`target`](JoinPath::target)).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(BOOK.title)
    ///     .from(BOOK)
    ///     .where_(BOOK.genres().exists(|g| g.name.eq("Science fiction")))
    ///     .render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE EXISTS (SELECT 1 FROM public.book_genres AS books_genres_link JOIN public.genres AS books_genres ON books_genres.id = books_genres_link.genre_id WHERE books_genres_link.book_id = books.id AND books_genres.name = $1)");
    /// ```
    pub fn exists(&self, filter: impl FnOnce(C) -> Condition) -> Condition {
        self.semi(Some(filter(self.target())), false)
    }

    /// `EXISTS` without a filter: the parent is linked to at least one
    /// target.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.genres().is_not_empty()).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE EXISTS (SELECT 1 FROM public.book_genres AS books_genres_link JOIN public.genres AS books_genres ON books_genres.id = books_genres_link.genre_id WHERE books_genres_link.book_id = books.id)");
    /// ```
    pub fn is_not_empty(&self) -> Condition {
        self.semi(None, false)
    }

    /// `NOT EXISTS` without a filter: the parent has no link.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// // Books without any genre.
    /// let (sql, _) = rooq::dsl::select(BOOK.title).from(BOOK).where_(BOOK.genres().is_empty()).render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE NOT EXISTS (SELECT 1 FROM public.book_genres AS books_genres_link JOIN public.genres AS books_genres ON books_genres.id = books_genres_link.genre_id WHERE books_genres_link.book_id = books.id)");
    /// ```
    pub fn is_empty(&self) -> Condition {
        self.semi(None, true)
    }

    /// `NOT EXISTS`: the parent is linked to no target matching the filter.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq_doc_schema::*;
    ///
    /// let (sql, _) = rooq::dsl::select(BOOK.title)
    ///     .from(BOOK)
    ///     .where_(BOOK.genres().none(|g| g.name.eq("Horror")))
    ///     .render();
    /// assert_eq!(sql, "SELECT books.title FROM public.books WHERE NOT EXISTS (SELECT 1 FROM public.book_genres AS books_genres_link JOIN public.genres AS books_genres ON books_genres.id = books_genres_link.genre_id WHERE books_genres_link.book_id = books.id AND books_genres.name = $1)");
    /// ```
    pub fn none(&self, filter: impl FnOnce(C) -> Condition) -> Condition {
        self.semi(Some(filter(self.target())), true)
    }

    fn semi(&self, filter: Option<Condition>, negated: bool) -> Condition {
        Condition::from_render(JoinExists {
            hop: self.__rooq_hop,
            link: self.__rooq_link,
            target: self.target().source(),
            filter,
            negated,
        })
    }
}

struct JoinExists {
    hop: &'static PathLink,
    link: &'static PathLink,
    target: TableSource,
    filter: Option<Condition>,
    negated: bool,
}

impl Render for JoinExists {
    fn render(&self, ctx: &mut RenderCtx) {
        let parent = self.hop.parent;
        let jalias = format!("{}_{}", parent.qualifier(), self.hop.name);
        let jq = quote_ident(&jalias);
        let tq = quote_ident(&self.target.qualifier());
        let pq = quote_ident(&parent.qualifier());
        let (filter_sql, paths) = ctx.scope(|c| {
            if let Some(f) = &self.filter {
                c.push(" AND ");
                f.render(c);
            }
        });
        ctx.note_source(parent);
        let mut joins = String::new();
        render_joins(&paths, &mut joins);
        let link = self
            .link
            .on
            .iter()
            .map(|(f, r)| format!("{tq}.{} = {jq}.{}", quote_ident(r), quote_ident(f)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let on = self
            .hop
            .on
            .iter()
            .map(|(r, n)| format!("{jq}.{} = {pq}.{}", quote_ident(n), quote_ident(r)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let jfrom = TableSource::new(self.hop.target_schema, self.hop.target_table)
            .with_alias(&jalias)
            .render_from();
        ctx.push(if self.negated {
            "NOT EXISTS (SELECT 1 FROM "
        } else {
            "EXISTS (SELECT 1 FROM "
        });
        ctx.push(&jfrom);
        ctx.push(&format!(" JOIN {} ON {link}", self.target.render_from()));
        ctx.push(&joins);
        ctx.push(" WHERE ");
        ctx.push(&on);
        ctx.push(&filter_sql);
        ctx.push(")");
    }
}
