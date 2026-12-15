//! The migration runner: applies and reverts migration files on a database.
//!
//! - History lives in `public.rooq_schema_migrations` (version, name,
//!   checksum, applied at, execution time), created on first use.
//! - A session advisory lock ([`LOCK_KEY`]) is held during [`apply`],
//!   [`revert`] and [`mark_applied`], so two deployments never migrate at once.
//! - Each file runs in its own transaction together with its history row,
//!   unless it is marked `-- rooq:no-transaction`.
//! - Transactional files run with a `lock_timeout` and are retried with
//!   backoff when they time out waiting for a lock ([`LockRetry`]).
//! - Applied files are checksummed: [`apply`] refuses to run when one was
//!   edited afterwards, and [`status`] reports it.
//!
//! # Examples
//!
//! ```no_run
//! # async fn example() -> rooq::migrate::Result<()> {
//! use rooq::migrate::{load_dir, runner, shadow};
//!
//! let config: tokio_postgres::Config = "postgres://app@localhost/bookstore".parse()?;
//! let client = shadow::connect(&config).await?;
//! let files = load_dir(std::path::Path::new("migrations"))?;
//! for applied in runner::apply(&client, &files, None).await? {
//!     println!("applied {applied}");
//! }
//! # Ok(())
//! # }
//! ```

use std::time::Instant;

use tokio_postgres::Client;

use crate::error::{MigrateError, Result};
use crate::files::{Migration, is_no_transaction};
use crate::shadow::execute_migration;

/// The session advisory lock key the runner holds while it migrates: "rooq" in ASCII.
///
/// Other tools can wait for a running migration with
/// `SELECT pg_advisory_lock(1919905649)`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::migrate::runner::LOCK_KEY, 1919905649);
/// ```
pub const LOCK_KEY: i64 = 0x726f_6f71;

const CREATE_HISTORY: &str = "CREATE TABLE IF NOT EXISTS public.rooq_schema_migrations (
    version      text PRIMARY KEY,
    name         text NOT NULL,
    checksum     text NOT NULL,
    applied_at   timestamptz NOT NULL DEFAULT now(),
    execution_ms bigint NOT NULL
)";

/// One row of the history table `public.rooq_schema_migrations`.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// for a in rooq::migrate::runner::applied(client).await? {
///     println!("{}_{} applied at {} in {} ms", a.version, a.name, a.applied_at, a.execution_ms);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// The migration's version.
    pub version: String,
    /// The migration's name.
    pub name: String,
    /// The up file's checksum when it was applied (see [`checksum`]).
    ///
    /// [`checksum`]: crate::files::checksum
    pub checksum: String,
    /// When the migration was applied.
    pub applied_at: chrono::DateTime<chrono::Utc>,
    /// How long it took, in milliseconds; `0` for a baseline recorded with
    /// [`mark_applied`].
    pub execution_ms: i64,
}

/// The state of one migration in [`status`].
///
/// `Display` prints `applied`, `pending`, `MODIFIED` and `MISSING FILE`.
///
/// # Examples
///
/// ```
/// use rooq::migrate::runner::State;
///
/// assert_eq!(State::Modified.to_string(), "MODIFIED");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Applied, and the file is unchanged.
    Applied,
    /// The file exists but hasn't been applied.
    Pending,
    /// Applied, but the file changed since (checksum mismatch).
    Modified,
    /// Recorded as applied, but the file is gone.
    Missing,
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            State::Applied => "applied",
            State::Pending => "pending",
            State::Modified => "MODIFIED",
            State::Missing => "MISSING FILE",
        })
    }
}

/// One line of `migrate status`: a migration and its [`State`].
///
/// # Examples
///
/// ```no_run
/// # fn example(rows: &[rooq::migrate::runner::StatusRow]) {
/// for r in rows {
///     println!("{:<14}  {:<12}  {}", r.version, r.state.to_string(), r.name);
/// }
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRow {
    /// The migration's version.
    pub version: String,
    /// The migration's name.
    pub name: String,
    /// Applied, pending, modified or missing.
    pub state: State,
    /// When it was applied; `None` for pending migrations.
    pub applied_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Reads the history, ordered by version; an absent history table means nothing is applied.
///
/// # Errors
///
/// [`MigrateError::Db`] when the query fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let applied = rooq::migrate::runner::applied(client).await?;
/// println!("{} migration(s) applied", applied.len());
/// # Ok(())
/// # }
/// ```
pub async fn applied(client: &Client) -> Result<Vec<Applied>> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('public.rooq_schema_migrations') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if !exists {
        return Ok(Vec::new());
    }
    let rows = client
        .query(
            "SELECT version, name, checksum, applied_at, execution_ms FROM public.rooq_schema_migrations ORDER BY version",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| Applied {
            version: r.get(0),
            name: r.get(1),
            checksum: r.get(2),
            applied_at: r.get(3),
            execution_ms: r.get(4),
        })
        .collect())
}

/// Combines the history with the files on disk, ordered by version.
///
/// A file with a history row is [`State::Applied`], or [`State::Modified`]
/// when its checksum changed; a file without one is [`State::Pending`]; a
/// history row without a file is [`State::Missing`]. This function doesn't
/// touch the database: read the history with [`applied`] first.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// use rooq::migrate::runner::{self, State};
///
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// let rows = runner::status(&runner::applied(client).await?, &files);
/// let pending = rows.iter().filter(|r| r.state == State::Pending).count();
/// println!("{pending} pending");
/// # Ok(())
/// # }
/// ```
pub fn status(applied: &[Applied], files: &[Migration]) -> Vec<StatusRow> {
    let mut rows: Vec<StatusRow> = files
        .iter()
        .map(|m| match applied.iter().find(|a| a.version == m.version) {
            Some(a) => StatusRow {
                version: m.version.clone(),
                name: m.name.clone(),
                state: if a.checksum == m.checksum {
                    State::Applied
                } else {
                    State::Modified
                },
                applied_at: Some(a.applied_at),
            },
            None => StatusRow {
                version: m.version.clone(),
                name: m.name.clone(),
                state: State::Pending,
                applied_at: None,
            },
        })
        .collect();
    for a in applied {
        if !files.iter().any(|m| m.version == a.version) {
            rows.push(StatusRow {
                version: a.version.clone(),
                name: a.name.clone(),
                state: State::Missing,
                applied_at: Some(a.applied_at),
            });
        }
    }
    rows.sort_by(|a, b| a.version.cmp(&b.version));
    rows
}

async fn with_lock<T>(client: &Client, f: impl AsyncFnOnce() -> Result<T>) -> Result<T> {
    client
        .execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
        .await?;
    let result = f().await;
    let _ = client
        .execute("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY])
        .await;
    result
}

/// How a transactional migration waits for locks.
///
/// Each attempt runs with `SET LOCAL lock_timeout`, so a blocked
/// `ALTER TABLE` gives up instead of queueing every application query behind
/// it, and is retried after a growing pause. The default is a 5 s timeout and
/// 5 retries starting at 500 ms. Files marked `-- rooq:no-transaction` are
/// not retried.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use rooq::migrate::runner::LockRetry;
///
/// let patient = LockRetry { lock_timeout: Some(Duration::from_secs(2)), retries: 10, ..LockRetry::default() };
/// assert_eq!(patient.backoff, Duration::from_millis(500));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LockRetry {
    /// `None`: no `lock_timeout`, no retries.
    pub lock_timeout: Option<std::time::Duration>,
    /// Attempts after the first one.
    pub retries: u32,
    /// Pause before the first retry; doubled each time.
    pub backoff: std::time::Duration,
}

impl Default for LockRetry {
    fn default() -> Self {
        LockRetry {
            lock_timeout: Some(std::time::Duration::from_secs(5)),
            retries: 5,
            backoff: std::time::Duration::from_millis(500),
        }
    }
}

/// `55P03` (`lock_not_available`): the statement hit `lock_timeout`.
fn is_lock_timeout(e: &MigrateError) -> bool {
    let code = match e {
        MigrateError::Db(e) | MigrateError::Statement { source: e, .. } => e.code(),
        _ => None,
    };
    code.is_some_and(|c| c.code() == "55P03")
}

/// Applies pending migrations in version order, up to and including `target`.
///
/// Creates the history table if needed and holds the [`LOCK_KEY`] advisory
/// lock throughout. Each file runs in one transaction together with its
/// history row (statement by statement for `-- rooq:no-transaction` files).
/// Returns the labels (`<version>_<name>`) of the migrations applied; empty
/// when nothing was pending. Uses [`LockRetry::default`].
///
/// # Errors
///
/// - [`MigrateError::Invalid`] when an applied migration's file was modified
///   (checksum mismatch); nothing is applied.
/// - [`MigrateError::Statement`] when a statement fails; that file is rolled
///   back and the earlier ones stay applied.
/// - [`MigrateError::Db`] for connection and other database errors.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// // Everything pending:
/// rooq::migrate::runner::apply(client, &files, None).await?;
/// // Or only up to a version:
/// rooq::migrate::runner::apply(client, &files, Some("20260101000000")).await?;
/// # Ok(())
/// # }
/// ```
pub async fn apply(
    client: &Client,
    files: &[Migration],
    target: Option<&str>,
) -> Result<Vec<String>> {
    apply_with(client, files, target, LockRetry::default()).await
}

/// Applies pending migrations like [`apply`], with an explicit lock policy.
///
/// # Errors
///
/// As [`apply`]; a statement that still hits `lock_timeout` after the last
/// retry fails with [`MigrateError::Statement`] (SQLSTATE `55P03`).
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// use rooq::migrate::runner::{self, LockRetry};
///
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// // Wait for locks as long as it takes, without retries:
/// let wait = LockRetry { lock_timeout: None, ..LockRetry::default() };
/// runner::apply_with(client, &files, None, wait).await?;
/// # Ok(())
/// # }
/// ```
pub async fn apply_with(
    client: &Client,
    files: &[Migration],
    target: Option<&str>,
    retry: LockRetry,
) -> Result<Vec<String>> {
    client.batch_execute(CREATE_HISTORY).await?;
    with_lock(client, async || {
        let done = applied(client).await?;
        if let Some(m) = files.iter().find(|m| done.iter().any(|a| a.version == m.version && a.checksum != m.checksum)) {
            return Err(MigrateError::Invalid(format!(
                "migration {} was modified after it was applied (checksum mismatch); restore the file or write a new migration",
                m.label()
            )));
        }
        let mut out = Vec::new();
        for m in files {
            if target.is_some_and(|t| m.version.as_str() > t) {
                break;
            }
            if done.iter().any(|a| a.version == m.version) {
                continue;
            }
            let started = Instant::now();
            let context = format!("migration {}", m.label());
            let label = m.label();
            let fail = |e: MigrateError| log_failed(&label, started, e);
            let record = "INSERT INTO public.rooq_schema_migrations (version, name, checksum, execution_ms) VALUES ($1, $2, $3, $4)";
            if m.no_transaction() {
                execute_migration(client, &m.up_sql, &context).await.map_err(fail)?;
                let ms = started.elapsed().as_millis() as i64;
                client
                    .execute(record, &[&m.version, &m.name, &m.checksum, &ms])
                    .await
                    .map_err(|e| fail(e.into()))?;
            } else {
                // The history row commits with the migration itself.
                let mut attempt = 0;
                loop {
                    client.batch_execute("BEGIN").await.map_err(|e| fail(e.into()))?;
                    let r = async {
                        if let Some(lt) = retry.lock_timeout {
                            client
                                .execute(
                                    "SELECT set_config('lock_timeout', $1, true)",
                                    &[&format!("{}ms", lt.as_millis())],
                                )
                                .await?;
                        }
                        crate::shadow::execute_script(client, &m.up_sql, &context).await?;
                        let ms = started.elapsed().as_millis() as i64;
                        client.execute(record, &[&m.version, &m.name, &m.checksum, &ms]).await?;
                        Ok::<_, MigrateError>(())
                    }
                    .await;
                    match r {
                        Ok(()) => {
                            client.batch_execute("COMMIT").await.map_err(|e| fail(e.into()))?;
                            break;
                        }
                        Err(e) => {
                            let _ = client.batch_execute("ROLLBACK").await;
                            if retry.lock_timeout.is_some() && attempt < retry.retries && is_lock_timeout(&e) {
                                let backoff = retry.backoff * 2u32.pow(attempt);
                                attempt += 1;
                                tracing::event!(
                                    name: "rooq.migration.lock_retry",
                                    target: "rooq::migrate",
                                    tracing::Level::WARN,
                                    migration = %label,
                                    attempt,
                                    retries = retry.retries,
                                    backoff_ms = backoff.as_millis() as u64,
                                    "migration {{migration}} hit lock_timeout; retry {{attempt}} of {{retries}} in {{backoff_ms}} ms"
                                );
                                tokio::time::sleep(backoff).await;
                                continue;
                            }
                            return Err(fail(e));
                        }
                    }
                }
            }
            log_done(false, &label, started);
            out.push(label);
        }
        tracing::event!(
            name: "rooq.migrations.done",
            target: "rooq::migrate",
            tracing::Level::INFO,
            applied = out.len(),
            "{{applied}} migration(s) applied"
        );
        Ok(out)
    })
    .await
}

/// Logs a migration that was applied or reverted.
fn log_done(reverted: bool, label: &str, started: Instant) {
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    if reverted {
        tracing::event!(
            name: "rooq.migration.reverted",
            target: "rooq::migrate",
            tracing::Level::INFO,
            migration = label,
            duration_ms = ms,
            "migration {{migration}} reverted in {{duration_ms}} ms"
        );
    } else {
        tracing::event!(
            name: "rooq.migration.applied",
            target: "rooq::migrate",
            tracing::Level::INFO,
            migration = label,
            duration_ms = ms,
            "migration {{migration}} applied in {{duration_ms}} ms"
        );
    }
}

/// Logs a failed migration and returns its error. Only the context, the
/// SQLSTATE and a data-free message ([`rooq_exec::logging::safe_db_message`])
/// are logged: the message and DETAIL of an error can carry row values, and
/// the statement can carry literals.
fn log_failed(label: &str, started: Instant, e: MigrateError) -> MigrateError {
    let (code, message) = match &e {
        MigrateError::Db(d) | MigrateError::Statement { source: d, .. } => match d.as_db_error() {
            Some(db) => (db.code().code().to_string(), rooq_exec::logging::safe_db_message(db)),
            None => (String::new(), "database client error".to_string()),
        },
        MigrateError::Io(io) => (String::new(), format!("i/o error: {}", io.kind())),
        MigrateError::Shadow(_) => (String::new(), "shadow database error".to_string()),
        MigrateError::Invalid(m) => (String::new(), m.clone()),
    };
    let context = match &e {
        MigrateError::Statement { context, .. } => context.as_str(),
        _ => label,
    };
    tracing::event!(
        name: "rooq.migration.failed",
        target: "rooq::migrate",
        tracing::Level::ERROR,
        migration = label,
        context,
        db.response.status_code = code.as_str(),
        error.message = message.as_str(),
        duration_ms = started.elapsed().as_secs_f64() * 1000.0,
        "{{context}} failed: {{error.message}}"
    );
    e
}

/// Reverts the last `steps` applied migrations using their down files.
///
/// Newest first, each in one transaction together with the removal of its
/// history row (statement by statement for `-- rooq:no-transaction` down
/// files), under the [`LOCK_KEY`] advisory lock. Returns the labels of the
/// migrations reverted.
///
/// # Errors
///
/// [`MigrateError::Invalid`] when an applied migration has no file or no down
/// file; [`MigrateError::Statement`] when a statement fails (that file is
/// rolled back); [`MigrateError::Db`] for other database errors.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// for m in rooq::migrate::runner::revert(client, &files, 1).await? {
///     println!("reverted {m}");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn revert(client: &Client, files: &[Migration], steps: usize) -> Result<Vec<String>> {
    with_lock(client, async || {
        let done = applied(client).await?;
        let mut out = Vec::new();
        for a in done.iter().rev().take(steps) {
            let m = files
                .iter()
                .find(|m| m.version == a.version)
                .ok_or_else(|| {
                    MigrateError::Invalid(format!(
                        "no file for applied migration {}_{}",
                        a.version, a.name
                    ))
                })?;
            let down = m.down_sql.as_deref().ok_or_else(|| {
                MigrateError::Invalid(format!("migration {} has no down file", m.label()))
            })?;
            let context = format!("down migration {}", m.label());
            let label = m.label();
            let started = Instant::now();
            let fail = |e: MigrateError| log_failed(&label, started, e);
            let delete = "DELETE FROM public.rooq_schema_migrations WHERE version = $1";
            if is_no_transaction(down) {
                execute_migration(client, down, &context).await.map_err(fail)?;
                client.execute(delete, &[&m.version]).await.map_err(|e| fail(e.into()))?;
            } else {
                client.batch_execute("BEGIN").await.map_err(|e| fail(e.into()))?;
                let r = async {
                    crate::shadow::execute_script(client, down, &context).await?;
                    client.execute(delete, &[&m.version]).await?;
                    Ok::<_, MigrateError>(())
                }
                .await;
                match r {
                    Ok(()) => client.batch_execute("COMMIT").await.map_err(|e| fail(e.into()))?,
                    Err(e) => {
                        let _ = client.batch_execute("ROLLBACK").await;
                        return Err(fail(e));
                    }
                }
            }
            log_done(true, &label, started);
            out.push(label);
        }
        Ok(out)
    })
    .await
}

/// Records migrations as applied without running them.
///
/// This is the baseline for adopting an existing database whose schema
/// already matches the files (`migrate diff --baseline`). Migrations already
/// in the history are skipped. Returns the labels of the migrations recorded.
///
/// # Errors
///
/// [`MigrateError::Db`] when creating the history table or inserting fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// for m in rooq::migrate::runner::mark_applied(client, &files).await? {
///     println!("baseline: recorded {m} as applied (not executed)");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn mark_applied(client: &Client, files: &[Migration]) -> Result<Vec<String>> {
    client.batch_execute(CREATE_HISTORY).await?;
    with_lock(client, async || {
        let done = applied(client).await?;
        let mut out = Vec::new();
        for m in files {
            if done.iter().any(|a| a.version == m.version) {
                continue;
            }
            client
                .execute(
                    "INSERT INTO public.rooq_schema_migrations (version, name, checksum, execution_ms) VALUES ($1, $2, $3, 0)",
                    &[&m.version, &m.name, &m.checksum],
                )
                .await?;
            out.push(m.label());
        }
        Ok(out)
    })
    .await
}
