//! The diff pipeline behind `migrate diff`: entities and migration files,
//! compared through shadow databases.
//!
//! Both sides are executed by PostgreSQL and introspected back, so defaults,
//! types and constraint definitions are compared in the form the server
//! stores them, not as written:
//!
//! ```text
//! entities          ─render DDL─▶ shadow A ─introspect─▶ desired
//! migrations/*.sql  ─apply all──▶ shadow B ─introspect─▶ current
//! renames (renamed_from) are executed in B, which is introspected again
//! diff(current, desired) ─▶ up plan
//! the up plan is applied to B and B is diffed again: anything left over is
//! reported (destructive steps that were commented out, or a recipe bug)
//! renames reversed in B, diff(B, current) ─▶ down plan (so the down file
//! undoes exactly what the up file does)
//! ```
//!
//! [`compute`] runs the pipeline and returns a [`DiffOutcome`]; [`layout`]
//! turns it into file contents, which [`files::write_format`] writes.
//!
//! [`files::write_format`]: crate::files::write_format
//!
//! # Examples
//!
//! ```no_run
//! # async fn example() -> rooq::migrate::Result<()> {
//! use rooq::prelude::*;
//! use rooq::migrate::{files, load_dir, pipeline, ShadowServer, ShadowSource};
//! use rooq_doc_schema::AppSchema;
//!
//! let dir = std::path::Path::new("migrations");
//! let migrations = load_dir(dir)?;
//! let server = ShadowServer::start(&ShadowSource::Docker { image: "postgres:18".into() }).await?;
//! let outcome = pipeline::compute(&server, &AppSchema::model(), &migrations, false).await;
//! server.shutdown();
//! let outcome = outcome?;
//! if !outcome.is_empty() {
//!     let version = files::next_version(&migrations, Utc::now());
//!     for (v, name, up, down) in pipeline::layout(&outcome, &version, "add_subtitle").files {
//!         files::write_format(dir, files::Format::Rooq, &v, &name, &up, &down)?;
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use rooq_schema::{
    DiffOptions, Plan, RenameHints, SchemaModel, Step, ddl, diff, introspect, rename_steps,
};
use tokio_postgres::Client;

use crate::error::{MigrateError, Result};
use crate::files::{Migration, NO_TRANSACTION};
use crate::shadow::{ShadowServer, execute_migration, execute_script};

/// Result of comparing the entities with the migrations.
///
/// Returned by [`compute`]; [`layout`] turns it into migration files.
///
/// # Examples
///
/// ```no_run
/// # fn example(outcome: rooq::migrate::DiffOutcome) {
/// for step in outcome.leftover.steps() {
///     eprintln!("still differs: {}", step.sql);
/// }
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct DiffOutcome {
    /// The steps from the migrations' schema to the entities' schema: explicit
    /// renames first, then the diff. Destructive steps are commented out
    /// (`live == false`) unless `allow_destructive` was set.
    pub up: Plan,
    /// The steps that undo `up`, computed from what `up` really leaves behind.
    pub down: Plan,
    /// What still differs after applying `up` in a shadow database: steps
    /// commented out for review, or a diff the generator couldn't express.
    pub leftover: Plan,
    /// Major version of the shadow server, e.g. `18`.
    pub shadow_version: u32,
}

impl DiffOutcome {
    /// Whether the migrations already match the entities (the up plan is empty).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::migrate::DiffOutcome;
    /// use rooq::schema::Plan;
    ///
    /// let outcome = DiffOutcome {
    ///     up: Plan::default(), down: Plan::default(), leftover: Plan::default(), shadow_version: 18,
    /// };
    /// assert!(outcome.is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.up.is_empty()
    }
}

fn mark_external(model: &mut SchemaModel, src: &SchemaModel) {
    for t in &mut model.tables {
        t.external = src.table(&t.schema, &t.name).is_some_and(|s| s.external);
    }
}

async fn read(client: &Client, src: &SchemaModel) -> Result<SchemaModel> {
    let mut m = introspect(client).await?;
    mark_external(&mut m, src);
    Ok(m)
}

/// Creates the tables declared `external`, which migrations never create but
/// may reference.
async fn create_external(client: &Client, src: &SchemaModel) -> Result<()> {
    for t in src.tables.iter().filter(|t| t.external) {
        let sql = ddl::create_table(t, false);
        execute_script(
            client,
            &sql,
            &format!("external table {}", t.qualified_name()),
        )
        .await?;
    }
    Ok(())
}

/// Executes the live steps of a plan the way the runner would.
///
/// The live `main` steps run as one transactional migration, then the live
/// `concurrent` steps run as a `-- rooq:no-transaction` file. Steps commented
/// out for review are skipped. `context` prefixes error messages.
///
/// # Errors
///
/// [`MigrateError::Statement`] naming the failing statement, or
/// [`MigrateError::Db`].
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// use rooq::schema::{Plan, Step};
///
/// let plan = Plan { main: vec![Step::live("ALTER TABLE books ADD COLUMN subtitle text;")], concurrent: vec![] };
/// rooq::migrate::pipeline::apply_plan(client, &plan, "add subtitle").await?;
/// # Ok(())
/// # }
/// ```
pub async fn apply_plan(client: &Client, plan: &Plan, context: &str) -> Result<()> {
    let main: String = plan
        .main
        .iter()
        .filter(|s| s.live)
        .map(|s| s.sql.clone())
        .collect::<Vec<_>>()
        .join("\n");
    if !main.trim().is_empty() {
        execute_migration(client, &main, context).await?;
    }
    let conc: String = plan
        .concurrent
        .iter()
        .filter(|s| s.live)
        .map(|s| s.sql.clone())
        .collect::<Vec<_>>()
        .join("\n");
    if !conc.trim().is_empty() {
        execute_migration(client, &format!("{NO_TRANSACTION}\n{conc}"), context).await?;
    }
    Ok(())
}

/// Runs the full pipeline against `server` and returns the next migration's plans.
///
/// Creates two shadow databases on `server` (and drops them afterwards): one
/// with the entities' DDL, one with every file of `migrations` applied in
/// order. Explicit renames (`renamed_from`) are executed first, then the two
/// introspected models are diffed. The up plan is applied to check that it
/// converges ([`DiffOutcome::leftover`]), and the down plan is diffed back from
/// the result. With `allow_destructive` false, drops are emitted commented out.
///
/// # Errors
///
/// - [`MigrateError::Shadow`] when the shadow server runs an older PostgreSQL
///   than `model.pg_version`.
/// - [`MigrateError::Statement`] when the entity DDL or a migration file fails
///   in the shadow database.
/// - [`MigrateError::Invalid`] when the generated migration itself fails there.
/// - [`MigrateError::Db`] for other database errors.
///
/// # Examples
///
/// ```no_run
/// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
/// use rooq::prelude::*;
/// use rooq_doc_schema::AppSchema;
///
/// let migrations = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// let outcome = rooq::migrate::compute(server, &AppSchema::model(), &migrations, false).await?;
/// if outcome.is_empty() {
///     println!("No changes: the migrations already match the entities.");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn compute(
    server: &ShadowServer,
    model: &SchemaModel,
    migrations: &[Migration],
    allow_destructive: bool,
) -> Result<DiffOutcome> {
    let shadow_version = server.version().await?;
    if shadow_version < model.pg_version {
        return Err(MigrateError::Shadow(format!(
            "the shadow server runs PostgreSQL {shadow_version}, but the schema targets pg_version = {}",
            model.pg_version
        )));
    }
    let opts = DiffOptions {
        pg_version: model.pg_version,
        allow_destructive,
    };

    // Desired: the entities, validated and normalised by PostgreSQL.
    let a = server.create_db().await?;
    let result = async {
        ensure_roles(&a.client, model).await?;
        ensure_servers(&a.client, model).await?;
        execute_script(&a.client, &ddl::render_schema(model, true), "entity DDL").await?;
        let desired = read(&a.client, model).await?;

        // Current: every migration file applied in order.
        let b = server.create_db().await?;
        let result = async {
            ensure_servers(&b.client, model).await?;
            create_external(&b.client, model).await?;
            for m in migrations {
                execute_migration(&b.client, &m.up_sql, &format!("migration {}", m.label()))
                    .await?;
            }
            let current0 = read(&b.client, model).await?;

            // Explicit renames first, executed in the shadow so catalog
            // definitions are rewritten by PostgreSQL itself.
            let hints = RenameHints::from_model(model);
            let renames = rename_steps(&current0, &hints);
            for s in &renames {
                execute_script(&b.client, &s.sql, "rename").await?;
            }
            let current = if renames.is_empty() {
                current0.clone()
            } else {
                read(&b.client, model).await?
            };
            let mut up = diff(&current, &desired, Some(model), &opts);

            // Convergence check: apply the up plan and diff again.
            apply_plan(&b.client, &up, "generated migration").await.map_err(|e| {
                MigrateError::Invalid(format!(
                    "the generated migration failed in the shadow database; please report this, \
                     or write the migration by hand:\n{e}"
                ))
            })?;
            let after = read(&b.client, model).await?;
            let leftover = diff(&after, &desired, Some(model), &opts);

            // Down: from what the up file really leaves behind (steps commented
            // out for review didn't run), undo the renames, then diff back.
            let down_renames = rename_steps(&after, &hints.reversed());
            for s in &down_renames {
                execute_script(&b.client, &s.sql, "rename (down)").await?;
            }
            let after_unrenamed = if down_renames.is_empty() {
                after
            } else {
                read(&b.client, model).await?
            };
            let down_opts = DiffOptions {
                allow_destructive: true,
                ..opts.clone()
            };
            let mut down = diff(&after_unrenamed, &current0, Some(&current0), &down_opts);
            down.prepend(down_renames);

            up.prepend(renames);
            Ok::<_, MigrateError>(DiffOutcome {
                up,
                down,
                leftover,
                shadow_version,
            })
        }
        .await;
        server.drop_db(b).await?;
        result
    }
    .await;
    server.drop_db(a).await?;
    result
}

/// Migration file contents for one `migrate diff`, produced by [`layout`].
///
/// # Examples
///
/// ```no_run
/// # fn example(outcome: &rooq::migrate::DiffOutcome) -> rooq::migrate::Result<()> {
/// use rooq::migrate::files::{self, Format};
///
/// let out = rooq::migrate::layout(outcome, "20260101000000", "add_subtitle");
/// for (version, name, up, down) in &out.files {
///     files::write_format("migrations".as_ref(), Format::Rooq, version, name, up, down)?;
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationFiles {
    /// `(version, name, up_sql, down_sql)` per migration. The second entry, if
    /// any, is the non-transactional companion (`CREATE INDEX CONCURRENTLY`).
    pub files: Vec<(String, String, String, String)>,
}

fn header(version: &str, name: &str, up: bool) -> String {
    let kind = if up { "up" } else { "down" };
    format!(
        "-- {version}_{name}.{kind}.sql — generated by rooq-migrate; review before committing\n"
    )
}

fn body(steps: &[Step]) -> String {
    if steps.is_empty() {
        "-- nothing to do\n".to_string()
    } else {
        format!("{}\n", Plan::render_steps(steps))
    }
}

fn mentions_name(sql: &str, name: &str) -> bool {
    sql.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '"'))
        .any(|tok| tok.trim_matches('"') == name)
}

/// Lays the outcome out as files: the main migration, plus a
/// `-- rooq:no-transaction` companion one second later when needed.
///
/// `CREATE INDEX CONCURRENTLY` can't run in a transaction, so concurrent steps
/// go to a second migration named `<name>_indexes` with version
/// `base_version + 1` (or, when there are no other steps, to the only
/// migration). Its down file drops those indexes `CONCURRENTLY`; the main
/// down file, which runs in a transaction, builds indexes without it. Every
/// file starts with a `-- <version>_<name>.up.sql — generated by rooq-migrate`
/// header.
///
/// # Examples
///
/// ```
/// use rooq::migrate::pipeline::{layout, DiffOutcome};
/// use rooq::schema::{Plan, Step};
///
/// let outcome = DiffOutcome {
///     up: Plan {
///         main: vec![Step::live("ALTER TABLE books ADD COLUMN subtitle text;")],
///         concurrent: vec![Step::live("CREATE INDEX CONCURRENTLY books_subtitle_idx ON books (subtitle);")],
///     },
///     down: Plan {
///         main: vec![
///             Step::live("DROP INDEX books_subtitle_idx;"),
///             Step::live("ALTER TABLE books DROP COLUMN subtitle;"),
///         ],
///         concurrent: vec![],
///     },
///     leftover: Plan::default(),
///     shadow_version: 18,
/// };
/// let files = layout(&outcome, "20260101000000", "add_subtitle").files;
/// assert_eq!(files.len(), 2);
/// let (version, name, up, down) = &files[1];
/// assert_eq!((version.as_str(), name.as_str()), ("20260101000001", "add_subtitle_indexes"));
/// assert!(up.contains("-- rooq:no-transaction"));
/// assert!(down.contains("DROP INDEX CONCURRENTLY books_subtitle_idx;"));
/// ```
pub fn layout(outcome: &DiffOutcome, base_version: &str, name: &str) -> MigrationFiles {
    let up = &outcome.up;
    let has_main = !up.main.is_empty();
    let has_conc = !up.concurrent.is_empty();

    // Objects the concurrent file creates; their drops belong to its down file.
    let created: Vec<String> = up
        .concurrent
        .iter()
        .filter_map(|s| {
            let sql = &s.sql;
            let after = sql.split_once(" CONCURRENTLY ").map(|x| x.1)?;
            let n = after.split_whitespace().next()?;
            Some(n.trim_matches('"').to_string())
        })
        .collect();
    let (down_conc, down_main): (Vec<Step>, Vec<Step>) =
        outcome.down.main.iter().cloned().partition(|s| {
            (s.sql.starts_with("DROP INDEX") || s.sql.contains(" DROP CONSTRAINT "))
                && created.iter().any(|n| mentions_name(&s.sql, n))
        });
    // The main down file runs in a transaction, so its index builds can't be concurrent.
    let mut down_main = down_main;
    down_main.extend(outcome.down.concurrent.iter().cloned().map(|mut s| {
        s.sql = s.sql.replacen(" INDEX CONCURRENTLY ", " INDEX ", 1);
        s
    }));

    let mut files = Vec::new();
    let next = |v: &str| (v.parse::<u64>().unwrap_or(0) + 1).to_string();
    if has_main || !has_conc {
        let up_sql = format!("{}{}", header(base_version, name, true), body(&up.main));
        let down_sql = format!("{}{}", header(base_version, name, false), body(&down_main));
        files.push((base_version.to_string(), name.to_string(), up_sql, down_sql));
    }
    if has_conc {
        let (version, cname) = if has_main {
            (next(base_version), format!("{name}_indexes"))
        } else {
            (base_version.to_string(), name.to_string())
        };
        let up_sql = format!(
            "{}{NO_TRANSACTION}\n{}",
            header(&version, &cname, true),
            body(&up.concurrent)
        );
        let mut down_steps = down_conc;
        if !has_main {
            down_steps.extend(down_main.iter().cloned());
        }
        let down_sql = format!(
            "{}{NO_TRANSACTION}\n{}",
            header(&version, &cname, false),
            body(&concurrently(&down_steps))
        );
        files.push((version, cname, up_sql, down_sql));
    }
    MigrationFiles { files }
}

/// `DROP INDEX` → `DROP INDEX CONCURRENTLY` for non-transactional down files.
fn concurrently(steps: &[Step]) -> Vec<Step> {
    steps
        .iter()
        .cloned()
        .map(|mut s| {
            if let Some(rest) = s.sql.strip_prefix("DROP INDEX ") {
                s.sql = format!("DROP INDEX CONCURRENTLY {rest}");
            }
            s
        })
        .collect()
}

/// Creates the `NOLOGIN` roles that grants and policies name; for shadow servers only.
///
/// The entities' DDL can't run when a `GRANT` or a policy names a role that
/// doesn't exist. Roles are cluster-wide, so Rooq creates them only on shadow
/// servers, never on a target database: there they must exist already.
///
/// # Errors
///
/// [`MigrateError::Db`] when creating a role fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(db: &rooq::migrate::shadow::ShadowDb) -> rooq::migrate::Result<()> {
/// use rooq::prelude::*;
/// use rooq_doc_schema::AppSchema;
///
/// rooq::migrate::pipeline::ensure_roles(&db.client, &AppSchema::model()).await?;
/// # Ok(())
/// # }
/// ```
pub async fn ensure_roles(client: &Client, model: &SchemaModel) -> Result<()> {
    for role in model.referenced_roles() {
        let lit = role.replace('\'', "''");
        let ident = format!("\"{}\"", role.replace('"', "\"\""));
        client
            .batch_execute(&format!(
                "DO $rooq$ BEGIN
                   IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{lit}') THEN CREATE ROLE {ident} NOLOGIN; END IF;
                 EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
                 END $rooq$"
            ))
            .await?;
    }
    Ok(())
}

/// Creates the foreign servers that foreign-table entities name; for shadow databases only.
///
/// The servers are placeholders on an option-less foreign data wrapper
/// (`rooq_placeholder`), enough for `CREATE FOREIGN TABLE` to run. Real
/// databases must have the servers already.
///
/// # Errors
///
/// [`MigrateError::Db`] when creating a wrapper or server fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(db: &rooq::migrate::shadow::ShadowDb) -> rooq::migrate::Result<()> {
/// use rooq::prelude::*;
/// use rooq_doc_schema::AppSchema;
///
/// rooq::migrate::pipeline::ensure_servers(&db.client, &AppSchema::model()).await?;
/// # Ok(())
/// # }
/// ```
pub async fn ensure_servers(client: &Client, model: &SchemaModel) -> Result<()> {
    for server in model.referenced_servers() {
        let lit = server.replace('\'', "''");
        let ident = format!("\"{}\"", server.replace('"', "\"\""));
        client
            .batch_execute(&format!(
                "DO $rooq$ BEGIN
                   IF NOT EXISTS (SELECT 1 FROM pg_foreign_server WHERE srvname = '{lit}') THEN
                     IF NOT EXISTS (SELECT 1 FROM pg_foreign_data_wrapper WHERE fdwname = 'rooq_placeholder') THEN
                       CREATE FOREIGN DATA WRAPPER rooq_placeholder;
                     END IF;
                     CREATE SERVER {ident} FOREIGN DATA WRAPPER rooq_placeholder;
                   END IF;
                 END $rooq$"
            ))
            .await?;
    }
    Ok(())
}

/// The entities' schema as PostgreSQL stores it.
///
/// The DDL is applied to a fresh shadow database on `server` and introspected
/// back: the "desired" side of every diff. The database is dropped afterwards.
///
/// # Errors
///
/// [`MigrateError::Statement`] when the entity DDL fails, [`MigrateError::Db`]
/// for other database errors.
///
/// # Examples
///
/// ```no_run
/// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
/// use rooq::prelude::*;
/// use rooq_doc_schema::AppSchema;
///
/// let desired = rooq::migrate::pipeline::desired_model(server, &AppSchema::model()).await?;
/// println!("{} tables", desired.tables.len());
/// # Ok(())
/// # }
/// ```
pub async fn desired_model(server: &ShadowServer, model: &SchemaModel) -> Result<SchemaModel> {
    let a = server.create_db().await?;
    let result = async {
        ensure_roles(&a.client, model).await?;
        ensure_servers(&a.client, model).await?;
        execute_script(&a.client, &ddl::render_schema(model, true), "entity DDL").await?;
        read(&a.client, model).await
    }
    .await;
    server.drop_db(a).await?;
    result
}

/// Whether every statement of a step only adds to the schema.
///
/// Additive statements are `CREATE` (but not `CREATE OR REPLACE`), added
/// columns, constraints, enum values and domain checks, constraint validation,
/// enabling row-level security, comments and grants. Steps commented out for
/// review are never additive. `sync_schema` with `SyncPolicy::AdditiveOnly`
/// applies only such steps.
///
/// # Examples
///
/// ```
/// use rooq::migrate::pipeline::is_additive;
/// use rooq::schema::Step;
///
/// assert!(is_additive(&Step::live("ALTER TABLE books ADD COLUMN subtitle text;")));
/// assert!(!is_additive(&Step::live("ALTER TABLE books DROP COLUMN subtitle;")));
/// ```
pub fn is_additive(step: &Step) -> bool {
    if !step.live {
        return false;
    }
    let sql: String = step
        .sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    sql.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .all(|stmt| {
            let up = stmt.to_ascii_uppercase();
            let words: Vec<&str> = up.split_whitespace().collect();
            match words.as_slice() {
                ["CREATE", "OR", ..] => false,
                ["CREATE", ..] | ["COMMENT", "ON", ..] | ["GRANT", ..] => true,
                ["ALTER", "TABLE", _, "ADD", ..]
                | ["ALTER", "TABLE", _, "VALIDATE", "CONSTRAINT", ..]
                | ["ALTER", "TABLE", _, "ENABLE", "ROW", ..]
                | ["ALTER", "TYPE", _, "ADD", ..]
                | ["ALTER", "DOMAIN", _, "ADD", ..]
                | ["ALTER", "DOMAIN", _, "VALIDATE", ..] => true,
                _ => false,
            }
        })
}
