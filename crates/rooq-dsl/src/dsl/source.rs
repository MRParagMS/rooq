//! Table sources, aliases and implicit-join paths.
//!
//! Every [`Column`](super::Column) knows its [`TableSource`]: a plain table, an
//! aliased table, or a table reached through a to-one relationship path such
//! as `BOOK.author()`. A column of a path source makes the query add the join
//! (`LEFT JOIN public.authors AS books_author ON …`) automatically.
//!
//! Sources are `Copy` so generated table constants (`BOOK`) and their columns can
//! be used freely. Runtime aliases and path links are interned: the set of
//! distinct aliases and paths in a program is finite, so interning is bounded.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//!
//! let (sql, _binds) = rooq::dsl::select(BOOK.author().name).from(BOOK).render();
//! assert_eq!(
//!     sql,
//!     "SELECT books_author.name FROM public.books \
//!      LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id"
//! );
//! ```

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use crate::ident::quote_ident;

/// Where a column's table comes from: a plain table, an aliased table, or a
/// to-one path joined implicitly from another source.
///
/// Generated table constants carry one (`BOOK.title.source()`); you rarely
/// build one by hand.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let books = BOOK.title.source();
/// assert_eq!((books.schema, books.table, books.alias), ("public", "books", None));
/// assert!(BOOK.author().name.source().path.is_some());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TableSource {
    /// The table's schema.
    pub schema: &'static str,
    /// The table's name.
    pub table: &'static str,
    /// The alias given with [`with_alias`](Self::with_alias).
    pub alias: Option<&'static str>,
    /// The to-one path step this source is reached through.
    pub path: Option<&'static PathLink>,
}

/// One to-one navigation step: `parent.fk_cols = target.ref_cols`.
///
/// Created (once per parent and name) by the generated path methods such as
/// `BOOK.author()`, through [`intern_path`] or [`intern_path_with`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// let link = BOOK.author().name.source().path.unwrap();
/// assert_eq!((link.name, link.target_table), ("author", "authors"));
/// assert_eq!(link.on, [("author_id", "id")]);
/// assert!(link.optional); // books.author_id is nullable
/// ```
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PathLink {
    /// The source the step starts from.
    pub parent: TableSource,
    /// The path name (`author`), used in the generated alias `books_author`.
    pub name: &'static str,
    /// The joined table's schema.
    pub target_schema: &'static str,
    /// The joined table's name.
    pub target_table: &'static str,
    /// `(column on parent, column on target)` pairs.
    pub on: &'static [(&'static str, &'static str)],
    /// `LEFT JOIN` when the FK is nullable (or any ancestor link is), else `JOIN`.
    pub optional: bool,
    /// The target's `soft_delete` column: the join only sees live rows.
    pub soft_delete: Option<&'static str>,
}

impl TableSource {
    /// A plain table, without alias or path.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::TableSource;
    ///
    /// let books = TableSource::new("public", "books");
    /// assert_eq!(books.render_from(), "public.books");
    /// ```
    pub const fn new(schema: &'static str, table: &'static str) -> Self {
        TableSource {
            schema,
            table,
            alias: None,
            path: None,
        }
    }

    /// The same table under `alias`, as in `FROM public.books AS b`. Columns
    /// of the aliased source are qualified with the alias. Any path is
    /// dropped: the aliased table is joined explicitly.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::TableSource;
    ///
    /// let b = TableSource::new("public", "books").with_alias("b");
    /// assert_eq!(b.render_from(), "public.books AS b");
    /// assert_eq!(b.qualifier(), "b");
    /// ```
    pub fn with_alias(self, alias: &str) -> Self {
        TableSource {
            alias: Some(intern_str(alias)),
            path: None,
            ..self
        }
    }

    /// The source a to-one path leads to.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::dsl::TableSource;
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// let link = BOOK.author().name.source().path.unwrap();
    /// let authors = TableSource::of_path(link);
    /// assert_eq!(authors.qualifier(), "books_author");
    /// ```
    pub fn of_path(link: &'static PathLink) -> Self {
        TableSource {
            schema: link.target_schema,
            table: link.target_table,
            alias: None,
            path: Some(link),
        }
    }

    /// The name other clauses use to refer to this source: the alias, the
    /// path's generated alias (`books_author`, `books_author_publisher` …), or
    /// the table name.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.title.source().qualifier(), "books");
    /// assert_eq!(BOOK.author().name.source().qualifier(), "books_author");
    /// ```
    pub fn qualifier(&self) -> String {
        match (self.alias, self.path) {
            (Some(a), _) => a.to_string(),
            (None, Some(link)) => format!("{}_{}", link.parent.qualifier(), link.name),
            (None, None) => self.table.to_string(),
        }
    }

    /// The source as it appears in `FROM` or `JOIN`: `public.books` or
    /// `public.books AS b`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.title.source().render_from(), "public.books");
    /// assert_eq!(BOOK.author().name.source().render_from(), "public.authors AS books_author");
    /// ```
    pub fn render_from(&self) -> String {
        let base = format!("{}.{}", quote_ident(self.schema), quote_ident(self.table));
        if self.alias.is_some() || self.path.is_some() {
            format!("{base} AS {}", quote_ident(&self.qualifier()))
        } else {
            base
        }
    }

    /// Whether this source, or any path step leading to it, may produce no row,
    /// which makes the implicit join a `LEFT JOIN`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert!(!BOOK.title.source().is_optional());
    /// assert!(BOOK.author().name.source().is_optional()); // author_id is nullable
    /// ```
    pub fn is_optional(&self) -> bool {
        match self.path {
            Some(link) => link.optional || link.parent.is_optional(),
            None => false,
        }
    }

    /// The source at the root of a path chain; a source without a path is its
    /// own root.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    ///
    /// assert_eq!(BOOK.author().name.source().root(), BOOK.title.source());
    /// ```
    pub fn root(&self) -> TableSource {
        match self.path {
            Some(link) => link.parent.root(),
            None => *self,
        }
    }
}

fn str_interner() -> &'static Mutex<HashSet<&'static str>> {
    static I: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    I.get_or_init(Default::default)
}

type PathKey = (TableSource, &'static str);

fn path_interner() -> &'static Mutex<HashMap<PathKey, &'static PathLink>> {
    static I: OnceLock<Mutex<HashMap<PathKey, &'static PathLink>>> = OnceLock::new();
    I.get_or_init(Default::default)
}

/// Returns a `'static` copy of `s`, allocated once per distinct value.
///
/// Used for runtime aliases and labels. The memory is never freed, so only
/// intern values from a bounded set (aliases written in code), never user
/// input.
///
/// # Examples
///
/// ```
/// use rooq::dsl::intern_str;
///
/// let a = intern_str("b");
/// let b = intern_str(&String::from("b"));
/// assert!(std::ptr::eq(a, b));
/// ```
pub fn intern_str(s: &str) -> &'static str {
    let mut set = str_interner().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = set.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// Returns the interned path link for `(parent, name)`. A path's join columns
/// and optionality are fixed by the entity declarations, so `(parent, name)`
/// identifies it; `on` is only evaluated the first time.
///
/// Called by generated path methods; `target` is the joined table's
/// `(schema, table)` and `on` gives `(column on parent, column on target)`
/// pairs.
///
/// # Examples
///
/// ```
/// use rooq::dsl::{TableSource, intern_path};
///
/// let books = TableSource::new("public", "books");
/// let link = intern_path(books, "author", ("public", "authors"), || vec![("author_id", "id")], true, None);
/// let authors = TableSource::of_path(link);
/// assert_eq!(authors.render_from(), "public.authors AS books_author");
/// ```
pub fn intern_path(
    parent: TableSource,
    name: &'static str,
    target: (&'static str, &'static str),
    on: impl FnOnce() -> Vec<(&'static str, &'static str)>,
    optional: bool,
    soft_delete: Option<&'static str>,
) -> &'static PathLink {
    intern_path_with(parent, name, || PathSpec {
        target,
        on: on(),
        optional,
        soft_delete,
    })
}

/// What a path step joins, computed once per `(parent, name)` by
/// [`intern_path_with`].
///
/// # Examples
///
/// ```
/// use rooq::dsl::PathSpec;
///
/// let spec = PathSpec {
///     target: ("public", "authors"),
///     on: vec![("author_id", "id")],
///     optional: true,
///     soft_delete: None,
/// };
/// # let _ = spec;
/// ```
pub struct PathSpec {
    /// `(schema, table)` of the joined table.
    pub target: (&'static str, &'static str),
    /// `(column on parent, column on target)` pairs.
    pub on: Vec<(&'static str, &'static str)>,
    /// Whether the step may produce no row (`LEFT JOIN`).
    pub optional: bool,
    /// The target's `soft_delete` column, if any: the join only sees live rows.
    pub soft_delete: Option<&'static str>,
}

/// Like [`intern_path`], but the whole step is computed lazily: only the first
/// use of `(parent, name)` resolves the relation's tables and columns.
///
/// # Examples
///
/// ```
/// use rooq::dsl::{PathSpec, TableSource, intern_path_with};
///
/// let books = TableSource::new("public", "books");
/// let link = intern_path_with(books, "author", || PathSpec {
///     target: ("public", "authors"),
///     on: vec![("author_id", "id")],
///     optional: true,
///     soft_delete: None,
/// });
/// assert_eq!(link.target_table, "authors");
/// ```
pub fn intern_path_with(
    parent: TableSource,
    name: &'static str,
    spec: impl FnOnce() -> PathSpec,
) -> &'static PathLink {
    let mut map = path_interner().lock().unwrap_or_else(|e| e.into_inner());
    map.entry((parent, name)).or_insert_with(|| {
        let s = spec();
        Box::leak(Box::new(PathLink {
            parent,
            name,
            target_schema: s.target.0,
            target_table: s.target.1,
            on: Box::leak(s.on.into_boxed_slice()),
            optional: s.optional,
            soft_delete: s.soft_delete,
        }))
    })
}
