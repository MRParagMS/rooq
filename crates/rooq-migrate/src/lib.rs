//! Rooq migrations: SQL migration files, the shadow-database diff pipeline,
//! safety lints and the runner.
//!
//! Most applications never call this crate directly. They add a small binary
//! that runs `rooq::cli::run::<AppSchema>()` and use its `migrate diff`,
//! `migrate apply`, `migrate revert`, `migrate status`, `migrate check` and
//! `migrate lint` commands. With the `cli` feature (on by default) the crate is
//! re-exported as `rooq::migrate`, for tools that need the pieces themselves.
//!
//! # How the pieces fit together
//!
//! - [`files`]: migrations on disk, `migrations/<version>_<name>.up.sql` and
//!   `.down.sql`, plain SQL. The layouts of sqlx, refinery, Flyway and dbmate
//!   are read and written too ([`files::Format`]). A file containing the line
//!   `-- rooq:no-transaction` runs outside a transaction.
//! - [`shadow`]: scratch databases, on a server you name or in an ephemeral
//!   `postgres:<pg_version>` Docker container, where PostgreSQL itself
//!   validates and normalizes both sides of a diff.
//! - [`pipeline`]: renders the entities' DDL in one shadow database, applies
//!   every migration file in another, introspects both and diffs them into the
//!   up and down files of the next migration.
//! - [`lint`]: safety lints for generated and hand-written files alike (table
//!   rewrites, long locks, missing `CONCURRENTLY`, destructive statements).
//! - [`runner`]: applies and reverts files on a database, with the history in
//!   `public.rooq_schema_migrations`, an advisory lock, one transaction per
//!   file and `lock_timeout` retries.
//! - [`tenants`]: applies the same files to every tenant schema of a
//!   `tenancy = schema_per_tenant(…)` schema.
//! - [`split`]: the SQL statement splitter the other modules share.
//!
//! # Examples
//!
//! Writing a migration and loading the directory back:
//!
//! ```
//! use rooq::migrate::files::{self, Format};
//!
//! let dir = std::env::temp_dir().join(format!("rooq_doc_lib_{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&dir);
//! files::write_format(&dir, Format::Rooq, "20260101000000", "create_genres",
//!     "CREATE TABLE genres (id bigint PRIMARY KEY, name text NOT NULL);\n",
//!     "DROP TABLE genres;\n")?;
//!
//! let migrations = rooq::migrate::load_dir(&dir)?;
//! assert_eq!(migrations[0].label(), "20260101000000_create_genres");
//! # std::fs::remove_dir_all(&dir)?;
//! # Ok::<(), rooq::migrate::MigrateError>(())
//! ```
//!
//! Applying the pending migrations from code, as `migrate apply` does:
//!
//! ```no_run
//! # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
//! let migrations = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
//! for applied in rooq::migrate::runner::apply(client, &migrations, None).await? {
//!     println!("applied {applied}");
//! }
//! # Ok(())
//! # }
//! ```

pub mod error;
pub mod files;
pub mod lint;
pub mod pipeline;
pub mod runner;
pub mod shadow;
pub mod split;
pub mod tenants;

pub use error::{MigrateError, Result};
pub use files::{Migration, load_dir};
pub use pipeline::{DiffOutcome, MigrationFiles, compute, layout};
pub use shadow::{ShadowServer, ShadowSource};
