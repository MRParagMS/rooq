//! Helpers for tests and local development: throwaway databases and schema sync.
//!
//! - [`fresh_db`] creates a new database holding the entities' schema, for
//!   integration tests. No migration files are involved.
//! - With the `dev-sync` feature, `SyncSchema::sync_schema` brings an existing
//!   development database up to date with the entities, applying additive
//!   changes only. Production databases are changed with migrations instead
//!   (see [`cli`](crate::cli)).
//!
//! # Examples
//!
//! ```no_run
//! use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//!
//! # async fn example() -> rooq::Result<()> {
//! let db = rooq::dev::fresh_db::<AppSchema>().await?;
//! let count: i64 = db.ctx.select(count()).from(BOOK).fetch_one().await?;
//! assert_eq!(count, 0);
//! db.drop().await?;
//! # Ok(())
//! # }
//! ```

use rooq_exec::{DslContext, Error, Result};
#[cfg(feature = "dev-sync")]
use rooq_migrate::pipeline;
use rooq_migrate::shadow::{ShadowDb, ShadowServer, ShadowSource, execute_script};
#[cfg(feature = "dev-sync")]
use rooq_schema::{DiffOptions, diff, introspect};
use rooq_schema::{SchemaDef, ddl};

fn migrate_err(e: rooq_migrate::MigrateError) -> Error {
    Error::Pool(e.to_string())
}

/// A throwaway database holding the entities' schema, returned by [`fresh_db`].
///
/// Call [`FreshDb::drop`] when done: it drops the database and stops the
/// container, if one was started. Dropping the value without calling it leaves
/// the database (and any container) behind.
pub struct FreshDb {
    /// A context connected to the new database.
    pub ctx: DslContext,
    /// The new database's connection string, including the password: don't log it.
    pub url: String,
    server: ShadowServer,
    db: ShadowDb,
}

impl FreshDb {
    /// Closes the context, drops the database and stops the container, if any.
    ///
    /// # Errors
    ///
    /// [`Error::Pool`] if the database can't be dropped (for example, because
    /// another connection to it is still open).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq_doc_schema::*;
    /// # async fn example() -> rooq::Result<()> {
    /// let db = rooq::dev::fresh_db::<AppSchema>().await?;
    /// // … run the test against db.ctx …
    /// db.drop().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn drop(self) -> Result<()> {
        drop(self.ctx);
        self.server.drop_db(self.db).await.map_err(migrate_err)?;
        self.server.shutdown();
        Ok(())
    }
}

/// Creates a new database holding the schema of `S`, for tests.
///
/// The database is created on the server named by `ROOQ_TEST_DATABASE_URL`,
/// else `ROOQ_SHADOW_DATABASE_URL` (a server where the connecting role may
/// create databases), else in an ephemeral `postgres:<pg_version>` Docker
/// container. The roles and foreign servers the schema needs are created, then
/// the entities' DDL is applied as [`schema print`](crate::cli) renders it. No
/// migration files are involved: to test the migrations themselves, apply them
/// with `migrate apply` instead.
///
/// # Errors
///
/// [`Error::Pool`] if no server is reachable (no URL set and Docker
/// unavailable), the database can't be created, or the DDL fails.
///
/// # Examples
///
/// ```no_run
/// use rooq::prelude::*;
/// # use rooq_doc_schema::*;
///
/// # async fn example() -> rooq::Result<()> {
/// let db = rooq::dev::fresh_db::<AppSchema>().await?;
/// let author = db.ctx.insert_new(NewAuthor { name: "Ursula K. Le Guin".into(), email: None }).await?;
/// assert_eq!(db.ctx.fetch_by_pk(AUTHOR, author.id).await?.name, "Ursula K. Le Guin");
/// db.drop().await?;
/// # Ok(())
/// # }
/// ```
pub async fn fresh_db<S: SchemaDef>() -> Result<FreshDb> {
    let model = S::model();
    let source = match std::env::var("ROOQ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("ROOQ_SHADOW_DATABASE_URL"))
    {
        Ok(url) => ShadowSource::Url(url),
        Err(_) => ShadowSource::Docker {
            image: format!("postgres:{}", model.pg_version),
        },
    };
    let server = ShadowServer::start(&source).await.map_err(migrate_err)?;
    let db = server.create_db().await.map_err(migrate_err)?;
    rooq_migrate::pipeline::ensure_roles(&db.client, &model)
        .await
        .map_err(migrate_err)?;
    rooq_migrate::pipeline::ensure_servers(&db.client, &model)
        .await
        .map_err(migrate_err)?;
    execute_script(&db.client, &ddl::render_schema(&model, false), "entity DDL")
        .await
        .map_err(migrate_err)?;
    let url = server.database_url(&db.name);
    let ctx = DslContext::connect(&url)?;
    Ok(FreshDb {
        ctx,
        url,
        server,
        db,
    })
}

/// What [`SyncSchema::sync_schema`] may change.
#[cfg(feature = "dev-sync")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPolicy {
    /// Creates and additions only; drops, renames and type changes are refused.
    AdditiveOnly,
}

/// The statements [`SyncSchema::sync_schema`] applied.
#[cfg(feature = "dev-sync")]
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    /// The SQL statements, in the order they ran; empty when the database was
    /// already up to date.
    pub applied: Vec<String>,
}

/// Brings a development database up to date with the entities, without migrations.
///
/// For local prototyping only (`dev-sync` feature): production databases are
/// changed with reviewed migrations. Implemented for [`DslContext`].
///
/// # Examples
///
/// ```no_run
/// use rooq::prelude::*;
/// use rooq::dev::{SyncPolicy, SyncSchema};
/// # use rooq_doc_schema::*;
///
/// # async fn example() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://postgres:secret@localhost/app_dev")?;
/// let report = ctx.sync_schema::<AppSchema>(SyncPolicy::AdditiveOnly).await?;
/// for sql in &report.applied {
///     println!("{sql}");
/// }
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "dev-sync")]
pub trait SyncSchema {
    /// Diffs the live database against the entities of `S` and applies the
    /// plan if every step is allowed by `policy`.
    ///
    /// With [`SyncPolicy::AdditiveOnly`], nothing is applied when any step would
    /// drop, rename or change the type of something. The context must come from
    /// [`DslContext::connect`], and its role must be allowed to create
    /// databases: the entities' schema is built in a temporary database on the
    /// same server to normalize it.
    ///
    /// # Errors
    ///
    /// [`Error::SchemaMismatch`] listing the refused statements;
    /// [`Error::Pool`] when the context has no URL or the temporary database
    /// can't be created; any database error from a statement.
    fn sync_schema<S: SchemaDef>(
        &self,
        policy: SyncPolicy,
    ) -> impl Future<Output = Result<SyncReport>> + Send;
}

#[cfg(feature = "dev-sync")]
impl SyncSchema for DslContext {
    /// Diffs the live database against the entities and applies the plan if every
    /// step is additive; otherwise applies nothing and lists the refused steps.
    /// Needs a context from [`DslContext::connect`] and the right to create
    /// databases (the entities are built in a shadow database on the same server).
    async fn sync_schema<S: SchemaDef>(&self, policy: SyncPolicy) -> Result<SyncReport> {
        let SyncPolicy::AdditiveOnly = policy;
        let url = self
            .database_url()
            .ok_or_else(|| {
                Error::Pool(
                    "sync_schema needs a DslContext created with DslContext::connect(url)".into(),
                )
            })?
            .to_string();
        let model = S::model();
        let server = ShadowServer::start(&ShadowSource::Url(url))
            .await
            .map_err(migrate_err)?;
        let desired = pipeline::desired_model(&server, &model)
            .await
            .map_err(migrate_err);
        server.shutdown();
        let desired = desired?;
        let current = self
            .with_connection(async |c| introspect(c).await)
            .await??;
        let plan = diff(
            &current,
            &desired,
            Some(&model),
            &DiffOptions {
                pg_version: model.pg_version,
                allow_destructive: false,
            },
        );
        let refused: Vec<&str> = plan
            .steps()
            .filter(|s| !pipeline::is_additive(s))
            .map(|s| s.sql.as_str())
            .collect();
        if !refused.is_empty() {
            return Err(Error::SchemaMismatch(format!(
                "sync_schema (AdditiveOnly) refuses these changes; write a migration instead (`migrate diff`):\n{}",
                refused.join("\n")
            )));
        }
        let mut report = SyncReport::default();
        for s in &plan.main {
            self.batch_execute(&s.sql).await?;
            report.applied.push(s.sql.clone());
        }
        for s in &plan.concurrent {
            self.batch_execute(&s.sql).await?;
            report.applied.push(s.sql.clone());
        }
        Ok(report)
    }
}
