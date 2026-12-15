// Rust guideline compliant 2026-11-30
//! Structured logging and tracing spans, through the [`tracing`] crate.
//!
//! Rooq reports what it does to the application's `tracing` subscriber:
//! `tracing-subscriber`'s text or JSON output, `tracing-opentelemetry`, or
//! any other. Without a subscriber nothing is recorded, and a disabled level
//! costs one atomic load per call site.
//!
//! | Target | Spans | Events |
//! |---|---|---|
//! | `rooq::query` | `rooq.query` (INFO), one per statement | `DEBUG` finished, `WARN` slow, `INFO`/`WARN`/`ERROR` failed |
//! | `rooq::transaction` | `rooq.transaction` (INFO), one per top-level transaction | `DEBUG` committed, rolled back or cancelled, `ERROR` commit outcome unknown, `TRACE` savepoints |
//! | `rooq::pool` | | `TRACE` checkout, `WARN` slow checkout, `ERROR` checkout failed |
//! | `rooq::batch` | | `TRACE` simple-protocol statement, `WARN` failed |
//! | `rooq::migrate` | | `INFO` applied or reverted, `WARN` lock retry, `ERROR` failed |
//!
//! A failed statement is logged at `ERROR` when the connection or the pool
//! failed, at `INFO` for constraint violations (SQLSTATE class `23`) and
//! transaction rollbacks such as serialization failures and deadlocks (class
//! `40`), which applications usually handle, and at `WARN` otherwise.
//!
//! Span fields follow the OpenTelemetry database conventions
//! (`db.system.name`, `db.operation.name`, `db.query.text`,
//! `db.response.status_code`, `error.type`, `otel.name`, `otel.kind`,
//! `otel.status_code`), so `tracing-opentelemetry` exports them as client
//! spans. Rooq adds `rooq.label`, `rooq.class`, `rooq.route`, `rooq.src`,
//! `rooq.rows` and `duration_ms`. Events carry the same fields, so a filter
//! that drops the spans still gets complete log lines.
//!
//! # What never reaches the log
//!
//! - Parameter values. Rooq's statements bind every value as a parameter, and
//!   parameters are never recorded.
//! - Literals in SQL text, with the default [`SqlLogging::Redacted`]: strings,
//!   numbers and dollar-quoted bodies become `?` (see [`redact_sql`]), so
//!   values written into raw SQL or DDL stay out too.
//! - The DETAIL, HINT and WHERE of database errors, which PostgreSQL fills
//!   with row values (`Key (email)=(ada@example.com) already exists`), and
//!   any other error text that can carry data (see [`safe_message`]).
//! - Tenant ids, actors and other transaction settings.
//!
//! # Examples
//!
//! The application installs a subscriber once, and filters by target:
//!
//! ```ignore
//! tracing_subscriber::fmt()
//!     .json()
//!     .with_env_filter("info,rooq::query=debug,rooq::pool=warn")
//!     .init();
//! ```
//!
//! and tunes Rooq's thresholds per context:
//!
//! ```
//! use rooq::prelude::*;
//! use rooq::logging::{LogConfig, SqlLogging};
//! use std::time::Duration;
//!
//! # fn main() -> rooq::Result<()> {
//! let ctx = DslContext::connect("postgres://localhost/app")?.with_logging(
//!     LogConfig::new()
//!         .slow_statement(Some(Duration::from_millis(250)))
//!         .slow_checkout(Some(Duration::from_millis(50)))
//!         .sql(SqlLogging::Redacted),
//! );
//! assert_eq!(ctx.log_config().slow_statement_threshold(), Some(Duration::from_millis(250)));
//! # Ok(())
//! # }
//! ```

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use tracing::field::Empty;
use tracing::{Level, Span};

use crate::error::Error;
use crate::exec::DslContext;

/// How much SQL text logs and spans carry.
///
/// # Examples
///
/// ```
/// use rooq::logging::{LogConfig, SqlLogging};
///
/// // Keep literals, for a development database.
/// let config = LogConfig::new().sql(SqlLogging::Full);
/// assert_eq!(config.sql_logging(), SqlLogging::Full);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqlLogging {
    /// No SQL text at all; the operation (`SELECT`, …) and label still show.
    Off,
    /// The SQL with string, numeric and dollar-quoted literals replaced by
    /// `?` ([`redact_sql`]). Placeholders (`$1`), identifiers, comments and
    /// the `/* rooq:… */` tag are kept. The default.
    #[default]
    Redacted,
    /// The SQL as sent. Parameter values are still never logged, but literals
    /// written into the SQL are. Use only where logs may hold data.
    Full,
}

/// Logging settings of a [`DslContext`]: SQL text policy and the thresholds
/// above which statements and connection checkouts are logged as slow.
///
/// Which levels and targets are recorded is up to the subscriber's filter;
/// this only decides what Rooq puts in them.
///
/// # Examples
///
/// ```
/// use rooq::logging::{LogConfig, SqlLogging};
/// use std::time::Duration;
///
/// let config = LogConfig::default();
/// assert_eq!(config.sql_logging(), SqlLogging::Redacted);
/// assert_eq!(config.slow_statement_threshold(), Some(Duration::from_secs(1)));
/// assert_eq!(config.slow_checkout_threshold(), Some(Duration::from_millis(100)));
/// assert_eq!(config.sql_len_limit(), 2048);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    sql: SqlLogging,
    slow_statement: Option<Duration>,
    slow_checkout: Option<Duration>,
    max_sql_len: usize,
}

/// The default slow-statement threshold. An OLTP statement past a second
/// usually means a missing index or lock contention; lower it for
/// latency-sensitive services.
const SLOW_STATEMENT: Duration = Duration::from_secs(1);

/// The default slow-checkout threshold. A checkout waiting this long means the
/// pool is exhausted or the database refuses connections; healthy checkouts
/// take well under a millisecond.
const SLOW_CHECKOUT: Duration = Duration::from_millis(100);

/// The default cut-off of SQL text, in characters. Long enough for generated
/// statements with joins; short enough that one bulk `INSERT` or migration
/// script doesn't flood the log pipeline (many cap a line at 16-64 KiB).
const MAX_SQL_LEN: usize = 2048;

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            sql: SqlLogging::Redacted,
            slow_statement: Some(SLOW_STATEMENT),
            slow_checkout: Some(SLOW_CHECKOUT),
            max_sql_len: MAX_SQL_LEN,
        }
    }
}

impl LogConfig {
    /// The defaults: redacted SQL, slow statements from 1 s, slow checkouts
    /// from 100 ms, SQL cut at 2048 characters.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::logging::LogConfig::new(), rooq::logging::LogConfig::default());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// How much SQL text to log.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::{LogConfig, SqlLogging};
    ///
    /// let config = LogConfig::new().sql(SqlLogging::Off);
    /// assert_eq!(config.sql_logging(), SqlLogging::Off);
    /// ```
    pub fn sql(mut self, sql: SqlLogging) -> Self {
        self.sql = sql;
        self
    }

    /// Statements that take at least `threshold` are logged at `WARN` as
    /// slow; `None` turns slow-statement warnings off.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    /// use std::time::Duration;
    ///
    /// let config = LogConfig::new().slow_statement(Some(Duration::from_millis(200)));
    /// assert_eq!(config.slow_statement_threshold(), Some(Duration::from_millis(200)));
    /// ```
    pub fn slow_statement(mut self, threshold: Option<Duration>) -> Self {
        self.slow_statement = threshold;
        self
    }

    /// Connection checkouts that wait at least `threshold` are logged at
    /// `WARN`, with the pool's size and waiters; `None` turns them off.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    ///
    /// let config = LogConfig::new().slow_checkout(None);
    /// assert_eq!(config.slow_checkout_threshold(), None);
    /// ```
    pub fn slow_checkout(mut self, threshold: Option<Duration>) -> Self {
        self.slow_checkout = threshold;
        self
    }

    /// SQL text longer than `chars` characters is cut and ends in `…`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    ///
    /// assert_eq!(LogConfig::new().max_sql_len(512).sql_len_limit(), 512);
    /// ```
    pub fn max_sql_len(mut self, chars: usize) -> Self {
        self.max_sql_len = chars;
        self
    }

    /// The SQL text policy.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::{LogConfig, SqlLogging};
    ///
    /// assert_eq!(LogConfig::new().sql_logging(), SqlLogging::Redacted);
    /// ```
    pub fn sql_logging(&self) -> SqlLogging {
        self.sql
    }

    /// The slow-statement threshold.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    /// use std::time::Duration;
    ///
    /// assert_eq!(LogConfig::new().slow_statement_threshold(), Some(Duration::from_secs(1)));
    /// ```
    pub fn slow_statement_threshold(&self) -> Option<Duration> {
        self.slow_statement
    }

    /// The length SQL text is cut at, in characters.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    ///
    /// assert_eq!(LogConfig::new().sql_len_limit(), 2048);
    /// ```
    pub fn sql_len_limit(&self) -> usize {
        self.max_sql_len
    }

    /// The slow-checkout threshold.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::LogConfig;
    /// use std::time::Duration;
    ///
    /// assert_eq!(LogConfig::new().slow_checkout_threshold(), Some(Duration::from_millis(100)));
    /// ```
    pub fn slow_checkout_threshold(&self) -> Option<Duration> {
        self.slow_checkout
    }

    /// `sql` as this policy logs it: redacted or not, and cut to length.
    /// `None` with [`SqlLogging::Off`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::logging::{LogConfig, SqlLogging};
    ///
    /// let sql = "SELECT * FROM books WHERE isbn = '978-0' AND id = $1";
    /// assert_eq!(
    ///     LogConfig::new().render_sql(sql).as_deref(),
    ///     Some("SELECT * FROM books WHERE isbn = ? AND id = $1"),
    /// );
    /// assert_eq!(LogConfig::new().sql(SqlLogging::Off).render_sql(sql), None);
    /// assert_eq!(LogConfig::new().max_sql_len(8).render_sql(sql).as_deref(), Some("SELECT *…"));
    /// ```
    pub fn render_sql<'a>(&self, sql: &'a str) -> Option<Cow<'a, str>> {
        let text = match self.sql {
            SqlLogging::Off => return None,
            SqlLogging::Redacted => redact_sql(sql),
            SqlLogging::Full => Cow::Borrowed(sql),
        };
        Some(truncate(text, self.max_sql_len))
    }
}

fn truncate(text: Cow<'_, str>, max: usize) -> Cow<'_, str> {
    match text.char_indices().nth(max) {
        None => text,
        Some((at, _)) => Cow::Owned(format!("{}…", &text[..at])),
    }
}

impl DslContext {
    /// This context with logging settings `config`, for its clones,
    /// transactions and classes too. See [`logging`](crate::logging).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::logging::{LogConfig, SqlLogging};
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?
    ///     .with_logging(LogConfig::new().sql(SqlLogging::Off));
    /// assert_eq!(ctx.log_config().sql_logging(), SqlLogging::Off);
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_logging(&self, config: LogConfig) -> DslContext {
        let mut c = self.clone();
        c.logging = Arc::new(config);
        c
    }

    /// This context's logging settings ([`LogConfig::default`] unless set
    /// with [`with_logging`](Self::with_logging)).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::logging::LogConfig;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// assert_eq!(ctx.log_config(), &LogConfig::default());
    /// # Ok(())
    /// # }
    /// ```
    pub fn log_config(&self) -> &LogConfig {
        &self.logging
    }

    fn route_name(&self) -> &'static str {
        if self.on_replica_pool { "replica" } else { "primary" }
    }

    fn src_field(&self) -> Option<String> {
        self.src.map(|s| format!("{}:{}", s.file().replace('\\', "/"), s.line()))
    }
}

/// Replaces the literals of `sql` with `?`: string constants (`'…'`,
/// `E'…'`, `B'…'`, `X'…'`, `N'…'`), dollar-quoted bodies (`$$…$$`,
/// `$tag$…$tag$`) and numbers. Placeholders (`$1`), identifiers (quoted or
/// not), keywords, operators and comments are kept, so the statement's shape
/// stays readable.
///
/// # Examples
///
/// ```
/// use rooq::logging::redact_sql;
///
/// assert_eq!(
///     redact_sql("/* rooq:op=find */ SELECT t1.name FROM users t1 WHERE email = 'ada@example.com' AND age > 41 LIMIT $1"),
///     "/* rooq:op=find */ SELECT t1.name FROM users t1 WHERE email = ? AND age > ? LIMIT $1",
/// );
/// assert_eq!(redact_sql("SELECT E'it\\'s', 'o''k', $$body$$, $f$x$f$"), "SELECT ?, ?, ?, ?");
/// assert_eq!(redact_sql(r#"SELECT "col 1" FROM t"#), r#"SELECT "col 1" FROM t"#);
/// assert_eq!(redact_sql("SELECT 1.5e-3, -7, x'1F'"), "SELECT ?, -?, ?");
/// ```
pub fn redact_sql(sql: &str) -> Cow<'_, str> {
    let b = sql.as_bytes();
    if !b.iter().any(|c| *c == b'\'' || *c == b'$' || c.is_ascii_digit()) {
        return Cow::Borrowed(sql);
    }
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        match c {
            // -- line comment
            b'-' if next == Some(b'-') => {
                let end = sql[i..].find('\n').map_or(b.len(), |n| i + n);
                out.push_str(&sql[i..end]);
                i = end;
            }
            // /* block comment */, nested as PostgreSQL allows
            b'/' if next == Some(b'*') => {
                let start = i;
                let mut depth = 0;
                while i < b.len() {
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&sql[start..i.min(b.len())]);
            }
            // "quoted identifier"
            b'"' => {
                let start = i;
                i += 1;
                while i < b.len() {
                    if b[i] == b'"' {
                        if b.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.push_str(&sql[start..i.min(b.len())]);
            }
            // 'string', with an E / B / X / N prefix dropped
            b'\'' => {
                let mut backslash = false;
                let ob = out.as_bytes();
                if let Some(&p) = ob.last() {
                    let before = ob.len().checked_sub(2).map(|k| ob[k]);
                    if matches!(p, b'E' | b'e' | b'B' | b'b' | b'X' | b'x' | b'N' | b'n')
                        && !before.is_some_and(ident)
                    {
                        backslash = matches!(p, b'E' | b'e');
                        out.pop();
                    }
                }
                i += 1;
                while i < b.len() {
                    match b[i] {
                        b'\\' if backslash => i += 2,
                        b'\'' if b.get(i + 1) == Some(&b'\'') => i += 2,
                        b'\'' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                out.push('?');
            }
            // $1 placeholders and $tag$ dollar quotes
            b'$' => {
                if next.is_some_and(|n| n.is_ascii_digit()) {
                    let start = i;
                    i += 1;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    out.push_str(&sql[start..i]);
                    continue;
                }
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
                    j += 1;
                }
                if b.get(j) == Some(&b'$') {
                    let tag = &sql[i..=j];
                    match sql[j + 1..].find(tag) {
                        Some(n) => {
                            out.push('?');
                            i = j + 1 + n + tag.len();
                        }
                        None => {
                            // An unterminated body: hide the rest.
                            out.push('?');
                            i = b.len();
                        }
                    }
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            // numbers: 42, 1.5, .5, 1e-3, 0x1F, 1_000
            b'0'..=b'9' | b'.' if c != b'.' || next.is_some_and(|n| n.is_ascii_digit()) => {
                while i < b.len() {
                    let d = b[i];
                    if d.is_ascii_alphanumeric() || d == b'_' || d == b'.' {
                        i += 1;
                        if (d == b'e' || d == b'E')
                            && matches!(b.get(i), Some(b'+' | b'-'))
                            && b.get(i + 1).is_some_and(|n| n.is_ascii_digit())
                        {
                            i += 1;
                        }
                    } else {
                        break;
                    }
                }
                out.push('?');
            }
            // identifiers and keywords, digits included (t1, col_2)
            _ if ident(c) => {
                let start = i;
                while i < b.len() && ident(b[i]) {
                    i += 1;
                }
                out.push_str(&sql[start..i]);
            }
            _ => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    Cow::Owned(out)
}

/// An error's message without anything that can carry data, for logs.
///
/// - Database errors keep the server's primary message only for SQLSTATEs
///   whose message PostgreSQL builds from names alone (constraint, lock,
///   permission, missing-object and connection errors). Every other code,
///   such as a data exception (`22P02`: `invalid input syntax for type
///   integer: "…"`) or a `RAISE EXCEPTION` (`P0001`), is logged as a fixed
///   description of its SQLSTATE class plus the table, column and constraint
///   names (see [`safe_db_message`]). DETAIL, HINT and WHERE are never kept.
/// - Rooq's own errors keep entity, table, column and relation names; their
///   free text (converter, decoder, `Unsupported` and key-conflict messages,
///   idempotency keys) is replaced with a fixed description.
///
/// Use it to log Rooq errors in application code too.
///
/// # Examples
///
/// ```
/// use rooq::logging::safe_message;
///
/// let e = rooq::Error::Redacted {
///     code: "23505".into(),
///     constraint: Some("users_email_key".into()),
///     message: "duplicate key value violates unique constraint \"users_email_key\"".into(),
///     detail: "Key (email)=([redacted]) already exists.".into(),
/// };
/// assert_eq!(
///     safe_message(&e),
///     "duplicate key value violates unique constraint \"users_email_key\" (SQLSTATE 23505)",
/// );
/// let e = rooq::Error::Redacted {
///     code: "22P02".into(),
///     constraint: None,
///     message: "invalid input syntax for type integer: \"4111-1111\"".into(),
///     detail: String::new(),
/// };
/// assert_eq!(safe_message(&e), "data exception (SQLSTATE 22P02)");
/// assert_eq!(
///     safe_message(&rooq::Error::Convert { column: "ssn".into(), message: "bad value 123-45".into() }),
///     "cannot convert column ssn",
/// );
/// ```
pub fn safe_message(e: &Error) -> String {
    match e {
        Error::Db(d) => match d.as_db_error() {
            Some(db) => safe_db_message(db),
            None if d.is_closed() => "connection closed".to_string(),
            None => match d.code() {
                Some(code) => format!("{} (SQLSTATE {})", class_description(code.code()), code.code()),
                None => "database client error".to_string(),
            },
        },
        Error::Redacted {
            code, constraint, message, ..
        } => server_message(code, message, None, None, constraint.as_deref()),
        Error::Pool(_) => "connection pool error".to_string(),
        Error::NotFound { table } => format!("no row found in {table}"),
        Error::TooManyRows => "query returned more than one row".to_string(),
        Error::StaleRecord { table } => format!("stale record: {table} was changed or deleted"),
        Error::NoRowsAffected { table } => format!("record of {table} no longer exists"),
        Error::Decode { column, index, .. } => format!("cannot decode column {column} ({index})"),
        Error::Convert { column, .. } => format!("cannot convert column {column}"),
        Error::NoContext => "query is not attached to a DslContext".to_string(),
        Error::Unsupported(_) => "unsupported operation".to_string(),
        Error::SchemaMismatch(_) => "schema verification failed".to_string(),
        Error::NotLoaded { relation } => format!("relation {relation} is not loaded"),
        Error::Cardinality { relation, found } => {
            format!("relation {relation}: found {found} related rows where one is expected")
        }
        Error::PartialRelation { relation, state } => format!("relation {relation} is {state}"),
        Error::ReferenceNotFound {
            entity, constraint, ..
        } => format!("{entity} referenced by {constraint} does not exist"),
        Error::KeyConflict(_) => "key conflict".to_string(),
        Error::LiveChildren { relation, count } => format!("{relation}: {count} live child row(s)"),
        Error::MissingPartitionKey { table, column } => {
            format!("{table}: the query has no condition on the partition key {column}")
        }
        Error::CommitUnknown(_) => {
            "the connection was lost during COMMIT; the outcome is unknown".to_string()
        }
        Error::AlreadyApplied(_) => "idempotency key was already used".to_string(),
    }
}

/// A PostgreSQL error as [`safe_message`] logs it: the primary message for
/// SQLSTATEs whose message holds only names, otherwise a fixed description of
/// the SQLSTATE class; then the SQLSTATE and the table, column and constraint
/// the server named.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) {
/// if let Err(e) = client.execute("SELECT $1::int", &[&"not a number"]).await {
///     if let Some(db) = e.as_db_error() {
///         // "data exception (SQLSTATE 22P02)": the value isn't repeated.
///         println!("{}", rooq::logging::safe_db_message(db));
///     }
/// }
/// # }
/// ```
pub fn safe_db_message(db: &tokio_postgres::error::DbError) -> String {
    server_message(db.code().code(), db.message(), db.table(), db.column(), db.constraint())
}

fn server_message(
    code: &str,
    message: &str,
    table: Option<&str>,
    column: Option<&str>,
    constraint: Option<&str>,
) -> String {
    if names_only(code) {
        return format!("{message} (SQLSTATE {code})");
    }
    let mut out = format!("{} (SQLSTATE {code}", class_description(code));
    if let Some(t) = table {
        out.push_str(&format!("; table {t}"));
    }
    if let Some(c) = column {
        out.push_str(&format!("; column {c}"));
    }
    if let Some(c) = constraint {
        out.push_str(&format!("; constraint {c}"));
    }
    out.push(')');
    out
}

/// SQLSTATEs whose primary message PostgreSQL builds only from object names
/// and fixed text, never from values: integrity violations, serialization
/// failures and deadlocks, missing or duplicate objects, permissions, locks,
/// cancellation, read-only and aborted transactions, connection failures and
/// shutdown. Kept as a list, not by class: class `42` also holds `42601`
/// (`syntax error at or near "…"`, which quotes a token of the statement,
/// literal or not), and a new code stays redacted until it is reviewed.
fn names_only(code: &str) -> bool {
    matches!(
        code,
        "23000" | "23001" | "23502" | "23503" | "23505" | "23514" | "23P01"
            | "40001" | "40002" | "40003" | "40P01"
            | "42501" | "42P01" | "42703" | "42883" | "42P07" | "42710" | "42704"
            | "55P03" | "55006" | "57014" | "25006" | "25P02" | "25P03"
            | "57P01" | "57P02" | "57P03" | "53300"
            | "08000" | "08001" | "08003" | "08004" | "08006"
    )
}

/// A fixed description of a SQLSTATE's class.
fn class_description(code: &str) -> &'static str {
    match code.get(..2).unwrap_or("") {
        "0A" => "feature not supported",
        "08" => "connection exception",
        "21" => "cardinality violation",
        "22" => "data exception",
        "23" => "integrity constraint violation",
        "25" => "invalid transaction state",
        "28" => "invalid authorization",
        "2B" => "dependent privilege descriptors still exist",
        "38" | "39" => "external routine error",
        "3B" => "savepoint exception",
        "40" => "transaction rollback",
        "42" => "syntax error or access rule violation",
        "44" => "WITH CHECK OPTION violation",
        "53" => "insufficient resources",
        "54" => "program limit exceeded",
        "55" => "object not in prerequisite state",
        "57" => "operator intervention",
        "58" => "system error",
        "72" => "snapshot failure",
        "F0" => "configuration file error",
        "HV" => "foreign data wrapper error",
        "P0" => "PL/pgSQL error",
        "XX" => "internal error",
        _ => "database error",
    }
}

/// The `error.type` of `e`: its SQLSTATE, or the variant's name.
fn error_type(e: &Error) -> Cow<'static, str> {
    if let Some(code) = e.sqlstate() {
        return Cow::Owned(code.to_string());
    }
    Cow::Borrowed(match e {
        Error::Db(d) if d.is_closed() => "connection_closed",
        Error::Db(_) => "db_client",
        Error::Pool(_) => "pool",
        Error::NotFound { .. } => "not_found",
        Error::TooManyRows => "too_many_rows",
        Error::StaleRecord { .. } => "stale_record",
        Error::NoRowsAffected { .. } => "no_rows_affected",
        Error::Decode { .. } => "decode",
        Error::Convert { .. } => "convert",
        Error::CommitUnknown(_) => "commit_unknown",
        _ => "rooq",
    })
}

/// The level a failed statement is logged at.
fn failure_level(e: &Error) -> Level {
    if e.is_connection_lost() || matches!(e, Error::CommitUnknown(_)) {
        return Level::ERROR;
    }
    match e.sqlstate() {
        Some(s) if s.starts_with("23") || s.starts_with("40") => Level::INFO,
        _ => Level::WARN,
    }
}

/// `tracing::event!` at a level chosen at run time.
macro_rules! event_at {
    ($level:expr, $name:literal, $target:literal, $parent:expr, $($rest:tt)+) => {
        match $level {
            Level::ERROR => tracing::event!(name: $name, target: $target, parent: $parent, Level::ERROR, $($rest)+),
            Level::WARN => tracing::event!(name: $name, target: $target, parent: $parent, Level::WARN, $($rest)+),
            Level::INFO => tracing::event!(name: $name, target: $target, parent: $parent, Level::INFO, $($rest)+),
            Level::DEBUG => tracing::event!(name: $name, target: $target, parent: $parent, Level::DEBUG, $($rest)+),
            _ => tracing::event!(name: $name, target: $target, parent: $parent, Level::TRACE, $($rest)+),
        }
    };
}

/// The operation keyword of `sql`, after its tag: `SELECT`, `INSERT`, …
fn operation(sql: &str) -> String {
    crate::observe::strip_tag(sql)
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

/// The span of one statement; fields are filled only when it is enabled.
pub(crate) fn statement_span(ctx: &DslContext, sql: &str) -> Span {
    let span = tracing::info_span!(
        target: "rooq::query",
        "rooq.query",
        otel.name = Empty,
        otel.kind = "client",
        otel.status_code = Empty,
        db.system.name = "postgresql",
        db.operation.name = Empty,
        db.query.text = Empty,
        db.response.status_code = Empty,
        "error.type" = Empty,
        rooq.label = Empty,
        rooq.class = Empty,
        rooq.route = ctx.route_name(),
        rooq.src = Empty,
        rooq.rows = Empty,
        duration_ms = Empty,
    );
    if span.is_disabled() {
        return span;
    }
    let op = operation(sql);
    let name = match ctx.label.as_deref() {
        Some(l) => format!("{op} {l}"),
        None => op.clone(),
    };
    span.record("otel.name", name.as_str());
    span.record("db.operation.name", op.as_str());
    if let Some(text) = ctx.logging.render_sql(sql) {
        span.record("db.query.text", &*text);
    }
    if let Some(l) = ctx.label.as_deref() {
        span.record("rooq.label", l);
    }
    if let Some(c) = ctx.class_name() {
        span.record("rooq.class", c);
    }
    if let Some(src) = ctx.src_field() {
        span.record("rooq.src", src.as_str());
    }
    span
}

/// Completes the statement's span and logs its outcome.
pub(crate) fn statement_finished(
    ctx: &DslContext,
    span: &Span,
    sql: &str,
    duration: Duration,
    rows: Option<u64>,
    error: Option<&Error>,
) {
    let ms = duration.as_secs_f64() * 1000.0;
    if !span.is_disabled() {
        span.record("duration_ms", ms);
        if let Some(n) = rows {
            span.record("rooq.rows", n);
        }
        match error {
            None => {
                span.record("otel.status_code", "OK");
            }
            Some(e) => {
                span.record("otel.status_code", "ERROR");
                let kind = error_type(e);
                span.record("error.type", &*kind);
                if let Some(code) = e.sqlstate() {
                    span.record("db.response.status_code", code);
                }
            }
        }
    }

    let cfg = &ctx.logging;
    let slow = cfg.slow_statement.filter(|t| error.is_none() && duration >= *t);
    let level = match (error, slow) {
        (Some(e), _) => failure_level(e),
        (None, Some(_)) => Level::WARN,
        (None, None) => Level::DEBUG,
    };
    if !query_level_enabled(level) {
        return;
    }
    let text = cfg.render_sql(sql);
    let text = text.as_deref().unwrap_or("");
    let op = operation(sql);
    let label = ctx.label.as_deref().unwrap_or("");
    let class = ctx.class_name().unwrap_or("default");
    let route = ctx.route_name();
    let src = ctx.src_field();
    let src = src.as_deref().unwrap_or("");
    match (error, slow) {
        (Some(e), _) => {
            let kind = error_type(e);
            let message = safe_message(e);
            event_at!(
                level,
                "rooq.query.failed",
                "rooq::query",
                span,
                db.operation.name = %op,
                db.query.text = text,
                rooq.label = label,
                rooq.class = class,
                rooq.route = route,
                rooq.src = src,
                duration_ms = ms,
                "error.type" = &*kind,
                error.message = %message,
                retryable = e.is_retryable(),
                "{{db.operation.name}} {{rooq.label}} failed after {{duration_ms}} ms: {{error.message}}"
            );
        }
        (None, Some(threshold)) => {
            tracing::event!(
                name: "rooq.query.slow",
                target: "rooq::query",
                parent: span,
                Level::WARN,
                db.operation.name = %op,
                db.query.text = text,
                rooq.label = label,
                rooq.class = class,
                rooq.route = route,
                rooq.src = src,
                rooq.rows = rows,
                duration_ms = ms,
                threshold_ms = threshold.as_secs_f64() * 1000.0,
                "slow {{db.operation.name}} {{rooq.label}}: {{duration_ms}} ms (threshold {{threshold_ms}} ms)"
            );
        }
        (None, None) => {
            tracing::event!(
                name: "rooq.query.finished",
                target: "rooq::query",
                parent: span,
                Level::DEBUG,
                db.operation.name = %op,
                db.query.text = text,
                rooq.label = label,
                rooq.class = class,
                rooq.route = route,
                rooq.src = src,
                rooq.rows = rows,
                duration_ms = ms,
                "{{db.operation.name}} {{rooq.label}} finished in {{duration_ms}} ms"
            );
        }
    }
}

/// Whether an event at `level` to `rooq::query` would be recorded.
fn query_level_enabled(level: Level) -> bool {
    // One call site per level: `enabled!` needs a constant level.
    match level {
        Level::ERROR => tracing::enabled!(target: "rooq::query", Level::ERROR),
        Level::WARN => tracing::enabled!(target: "rooq::query", Level::WARN),
        Level::INFO => tracing::enabled!(target: "rooq::query", Level::INFO),
        Level::DEBUG => tracing::enabled!(target: "rooq::query", Level::DEBUG),
        _ => tracing::enabled!(target: "rooq::query", Level::TRACE),
    }
}

/// A statement sent with the simple-query protocol (`batch_execute`).
pub(crate) fn batch_finished(ctx: &DslContext, sql: &str, duration: Duration, error: Option<&Error>) {
    let ms = duration.as_secs_f64() * 1000.0;
    match error {
        None => {
            if tracing::enabled!(target: "rooq::batch", Level::TRACE) {
                let text = ctx.logging.render_sql(sql);
                tracing::event!(
                    name: "rooq.batch.finished",
                    target: "rooq::batch",
                    Level::TRACE,
                    db.operation.name = %operation(sql),
                    db.query.text = text.as_deref().unwrap_or(""),
                    duration_ms = ms,
                    "{{db.operation.name}} finished in {{duration_ms}} ms"
                );
            }
        }
        Some(e) => {
            if tracing::enabled!(target: "rooq::batch", Level::WARN) {
                let text = ctx.logging.render_sql(sql);
                tracing::event!(
                    name: "rooq.batch.failed",
                    target: "rooq::batch",
                    Level::WARN,
                    db.operation.name = %operation(sql),
                    db.query.text = text.as_deref().unwrap_or(""),
                    duration_ms = ms,
                    "error.type" = &*error_type(e),
                    error.message = %safe_message(e),
                    "{{db.operation.name}} failed: {{error.message}}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Connection pool
// ---------------------------------------------------------------------------

/// A finished checkout: `TRACE`, `WARN` when slow, `ERROR` when it failed.
pub(crate) fn checkout_finished(
    ctx: &DslContext,
    pool: &deadpool_postgres::Pool,
    wait: Duration,
    error: Option<&Error>,
) {
    let slow = ctx.logging.slow_checkout.is_some_and(|t| wait >= t);
    let level = match (error, slow) {
        (Some(_), _) => Level::ERROR,
        (None, true) => Level::WARN,
        (None, false) => Level::TRACE,
    };
    let enabled = match level {
        Level::ERROR => tracing::enabled!(target: "rooq::pool", Level::ERROR),
        Level::WARN => tracing::enabled!(target: "rooq::pool", Level::WARN),
        _ => tracing::enabled!(target: "rooq::pool", Level::TRACE),
    };
    if !enabled {
        return;
    }
    let status = pool.status();
    let ms = wait.as_secs_f64() * 1000.0;
    let route = ctx.route_name();
    match error {
        Some(e) => tracing::event!(
            name: "rooq.pool.checkout_failed",
            target: "rooq::pool",
            Level::ERROR,
            wait_ms = ms,
            pool.max_size = status.max_size,
            pool.size = status.size,
            pool.available = status.available,
            pool.waiting = status.waiting,
            rooq.route = route,
            "error.type" = &*error_type(e),
            error.message = %safe_message(e),
            "connection checkout failed after {{wait_ms}} ms: {{error.message}}"
        ),
        None if slow => tracing::event!(
            name: "rooq.pool.checkout_slow",
            target: "rooq::pool",
            Level::WARN,
            wait_ms = ms,
            pool.max_size = status.max_size,
            pool.size = status.size,
            pool.available = status.available,
            pool.waiting = status.waiting,
            rooq.route = route,
            "connection checkout waited {{wait_ms}} ms ({{pool.waiting}} waiting, {{pool.size}}/{{pool.max_size}} open)"
        ),
        None => tracing::event!(
            name: "rooq.pool.checkout",
            target: "rooq::pool",
            Level::TRACE,
            wait_ms = ms,
            pool.size = status.size,
            pool.available = status.available,
            rooq.route = route,
            "connection checked out in {{wait_ms}} ms"
        ),
    }
}

/// A connection's statement cache passed its limit and was cleared.
pub(crate) fn statement_cache_cleared(size: usize, limit: usize) {
    tracing::event!(
        name: "rooq.pool.statement_cache_cleared",
        target: "rooq::pool",
        Level::DEBUG,
        statements = size,
        limit,
        "statement cache held {{statements}} statements (limit {{limit}}); cleared"
    );
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

/// A top-level transaction: its span, and a log line however it ends,
/// including when its future is dropped.
pub(crate) struct TxLog {
    pub(crate) span: Span,
    start: std::time::Instant,
    done: bool,
}

impl TxLog {
    pub(crate) fn begin(ctx: &DslContext) -> TxLog {
        let span = tracing::info_span!(
            target: "rooq::transaction",
            "rooq.transaction",
            otel.name = "transaction",
            otel.kind = "client",
            otel.status_code = Empty,
            db.system.name = "postgresql",
            rooq.label = Empty,
            rooq.class = Empty,
            rooq.src = Empty,
            rooq.outcome = Empty,
            "error.type" = Empty,
            duration_ms = Empty,
        );
        if !span.is_disabled() {
            if let Some(l) = ctx.label.as_deref() {
                span.record("rooq.label", l);
            }
            if let Some(c) = ctx.class_name() {
                span.record("rooq.class", c);
            }
            if let Some(src) = ctx.src_field() {
                span.record("rooq.src", src.as_str());
            }
        }
        TxLog {
            span,
            start: std::time::Instant::now(),
            done: false,
        }
    }

    /// Records how the transaction ended.
    pub(crate) fn finish<T>(mut self, ctx: &DslContext, r: &crate::error::Result<T>) {
        self.done = true;
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let label = ctx.label.as_deref().unwrap_or("");
        let outcome = match r {
            Ok(_) => "committed",
            Err(Error::CommitUnknown(_)) => "commit_unknown",
            Err(_) => "rolled_back",
        };
        let span = &self.span;
        if !span.is_disabled() {
            span.record("duration_ms", ms);
            span.record("rooq.outcome", outcome);
            span.record("otel.status_code", if r.is_ok() { "OK" } else { "ERROR" });
            if let Err(e) = r {
                span.record("error.type", &*error_type(e));
            }
        }
        match r {
            Ok(_) => tracing::event!(
                name: "rooq.transaction.committed",
                target: "rooq::transaction",
                parent: span,
                Level::DEBUG,
                rooq.label = label,
                rooq.outcome = outcome,
                duration_ms = ms,
                "transaction {{rooq.label}} committed in {{duration_ms}} ms"
            ),
            Err(e @ Error::CommitUnknown(_)) => tracing::event!(
                name: "rooq.transaction.commit_unknown",
                target: "rooq::transaction",
                parent: span,
                Level::ERROR,
                rooq.label = label,
                rooq.outcome = outcome,
                duration_ms = ms,
                "error.type" = &*error_type(e),
                error.message = %safe_message(e),
                "transaction {{rooq.label}}: connection lost during COMMIT; it may or may not have committed"
            ),
            Err(e) => tracing::event!(
                name: "rooq.transaction.rolled_back",
                target: "rooq::transaction",
                parent: span,
                Level::DEBUG,
                rooq.label = label,
                rooq.outcome = outcome,
                duration_ms = ms,
                "error.type" = &*error_type(e),
                error.message = %safe_message(e),
                retryable = e.is_retryable(),
                "transaction {{rooq.label}} rolled back after {{duration_ms}} ms: {{error.message}}"
            ),
        }
    }
}

impl Drop for TxLog {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        if !self.span.is_disabled() {
            self.span.record("duration_ms", ms);
            self.span.record("rooq.outcome", "cancelled");
            self.span.record("otel.status_code", "ERROR");
        }
        tracing::event!(
            name: "rooq.transaction.cancelled",
            target: "rooq::transaction",
            parent: &self.span,
            Level::DEBUG,
            rooq.outcome = "cancelled",
            duration_ms = ms,
            "transaction cancelled after {{duration_ms}} ms; rolled back"
        );
    }
}

/// A savepoint released or rolled back to.
pub(crate) fn savepoint_finished(depth: u32, released: bool, error: Option<&Error>) {
    match error {
        None if released => tracing::event!(
            name: "rooq.savepoint.released",
            target: "rooq::transaction",
            Level::TRACE,
            depth,
            "savepoint {{depth}} released"
        ),
        None => tracing::event!(
            name: "rooq.savepoint.rolled_back",
            target: "rooq::transaction",
            Level::TRACE,
            depth,
            "rolled back to savepoint {{depth}}"
        ),
        Some(e) => tracing::event!(
            name: "rooq.savepoint.rolled_back",
            target: "rooq::transaction",
            Level::TRACE,
            depth,
            "error.type" = &*error_type(e),
            error.message = %safe_message(e),
            "rolled back to savepoint {{depth}}: {{error.message}}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fmt::Debug;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Debug, Clone)]
    struct Captured {
        level: Level,
        target: String,
        fields: BTreeMap<String, String>,
    }

    #[derive(Default)]
    struct Capture {
        events: Mutex<Vec<Captured>>,
        spans: Mutex<BTreeMap<u64, BTreeMap<String, String>>>,
        next: AtomicU64,
    }

    struct Fields<'a>(&'a mut BTreeMap<String, String>);

    impl Visit for Fields<'_> {
        fn record_debug(&mut self, f: &Field, v: &dyn Debug) {
            self.0.insert(f.name().to_string(), format!("{v:?}"));
        }
        fn record_str(&mut self, f: &Field, v: &str) {
            self.0.insert(f.name().to_string(), v.to_string());
        }
    }

    impl Subscriber for &'static Capture {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, a: &Attributes<'_>) -> Id {
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            let mut m = BTreeMap::new();
            a.record(&mut Fields(&mut m));
            self.spans.lock().unwrap().insert(id, m);
            Id::from_u64(id)
        }
        fn record(&self, id: &Id, r: &Record<'_>) {
            let mut spans = self.spans.lock().unwrap();
            r.record(&mut Fields(spans.entry(id.into_u64()).or_default()));
        }
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, e: &Event<'_>) {
            let mut fields = BTreeMap::new();
            e.record(&mut Fields(&mut fields));
            self.events.lock().unwrap().push(Captured {
                level: *e.metadata().level(),
                target: e.metadata().target().to_string(),
                fields,
            });
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    fn capture(f: impl FnOnce()) -> &'static Capture {
        let c: &'static Capture = Box::leak(Box::default());
        tracing::subscriber::with_default(c, f);
        c
    }

    fn ctx() -> DslContext {
        DslContext::connect("postgres://localhost/app").unwrap()
    }

    #[test]
    fn redaction() {
        assert_eq!(redact_sql("SELECT a FROM t WHERE b = $1"), "SELECT a FROM t WHERE b = $1");
        assert!(matches!(redact_sql("SELECT a FROM t"), Cow::Borrowed(_)));
        assert_eq!(
            redact_sql("INSERT INTO t (a, b) VALUES ('x', 12.5), ('y''z', 3)"),
            "INSERT INTO t (a, b) VALUES (?, ?), (?, ?)"
        );
        assert_eq!(redact_sql("SELECT 'a' -- note 42\nFROM t2"), "SELECT ? -- note 42\nFROM t2");
        assert_eq!(redact_sql("SELECT /* a /* 1 */ b */ 2"), "SELECT /* a /* 1 */ b */ ?");
        assert_eq!(redact_sql("SELECT e'x\\'y', be FROM t"), "SELECT ?, be FROM t");
        assert_eq!(redact_sql("SELECT name'x'"), "SELECT name?");
        assert_eq!(redact_sql("DO $body$ SELECT 'secret' $body$"), "DO ?");
        assert_eq!(redact_sql("SELECT $x$ unterminated"), "SELECT ?");
        assert_eq!(redact_sql("SELECT a[3], b::int4, 'é' FROM é1"), "SELECT a[?], b::int4, ? FROM é1");
        assert_eq!(redact_sql("SELECT 1_000, 0x1F, .5, 5."), "SELECT ?, ?, ?, ?");
        assert_eq!(redact_sql("SELECT 'unterminated"), "SELECT ?");
    }

    #[test]
    fn truncation_keeps_char_boundaries() {
        let cfg = LogConfig::new().sql(SqlLogging::Full).max_sql_len(3);
        assert_eq!(cfg.render_sql("ééééé").as_deref(), Some("ééé…"));
        assert_eq!(cfg.render_sql("abc").as_deref(), Some("abc"));
    }

    #[test]
    fn safe_messages_drop_data() {
        let e = Error::AlreadyApplied("order-4711".into());
        assert!(!safe_message(&e).contains("4711"));
        let e = Error::KeyConflict("tenant 42 vs 43".into());
        assert!(!safe_message(&e).contains("42"));
        let e = Error::ReferenceNotFound {
            entity: "Author".into(),
            constraint: "books_author_fk".into(),
            detail: "Key (author_id)=(99) is not present".into(),
        };
        assert_eq!(safe_message(&e), "Author referenced by books_author_fk does not exist");
        assert_eq!(error_type(&Error::Pool("x".into())), "pool");
        assert_eq!(failure_level(&Error::Pool("x".into())), Level::ERROR);
        let unique = Error::Redacted {
            code: "23505".into(),
            constraint: None,
            message: "duplicate".into(),
            detail: String::new(),
        };
        assert_eq!(failure_level(&unique), Level::INFO);
        assert_eq!(error_type(&unique), "23505");
    }

    #[test]
    fn server_messages_with_values_are_replaced() {
        let raise = Error::Redacted {
            code: "P0001".into(),
            constraint: None,
            message: "customer ada@example.com is blocked".into(),
            detail: String::new(),
        };
        assert_eq!(safe_message(&raise), "PL/pgSQL error (SQLSTATE P0001)");
        let syntax = Error::Redacted {
            code: "42601".into(),
            constraint: None,
            message: "syntax error at or near \"'secret'\"".into(),
            detail: String::new(),
        };
        assert_eq!(safe_message(&syntax), "syntax error or access rule violation (SQLSTATE 42601)");
        let check = server_message("23514", "new row for relation \"t\" violates check constraint \"c\"", Some("t"), None, Some("c"));
        assert!(check.starts_with("new row for relation"));
        assert_eq!(
            server_message("22001", "value too long: 'x'", Some("books"), Some("isbn"), None),
            "data exception (SQLSTATE 22001; table books; column isbn)"
        );
        assert_eq!(safe_message(&Error::Unsupported("isbn 978-0".into())), "unsupported operation");
        assert_eq!(safe_message(&Error::SchemaMismatch("row 7".into())), "schema verification failed");
    }

    #[test]
    fn statements_log_redacted_sql_and_outcome() {
        let ctx = ctx().labeled("orders.find");
        let sql = ctx.labeled_sql("SELECT * FROM orders WHERE note = 'card 4111' AND id = $1");
        let c = capture(|| {
            let span = statement_span(&ctx, &sql);
            statement_finished(&ctx, &span, &sql, Duration::from_millis(3), Some(1), None);
        });
        let spans = c.spans.lock().unwrap();
        let span = spans.values().next().expect("a span");
        assert_eq!(span["db.system.name"], "postgresql");
        assert_eq!(span["db.operation.name"], "SELECT");
        assert_eq!(span["otel.name"], "SELECT orders.find");
        assert_eq!(span["otel.status_code"], "OK");
        assert_eq!(span["rooq.rows"], "1");
        assert!(!span["db.query.text"].contains("4111"), "{}", span["db.query.text"]);
        assert!(span["db.query.text"].contains("note = ? AND id = $1"));
        assert!(span["rooq.src"].contains("logging.rs"));
        let events = c.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].level, Level::DEBUG);
        assert_eq!(events[0].target, "rooq::query");
        assert_eq!(events[0].fields["message"], "{db.operation.name} {rooq.label} finished in {duration_ms} ms");
        assert_eq!(events[0].fields["rooq.label"], "orders.find");
        assert!(!events[0].fields["db.query.text"].contains("4111"));
    }

    #[test]
    fn slow_and_failed_statements_are_warnings() {
        let ctx = ctx().with_logging(LogConfig::new().slow_statement(Some(Duration::from_millis(10))));
        let err = Error::Redacted {
            code: "42P01".into(),
            constraint: None,
            message: "relation \"nope\" does not exist".into(),
            detail: "secret detail".into(),
        };
        let c = capture(|| {
            let span = statement_span(&ctx, "SELECT 1");
            statement_finished(&ctx, &span, "SELECT 1", Duration::from_millis(20), Some(1), None);
            let span = statement_span(&ctx, "SELECT * FROM nope");
            statement_finished(&ctx, &span, "SELECT * FROM nope", Duration::from_millis(20), None, Some(&err));
        });
        let events = c.events.lock().unwrap();
        assert_eq!(events[0].level, Level::WARN);
        assert!(events[0].fields["message"].starts_with("slow "));
        assert_eq!(events[0].fields["threshold_ms"], "10.0");
        assert_eq!(events[1].level, Level::WARN);
        assert!(events[1].fields["message"].ends_with("failed after {duration_ms} ms: {error.message}"));
        assert_eq!(events[1].fields["error.type"], "42P01");
        assert!(!events[1].fields["error.message"].contains("secret"));
        let spans = c.spans.lock().unwrap();
        let failed = spans.values().nth(1).unwrap();
        assert_eq!(failed["otel.status_code"], "ERROR");
        assert_eq!(failed["db.response.status_code"], "42P01");
    }

    #[test]
    fn sql_off_logs_no_text() {
        let ctx = ctx().with_logging(LogConfig::new().sql(SqlLogging::Off));
        let c = capture(|| {
            let span = statement_span(&ctx, "SELECT 'x'");
            statement_finished(&ctx, &span, "SELECT 'x'", Duration::ZERO, Some(1), None);
        });
        let spans = c.spans.lock().unwrap();
        assert!(!spans.values().next().unwrap().contains_key("db.query.text"));
        assert_eq!(c.events.lock().unwrap()[0].fields["db.query.text"], "");
    }

    #[test]
    fn transactions_log_their_outcome() {
        let ctx = ctx();
        let c = capture(|| {
            TxLog::begin(&ctx).finish(&ctx, &Ok::<(), Error>(()));
            TxLog::begin(&ctx).finish(&ctx, &Err::<(), _>(Error::CommitUnknown("reset".into())));
            drop(TxLog::begin(&ctx));
        });
        let events = c.events.lock().unwrap();
        assert_eq!(events[0].fields["rooq.outcome"], "committed");
        assert_eq!(events[1].level, Level::ERROR);
        assert_eq!(events[1].fields["rooq.outcome"], "commit_unknown");
        assert_eq!(events[2].fields["rooq.outcome"], "cancelled");
    }
}
