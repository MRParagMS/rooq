//! Runtime errors: the [`Error`] every Rooq operation returns, and the
//! [`Result`] alias.
//!
//! Database errors keep their SQLSTATE and constraint name, so callers can
//! react to a specific failure with [`Error::sqlstate`],
//! [`Error::constraint`] or [`Error::is_unique_violation`], and retry
//! transient ones with [`Error::is_retryable`].
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! match ctx.fetch_by_pk(BOOK, 42).await {
//!     Ok(book) => println!("{}", book.title),
//!     Err(rooq::Error::NotFound { table }) => println!("no such row in {table}"),
//!     Err(e) => return Err(e),
//! }
//! # Ok(())
//! # }
//! ```

use tokio_postgres::Row;

/// `Result<T, rooq::Error>`, the return type of every fallible Rooq call.
///
/// The error type can be overridden like `std::result::Result`'s.
///
/// # Examples
///
/// ```
/// fn parse_isbn(s: &str) -> rooq::Result<String> {
///     if s.len() == 17 {
///         Ok(s.to_string())
///     } else {
///         Err(rooq::Error::Unsupported(format!("not an ISBN-13: {s}")))
///     }
/// }
/// assert!(parse_isbn("978-0-13-468599-1").is_ok());
/// ```
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The error type of every Rooq operation.
///
/// Database errors arrive as [`Error::Db`] (or [`Error::Redacted`] when their
/// DETAIL named personal data); the other variants are raised by Rooq itself.
/// The helper methods ([`sqlstate`](Error::sqlstate),
/// [`constraint`](Error::constraint), [`is_retryable`](Error::is_retryable),
/// …) work on both database variants, so matching on them rarely needs the
/// variant itself.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut book = ctx.fetch_by_pk(BOOK, 1).await?;
/// book.set_isbn("978-0-441-17271-9");
/// match book.store().await {
///     Ok(_) => {}
///     Err(rooq::Error::StaleRecord { .. }) => println!("someone else changed the book; reload it"),
///     Err(e) if e.is_unique_violation(Book::ISBN_KEY) => println!("ISBN already taken"),
///     Err(e) => return Err(e),
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An error reported by PostgreSQL or the `tokio-postgres` driver.
    ///
    /// Use [`Error::sqlstate`], [`Error::constraint`] and [`Error::detail`]
    /// to inspect it without matching on the driver's error type.
    #[error(transparent)]
    Db(#[from] tokio_postgres::Error),

    /// The connection pool could not provide a connection (timeout, pool
    /// closed, connection setup failed). Counts as a lost connection for
    /// [`Error::is_retryable`].
    #[error("connection pool: {0}")]
    Pool(String),

    /// A query that must return a row, such as `fetch_one` or
    /// `fetch_by_pk`, returned none. `table` is the queried table.
    #[error("no row found in {table}")]
    NotFound { table: String },

    /// A query expected to return at most one row returned more.
    #[error("query returned more than one row")]
    TooManyRows,

    /// Optimistic locking failed: the row's version changed since it was
    /// read, or the row was deleted.
    ///
    /// Raised when storing a record of an entity with a `#[rooq(version)]` or
    /// `#[rooq(timestamp)]` column; `table` is the entity's table. Reload the
    /// record and apply the change again.
    #[error("stale record: {table} was changed or deleted by another transaction")]
    StaleRecord { table: String },

    /// An update or delete of a record matched no row: the row of `table` no
    /// longer exists.
    #[error("record of {table} no longer exists")]
    NoRowsAffected { table: String },

    /// A column value could not be decoded into its Rust type.
    #[error("cannot decode column {column} ({index}): {source}")]
    Decode {
        /// The column name, as the server reported it.
        column: String,
        /// The column's position in the row.
        index: usize,
        /// The driver's decoding error.
        #[source]
        source: tokio_postgres::Error,
    },

    /// A database error whose DETAIL named personal data: the values are
    /// replaced with `[redacted]` so they don't end up in logs.
    ///
    /// The SQLSTATE and constraint name are kept, so [`Error::sqlstate`],
    /// [`Error::constraint`] and [`Error::is_unique_violation`] work as for
    /// [`Error::Db`].
    #[error("db error: {message} (SQLSTATE {code}; {detail})")]
    Redacted {
        /// The SQLSTATE, such as `23505`.
        code: String,
        /// The violated constraint, if the server reported one.
        constraint: Option<String>,
        /// The server's primary message.
        message: String,
        /// The DETAIL text with values replaced by `[redacted]`.
        detail: String,
    },

    /// A converter or decryption rejected the stored value of `column`
    /// (`convert = …`, `encrypted`); `message` is the converter's error.
    #[error("cannot convert column {column}: {message}")]
    Convert { column: String, message: String },

    /// A statement built with the free `select(…)` function was run without a
    /// context. Start it from a `DslContext` instead: `ctx.select(…)`.
    #[error("query is not attached to a DslContext; start it with ctx.select(…)")]
    NoContext,

    /// The operation is not supported for this entity, column type or
    /// server version; the message says what and why.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// Schema verification found mismatches between the entities and the
    /// database that would break decoding or queries. The message lists them.
    #[error("schema verification failed:\n{0}")]
    SchemaMismatch(String),

    /// The `Rel` named `relation` was read before it was loaded. Load it with
    /// `.load(…)` on the query or `ctx.load(…)` on the records.
    #[error("relation {relation} is not loaded; load it with .load({relation}) or ctx.load(…)")]
    NotLoaded { relation: String },

    /// The related rows don't fit the `Rel` cardinality, for example no row
    /// for a `Rel<Author>` that requires exactly one. `found` is the number of
    /// related rows.
    #[error("relation {relation}: found {found} related rows where the field expects exactly one")]
    Cardinality { relation: String, found: usize },

    /// `save().relations(…)` on a collection that is not loaded, or was loaded
    /// with a filter: saving it as the full set could delete links.
    #[error("relation {relation} is {state}; saving it as the full set could delete links")]
    PartialRelation {
        /// The relation's name.
        relation: String,
        /// Why the collection is not the full set: `not loaded` or
        /// `loaded with a filter`.
        state: &'static str,
    },

    /// A reference to a row that doesn't exist, reported by PostgreSQL's
    /// foreign key check.
    #[error("{entity} referenced by {constraint} does not exist ({detail})")]
    ReferenceNotFound {
        /// The referenced entity.
        entity: String,
        /// The foreign key constraint.
        constraint: String,
        /// The server's DETAIL text.
        detail: String,
    },

    /// A composite foreign key set from a reference disagrees with a column it
    /// shares with another key.
    #[error("key conflict: {0}")]
    KeyConflict(String),

    /// Soft-deleting a row that still has `count` live children through
    /// `relation`, which isn't listed in `soft_delete(cascade = …)`.
    #[error("{relation}: {count} live child row(s); add the relation to soft_delete(cascade = …) or delete them first")]
    LiveChildren { relation: String, count: i64 },

    /// A query on a `partitions(require_key_filter)` entity (`table`) without
    /// a condition on its partition key `column`.
    #[error("{table}: the query has no condition on the partition key {column} (partitions(require_key_filter))")]
    MissingPartitionKey { table: String, column: String },

    /// The connection failed while `COMMIT` was in flight: the transaction may
    /// or may not have committed. Retry only what is idempotent, for example
    /// under `DslContext::idempotent`. Not [retryable](Error::is_retryable).
    #[error("the connection was lost during COMMIT; the outcome is unknown: {0}")]
    CommitUnknown(String),

    /// A call to `DslContext::idempotent` with a key that is already
    /// recorded: the work was done before.
    #[error("idempotency key {0:?} was already used")]
    AlreadyApplied(String),
}

impl Error {
    #[doc(hidden)] pub fn decode(row: &Row, index: usize, source: tokio_postgres::Error) -> Self {
        let column = row
            .columns()
            .get(index)
            .map(|c| c.name().to_string())
            .unwrap_or_default();
        Error::Decode {
            column,
            index,
            source,
        }
    }

    /// The SQLSTATE of a database error (`23505` for a unique violation, …),
    /// or `None` for errors raised by Rooq itself.
    ///
    /// # Examples
    ///
    /// ```
    /// let e = rooq::Error::Redacted {
    ///     code: "23505".into(),
    ///     constraint: Some("books_isbn_key".into()),
    ///     message: "duplicate key value violates unique constraint".into(),
    ///     detail: "Key (isbn)=([redacted]) already exists.".into(),
    /// };
    /// assert_eq!(e.sqlstate(), Some("23505"));
    /// assert_eq!(rooq::Error::TooManyRows.sqlstate(), None);
    /// ```
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Error::Db(e) => e.code().map(|c| c.code()),
            Error::Redacted { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The violated constraint's name, for matching against generated key
    /// constants such as `Book::ISBN_KEY`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq_doc_schema::*;
    /// let e = rooq::Error::Redacted {
    ///     code: "23505".into(),
    ///     constraint: Some("books_isbn_key".into()),
    ///     message: "duplicate key value violates unique constraint".into(),
    ///     detail: "Key (isbn)=([redacted]) already exists.".into(),
    /// };
    /// assert_eq!(e.constraint(), Some(Book::ISBN_KEY));
    /// ```
    pub fn constraint(&self) -> Option<&str> {
        match self {
            Error::Db(e) => e.as_db_error().and_then(|d| d.constraint()),
            Error::Redacted { constraint, .. } => constraint.as_deref(),
            _ => None,
        }
    }

    /// The database error's DETAIL text, if any.
    ///
    /// # Examples
    ///
    /// ```
    /// let e = rooq::Error::Redacted {
    ///     code: "23505".into(),
    ///     constraint: Some("books_isbn_key".into()),
    ///     message: "duplicate key value violates unique constraint".into(),
    ///     detail: "Key (isbn)=([redacted]) already exists.".into(),
    /// };
    /// assert_eq!(e.detail(), Some("Key (isbn)=([redacted]) already exists."));
    /// ```
    pub fn detail(&self) -> Option<&str> {
        match self {
            Error::Db(e) => e.as_db_error().and_then(|d| d.detail()),
            Error::Redacted { detail, .. } => Some(detail),
            _ => None,
        }
    }

    /// Whether the whole transaction can be run again: serialization failures
    /// (`40001`), deadlocks (`40P01`) and a connection lost before `COMMIT`
    /// was sent ([`is_connection_lost`](Error::is_connection_lost)).
    ///
    /// [`Error::CommitUnknown`] is not retryable: the transaction may have
    /// committed.
    ///
    /// # Examples
    ///
    /// ```
    /// let serialization_failure = rooq::Error::Redacted {
    ///     code: "40001".into(),
    ///     constraint: None,
    ///     message: "could not serialize access".into(),
    ///     detail: String::new(),
    /// };
    /// assert!(serialization_failure.is_retryable());
    /// assert!(rooq::Error::Pool("timed out".into()).is_retryable());
    /// assert!(!rooq::Error::CommitUnknown("connection reset".into()).is_retryable());
    /// ```
    pub fn is_retryable(&self) -> bool {
        matches!(self.sqlstate(), Some("40001" | "40P01")) || self.is_connection_lost()
    }

    /// Whether the server or the network went away: a closed connection, a
    /// connection failure (`08000`, `08003`, `08006`), the server shutting
    /// down (`57P01`–`57P03`), or a pool error.
    ///
    /// # Examples
    ///
    /// ```
    /// assert!(rooq::Error::Pool("timed out".into()).is_connection_lost());
    /// assert!(!rooq::Error::TooManyRows.is_connection_lost());
    /// ```
    pub fn is_connection_lost(&self) -> bool {
        match self {
            Error::Db(e) => {
                e.is_closed()
                    || matches!(
                        e.code().map(|c| c.code()),
                        Some("57P01" | "57P02" | "57P03" | "08000" | "08003" | "08006")
                    )
            }
            Error::Pool(_) => true,
            _ => false,
        }
    }

    /// Whether this is a unique-constraint violation (`23505`) on
    /// `constraint`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// match ctx.insert_new(NewGenre { name: "Fantasy".into() }).await {
    ///     Ok(_) => {}
    ///     Err(e) if e.is_unique_violation(Genre::NAME_KEY) => println!("genre already exists"),
    ///     Err(e) => return Err(e),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn is_unique_violation(&self, constraint: &str) -> bool {
        self.sqlstate() == Some("23505") && self.constraint() == Some(constraint)
    }
}
