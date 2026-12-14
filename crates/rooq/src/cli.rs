//! The migration and maintenance command line, run from a binary in your crate.
//!
//! The CLI is generic over your [`SchemaDef`]: it reads the entities from the
//! compiled schema, so there is nothing to keep in sync. Add a binary to your
//! crate:
//!
//! ```no_run
//! # mod my_app { pub use rooq_doc_schema::AppSchema; }
//! // src/bin/rooq.rs
//! fn main() {
//!     rooq::cli::run::<my_app::AppSchema>();
//! }
//! ```
//!
//! and run it with `cargo run --bin rooq -- <command>`:
//!
//! ```text
//! cargo run --bin rooq -- migrate diff --name add_books
//! cargo run --bin rooq -- migrate apply
//! ```
//!
//! # Commands
//!
//! | Command | Purpose |
//! |---|---|
//! | `schema print` | Print the full DDL for the entities. |
//! | `schema verify [--mode strict\|compatible\|off]` | Compare the entities with `DATABASE_URL`; exit 1 on drift. |
//! | `migrate diff --name <name> [--allow-destructive] [--format <f>]` | Write the next migration from the entities-vs-migrations diff. `--format`: `rooq` (default), `sqlx`, `refinery`, `flyway` or `dbmate`. Drops are commented out unless `--allow-destructive`. |
//! | `migrate diff --name <name> --baseline` | Write the first migration and record it as applied to `DATABASE_URL` without running it (adopting an existing database). |
//! | `migrate apply [--target <version>]` | Apply pending migrations to `DATABASE_URL`. `--all-tenants` also brings every `schema_per_tenant` schema up to date; `--tenant-database-url <url>` (repeatable) applies to more databases; `--parallel <n>` (default 4) bounds the concurrency. |
//! | `migrate revert [--steps <n>]` | Run the down files of the latest applied migrations (default 1). |
//! | `migrate status` | List applied, pending, modified and missing migrations; exit 1 if any applied file was edited or removed. |
//! | `migrate check` | CI gate: fail if the entities and the migrations disagree, or (with `DATABASE_URL`) an applied file was edited. |
//! | `migrate lint [--all]` | Safety lints on pending migrations (all files with `--all` or without `DATABASE_URL`). |
//! | `entities scaffold [--out <dir>] [--mode scaffold\|managed] …` | Generate entity sources from a database or migration files; see [`ScaffoldArgs`] and [`config`](crate::config). |
//! | `doctor` | Health report: sequences near their maximum, transaction ID wraparound, invalid and duplicate indexes, foreign keys without an index, long sessions, replication slots, drift and the runtime role's privileges. |
//! | `advise indexes` | Index suggestions from the catalog, written as entity attributes. |
//! | `advise queries [--top <n>] [--min-rows <n>]` | Index suggestions from the slowest statements in `pg_stat_statements`, checked with `hypopg` when installed. |
//! | `analyze layout` | Tables whose rows would shrink with a packed column order. |
//! | `locks [--name <key>]…` | Advisory locks held and awaited. |
//! | `tenants list` | The tenant schemas (`schema_per_tenant`). |
//! | `tenants provision <tenant>` | Create a tenant schema and apply every migration to it. |
//! | `relay [--once] [--batch <n>] [--exec <cmd>] [--slot <s> --publication <p>]` | Relay outbox messages (or logical-replication messages) as JSON lines to stdout, or to a command's stdin. |
//! | `partitions maintain` | Create future partitions and expire old ones for every managed-partition entity. |
//! | `retention run [--chunk <n>]` | Delete expired rows of every entity with a retention policy. |
//! | `rotate-keys --entity <E> --field <f>` | Re-encrypt an encrypted field with the current key. |
//!
//! # Global options
//!
//! | Option | Environment variable | Default |
//! |---|---|---|
//! | `--database-url` | `DATABASE_URL` | none; required by commands that touch the database |
//! | `--migrations-dir` | `ROOQ_MIGRATIONS_DIR` | `migrations` |
//! | `--shadow-database-url` | `ROOQ_SHADOW_DATABASE_URL` | none: an ephemeral Docker container is started |
//! | `--pg-image` | `ROOQ_PG_IMAGE` | `postgres:<pg_version>` |
//!
//! `migrate diff` and `migrate check` need a server for shadow databases: a
//! server where Rooq may create and drop databases (`--shadow-database-url`),
//! or Docker.
//!
//! # Exit codes
//!
//! 0 on success, 1 on failure or drift (a failed check, lint findings,
//! modified migrations), 2 on a usage error.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use rooq_migrate::files::{self, Migration};
use rooq_migrate::runner::{self, State};
use rooq_migrate::shadow::{self, ShadowServer, ShadowSource};
use rooq_migrate::{MigrateError, pipeline};
use rooq_schema::{SchemaDef, SchemaModel, VerifyMode, ddl, introspect, verify};

#[derive(Parser, Debug)]
#[command(name = "rooq", about = "Rooq entity-first schema and migration tool")]
struct Cli {
    /// Directory holding the migration files.
    #[arg(
        long,
        global = true,
        env = "ROOQ_MIGRATIONS_DIR",
        default_value = "migrations"
    )]
    migrations_dir: PathBuf,

    /// The database to migrate or verify.
    #[arg(long, global = true, env = "DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,

    /// A server where Rooq may create and drop shadow databases. Without it, an
    /// ephemeral `postgres:<pg_version>` Docker container is started.
    #[arg(
        long,
        global = true,
        env = "ROOQ_SHADOW_DATABASE_URL",
        hide_env_values = true
    )]
    shadow_database_url: Option<String>,

    /// Docker image for the shadow container (default `postgres:<pg_version>`).
    #[arg(long, global = true, env = "ROOQ_PG_IMAGE")]
    pg_image: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Schema commands.
    #[command(subcommand)]
    Schema(SchemaCmd),
    /// Migration commands.
    #[command(subcommand)]
    Migrate(MigrateCmd),
    /// Database-first generation.
    #[command(subcommand)]
    Entities(EntitiesCmd),
    /// Health report: sequences near their maximum, wraparound,
    /// invalid and duplicate indexes, FKs without an index, long sessions,
    /// replication slots, drift and the runtime role.
    Doctor,
    /// Index advice.
    #[command(subcommand)]
    Advise(AdviseCmd),
    /// Advisory locks held and awaited, named from `--name` keys.
    Locks {
        /// A lock key to recognise (an `AdvisoryLock`'s `lock_key()`); repeatable.
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// Tenant schemas (`schema_per_tenant`).
    #[command(subcommand)]
    Tenants(TenantsCmd),
    /// Analysis of the live database.
    #[command(subcommand)]
    Analyze(AnalyzeCmd),
    /// Relays `rooq_outbox` messages: claims them in order with
    /// per-key advisory locks, publishes each one, then deletes it. A message
    /// is published by writing it as one JSON line to stdout, or with
    /// `--exec`, by running the command with the JSON on stdin (exit 0 = published).
    Relay {
        /// Messages per batch (one transaction).
        #[arg(long, default_value_t = 100)]
        batch: i64,
        /// Seconds a failed message waits before the next attempt.
        #[arg(long, default_value_t = 30)]
        lease: u64,
        /// Relay what is there and exit, instead of polling.
        #[arg(long)]
        once: bool,
        /// Poll interval in milliseconds when the outbox is empty.
        #[arg(long, default_value_t = 500)]
        interval: u64,
        /// Shell command that publishes one message read from stdin.
        #[arg(long)]
        exec: Option<String>,
        /// Relay `emit_changes(via = "logical")` messages from this logical
        /// replication slot instead of the outbox table (created if missing;
        /// needs `wal_level = logical`).
        #[arg(long, requires = "publication")]
        slot: Option<String>,
        /// A publication for the slot's `pgoutput` decoding (with `--slot`).
        #[arg(long)]
        publication: Option<String>,
    },
    /// Managed partitions.
    #[command(subcommand)]
    Partitions(PartitionsCmd),
    /// Retention.
    #[command(subcommand)]
    Retention(RetentionCmd),
    /// Re-encrypts an `encrypted` field with the current key. Keys
    /// come from the installed `KeyProvider`, or from `ROOQ_KEY_<NAME>_<ID>`
    /// environment variables (`rooq::crypto::EnvKeys`).
    RotateKeys {
        /// The entity's Rust name, e.g. `User`.
        #[arg(long)]
        entity: String,
        /// The field (column) to re-encrypt.
        #[arg(long)]
        field: String,
        /// Rows per batch (one transaction each).
        #[arg(long, default_value_t = 500)]
        batch: i64,
    },
}

/// `rooq tenants …` (`schema_per_tenant`).
#[derive(Subcommand, Debug)]
enum TenantsCmd {
    /// The tenant schemas.
    List,
    /// Creates `<prefix><tenant>` and applies every migration to it.
    Provision { tenant: String },
}

/// A connection string without its password, for messages: the URL form
/// (`postgres://user:secret@host/db`, also with `@` or `:` inside the
/// password and `?password=…`) and the key/value form (`password=…`,
/// quoted or not).
fn redact_url(url: &str) -> String {
    let url = redact_password_params(url);
    let Some(s) = url.find("://") else {
        return url;
    };
    let rest = &url[s + 3..];
    // userinfo ends at the last `@` before the query: passwords may hold `@`.
    let main_end = rest.find('?').unwrap_or(rest.len());
    match rest[..main_end].rfind('@') {
        Some(at) => match rest[..at].split_once(':') {
            Some((user, _)) => format!("{}{user}:***{}", &url[..s + 3], &rest[at..]),
            None => url.clone(),
        },
        None => url.clone(),
    }
}

/// Replaces the value of every `password=` parameter (key/value strings and
/// URL query parameters) with `***`.
fn redact_password_params(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(off) = lower[i..].find("password") {
        let k = i + off;
        // A parameter name: preceded by a separator, followed by `=`.
        let starts = k == 0 || matches!(text.as_bytes()[k - 1], b' ' | b'\t' | b'?' | b'&');
        let mut v = k + "password".len();
        while text.as_bytes().get(v) == Some(&b' ') {
            v += 1;
        }
        if !starts || text.as_bytes().get(v) != Some(&b'=') {
            out.push_str(&text[i..k + "password".len()]);
            i = k + "password".len();
            continue;
        }
        v += 1;
        while text.as_bytes().get(v) == Some(&b' ') {
            v += 1;
        }
        out.push_str(&text[i..v]);
        out.push_str("***");
        // Skip the value: a quoted string with `\'` escapes, or up to a separator.
        let b = text.as_bytes();
        let mut e = v;
        if b.get(e) == Some(&b'\'') {
            e += 1;
            while e < b.len() && b[e] != b'\'' {
                e += if b[e] == b'\\' { 2 } else { 1 };
            }
            e = (e + 1).min(b.len());
        } else {
            while e < b.len() && !matches!(b[e], b' ' | b'\t' | b'&') {
                e += 1;
            }
        }
        i = e;
    }
    out.push_str(&text[i..]);
    out
}

#[derive(Subcommand, Debug)]
enum AdviseCmd {
    /// Index suggestions from the catalog, as entity attributes.
    Indexes,
    /// Index suggestions from the slowest statements in `pg_stat_statements`,
    /// checked with `hypopg` when it is installed.
    Queries {
        /// Statements to read, by total time.
        #[arg(long, default_value_t = 50)]
        top: i64,
        /// Only tables with at least this many rows (planner estimate).
        #[arg(long, default_value_t = 10_000)]
        min_rows: i64,
    },
}

#[derive(Subcommand, Debug)]
enum AnalyzeCmd {
    /// Tables whose rows would shrink with the packed column order.
    Layout,
}

#[derive(Subcommand, Debug)]
enum PartitionsCmd {
    /// Creates future partitions and expires old ones for every `partitions(interval = …)` entity.
    Maintain,
}

#[derive(Subcommand, Debug)]
enum RetentionCmd {
    /// Deletes expired rows of every `retention(…)` entity.
    Run {
        /// Rows per DELETE statement.
        #[arg(long, default_value_t = 5000)]
        chunk: i64,
    },
}

#[derive(Subcommand, Debug)]
enum EntitiesCmd {
    /// Generate `#[derive(Entity)]` sources from the database at DATABASE_URL.
    Scaffold(ScaffoldArgs),
}

/// The options of `rooq entities scaffold` and of the `rooq-codegen` binary.
///
/// | Flag | Default | Meaning |
/// |---|---|---|
/// | `--out <dir>` | `src/db` | Output directory, written as a Rust module (`mod.rs`, `schema.rs`, `types.rs`, `entities/`, `views/`). |
/// | `--mode <m>` | `scaffold` | `scaffold`: the code is yours from now on (refuses to overwrite it); `managed`: entities are `external` and regenerated on every run, stale `@generated` files are removed. |
/// | `--schema <s>` | all | Schemas to generate (repeatable). |
/// | `--exclude <t>` | none | Tables to skip, `table` or `schema.table` (repeatable). |
/// | `--relations <r>` | `auto` | Relationship inference: `auto`, `to_one_only` or `off`. |
/// | `--no-inverse-fields` | off | No `Rel` fields on the referenced side. |
/// | `--schema-struct <name>` | `AppSchema` | Name of the generated `schema!` struct. |
/// | `--config <file>` | `rooq.toml` | The [`rooq.toml`](crate::config) file, read when it exists. |
///
/// Flags given with a non-default value win over `rooq.toml`. The fields are
/// private: the type is public only so the standalone generator can embed it.
///
/// # Examples
///
/// ```text
/// cargo run --bin rooq -- entities scaffold --out src/db --mode managed --exclude audit_log
/// rooq-codegen --database-url postgres://localhost/app --schema sales --relations to_one_only
/// ```
#[derive(clap::Args, Debug, Clone)]
pub struct ScaffoldArgs {
    /// Output directory (a Rust module: `mod.rs`, `schema.rs`, `types.rs`, `entities/`, `views/`).
    #[arg(long, default_value = "src/db")]
    out: PathBuf,
    /// `scaffold`: the code is yours from now on; `managed`: entities are `external` and regenerated.
    #[arg(long, default_value = "scaffold")]
    mode: String,
    /// Schemas to generate (repeatable; default: all).
    #[arg(long = "schema")]
    schemas: Vec<String>,
    /// Tables to skip (`table` or `schema.table`; repeatable).
    #[arg(long)]
    exclude: Vec<String>,
    /// `auto`, `to_one_only` or `off`.
    #[arg(long, default_value = "auto")]
    relations: String,
    /// No `Rel` fields on the referenced side.
    #[arg(long)]
    no_inverse_fields: bool,
    /// Name of the generated `schema!` struct.
    #[arg(long, default_value = "AppSchema")]
    schema_struct: String,
    /// `rooq.toml`; read when it exists. Flags given with a
    /// non-default value win over the file.
    #[arg(long, default_value = "rooq.toml")]
    config: PathBuf,
}

#[derive(Subcommand, Debug)]
enum SchemaCmd {
    /// Print the full DDL for the entities.
    Print,
    /// Compare the entities with the live database (DATABASE_URL).
    Verify {
        #[arg(long, default_value = "compatible")]
        mode: VerifyMode,
    },
}

#[derive(Subcommand, Debug)]
enum MigrateCmd {
    /// Generate the next migration from the entities-vs-migrations diff.
    Diff {
        #[arg(long)]
        name: String,
        /// Emit drops live instead of commented out.
        #[arg(long)]
        allow_destructive: bool,
        /// File layout: rooq (default), sqlx, refinery, flyway or dbmate.
        #[arg(long, default_value = "rooq")]
        format: files::Format,
        /// Record the new migration as already applied to DATABASE_URL, whose schema
        /// already matches (adopting an existing database).
        #[arg(long)]
        baseline: bool,
    },
    /// Apply pending migrations to DATABASE_URL.
    Apply {
        #[arg(long)]
        target: Option<String>,
        /// Schema per tenant: afterwards bring every tenant schema
        /// (`<prefix>…`) up to date, each with its own history table.
        #[arg(long)]
        all_tenants: bool,
        /// Tenant schemas or databases migrated at once.
        #[arg(long, default_value_t = 4)]
        parallel: usize,
        /// Database per tenant: also apply to this database; repeatable.
        #[arg(long = "tenant-database-url")]
        tenant_database_urls: Vec<String>,
    },
    /// Revert the latest applied migrations with their down files.
    Revert {
        #[arg(long, default_value_t = 1)]
        steps: usize,
    },
    /// Show applied, pending and modified migrations.
    Status,
    /// CI gate: fail if entities and migrations disagree or an applied file was edited.
    Check,
    /// Safety lints on pending migrations (all files with --all or without DATABASE_URL).
    Lint {
        #[arg(long)]
        all: bool,
    },
}

/// Runs the CLI for schema `S` with the process arguments, then exits the process.
///
/// This is the whole body of a migration binary. The exit code is the one
/// [`run_with_args`] returns: 0 on success, 1 on failure or drift, 2 on a usage
/// error. Errors are printed to stderr; connection strings in messages have
/// their password redacted. See the [module docs](self) for the commands.
///
/// # Examples
///
/// ```no_run
/// # mod my_app { pub use rooq_doc_schema::AppSchema; }
/// // src/bin/rooq.rs
/// fn main() {
///     rooq::cli::run::<my_app::AppSchema>();
/// }
/// ```
pub fn run<S: SchemaDef>() -> ! {
    std::process::exit(run_with_args::<S, _, _>(std::env::args_os()))
}

/// Runs the CLI for schema `S` with explicit arguments and returns the exit code.
///
/// The first argument is the program name, as in [`std::env::args_os`]. The
/// exit code is 0 on success (and for `--help`), 1 on failure or drift, and 2
/// on a usage error. Use it to embed the CLI in a binary that does more, or to
/// drive it from tests. It starts its own multi-threaded Tokio runtime, so
/// don't call it from inside an async context.
///
/// # Examples
///
/// ```
/// # use rooq_doc_schema::AppSchema;
/// // Prints the DDL for the entities; needs no database.
/// let code = rooq::cli::run_with_args::<AppSchema, _, _>(["rooq", "schema", "print"]);
/// assert_eq!(code, 0);
///
/// let code = rooq::cli::run_with_args::<AppSchema, _, _>(["rooq", "no-such-command"]);
/// assert_eq!(code, 2);
/// ```
pub fn run_with_args<S, I, T>(args: I) -> i32
where
    S: SchemaDef,
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let _ = e.print();
            return code;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return 1;
        }
    };
    match runtime.block_on(execute::<S>(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

type CliResult = Result<i32, MigrateError>;

fn require_db(cli: &Cli) -> Result<String, MigrateError> {
    cli.database_url
        .clone()
        .ok_or_else(|| MigrateError::Invalid("set DATABASE_URL or pass --database-url".into()))
}

async fn connect(url: &str) -> Result<tokio_postgres::Client, MigrateError> {
    let config: tokio_postgres::Config = url
        .parse()
        .map_err(|e| MigrateError::Invalid(format!("invalid database URL: {e}")))?;
    shadow::connect(&config).await
}

fn shadow_source(cli: &Cli, model: &SchemaModel) -> ShadowSource {
    match &cli.shadow_database_url {
        Some(url) => ShadowSource::Url(url.clone()),
        None => ShadowSource::Docker {
            image: cli
                .pg_image
                .clone()
                .unwrap_or_else(|| format!("postgres:{}", model.pg_version)),
        },
    }
}

async fn execute<S: SchemaDef>(cli: Cli) -> CliResult {
    let model = S::model();
    match &cli.command {
        Command::Schema(SchemaCmd::Print) => {
            print!("{}", ddl::render_schema(&model, false));
            Ok(0)
        }
        Command::Schema(SchemaCmd::Verify { mode }) => {
            let client = connect(&require_db(&cli)?).await?;
            let live = introspect(&client).await?;
            let report = verify(&live, &model, *mode);
            print!("{report}");
            Ok(if report.is_ok() { 0 } else { 1 })
        }
        Command::Migrate(cmd) => migrate(&cli, cmd, &model, S::TENANT_SCHEMAS).await,
        Command::Tenants(cmd) => {
            let (template, prefix) = S::TENANT_SCHEMAS.ok_or_else(|| {
                MigrateError::Invalid("schema! declares no tenancy = schema_per_tenant(…)".into())
            })?;
            let client = connect(&require_db(&cli)?).await?;
            match cmd {
                TenantsCmd::List => {
                    for s in rooq_migrate::tenants::tenant_schemas(&client, template, prefix).await? {
                        println!("{s}");
                    }
                }
                TenantsCmd::Provision { tenant } => {
                    if format!("{prefix}{tenant}") == template {
                        return Err(MigrateError::Invalid(format!("tenant {tenant} would be the template schema")));
                    }
                    let migrations = rooq_migrate::load_dir(&cli.migrations_dir)?;
                    let schema = format!("{prefix}{tenant}");
                    let applied = rooq_migrate::tenants::apply_tenant(&client, &migrations, template, &schema).await?;
                    println!("{schema}: {} migration(s) applied", applied.len());
                }
            }
            Ok(0)
        }
        Command::Entities(EntitiesCmd::Scaffold(args)) => scaffold(cli.database_url.as_deref(), args).await,
        Command::Doctor => {
            let url = require_db(&cli)?;
            let ctx = runtime_ctx(&url)?;
            let mut findings = ctx.doctor().await.map_err(core_err)?;
            findings.extend(
                ctx.check_runtime_role()
                    .await
                    .map_err(core_err)?
                    .into_iter()
                    .map(|f| rooq_exec::Finding {
                        severity: rooq_exec::Severity::Info,
                        message: format!(
                            "{} (fine for an admin connection; the application's role must not)",
                            f.message
                        ),
                        ..f
                    }),
            );
            let client = connect(&url).await?;
            let live = introspect(&client).await?;
            let report = verify(&live, &model, rooq_schema::VerifyMode::Compatible);
            for e in &report.errors {
                findings.push(rooq_exec::Finding {
                    check: "drift",
                    severity: rooq_exec::Severity::Error,
                    message: e.clone(),
                });
            }
            for w in &report.warnings {
                findings.push(rooq_exec::Finding {
                    check: "drift",
                    severity: rooq_exec::Severity::Warning,
                    message: w.clone(),
                });
            }
            // The runtime role's privileges, exactly.
            if let Some(role) = S::RUNTIME_ROLE {
                findings.extend(
                    rooq_schema::check_role_privileges(&ctx, &model, role)
                        .await
                        .map_err(core_err)?,
                );
            }
            print!("{}", rooq_exec::ops::render_findings(&findings));
            Ok(
                if findings
                    .iter()
                    .any(|f| f.severity == rooq_exec::Severity::Error)
                {
                    1
                } else {
                    0
                },
            )
        }
        Command::Advise(AdviseCmd::Indexes) => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            print!(
                "{}",
                rooq_exec::ops::render_findings(&ctx.advise_indexes().await.map_err(core_err)?)
            );
            Ok(0)
        }
        Command::Advise(AdviseCmd::Queries { top, min_rows }) => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            let findings = ctx
                .advise_from_stat_statements(*top, *min_rows)
                .await
                .map_err(core_err)?;
            print!("{}", rooq_exec::ops::render_findings(&findings));
            Ok(0)
        }
        Command::Locks { names } => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            let locks = ctx.locks(names).await.map_err(core_err)?;
            if locks.is_empty() {
                println!("no advisory locks");
            }
            for l in locks {
                println!(
                    "{} {} pid {} ({}){}{}",
                    if l.granted { "held   " } else { "waiting" },
                    l.name.unwrap_or_else(|| format!("key {}", l.key)),
                    l.pid,
                    l.application_name,
                    l.waiting_secs.map(|s| format!(", waiting {s:.1}s")).unwrap_or_default(),
                    l.query.map(|q| format!("\n    {}", q.chars().take(120).collect::<String>())).unwrap_or_default(),
                );
            }
            Ok(0)
        }
        Command::Analyze(AnalyzeCmd::Layout) => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            let reports = ctx.analyze_layout().await.map_err(core_err)?;
            if reports.is_empty() {
                println!("no table would shrink with the packed layout");
            }
            for r in reports {
                println!(
                    "{}: {} padding bytes per row now, {} packed{}\n  packed order: {}",
                    r.table,
                    r.padding_now,
                    r.padding_packed,
                    if r.fixed_after_variable > 0 {
                        format!(
                            "; {} fixed-width column(s) after variable-length ones",
                            r.fixed_after_variable
                        )
                    } else {
                        String::new()
                    },
                    r.suggested.join(", ")
                );
            }
            Ok(0)
        }
        Command::Relay {
            batch,
            lease,
            once,
            interval,
            exec,
            slot,
            publication,
        } => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            let mut total = 0usize;
            if let (Some(slot), Some(publication)) = (slot, publication) {
                ctx.create_message_slot(slot).await.map_err(core_err)?;
                loop {
                    let report = ctx
                        .relay_logical_messages(slot, publication, *batch as i32, async |m| {
                            let line = serde_json::json!({
                                "lsn": m.lsn,
                                "topic": m.topic,
                                "key": m.key,
                                "payload": m.payload,
                            })
                            .to_string();
                            publish_line(exec.as_deref(), &line)
                                .map_err(|e| rooq_exec::Error::Unsupported(e.to_string()))
                        })
                        .await
                        .map_err(core_err)?;
                    total += report.published;
                    if report.failed {
                        eprintln!("relay: a message failed; its transaction is decoded again");
                    }
                    let idle = report.published == 0;
                    if *once && (idle || report.failed) {
                        break;
                    }
                    if idle || report.failed {
                        tokio::time::sleep(std::time::Duration::from_millis(*interval)).await;
                    }
                }
                eprintln!("relay: {total} message(s) published");
                return Ok(0);
            }
            loop {
                let report = ctx
                    .relay_outbox(*batch, std::time::Duration::from_secs(*lease), async |m| {
                        let line = serde_json::json!({
                            "id": m.id,
                            "topic": m.topic,
                            "key": m.key,
                            "payload": m.payload,
                            "headers": m.headers,
                            "created_at": m.created_at.to_rfc3339(),
                        })
                        .to_string();
                        publish_line(exec.as_deref(), &line)
                            .map_err(|e| rooq_exec::Error::Unsupported(e.to_string()))
                    })
                    .await
                    .map_err(core_err)?;
                total += report.published.len();
                if !report.failed.is_empty() {
                    eprintln!("relay: {} message(s) failed; retried after the lease", report.failed.len());
                }
                let idle = report.published.is_empty() && report.failed.is_empty();
                if *once && (idle || (report.published.len() as i64) < *batch) {
                    break;
                }
                if idle {
                    tokio::time::sleep(std::time::Duration::from_millis(*interval)).await;
                }
            }
            eprintln!("relay: {total} message(s) published");
            Ok(0)
        }
        Command::Partitions(PartitionsCmd::Maintain) => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            for meta in S::entities()
                .into_iter()
                .filter(|m| m.managed_partitions.is_some())
            {
                let r = ctx
                    .maintain_partitions_meta(meta, rooq_exec::ops::calendar::today())
                    .await
                    .map_err(core_err)?;
                println!(
                    "{}: created [{}], detached [{}], dropped [{}]",
                    meta.qualified_name(),
                    r.created.join(", "),
                    r.detached.join(", "),
                    r.dropped.join(", ")
                );
            }
            Ok(0)
        }
        Command::Retention(RetentionCmd::Run { chunk }) => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            for meta in S::entities().into_iter().filter(|m| m.retention.is_some()) {
                let n = ctx
                    .enforce_retention_meta(meta, *chunk)
                    .await
                    .map_err(core_err)?;
                println!("{}: {n} expired", meta.qualified_name());
            }
            Ok(0)
        }
        Command::RotateKeys { entity, field, batch } => {
            let ctx = runtime_ctx(&require_db(&cli)?)?;
            let meta = S::entities()
                .into_iter()
                .find(|m| m.rust_name == entity.as_str() || m.table == entity.as_str())
                .ok_or_else(|| MigrateError::Invalid(format!("no entity {entity} in the schema")))?;
            let column = meta
                .columns
                .iter()
                .find(|c| c.field == field.as_str() || c.name == field.as_str())
                .map(|c| c.name)
                .ok_or_else(|| MigrateError::Invalid(format!("{entity} has no field {field}")))?;
            if rooq_exec::crypto::key_provider().is_err() {
                rooq_exec::crypto::set_key_provider(rooq_exec::crypto::EnvKeys);
            }
            let n = ctx
                .rotate_keys_meta(meta, column, *batch)
                .await
                .map_err(core_err)?;
            println!("{}.{column}: {n} values re-encrypted", meta.qualified_name());
            Ok(0)
        }
    }
}

/// Publishes one relayed message: stdout, or `sh -c <exec>` / `cmd /C <exec>` with it on stdin.
fn publish_line(exec: Option<&str>, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let Some(cmd) = exec else {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")?;
        return out.flush();
    };
    let mut child = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", cmd]).stdin(std::process::Stdio::piped()).spawn()?
    } else {
        std::process::Command::new("sh").args(["-c", cmd]).stdin(std::process::Stdio::piped()).spawn()?
    };
    child.stdin.take().expect("piped stdin").write_all(line.as_bytes())?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("{cmd} exited with {status}")))
    }
}

fn runtime_ctx(url: &str) -> Result<rooq_exec::DslContext, MigrateError> {
    rooq_exec::DslContext::connect_with_size(url, 2).map_err(core_err)
}

fn core_err(e: rooq_exec::Error) -> MigrateError {
    MigrateError::Invalid(e.to_string())
}

/// `entities scaffold`: introspect, generate, write; stale `@generated` files are removed in managed mode.
async fn scaffold(url: Option<&str>, args: &ScaffoldArgs) -> CliResult {
    use rooq_schema::codegen::{self, CodegenMode, CodegenOptions, RelationInference};
    let mode = match args.mode.as_str() {
        "scaffold" => CodegenMode::Scaffold,
        "managed" => CodegenMode::Managed,
        m => {
            return Err(MigrateError::Invalid(format!(
                "unknown mode `{m}` (expected scaffold or managed)"
            )));
        }
    };
    let relations = match args.relations.as_str() {
        "auto" => RelationInference::Auto,
        "to_one_only" => RelationInference::ToOneOnly,
        "off" => RelationInference::Off,
        r => {
            return Err(MigrateError::Invalid(format!(
                "unknown relations `{r}` (expected auto, to_one_only or off)"
            )));
        }
    };
    let config = crate::config::RooqToml::load(&args.config).map_err(MigrateError::Invalid)?;
    let mut opts = CodegenOptions::default();
    let mut out_dir = args.out.clone();
    if let Some(cfg) = &config {
        cfg.apply(&mut opts).map_err(MigrateError::Invalid)?;
        if let (Some(d), true) = (&cfg.target.output_dir, args.out == std::path::Path::new("src/db")) {
            out_dir = PathBuf::from(d);
        }
    }
    // Flags with a non-default value win over rooq.toml.
    if args.mode != "scaffold" || config.as_ref().and_then(|c| c.target.mode.as_ref()).is_none() {
        opts.mode = mode;
    }
    if args.relations != "auto" || config.as_ref().and_then(|c| c.entities.relations.as_ref()).is_none() {
        opts.relations = relations;
    }
    if args.no_inverse_fields {
        opts.inverse_fields = false;
    }
    if args.schema_struct != "AppSchema" {
        opts.schema_struct = args.schema_struct.clone();
    }
    opts.schemas.extend(args.schemas.iter().cloned());
    opts.exclude.extend(args.exclude.iter().cloned());
    let mode = opts.mode;
    let args = &ScaffoldArgs {
        out: out_dir,
        ..args.clone()
    };
    let model = match config.as_ref().and_then(|c| c.source.migrations.as_ref().map(|m| (c, m))) {
        // `[source] migrations`: apply the files to a shadow database and introspect that.
        Some((cfg, m)) => {
            let base = args.config.parent().unwrap_or(std::path::Path::new(""));
            let dir = base.join(&m.path);
            let files = rooq_migrate::load_dir(&dir)?;
            if let Some(f) = &m.migrator {
                check_layout(f, &files)?;
            }
            let source = match cfg
                .source
                .shadow_database_url
                .clone()
                .or_else(|| std::env::var("ROOQ_SHADOW_DATABASE_URL").ok())
            {
                Some(u) => ShadowSource::Url(u),
                None => ShadowSource::Docker {
                    image: m.pg_image.clone().unwrap_or_else(|| "postgres:19".into()),
                },
            };
            let server = ShadowServer::start(&source).await?;
            let db = server.create_db().await?;
            let mut result = Ok(());
            for f in &files {
                result = shadow::execute_migration(&db.client, &f.up_sql, &f.label()).await;
                if result.is_err() {
                    break;
                }
            }
            let model = match result {
                Ok(()) => introspect(&db.client).await.map_err(MigrateError::from),
                Err(e) => Err(e),
            };
            server.drop_db(db).await?;
            server.shutdown();
            let model = model?;
            println!(
                "introspected a shadow database built from {} migration(s) in {}",
                files.len(),
                dir.display()
            );
            model
        }
        None => {
            let url = url
                .map(str::to_string)
                .or_else(|| config.as_ref().and_then(|c| c.source.database_url.clone()))
                .ok_or_else(|| {
                    MigrateError::Invalid(
                        "set DATABASE_URL, pass --database-url, or set [source] in rooq.toml".into(),
                    )
                })?;
            let client = connect(&url).await?;
            introspect(&client).await?
        }
    };
    let out = codegen::generate(&model, &opts);
    if mode == CodegenMode::Scaffold && args.out.join("mod.rs").exists() {
        let existing = std::fs::read_to_string(args.out.join("mod.rs")).unwrap_or_default();
        if existing.starts_with("// @generated") {
            // managed output may be replaced
        } else {
            return Err(MigrateError::Invalid(format!(
                "{} already holds scaffolded code; scaffolding again would overwrite your edits (remove it first)",
                args.out.display()
            )));
        }
    }
    if mode == CodegenMode::Managed && args.out.exists() {
        remove_stale_generated(&args.out, &out.files)?;
    }
    for (path, text) in &out.files {
        let p = args.out.join(path);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&p, text)?;
        println!("wrote {}", p.display());
    }
    for w in &out.warnings {
        eprintln!("warning: {w}");
    }
    Ok(0)
}

/// Deletes `.rs` files under `dir` that carry the `@generated` header and aren't in `keep`.
fn remove_stale_generated(
    dir: &std::path::Path,
    keep: &std::collections::BTreeMap<String, String>,
) -> Result<(), MigrateError> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        keep: &std::collections::BTreeMap<String, String>,
    ) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let p = e?.path();
            if p.is_dir() {
                walk(root, &p, keep)?;
            } else if p.extension().is_some_and(|x| x == "rs") {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if !keep.contains_key(&rel)
                    && std::fs::read_to_string(&p)?.starts_with("// @generated")
                {
                    std::fs::remove_file(&p)?;
                }
            }
        }
        Ok(())
    }
    walk(dir, dir, keep)?;
    Ok(())
}

/// `[source] migrations.migrator`: every file has that tool's layout.
fn check_layout(migrator: &str, files: &[Migration]) -> Result<(), MigrateError> {
    let format: files::Format = migrator
        .parse()
        .map_err(|e: String| MigrateError::Invalid(format!("rooq.toml: source.migrations.migrator: {e}")))?;
    for m in files {
        let name = m
            .up_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ok = match format {
            files::Format::Rooq | files::Format::Sqlx => name.ends_with(".up.sql"),
            files::Format::Refinery | files::Format::Flyway => name.starts_with('V'),
            files::Format::Dbmate => !name.ends_with(".up.sql") && !name.starts_with('V'),
        };
        if !ok {
            return Err(MigrateError::Invalid(format!(
                "{name}: not a {migrator} migration file (rooq.toml source.migrations.migrator)"
            )));
        }
    }
    Ok(())
}

/// Runs the standalone database-first generator with explicit arguments and returns the exit code.
///
/// This is the `rooq-codegen` binary: `entities scaffold` without a compiled
/// schema, for crates whose entities don't exist yet. It takes
/// `--database-url` (or `DATABASE_URL`; optional when `rooq.toml` has a
/// `[source]`) plus every [`ScaffoldArgs`] flag. The first argument is the
/// program name. The exit code is 0 on success (and for `--help`), 1 on
/// failure and 2 on a usage error. It starts its own Tokio runtime.
///
/// # Examples
///
/// ```no_run
/// // A binary equivalent to `rooq-codegen`:
/// fn main() {
///     std::process::exit(rooq::cli::run_codegen(std::env::args_os()));
/// }
/// ```
///
/// ```
/// let code = rooq::cli::run_codegen(["rooq-codegen", "--mode"]);
/// assert_eq!(code, 2); // `--mode` needs a value
/// ```
pub fn run_codegen<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    #[derive(Parser, Debug)]
    #[command(
        name = "rooq-codegen",
        about = "Generate Rooq entities from a PostgreSQL database"
    )]
    struct Codegen {
        /// The database to read; optional when rooq.toml has a `[source]`.
        #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
        database_url: Option<String>,
        #[command(flatten)]
        args: ScaffoldArgs,
    }
    let cli = match Codegen::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let _ = e.print();
            return code;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            return 1;
        }
    };
    match runtime.block_on(scaffold(cli.database_url.as_deref(), &cli.args)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn print_leftover(outcome: &pipeline::DiffOutcome) {
    if !outcome.leftover.is_empty() {
        let live = outcome.leftover.steps().filter(|s| s.live).count();
        eprintln!("note: after this migration the schema still differs from the entities:");
        for s in outcome.leftover.steps() {
            let first = s.sql.lines().next().unwrap_or("");
            eprintln!("  {}{first}", if s.live { "" } else { "(commented) " });
        }
        if live == 0 {
            eprintln!(
                "  (only steps that are commented out for review; re-run with --allow-destructive to emit them)"
            );
        }
    }
}

async fn migrate(
    cli: &Cli,
    cmd: &MigrateCmd,
    model: &SchemaModel,
    tenant_schemas: Option<(&'static str, &'static str)>,
) -> CliResult {
    let migrations: Vec<Migration> = files::load_dir(&cli.migrations_dir)?;
    match cmd {
        MigrateCmd::Diff {
            name,
            allow_destructive,
            baseline,
            format,
        } => {
            if *baseline && !migrations.is_empty() {
                return Err(MigrateError::Invalid(
                    "--baseline writes the first migration; the migrations directory isn't empty"
                        .into(),
                ));
            }
            let baseline_db = if *baseline {
                Some(require_db(cli)?)
            } else {
                None
            };
            let server = ShadowServer::start(&shadow_source(cli, model)).await?;
            let outcome = pipeline::compute(&server, model, &migrations, *allow_destructive).await;
            server.shutdown();
            let outcome = outcome?;
            if outcome.is_empty() {
                println!("No changes: the migrations already match the entities.");
                return Ok(0);
            }
            let version = files::next_version(&migrations, chrono::Utc::now());
            let name = files::sanitize_name(name);
            let layout = pipeline::layout(&outcome, &version, &name);
            for (v, n, up, down) in &layout.files {
                for p in files::write_format(&cli.migrations_dir, *format, v, n, up, down)? {
                    println!("wrote {}", p.display());
                }
            }
            if let Some(url) = baseline_db {
                let written = files::load_dir(&cli.migrations_dir)?;
                let client = connect(&url).await?;
                for m in runner::mark_applied(&client, &written).await? {
                    println!("baseline: recorded {m} as applied (not executed)");
                }
            }
            for lint in outcome.up.lints() {
                println!("  lint {}: {}", lint.id, lint.message);
            }
            print_leftover(&outcome);
            Ok(0)
        }
        MigrateCmd::Apply {
            target,
            all_tenants,
            parallel,
            tenant_database_urls,
        } => {
            let client = connect(&require_db(cli)?).await?;
            let applied = runner::apply(&client, &migrations, target.as_deref()).await?;
            if applied.is_empty() {
                println!("Nothing to apply.");
            }
            for m in applied {
                println!("applied {m}");
            }
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new((*parallel).max(1)));
            let mut failed = 0usize;
            // Database per tenant: the same files, database by database.
            let mut jobs = tokio::task::JoinSet::new();
            for url in tenant_database_urls.clone() {
                let (sem, files, target) = (sem.clone(), migrations.clone(), target.clone());
                jobs.spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let r = async {
                        let c = connect(&url).await?;
                        runner::apply(&c, &files, target.as_deref()).await
                    }
                    .await;
                    (redact_url(&url), r)
                });
            }
            while let Some(j) = jobs.join_next().await {
                match j {
                    Ok((who, Ok(done))) => println!("{who}: {} migration(s) applied", done.len()),
                    Ok((who, Err(e))) => {
                        failed += 1;
                        eprintln!("{who}: {e}");
                    }
                    Err(e) => {
                        failed += 1;
                        eprintln!("tenant database task: {e}");
                    }
                }
            }
            if *all_tenants {
                let (template, prefix) = tenant_schemas.ok_or_else(|| {
                    MigrateError::Invalid(
                        "--all-tenants needs tenancy = schema_per_tenant(…) in schema!".into(),
                    )
                })?;
                let url = require_db(cli)?;
                let mut jobs = tokio::task::JoinSet::new();
                for schema in rooq_migrate::tenants::tenant_schemas(&client, template, prefix).await? {
                    let (sem, files, url) = (sem.clone(), migrations.clone(), url.clone());
                    jobs.spawn(async move {
                        let _permit = sem.acquire_owned().await;
                        let r = async {
                            let c = connect(&url).await?;
                            rooq_migrate::tenants::apply_tenant(&c, &files, template, &schema).await
                        }
                        .await;
                        (schema, r)
                    });
                }
                while let Some(j) = jobs.join_next().await {
                    match j {
                        Ok((schema, Ok(done))) => println!("{schema}: {} migration(s) applied", done.len()),
                        Ok((schema, Err(e))) => {
                            failed += 1;
                            eprintln!("{schema}: {e}");
                        }
                        Err(e) => {
                            failed += 1;
                            eprintln!("tenant schema task: {e}");
                        }
                    }
                }
            }
            Ok(if failed > 0 { 1 } else { 0 })
        }
        MigrateCmd::Revert { steps } => {
            let client = connect(&require_db(cli)?).await?;
            let reverted = runner::revert(&client, &migrations, *steps).await?;
            if reverted.is_empty() {
                println!("Nothing to revert.");
            }
            for m in reverted {
                println!("reverted {m}");
            }
            Ok(0)
        }
        MigrateCmd::Status => {
            let client = connect(&require_db(cli)?).await?;
            let applied = runner::applied(&client).await?;
            let rows = runner::status(&applied, &migrations);
            if rows.is_empty() {
                println!("No migrations in {}.", cli.migrations_dir.display());
            }
            for r in &rows {
                let at = r
                    .applied_at
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_default();
                println!(
                    "{:<14}  {:<12}  {:<19}  {}",
                    r.version,
                    r.state.to_string(),
                    at,
                    r.name
                );
            }
            let bad = rows
                .iter()
                .any(|r| matches!(r.state, State::Modified | State::Missing));
            Ok(if bad { 1 } else { 0 })
        }
        MigrateCmd::Check => {
            let mut failed = false;
            if let Some(url) = &cli.database_url {
                let client = connect(url).await?;
                let applied = runner::applied(&client).await?;
                for r in runner::status(&applied, &migrations) {
                    if matches!(r.state, State::Modified | State::Missing) {
                        eprintln!("migration {}_{}: {}", r.version, r.name, r.state);
                        failed = true;
                    }
                }
            }
            let server = ShadowServer::start(&shadow_source(cli, model)).await?;
            let outcome = pipeline::compute(&server, model, &migrations, false).await;
            server.shutdown();
            let outcome = outcome?;
            if !outcome.is_empty() {
                eprintln!(
                    "The entities differ from the migrations. Run `migrate diff --name <name>`; it would generate:\n"
                );
                eprintln!("{}", rooq_schema::Plan::render_steps(&outcome.up.main));
                if !outcome.up.concurrent.is_empty() {
                    eprintln!(
                        "{}",
                        rooq_schema::Plan::render_steps(&outcome.up.concurrent)
                    );
                }
                failed = true;
            }
            if failed {
                Ok(1)
            } else {
                println!("OK: {} migration(s) match the entities.", migrations.len());
                Ok(0)
            }
        }
        MigrateCmd::Lint { all } => {
            let pending: Vec<&Migration> = match (&cli.database_url, all) {
                (Some(url), false) => {
                    let client = connect(url).await?;
                    let applied = runner::applied(&client).await?;
                    migrations
                        .iter()
                        .filter(|m| !applied.iter().any(|a| a.version == m.version))
                        .collect()
                }
                _ => migrations.iter().collect(),
            };
            let mut count = 0;
            for m in pending {
                for f in rooq_migrate::lint::lint_sql_with_model(&m.up_sql, model) {
                    count += 1;
                    println!(
                        "{}:{}: {} — {}",
                        m.up_path.display(),
                        f.line,
                        f.lint,
                        f.message
                    );
                }
            }
            if count == 0 {
                println!("No lint findings.");
                Ok(0)
            } else {
                println!(
                    "{count} finding(s). Silence one with `-- rooq:allow(<lint>) reason: …` in the file."
                );
                Ok(1)
            }
        }
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact_url;

    #[test]
    fn passwords_never_survive() {
        let cases = [
            ("postgres://app:s3cret@db/x", "postgres://app:***@db/x"),
            ("postgres://app:p@ss:w@rd@db:5432/x", "postgres://app:***@db:5432/x"),
            ("postgres://app@db/x", "postgres://app@db/x"),
            ("postgres://db/x?user=app&password=s3cret&sslmode=require", "postgres://db/x?user=app&password=***&sslmode=require"),
            ("host=db user=app password=s3cret dbname=x", "host=db user=app password=*** dbname=x"),
            ("host=db password = 'a b\\' c' dbname=x", "host=db password = *** dbname=x"),
            ("host=db PASSWORD=s3cret", "host=db PASSWORD=***"),
        ];
        for (input, want) in cases {
            let got = redact_url(input);
            assert_eq!(got, want, "{input}");
            assert!(!got.contains("s3cret") && !got.contains("ss:w") && !got.contains("a b"), "{got}");
        }
    }
}
