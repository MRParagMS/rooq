//! Column traits: reusable conditions over entities that share a column
//! convention, declared with `#[rooq(implements(SoftDelete, …))]`.
//!
//! The macro implements a trait on the entity's table type by returning the
//! entity's own column; a missing field or a field of the wrong type is a
//! compile error at the `implements` site. Any other trait path gets an
//! empty impl, so marker traits and traits made only of default methods work
//! too: write your own trait over [`Table`] and list it in `implements(…)`.
//!
//! | Trait | Required field |
//! |---|---|
//! | [`SoftDelete`] | `deleted_at: Option<DateTime<Utc>>` (or the `soft_delete(column = …)` column) |
//! | [`Timestamps`] | `created_at: DateTime<Utc>` and `updated_at: DateTime<Utc>` |
//! | [`Versioned`] | an `i64` field marked `#[rooq(version)]` |
//!
//! # Examples
//!
//! Generic code over every soft-deletable table:
//!
//! ```
//! use rooq::prelude::*;
//!
//! #[derive(Entity, Debug, Clone)]
//! #[rooq(table = "sessions", implements(SoftDelete))]
//! pub struct Session {
//!     #[rooq(primary_key)]
//!     pub id: Uuid,
//!     pub deleted_at: Option<DateTime<Utc>>,
//! }
//! rooq::schema! { pub struct Sessions; pg_version = 18; entities = [Session]; }
//!
//! fn live_ids<T: SoftDelete>(table: T, id: rooq::Column<Uuid>) -> String {
//!     rooq::dsl::select(id).from(table).where_(table.live()).render().0
//! }
//!
//! # fn main() {
//! assert_eq!(
//!     live_ids(SESSION, SESSION.id),
//!     "SELECT sessions.id FROM public.sessions WHERE sessions.deleted_at IS NULL"
//! );
//! # }
//! ```

use chrono::{DateTime, Utc};

use crate::dsl::{Column, Condition, ExprOps, Table};

/// A `deleted_at` timestamp: `NULL` while the row is live.
///
/// Implemented by `#[rooq(implements(SoftDelete))]`, on an entity with a
/// `deleted_at: Option<DateTime<Utc>>` field (or the column named by
/// `soft_delete(column = "…")`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "sessions", implements(SoftDelete))]
/// pub struct Session {
///     #[rooq(primary_key)]
///     pub id: Uuid,
///     pub deleted_at: Option<DateTime<Utc>>,
/// }
/// # rooq::schema! { pub struct Sessions; pg_version = 18; entities = [Session]; }
///
/// # fn main() {
/// let (sql, _) = rooq::dsl::select(SESSION.id).from(SESSION).where_(SESSION.deleted()).render();
/// assert_eq!(sql, "SELECT sessions.id FROM public.sessions WHERE sessions.deleted_at IS NOT NULL");
/// # }
/// ```
pub trait SoftDelete: Table {
    /// The `deleted_at` column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "sessions", implements(SoftDelete))]
    /// # pub struct Session {
    /// #     #[rooq(primary_key)]
    /// #     pub id: Uuid,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct Sessions; pg_version = 18; entities = [Session]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(SESSION.deleted_at_column()).from(SESSION).render();
    /// assert_eq!(sql, "SELECT sessions.deleted_at FROM public.sessions");
    /// # }
    /// ```
    fn deleted_at_column(&self) -> Column<Option<DateTime<Utc>>>;

    /// `deleted_at IS NULL`: the row is live.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "sessions", implements(SoftDelete))]
    /// # pub struct Session {
    /// #     #[rooq(primary_key)]
    /// #     pub id: Uuid,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct Sessions; pg_version = 18; entities = [Session]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(SESSION.id).from(SESSION).where_(SESSION.live()).render();
    /// assert_eq!(sql, "SELECT sessions.id FROM public.sessions WHERE sessions.deleted_at IS NULL");
    /// # }
    /// ```
    fn live(&self) -> Condition {
        self.deleted_at_column().is_null()
    }

    /// `deleted_at IS NOT NULL`: the row was soft-deleted.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "sessions", implements(SoftDelete))]
    /// # pub struct Session {
    /// #     #[rooq(primary_key)]
    /// #     pub id: Uuid,
    /// #     pub deleted_at: Option<DateTime<Utc>>,
    /// # }
    /// # rooq::schema! { pub struct Sessions; pg_version = 18; entities = [Session]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(SESSION.id).from(SESSION).where_(SESSION.deleted()).render();
    /// assert_eq!(sql, "SELECT sessions.id FROM public.sessions WHERE sessions.deleted_at IS NOT NULL");
    /// # }
    /// ```
    fn deleted(&self) -> Condition {
        self.deleted_at_column().is_not_null()
    }
}

/// `created_at` and `updated_at` timestamps.
///
/// Implemented by `#[rooq(implements(Timestamps))]`, on an entity with
/// `created_at: DateTime<Utc>` and `updated_at: DateTime<Utc>` fields.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "notes", implements(Timestamps))]
/// pub struct Note {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(default = "now()")]
///     pub created_at: DateTime<Utc>,
///     #[rooq(default = "now()")]
///     pub updated_at: DateTime<Utc>,
/// }
/// # rooq::schema! { pub struct Notes; pg_version = 18; entities = [Note]; }
///
/// # fn main() {
/// let since = Utc::now() - chrono::Duration::days(7);
/// let (sql, binds) = rooq::dsl::select(NOTE.id).from(NOTE).where_(NOTE.updated_since(since)).render();
/// assert_eq!(sql, "SELECT notes.id FROM public.notes WHERE notes.updated_at >= $1");
/// assert_eq!(binds.len(), 1);
/// # }
/// ```
pub trait Timestamps: Table {
    /// The `created_at` column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "notes", implements(Timestamps))]
    /// # pub struct Note {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub created_at: DateTime<Utc>,
    /// #     pub updated_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Notes; pg_version = 18; entities = [Note]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(NOTE.created_at_column()).from(NOTE).render();
    /// assert_eq!(sql, "SELECT notes.created_at FROM public.notes");
    /// # }
    /// ```
    fn created_at_column(&self) -> Column<DateTime<Utc>>;
    /// The `updated_at` column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "notes", implements(Timestamps))]
    /// # pub struct Note {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub created_at: DateTime<Utc>,
    /// #     pub updated_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Notes; pg_version = 18; entities = [Note]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(NOTE.updated_at_column()).from(NOTE).render();
    /// assert_eq!(sql, "SELECT notes.updated_at FROM public.notes");
    /// # }
    /// ```
    fn updated_at_column(&self) -> Column<DateTime<Utc>>;

    /// `created_at >= $1`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "notes", implements(Timestamps))]
    /// # pub struct Note {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub created_at: DateTime<Utc>,
    /// #     pub updated_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Notes; pg_version = 18; entities = [Note]; }
    ///
    /// # fn main() {
    /// let since = Utc::now() - chrono::Duration::days(1);
    /// let (sql, _) = rooq::dsl::select(NOTE.id).from(NOTE).where_(NOTE.created_since(since)).render();
    /// assert_eq!(sql, "SELECT notes.id FROM public.notes WHERE notes.created_at >= $1");
    /// # }
    /// ```
    fn created_since(&self, t: DateTime<Utc>) -> Condition {
        self.created_at_column().ge(t)
    }

    /// `updated_at >= $1`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "notes", implements(Timestamps))]
    /// # pub struct Note {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     pub created_at: DateTime<Utc>,
    /// #     pub updated_at: DateTime<Utc>,
    /// # }
    /// # rooq::schema! { pub struct Notes; pg_version = 18; entities = [Note]; }
    ///
    /// # fn main() {
    /// let since = Utc::now() - chrono::Duration::hours(1);
    /// let (sql, _) = rooq::dsl::select(NOTE.id).from(NOTE).where_(NOTE.updated_since(since)).render();
    /// assert_eq!(sql, "SELECT notes.id FROM public.notes WHERE notes.updated_at >= $1");
    /// # }
    /// ```
    fn updated_since(&self, t: DateTime<Utc>) -> Condition {
        self.updated_at_column().ge(t)
    }
}

/// An optimistic-locking `version` column.
///
/// Implemented by `#[rooq(implements(Versioned))]`, on an entity with an
/// `i64` field marked `#[rooq(version)]` (a counter, not
/// `#[rooq(timestamp)]`).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "documents", implements(Versioned))]
/// pub struct Document {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub body: String,
///     #[rooq(version)]
///     pub version: i64,
/// }
/// # rooq::schema! { pub struct Documents; pg_version = 18; entities = [Document]; }
///
/// # fn main() {
/// let (sql, _) = rooq::dsl::select(DOCUMENT.id).from(DOCUMENT).where_(DOCUMENT.at_version(3)).render();
/// assert_eq!(sql, "SELECT documents.id FROM public.documents WHERE documents.version = $1");
/// # }
/// ```
pub trait Versioned: Table {
    /// The `version` column.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "documents", implements(Versioned))]
    /// # pub struct Document {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(version)]
    /// #     pub version: i64,
    /// # }
    /// # rooq::schema! { pub struct Documents; pg_version = 18; entities = [Document]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(DOCUMENT.version_column()).from(DOCUMENT).render();
    /// assert_eq!(sql, "SELECT documents.version FROM public.documents");
    /// # }
    /// ```
    fn version_column(&self) -> Column<i64>;

    /// `version = $1`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "documents", implements(Versioned))]
    /// # pub struct Document {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(version)]
    /// #     pub version: i64,
    /// # }
    /// # rooq::schema! { pub struct Documents; pg_version = 18; entities = [Document]; }
    ///
    /// # fn main() {
    /// let (sql, binds) = rooq::dsl::select(DOCUMENT.id).from(DOCUMENT).where_(DOCUMENT.at_version(3)).render();
    /// assert_eq!(sql, "SELECT documents.id FROM public.documents WHERE documents.version = $1");
    /// assert_eq!(binds.len(), 1);
    /// # }
    /// ```
    fn at_version(&self, v: i64) -> Condition {
        self.version_column().eq(v)
    }
}
