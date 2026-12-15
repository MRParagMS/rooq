// Rust guideline compliant 2026-11-30
//! Connection pool settings: [`ConnectOptions`] and
//! [`DslContext::connect_with`].

use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

use crate::error::{Error, Result};
use crate::exec::DslContext;

/// The default pool size of [`DslContext::connect`].
const MAX_SIZE: usize = 16;

/// How long a checkout waits for a free connection by default. Long enough to
/// ride out a burst; short enough that a request fails with
/// [`Error::Pool`] (retryable) instead of hanging while the pool is exhausted
/// or the database is down. Before 0.0.1-dev.5 checkouts waited forever.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long opening a new connection may take by default: TCP connect,
/// TLS and authentication. A healthy server answers in milliseconds.
const CREATE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long recycling a returned connection may take by default. With
/// [`RecyclingMethod::Fast`] recycling only checks the connection is open.
const RECYCLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The default number of prepared statements each connection keeps.
///
/// An application has a few hundred statement shapes at most; more mean SQL
/// built from data (labels, schema-per-tenant schemas, `IN` lists), which
/// would otherwise grow the cache, and the server process behind each
/// connection, without bound.
pub(crate) const STATEMENT_CACHE: usize = 1024;

/// Connection pool settings for [`DslContext::connect_with`].
///
/// The defaults: 16 connections; checkouts wait at most 30 s for a free
/// connection, opening one takes at most 10 s and recycling at most 5 s; each
/// connection keeps up to 1024 prepared statements.
///
/// # Examples
///
/// ```
/// use rooq::ConnectOptions;
/// use std::time::Duration;
///
/// let options = ConnectOptions::new()
///     .max_size(32)
///     .wait_timeout(Some(Duration::from_secs(5)));
/// assert_eq!(options.pool_size(), 32);
/// assert_eq!(options.checkout_timeout(), Some(Duration::from_secs(5)));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    max_size: usize,
    wait_timeout: Option<Duration>,
    create_timeout: Option<Duration>,
    recycle_timeout: Option<Duration>,
    statement_cache: usize,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        ConnectOptions {
            max_size: MAX_SIZE,
            wait_timeout: Some(WAIT_TIMEOUT),
            create_timeout: Some(CREATE_TIMEOUT),
            recycle_timeout: Some(RECYCLE_TIMEOUT),
            statement_cache: STATEMENT_CACHE,
        }
    }
}

impl ConnectOptions {
    /// The defaults (see [`ConnectOptions`]).
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ConnectOptions::new(), rooq::ConnectOptions::default());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// The most connections the pool opens.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ConnectOptions::new().max_size(8).pool_size(), 8);
    /// ```
    pub fn max_size(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }

    /// How long a checkout waits for a free connection before failing with
    /// [`Error::Pool`]; `None` waits forever.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let options = rooq::ConnectOptions::new().wait_timeout(Some(Duration::from_millis(500)));
    /// assert_eq!(options.checkout_timeout(), Some(Duration::from_millis(500)));
    /// ```
    pub fn wait_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.wait_timeout = timeout;
        self
    }

    /// How long opening a new connection may take; `None` waits forever.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// let options = rooq::ConnectOptions::new().create_timeout(Some(Duration::from_secs(3)));
    /// # let _ = options;
    /// ```
    pub fn create_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.create_timeout = timeout;
        self
    }

    /// How long recycling a returned connection may take; `None` waits
    /// forever.
    ///
    /// # Examples
    ///
    /// ```
    /// let options = rooq::ConnectOptions::new().recycle_timeout(None);
    /// # let _ = options;
    /// ```
    pub fn recycle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.recycle_timeout = timeout;
        self
    }

    /// The most prepared statements each connection keeps. Past it, the
    /// connection's cache is cleared and refills with the statements in use.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ConnectOptions::new().statement_cache(256).statement_cache_size(), 256);
    /// ```
    pub fn statement_cache(mut self, statements: usize) -> Self {
        self.statement_cache = statements;
        self
    }

    /// The pool size.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ConnectOptions::new().pool_size(), 16);
    /// ```
    pub fn pool_size(&self) -> usize {
        self.max_size
    }

    /// The checkout timeout.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    ///
    /// assert_eq!(rooq::ConnectOptions::new().checkout_timeout(), Some(Duration::from_secs(30)));
    /// ```
    pub fn checkout_timeout(&self) -> Option<Duration> {
        self.wait_timeout
    }

    /// The per-connection statement cache size.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(rooq::ConnectOptions::new().statement_cache_size(), 1024);
    /// ```
    pub fn statement_cache_size(&self) -> usize {
        self.statement_cache
    }
}

/// The hook that prepares warm-up statements on each new connection.
pub(crate) type PostCreate = deadpool_postgres::Hook;

/// Builds the pool for `url` with `options`, and `post_create` if given.
pub(crate) fn build_pool(url: &str, options: &ConnectOptions, post_create: Option<PostCreate>) -> Result<Pool> {
    let config: tokio_postgres::Config = url.parse()?;
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    let mut builder = Pool::builder(manager)
        .max_size(options.max_size)
        .wait_timeout(options.wait_timeout)
        .create_timeout(options.create_timeout)
        .recycle_timeout(options.recycle_timeout)
        // Timeouts need a timer.
        .runtime(Runtime::Tokio1);
    if let Some(hook) = post_create {
        builder = builder.post_create(hook);
    }
    builder.build().map_err(|e| Error::Pool(e.to_string()))
}

impl DslContext {
    /// Creates a context for a `postgres://` URL (no TLS) with the pool
    /// settings `options`. No connection is opened until the first statement
    /// runs.
    ///
    /// # Errors
    ///
    /// `Error::Db` when the URL can't be parsed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::ConnectOptions;
    /// use std::time::Duration;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect_with(
    ///     "postgres://app@localhost/bookstore",
    ///     ConnectOptions::new().max_size(32).wait_timeout(Some(Duration::from_secs(2))),
    /// )?;
    /// assert_eq!(ctx.pool().unwrap().status().max_size, 32);
    /// # Ok(())
    /// # }
    /// ```
    pub fn connect_with(url: &str, options: ConnectOptions) -> Result<Self> {
        let pool = build_pool(url, &options, None)?;
        Ok(Self::from_parts(pool, url, &options))
    }

    /// A context over `pool`, remembering `url` and the statement cache size.
    pub(crate) fn from_parts(pool: Pool, url: &str, options: &ConnectOptions) -> Self {
        let mut ctx = Self::new(pool);
        ctx.set_origin(Arc::from(url), options.statement_cache);
        ctx
    }
}
