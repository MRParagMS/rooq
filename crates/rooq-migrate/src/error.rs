//! The error type of migration operations.
//!
//! Every fallible function of this crate returns [`Result`], whose error is
//! [`MigrateError`]. PostgreSQL errors are displayed with their SQLSTATE,
//! detail and hint.
//!
//! ```
//! use rooq::migrate::MigrateError;
//!
//! let err = MigrateError::Invalid("two migrations share version 20260101000000".into());
//! assert_eq!(err.to_string(), "two migrations share version 20260101000000");
//! ```

/// The result type of this crate: `std::result::Result<T, MigrateError>`.
///
/// # Examples
///
/// ```
/// fn versions(dir: &std::path::Path) -> rooq::migrate::Result<Vec<String>> {
///     Ok(rooq::migrate::load_dir(dir)?.into_iter().map(|m| m.version).collect())
/// }
/// assert!(versions(std::path::Path::new("no/such/dir"))?.is_empty());
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
pub type Result<T, E = MigrateError> = std::result::Result<T, E>;

/// An error from loading, generating, linting or applying migrations.
///
/// The `Display` form is meant for people: database errors include the
/// SQLSTATE code, detail and hint, and [`Statement`](Self::Statement) errors
/// name the file, line and statement that failed.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) {
/// use rooq::migrate::MigrateError;
///
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations")).unwrap();
/// match rooq::migrate::runner::apply(client, &files, None).await {
///     Ok(applied) => println!("{} migration(s) applied", applied.len()),
///     Err(MigrateError::Statement { context, statement, .. }) => {
///         eprintln!("{context} failed: {statement}")
///     }
///     Err(e) => eprintln!("error: {e}"),
/// }
/// # }
/// ```
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    /// A PostgreSQL or connection error outside a migration statement.
    #[error("{}", format_db(.0))]
    Db(#[from] tokio_postgres::Error),

    /// Reading or writing a migration file failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// A statement of a migration or of generated DDL failed.
    #[error("{context}: {}\n  statement: {statement}", format_db(source))]
    Statement {
        /// Where the statement came from, with its line, e.g.
        /// `migration 20260101000000_init (line 3)`.
        context: String,
        /// The statement, on one line and shortened to about 300 characters.
        statement: String,
        /// The PostgreSQL error.
        #[source]
        source: tokio_postgres::Error,
    },

    /// The shadow server could not be started, reached or used, e.g. Docker
    /// is missing or the server runs an older PostgreSQL than `pg_version`.
    #[error("shadow database: {0}")]
    Shadow(String),

    /// Invalid input or state: a modified applied migration, a missing down
    /// file, duplicate versions, a file that already exists, a bad tenant name.
    #[error("{0}")]
    Invalid(String),
}

/// PostgreSQL errors with their message, detail and hint.
fn format_db(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => {
            let mut s = format!("{} ({})", db.message(), db.code().code());
            if let Some(d) = db.detail() {
                s.push_str(&format!("; detail: {d}"));
            }
            if let Some(h) = db.hint() {
                s.push_str(&format!("; hint: {h}"));
            }
            s
        }
        None => e.to_string(),
    }
}

/// Shortens a statement for error messages.
pub(crate) fn excerpt(sql: &str) -> String {
    let one_line: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.len() > 300 {
        format!(
            "{}…",
            &one_line[..one_line
                .char_indices()
                .nth(300)
                .map_or(one_line.len(), |(i, _)| i)]
        )
    } else {
        one_line
    }
}
