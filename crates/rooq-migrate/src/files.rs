//! Migration files on disk: `migrations/<version>_<name>.up.sql` and
//! `.down.sql`, plain SQL.
//!
//! The version is a `YYYYMMDDHHMMSS` timestamp ([`next_version`]); the name is
//! a lower-case identifier ([`sanitize_name`]). Other runners' layouts are read
//! and written too ([`Format`]), for teams that keep their existing runner:
//! [`load_dir`] recognizes all of them, [`write_format`] writes the one you
//! pick.
//!
//! A file containing the line `-- rooq:no-transaction` ([`NO_TRANSACTION`]) is
//! executed statement by statement outside a transaction, which
//! `CREATE INDEX CONCURRENTLY` requires. Every up file has a SHA-256
//! [`checksum`]; the runner refuses to continue when an applied file changed.
//!
//! # Examples
//!
//! ```
//! use rooq::migrate::files::{self, Format};
//!
//! let dir = std::env::temp_dir().join(format!("rooq_doc_files_{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&dir);
//! let name = files::sanitize_name("Add book tags");
//! files::write_format(&dir, Format::Rooq, "20260101000000", &name,
//!     "ALTER TABLE books ADD COLUMN tags text[] NOT NULL DEFAULT '{}';\n",
//!     "ALTER TABLE books DROP COLUMN tags;\n")?;
//!
//! let migrations = files::load_dir(&dir)?;
//! assert_eq!(migrations.len(), 1);
//! assert_eq!(migrations[0].name, "add_book_tags");
//! assert!(migrations[0].down_sql.is_some());
//! # std::fs::remove_dir_all(&dir)?;
//! # Ok::<(), rooq::migrate::MigrateError>(())
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{MigrateError, Result};

/// Marks a file that must run outside a transaction (`CREATE INDEX CONCURRENTLY`).
///
/// The marker must be a line of its own. Such a file is executed statement by
/// statement in autocommit mode, so a failure can leave the earlier statements
/// applied; keep these files small (the diff pipeline puts only concurrent
/// index builds in them).
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::{is_no_transaction, NO_TRANSACTION};
///
/// let sql = format!("{NO_TRANSACTION}\nCREATE INDEX CONCURRENTLY books_title_idx ON books (title);\n");
/// assert!(is_no_transaction(&sql));
/// ```
pub const NO_TRANSACTION: &str = "-- rooq:no-transaction";

/// One migration loaded from disk: its up file and, when present, its down file.
///
/// [`load_dir`] returns them ordered by version. Two files belong to the same
/// migration when they share a version; for dbmate's single-file layout, the
/// `-- migrate:up` and `-- migrate:down` sections are split apart.
///
/// # Examples
///
/// ```
/// # use rooq::migrate::files::{self, Format};
/// # let dir = std::env::temp_dir().join(format!("rooq_doc_migration_{}", std::process::id()));
/// # let _ = std::fs::remove_dir_all(&dir);
/// # files::write_format(&dir, Format::Rooq, "20260101000000", "create_genres",
/// #     "CREATE TABLE genres (id bigint PRIMARY KEY);\n", "DROP TABLE genres;\n")?;
/// let m = &rooq::migrate::load_dir(&dir)?[0];
/// assert_eq!(m.version, "20260101000000");
/// assert_eq!(m.label(), "20260101000000_create_genres");
/// assert_eq!(m.down_sql.as_deref(), Some("DROP TABLE genres;\n"));
/// assert!(!m.no_transaction());
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migration {
    /// The version from the file name, normally `YYYYMMDDHHMMSS`; refinery and
    /// Flyway files may use any number (`V9`, `V10`).
    pub version: String,
    /// The name from the file name, e.g. `create_books`.
    pub name: String,
    /// Path of the up file.
    pub up_path: PathBuf,
    /// SQL of the up file (for dbmate, the `-- migrate:up` section).
    pub up_sql: String,
    /// Path of the down file, if the migration has one.
    pub down_path: Option<PathBuf>,
    /// SQL of the down file, if the migration has one.
    pub down_sql: Option<String>,
    /// SHA-256 of the up file (line endings normalized), see [`checksum`].
    pub checksum: String,
}

impl Migration {
    /// Whether the up file is marked [`NO_TRANSACTION`].
    ///
    /// # Examples
    ///
    /// ```
    /// # let dir = std::env::temp_dir().join(format!("rooq_doc_notx_{}", std::process::id()));
    /// # let _ = std::fs::remove_dir_all(&dir);
    /// # rooq::migrate::files::write(&dir, "20260101000000", "title_index",
    /// #     "-- rooq:no-transaction\nCREATE INDEX CONCURRENTLY books_title_idx ON books (title);\n",
    /// #     "-- rooq:no-transaction\nDROP INDEX CONCURRENTLY books_title_idx;\n")?;
    /// let m = &rooq::migrate::load_dir(&dir)?[0];
    /// assert!(m.no_transaction());
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), rooq::migrate::MigrateError>(())
    /// ```
    pub fn no_transaction(&self) -> bool {
        is_no_transaction(&self.up_sql)
    }

    /// `<version>_<name>`, the form used in messages and in the runner's output.
    ///
    /// # Examples
    ///
    /// ```
    /// # let dir = std::env::temp_dir().join(format!("rooq_doc_label_{}", std::process::id()));
    /// # let _ = std::fs::remove_dir_all(&dir);
    /// # rooq::migrate::files::write(&dir, "20260101000000", "create_books", "SELECT 1;", "SELECT 1;")?;
    /// let m = &rooq::migrate::load_dir(&dir)?[0];
    /// assert_eq!(m.label(), "20260101000000_create_books");
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), rooq::migrate::MigrateError>(())
    /// ```
    pub fn label(&self) -> String {
        format!("{}_{}", self.version, self.name)
    }
}

/// Whether `sql` contains the [`NO_TRANSACTION`] marker on a line of its own.
///
/// Leading and trailing whitespace on the line is ignored.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::is_no_transaction;
///
/// assert!(is_no_transaction("  -- rooq:no-transaction\nCREATE INDEX CONCURRENTLY i ON books (title);"));
/// assert!(!is_no_transaction("CREATE INDEX i ON books (title); -- rooq:no-transaction"));
/// ```
pub fn is_no_transaction(sql: &str) -> bool {
    sql.lines().any(|l| l.trim() == NO_TRANSACTION)
}

/// SHA-256 hex digest of a migration file, with `\r\n` normalized to `\n`.
///
/// Normalizing line endings makes checkouts with `core.autocrlf` on Windows
/// agree with the checksum recorded from a Unix checkout. The runner compares
/// this value with the one in `rooq_schema_migrations` to detect edited files.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::checksum;
///
/// let sum = checksum("DROP TABLE genres;\r\n");
/// assert_eq!(sum, checksum("DROP TABLE genres;\n"));
/// assert_eq!(sum.len(), 64);
/// ```
pub fn checksum(sql: &str) -> String {
    let normalised = sql.replace("\r\n", "\n");
    let digest = Sha256::digest(normalised.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Migration file layouts (`migrate diff --format`).
///
/// [`load_dir`] reads every layout; [`write_format`] writes the chosen one.
/// Parses from the lower-case names `rooq`, `sqlx`, `refinery`, `flyway` and
/// `dbmate`.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::Format;
///
/// assert_eq!("flyway".parse::<Format>(), Ok(Format::Flyway));
/// assert_eq!(Format::default(), Format::Rooq);
/// assert!("liquibase".parse::<Format>().is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    /// `<version>_<name>.up.sql` / `.down.sql` (also sqlx's reversible layout).
    #[default]
    Rooq,
    /// Same files as `Rooq`, named for sqlx users.
    Sqlx,
    /// `V<version>__<name>.sql`; refinery has no down migrations.
    Refinery,
    /// `V<version>__<name>.sql` and the undo file `U<version>__<name>.sql`.
    Flyway,
    /// `<version>_<name>.sql` with `-- migrate:up` / `-- migrate:down` sections.
    Dbmate,
}

impl std::str::FromStr for Format {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        Ok(match s {
            "rooq" => Format::Rooq,
            "sqlx" => Format::Sqlx,
            "refinery" => Format::Refinery,
            "flyway" => Format::Flyway,
            "dbmate" => Format::Dbmate,
            _ => {
                return Err(format!(
                    "unknown format `{s}` (expected rooq, sqlx, refinery, flyway or dbmate)"
                ));
            }
        })
    }
}

/// What a file name says about a migration file.
enum FileKind {
    Up,
    Down,
    /// dbmate: both directions in one file.
    Both,
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

fn parse_any(file: &str) -> Option<(String, String, FileKind)> {
    if let Some((v, n, up)) = parse_name(file) {
        return Some((v, n, if up { FileKind::Up } else { FileKind::Down }));
    }
    let stem = file.strip_suffix(".sql")?;
    for (prefix, kind) in [("V", FileKind::Up), ("U", FileKind::Down)] {
        if let Some((v, n)) = stem.strip_prefix(prefix).and_then(|r| r.split_once("__")) {
            if digits(v) {
                return Some((v.to_string(), n.to_string(), kind));
            }
        }
    }
    let (v, n) = stem.split_once('_')?;
    digits(v).then(|| (v.to_string(), n.to_string(), FileKind::Both))
}

/// Splits a dbmate file into its up and down parts.
fn split_dbmate(text: &str) -> (String, Option<String>) {
    let mut up = String::new();
    let mut down: Option<String> = None;
    let mut in_down = false;
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("-- migrate:up") {
            in_down = false;
            if rest.contains("transaction:false") {
                up.push_str(NO_TRANSACTION);
                up.push('\n');
            }
            continue;
        }
        if t.starts_with("-- migrate:down") {
            in_down = true;
            down.get_or_insert_with(String::new);
            continue;
        }
        let target = if in_down {
            down.as_mut().unwrap()
        } else {
            &mut up
        };
        target.push_str(line);
        target.push('\n');
    }
    (up, down)
}

fn parse_name(file: &str) -> Option<(String, String, bool)> {
    let (stem, up) = if let Some(s) = file.strip_suffix(".up.sql") {
        (s, true)
    } else {
        (file.strip_suffix(".down.sql")?, false)
    };
    let (version, name) = stem.split_once('_')?;
    if version.len() < 14 || !version.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((version.to_string(), name.to_string(), up))
}

/// Loads every migration in `dir`, ordered by version.
///
/// Files of any [`Format`] are recognized; other files (a `README.md`, say)
/// are ignored. Versions sort numerically, so `V9` comes before `V10`. A
/// missing directory means no migrations.
///
/// # Errors
///
/// [`MigrateError::Io`] when the directory or a file can't be read, and
/// [`MigrateError::Invalid`] when two up files share a version.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files;
///
/// let dir = std::env::temp_dir().join(format!("rooq_doc_load_{}", std::process::id()));
/// # let _ = std::fs::remove_dir_all(&dir);
/// files::write(&dir, "20260101000000", "create_authors", "CREATE TABLE authors (id bigint);", "DROP TABLE authors;")?;
/// files::write(&dir, "20260102000000", "create_books", "CREATE TABLE books (id bigint);", "DROP TABLE books;")?;
///
/// let names: Vec<String> = files::load_dir(&dir)?.into_iter().map(|m| m.name).collect();
/// assert_eq!(names, ["create_authors", "create_books"]);
/// assert!(files::load_dir(&dir.join("missing"))?.is_empty());
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
pub fn load_dir(dir: &Path) -> Result<Vec<Migration>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut ups: Vec<(String, String, PathBuf, String)> = Vec::new();
    let mut downs: Vec<(String, PathBuf, String)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        let Some((version, name, kind)) = parse_any(file) else {
            continue;
        };
        let text = fs::read_to_string(&path)?;
        match kind {
            FileKind::Up => ups.push((version, name, path, text)),
            FileKind::Down => downs.push((version, path, text)),
            FileKind::Both => {
                let (up, down) = split_dbmate(&text);
                if let Some(d) = down {
                    downs.push((version.clone(), path.clone(), d));
                }
                ups.push((version, name, path, up));
            }
        }
    }
    // Numeric order, so `V9` sorts before `V10`.
    ups.sort_by(|a, b| (a.0.len(), &a.0).cmp(&(b.0.len(), &b.0)));
    let mut out: Vec<Migration> = Vec::with_capacity(ups.len());
    for (version, name, up_path, up_sql) in ups {
        if out.last().is_some_and(|m| m.version == version) {
            return Err(MigrateError::Invalid(format!(
                "two migrations share version {version}"
            )));
        }
        let down = downs.iter().find(|(v, _, _)| *v == version);
        out.push(Migration {
            checksum: checksum(&up_sql),
            version,
            name,
            up_path,
            up_sql,
            down_path: down.map(|d| d.1.clone()),
            down_sql: down.map(|d| d.2.clone()),
        });
    }
    Ok(out)
}

/// A version for "now" that sorts after every existing migration.
///
/// The version is `now` as `YYYYMMDDHHMMSS` (UTC). When the last migration in
/// `existing` has the same or a later version, which happens when two
/// migrations are generated within one second or a clock is behind, the result
/// is that version plus one.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files;
/// use rooq::prelude::{DateTime, Utc};
///
/// let now: DateTime<Utc> = "2026-03-01T12:00:00Z".parse().unwrap();
/// assert_eq!(files::next_version(&[], now), "20260301120000");
///
/// # let dir = std::env::temp_dir().join(format!("rooq_doc_next_{}", std::process::id()));
/// # let _ = std::fs::remove_dir_all(&dir);
/// # files::write(&dir, "20260301120000", "init", "SELECT 1;", "SELECT 1;")?;
/// let existing = files::load_dir(&dir)?; // holds 20260301120000_init
/// assert_eq!(files::next_version(&existing, now), "20260301120001");
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
pub fn next_version(existing: &[Migration], now: chrono::DateTime<chrono::Utc>) -> String {
    let mut v: u64 = now.format("%Y%m%d%H%M%S").to_string().parse().unwrap_or(0);
    if let Some(last) = existing.last().and_then(|m| m.version.parse::<u64>().ok()) {
        if v <= last {
            v = last + 1;
        }
    }
    v.to_string()
}

/// Turns a user-supplied migration name into a file-name-safe identifier.
///
/// ASCII letters and digits are lower-cased, every other character becomes
/// `_`, and leading and trailing underscores are trimmed. An empty result
/// becomes `migration`.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::sanitize_name;
///
/// assert_eq!(sanitize_name("Add book price!"), "add_book_price");
/// assert_eq!(sanitize_name("  "), "migration");
/// ```
pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() { "migration".into() } else { s }
}

/// Writes one migration in `format`; returns the paths written.
///
/// `dir` is created if needed. The files written per format:
///
/// | Format | Files |
/// |---|---|
/// | [`Rooq`](Format::Rooq), [`Sqlx`](Format::Sqlx) | `<version>_<name>.up.sql`, `<version>_<name>.down.sql` |
/// | [`Refinery`](Format::Refinery) | `V<version>__<name>.sql` (`down` is discarded) |
/// | [`Flyway`](Format::Flyway) | `V<version>__<name>.sql`, `U<version>__<name>.sql` |
/// | [`Dbmate`](Format::Dbmate) | `<version>_<name>.sql` with `-- migrate:up` / `-- migrate:down` sections |
///
/// For dbmate, a [`NO_TRANSACTION`] up file gets `-- migrate:up transaction:false`.
///
/// # Errors
///
/// [`MigrateError::Invalid`] when a target file already exists (nothing is
/// overwritten), [`MigrateError::Io`] when writing fails.
///
/// # Examples
///
/// ```
/// use rooq::migrate::files::{self, Format};
///
/// let dir = std::env::temp_dir().join(format!("rooq_doc_write_format_{}", std::process::id()));
/// # let _ = std::fs::remove_dir_all(&dir);
/// let written = files::write_format(&dir, Format::Flyway, "20260101000000", "create_genres",
///     "CREATE TABLE genres (id bigint PRIMARY KEY);\n", "DROP TABLE genres;\n")?;
///
/// let names: Vec<_> = written.iter().map(|p| p.file_name().unwrap().to_owned()).collect();
/// assert_eq!(names, ["V20260101000000__create_genres.sql", "U20260101000000__create_genres.sql"]);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
pub fn write_format(
    dir: &Path,
    format: Format,
    version: &str,
    name: &str,
    up: &str,
    down: &str,
) -> Result<Vec<PathBuf>> {
    let new = |p: PathBuf| -> Result<PathBuf> {
        if p.exists() {
            return Err(MigrateError::Invalid(format!(
                "{} already exists",
                p.display()
            )));
        }
        Ok(p)
    };
    fs::create_dir_all(dir)?;
    match format {
        Format::Rooq | Format::Sqlx => {
            let (u, d) = write(dir, version, name, up, down)?;
            Ok(vec![u, d])
        }
        Format::Refinery => {
            let u = new(dir.join(format!("V{version}__{name}.sql")))?;
            fs::write(&u, up)?;
            Ok(vec![u])
        }
        Format::Flyway => {
            let u = new(dir.join(format!("V{version}__{name}.sql")))?;
            let d = new(dir.join(format!("U{version}__{name}.sql")))?;
            fs::write(&u, up)?;
            fs::write(&d, down)?;
            Ok(vec![u, d])
        }
        Format::Dbmate => {
            let f = new(dir.join(format!("{version}_{name}.sql")))?;
            let tx = if is_no_transaction(up) {
                " transaction:false"
            } else {
                ""
            };
            fs::write(
                &f,
                format!("-- migrate:up{tx}\n{up}\n-- migrate:down\n{down}"),
            )?;
            Ok(vec![f])
        }
    }
}

/// Writes `<version>_<name>.up.sql` and `.down.sql`; returns their paths.
///
/// The Rooq layout of [`write_format`]. `dir` is created if needed.
///
/// # Errors
///
/// [`MigrateError::Invalid`] when either file already exists,
/// [`MigrateError::Io`] when writing fails.
///
/// # Examples
///
/// ```
/// let dir = std::env::temp_dir().join(format!("rooq_doc_write_{}", std::process::id()));
/// # let _ = std::fs::remove_dir_all(&dir);
/// let (up, down) = rooq::migrate::files::write(&dir, "20260101000000", "create_genres",
///     "CREATE TABLE genres (id bigint PRIMARY KEY);\n", "DROP TABLE genres;\n")?;
/// assert!(up.ends_with("20260101000000_create_genres.up.sql"));
/// assert!(down.ends_with("20260101000000_create_genres.down.sql"));
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), rooq::migrate::MigrateError>(())
/// ```
pub fn write(
    dir: &Path,
    version: &str,
    name: &str,
    up: &str,
    down: &str,
) -> Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(dir)?;
    let up_path = dir.join(format!("{version}_{name}.up.sql"));
    let down_path = dir.join(format!("{version}_{name}.down.sql"));
    if up_path.exists() || down_path.exists() {
        return Err(MigrateError::Invalid(format!(
            "{} already exists",
            up_path.display()
        )));
    }
    fs::write(&up_path, up)?;
    fs::write(&down_path, down)?;
    Ok((up_path, down_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(
            parse_name("20261209120000_create_books.up.sql"),
            Some(("20261209120000".into(), "create_books".into(), true))
        );
        assert_eq!(parse_name("readme.md"), None);
        assert_eq!(sanitize_name("Add book price!"), "add_book_price");
    }

    #[test]
    fn other_formats_round_trip() {
        let dir = std::env::temp_dir().join(format!("rooq_formats_{}", std::process::id()));
        for (i, f) in [Format::Refinery, Format::Flyway, Format::Dbmate]
            .into_iter()
            .enumerate()
        {
            let d = dir.join(i.to_string());
            write_format(
                &d,
                f,
                "20260101000000",
                "init",
                "CREATE TABLE t (id int);\n",
                "DROP TABLE t;\n",
            )
            .unwrap();
            write_format(
                &d,
                f,
                "20260102000000",
                "more",
                "-- rooq:no-transaction\nCREATE INDEX CONCURRENTLY i ON t (id);\n",
                "DROP INDEX i;\n",
            )
            .unwrap();
            let m = load_dir(&d).unwrap();
            assert_eq!(m.len(), 2, "{f:?}");
            assert_eq!(m[0].name, "init");
            assert!(m[0].up_sql.contains("CREATE TABLE t"));
            assert!(m[1].no_transaction(), "{f:?}");
            match f {
                Format::Refinery => assert!(m[0].down_sql.is_none()),
                _ => assert!(
                    m[0].down_sql.as_deref().unwrap().contains("DROP TABLE t"),
                    "{f:?}"
                ),
            }
        }
        let small = dir.join("v");
        fs::create_dir_all(&small).unwrap();
        fs::write(small.join("V10__b.sql"), "SELECT 2;").unwrap();
        fs::write(small.join("V9__a.sql"), "SELECT 1;").unwrap();
        assert_eq!(
            load_dir(&small)
                .unwrap()
                .iter()
                .map(|m| m.version.as_str())
                .collect::<Vec<_>>(),
            ["9", "10"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checksums_ignore_line_endings() {
        assert_eq!(checksum("a;\r\nb;\r\n"), checksum("a;\nb;\n"));
    }
}
