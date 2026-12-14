//! Shadow databases: scratch databases where entity DDL and migration files
//! are executed, so PostgreSQL itself validates and normalizes both sides of a
//! diff.
//!
//! The server is either given ([`ShadowSource::Url`], the CLI's
//! `--shadow-database-url` / `ROOQ_SHADOW_DATABASE_URL`; Rooq creates and
//! drops uniquely named databases on it) or an ephemeral Docker container
//! running `postgres:<pg_version>` ([`ShadowSource::Docker`]). Never point a
//! shadow URL at a server whose databases matter: Rooq needs `CREATEDB` there.
//!
//! The module also holds the statement executors the runner uses:
//! [`execute_script`] and [`execute_migration`].
//!
//! # Examples
//!
//! ```no_run
//! # async fn example() -> rooq::migrate::Result<()> {
//! use rooq::migrate::{ShadowServer, ShadowSource};
//!
//! let server = ShadowServer::start(&ShadowSource::Url("postgres://postgres@localhost:55432/postgres".into())).await?;
//! let db = server.create_db().await?;
//! db.client.batch_execute("CREATE TABLE genres (id bigint PRIMARY KEY)").await?;
//! server.drop_db(db).await?;
//! server.shutdown();
//! # Ok(())
//! # }
//! ```

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tokio_postgres::{Client, Config, NoTls};

use crate::error::{MigrateError, Result, excerpt};
use crate::split::split_statements;

/// Where shadow databases come from.
///
/// # Examples
///
/// ```
/// use rooq::migrate::ShadowSource;
///
/// let source = match std::env::var("ROOQ_SHADOW_DATABASE_URL") {
///     Ok(url) => ShadowSource::Url(url),
///     Err(_) => ShadowSource::Docker { image: "postgres:18".into() },
/// };
/// # let _ = source;
/// ```
#[derive(Clone, Debug)]
pub enum ShadowSource {
    /// A server Rooq may create and drop databases on, as a connection string.
    Url(String),
    /// Start a container from this image (`postgres:18`).
    Docker {
        /// The Docker image, e.g. `postgres:18`.
        image: String,
    },
}

/// A server that hosts shadow databases.
///
/// Created with [`start`](Self::start). A container Rooq started is removed by
/// [`shutdown`](Self::shutdown), or when the value is dropped.
///
/// # Examples
///
/// ```no_run
/// # async fn example() -> rooq::migrate::Result<()> {
/// use rooq::migrate::{ShadowServer, ShadowSource};
///
/// let server = ShadowServer::start(&ShadowSource::Docker { image: "postgres:18".into() }).await?;
/// println!("shadow server runs PostgreSQL {}", server.version().await?);
/// server.shutdown();
/// # Ok(())
/// # }
/// ```
pub struct ShadowServer {
    admin: Config,
    container: Option<String>,
}

/// One scratch database; dropped by [`ShadowServer::drop_db`].
///
/// Dropping the value only closes the connection; the database stays until
/// [`ShadowServer::drop_db`] is called or the container is removed.
///
/// # Examples
///
/// ```no_run
/// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
/// let db = server.create_db().await?;
/// let model = rooq::schema::introspect(&db.client).await?;
/// println!("{}: {} tables", db.name, model.tables.len());
/// server.drop_db(db).await?;
/// # Ok(())
/// # }
/// ```
pub struct ShadowDb {
    /// The database name, `rooq_shadow_<pid>_<n>_<nanos>`.
    pub name: String,
    /// A connection to the database.
    pub client: Client,
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Connects without TLS and drives the connection on the Tokio runtime.
///
/// The connection task is spawned with `tokio::spawn`, so this must run inside
/// a Tokio runtime. The CLI uses it for the target database too.
///
/// # Errors
///
/// [`MigrateError::Db`] when the connection fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example() -> rooq::migrate::Result<()> {
/// let config: tokio_postgres::Config = "postgres://app@localhost/bookstore".parse()?;
/// let client = rooq::migrate::shadow::connect(&config).await?;
/// let applied = rooq::migrate::runner::applied(&client).await?;
/// # let _ = applied;
/// # Ok(())
/// # }
/// ```
pub async fn connect(config: &Config) -> Result<Client> {
    let (client, conn) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(client)
}

impl ShadowServer {
    /// Connects to the given server, or starts a container and waits until it accepts queries.
    ///
    /// For [`ShadowSource::Docker`], runs `docker run -d --rm` with the image,
    /// publishing PostgreSQL on a random local port, and waits up to 60
    /// seconds for it to accept queries.
    ///
    /// # Errors
    ///
    /// [`MigrateError::Shadow`] when the URL is invalid or the server can't be
    /// reached, when Docker isn't installed or `docker run` fails, or when the
    /// container doesn't become ready.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> rooq::migrate::Result<()> {
    /// use rooq::migrate::{ShadowServer, ShadowSource};
    ///
    /// let server = ShadowServer::start(&ShadowSource::Url("postgres://postgres@localhost:55432/postgres".into())).await?;
    /// # let _ = server;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn start(source: &ShadowSource) -> Result<Self> {
        match source {
            ShadowSource::Url(url) => {
                let admin: Config = url.parse().map_err(|e| {
                    MigrateError::Shadow(format!("invalid shadow database URL: {e}"))
                })?;
                // Fail early with a clear message when the server is unreachable.
                connect(&admin).await.map_err(|e| {
                    MigrateError::Shadow(format!("cannot connect to the shadow server: {e}"))
                })?;
                Ok(ShadowServer {
                    admin,
                    container: None,
                })
            }
            ShadowSource::Docker { image } => Self::start_container(image).await,
        }
    }

    async fn start_container(image: &str) -> Result<Self> {
        let output = Command::new("docker")
            .args([
                "run", "-d", "--rm",
                "-e", "POSTGRES_PASSWORD=rooq",
                "-e", "POSTGRES_HOST_AUTH_METHOD=trust",
                "-p", "127.0.0.1::5432",
                "--label", "rooq.shadow=1",
                image,
            ])
            .output()
            .map_err(|e| MigrateError::Shadow(format!(
                "cannot run docker ({e}); install Docker or set ROOQ_SHADOW_DATABASE_URL to a server Rooq may create databases on"
            )))?;
        if !output.status.success() {
            return Err(MigrateError::Shadow(format!(
                "docker run {image} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        // Created before anything else can fail, so Drop removes the container.
        let mut server = ShadowServer {
            admin: Config::new(),
            container: Some(id.clone()),
        };
        let port = Command::new("docker")
            .args(["port", &id, "5432/tcp"])
            .output()
            .map_err(|e| MigrateError::Shadow(format!("docker port: {e}")))?;
        let mapping = String::from_utf8_lossy(&port.stdout);
        let port: u16 = mapping
            .lines()
            .find_map(|l| l.rsplit(':').next().and_then(|p| p.trim().parse().ok()))
            .ok_or_else(|| {
                MigrateError::Shadow(format!("cannot read the container's port from `{mapping}`"))
            })?;
        let mut admin = Config::new();
        admin
            .host("127.0.0.1")
            .port(port)
            .user("postgres")
            .password("rooq")
            .dbname("postgres");
        server.admin = admin;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match connect(&server.admin).await {
                Ok(client) => {
                    // The entrypoint restarts the server after init; wait until queries work.
                    if client.simple_query("SELECT 1").await.is_ok() {
                        break;
                    }
                }
                Err(e) if Instant::now() > deadline => {
                    return Err(MigrateError::Shadow(format!(
                        "container {image} did not become ready: {e}"
                    )));
                }
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(server)
    }

    /// Creates a uniquely named empty database from `template0` and connects to it.
    ///
    /// # Errors
    ///
    /// [`MigrateError::Db`] when connecting or `CREATE DATABASE` fails (for
    /// example, the role lacks `CREATEDB`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
    /// let db = server.create_db().await?;
    /// db.client.batch_execute("CREATE TABLE genres (id bigint PRIMARY KEY)").await?;
    /// server.drop_db(db).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_db(&self) -> Result<ShadowDb> {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let name = format!("rooq_shadow_{}_{n}_{nanos:x}", std::process::id());
        let admin = connect(&self.admin).await?;
        admin
            .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
            .await?;
        let mut cfg = self.admin.clone();
        cfg.dbname(&name);
        let client = connect(&cfg).await?;
        Ok(ShadowDb { name, client })
    }

    /// Drops a shadow database, closing its connection first.
    ///
    /// Uses `DROP DATABASE … WITH (FORCE)`, so other sessions on it are ended.
    ///
    /// # Errors
    ///
    /// [`MigrateError::Db`] when connecting or the drop fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
    /// let db = server.create_db().await?;
    /// server.drop_db(db).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn drop_db(&self, db: ShadowDb) -> Result<()> {
        drop(db.client);
        let admin = connect(&self.admin).await?;
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", db.name))
            .await?;
        Ok(())
    }

    /// A connection string for database `name` on this server.
    ///
    /// The key/value form (`host='…' port=… user='…' password='…' dbname='…'`),
    /// password included, for handing a shadow database to other tools.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
    /// let db = server.create_db().await?;
    /// let url = server.database_url(&db.name);
    /// assert!(url.contains(&format!("dbname='{}'", db.name)));
    /// # Ok(())
    /// # }
    /// ```
    pub fn database_url(&self, name: &str) -> String {
        let q = |v: &str| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "\\'"));
        let mut parts = Vec::new();
        for h in self.admin.get_hosts() {
            #[allow(irrefutable_let_patterns)] // only `Tcp` exists on Windows
            if let tokio_postgres::config::Host::Tcp(h) = h {
                parts.push(format!("host={}", q(h)));
            }
        }
        if let Some(p) = self.admin.get_ports().first() {
            parts.push(format!("port={p}"));
        }
        if let Some(u) = self.admin.get_user() {
            parts.push(format!("user={}", q(u)));
        }
        if let Some(p) = self.admin.get_password() {
            parts.push(format!("password={}", q(&String::from_utf8_lossy(p))));
        }
        parts.push(format!("dbname={}", q(name)));
        parts.join(" ")
    }

    /// The server's PostgreSQL major version, e.g. `18`.
    ///
    /// # Errors
    ///
    /// [`MigrateError::Db`] when connecting or the query fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: &rooq::migrate::ShadowServer) -> rooq::migrate::Result<()> {
    /// assert!(server.version().await? >= 18);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn version(&self) -> Result<u32> {
        let admin = connect(&self.admin).await?;
        let v: i32 = admin
            .query_one("SELECT current_setting('server_version_num')::int", &[])
            .await?
            .get(0);
        Ok((v / 10000) as u32)
    }

    /// Stops and removes the container, if Rooq started one.
    ///
    /// Dropping the server does the same; calling this makes the point explicit.
    /// Databases created on a [`ShadowSource::Url`] server are not touched:
    /// drop them with [`drop_db`](Self::drop_db).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> rooq::migrate::Result<()> {
    /// use rooq::migrate::{ShadowServer, ShadowSource};
    ///
    /// let server = ShadowServer::start(&ShadowSource::Docker { image: "postgres:18".into() }).await?;
    /// server.shutdown();
    /// # Ok(())
    /// # }
    /// ```
    pub fn shutdown(mut self) {
        self.stop_container();
    }

    fn stop_container(&mut self) {
        if let Some(id) = self.container.take() {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
    }
}

impl Drop for ShadowServer {
    fn drop(&mut self) {
        self.stop_container();
    }
}

/// Executes a script statement by statement, so a failure names the statement.
///
/// No transaction is opened: wrap the call in `BEGIN` / `COMMIT` or use
/// [`execute_migration`] for that. `context` prefixes error messages.
///
/// # Errors
///
/// [`MigrateError::Statement`] with the context, the statement's line and an
/// excerpt of the statement.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let script = "CREATE TABLE genres (id bigint PRIMARY KEY);\nCREATE TABLE tags (id bigint PRIMARY KEY);";
/// rooq::migrate::shadow::execute_script(client, script, "seed").await?;
/// # Ok(())
/// # }
/// ```
pub async fn execute_script(client: &Client, script: &str, context: &str) -> Result<()> {
    for stmt in split_statements(script) {
        client
            .batch_execute(&stmt.sql)
            .await
            .map_err(|source| MigrateError::Statement {
                context: format!("{context} (line {})", stmt.line),
                statement: excerpt(&stmt.sql),
                source,
            })?;
    }
    Ok(())
}

/// Executes a migration file the way the runner does: in one transaction, or
/// statement by statement for `-- rooq:no-transaction` files.
///
/// A failure rolls the transaction back. Unlike the runner, no history row is
/// written.
///
/// # Errors
///
/// [`MigrateError::Statement`] naming the failing statement, or
/// [`MigrateError::Db`] when `BEGIN` / `COMMIT` fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// let files = rooq::migrate::load_dir(std::path::Path::new("migrations"))?;
/// for m in &files {
///     rooq::migrate::shadow::execute_migration(client, &m.up_sql, &m.label()).await?;
/// }
/// # Ok(())
/// # }
/// ```
pub async fn execute_migration(client: &Client, script: &str, context: &str) -> Result<()> {
    if crate::files::is_no_transaction(script) {
        execute_script(client, script, context).await
    } else {
        client.batch_execute("BEGIN").await?;
        match execute_script(client, script, context).await {
            Ok(()) => {
                client.batch_execute("COMMIT").await?;
                Ok(())
            }
            Err(e) => {
                let _ = client.batch_execute("ROLLBACK").await;
                Err(e)
            }
        }
    }
}
