//! Runtime behaviour for production deployments.
//!
//! - **Server-side cancel:** a query whose future is dropped (client
//!   timeout, request cancelled) is cancelled on the server through
//!   `tokio-postgres`'s `CancelToken`. Its connection is detached from the
//!   pool, so the cancel can't hit someone else's query. A transaction that is
//!   dropped mid-way is cancelled and rolled back before its connection
//!   returns to the pool.
//! - **Deployment:** [`PoolerMode`], graceful shutdown
//!   ([`DslContext::shutdown_graceful`]), idempotency keys
//!   ([`DslContext::idempotent`]), retries ([`RetryPolicy`]), cross-tenant
//!   work ([`DslContext::as_platform_admin`]) and a pool per tenant database
//!   ([`TenantPools`]).
//! - **Notifications and locks:** [`PgListener`], a `LISTEN` wake-up helper,
//!   and session-scoped advisory locks ([`SessionLock`]).
//! - **Relays:** [`DslContext::relay_outbox`] for the outbox table and
//!   [`DslContext::relay_logical_messages`] for change events sent through
//!   logical decoding.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! use rooq::RetryPolicy;
//! use std::time::Duration;
//!
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let renamed = ctx
//!     .transaction_retry(RetryPolicy::default(), async |tx: DslContext| {
//!         tx.execute("UPDATE authors SET name = $1 WHERE id = $2", &[&"Ada Lovelace", &7_i64]).await
//!     })
//!     .await?;
//!
//! // On shutdown: let running work finish, then close the pool.
//! ctx.shutdown_graceful(Duration::from_secs(10)).await;
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use deadpool_postgres::{Object, Pool};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use tokio_postgres::{AsyncMessage, CancelToken, NoTls};

use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ops::OutboxMessage;

// ---------------------------------------------------------------------------
// In-flight registry and cancel on drop
// ---------------------------------------------------------------------------

/// Cancel tokens of the connections this context's pool has checked out.
#[derive(Default)]
pub(crate) struct Inflight {
    inner: StdMutex<(u64, HashMap<u64, CancelToken>)>,
}

impl Inflight {
    fn register(&self, token: CancelToken) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.0 += 1;
        let id = g.0;
        g.1.insert(id, token);
        id
    }

    fn unregister(&self, id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.1.remove(&id);
    }

    fn tokens(&self) -> Vec<CancelToken> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.1.values().cloned().collect()
    }

    /// How many checked-out connections are registered.
    pub(crate) fn len(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.1.len()
    }
}

fn spawn_cancel(token: CancelToken, after: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn(async move {
                let _ = token.cancel_query(NoTls).await;
                after();
            });
        }
        Err(_) => after(),
    }
}

/// A pooled connection used for one call. Dropped before [`finish`](Self::finish)
/// (the caller's future was dropped), it cancels the running statement and
/// closes the connection instead of returning it to the pool.
pub(crate) struct PooledCall<'a> {
    conn: Option<Object>,
    token: CancelToken,
    id: u64,
    reg: &'a Inflight,
}

impl<'a> PooledCall<'a> {
    pub(crate) fn new(conn: Object, reg: &'a Inflight) -> Self {
        let token = conn.cancel_token();
        let id = reg.register(token.clone());
        PooledCall {
            conn: Some(conn),
            token,
            id,
            reg,
        }
    }

    pub(crate) fn client(&self) -> &deadpool_postgres::ClientWrapper {
        self.conn.as_ref().expect("connection taken")
    }

    /// The call completed (successfully or not): the connection goes back to the pool.
    pub(crate) fn finish(mut self) {
        self.reg.unregister(self.id);
        drop(self.conn.take());
    }
}

impl Drop for PooledCall<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.reg.unregister(self.id);
            let client = Object::take(conn);
            spawn_cancel(self.token.clone(), move || drop(client));
        }
    }
}

/// Guards an open transaction. Dropped before [`finish`](Self::finish), it
/// cancels the running statement and rolls back in the background, so the
/// connection returns to the pool clean.
pub(crate) struct TxGuard<'a> {
    conn: Option<Arc<Mutex<Object>>>,
    token: CancelToken,
    id: u64,
    reg: &'a Inflight,
}

impl<'a> TxGuard<'a> {
    pub(crate) fn new(conn: Arc<Mutex<Object>>, token: CancelToken, reg: &'a Inflight) -> Self {
        let id = reg.register(token.clone());
        TxGuard {
            conn: Some(conn),
            token,
            id,
            reg,
        }
    }

    pub(crate) fn finish(mut self) {
        self.reg.unregister(self.id);
        self.conn = None;
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.reg.unregister(self.id);
            let token = self.token.clone();
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                h.spawn(async move {
                    let _ = token.cancel_query(NoTls).await;
                    let c = conn.lock().await;
                    if c.batch_execute("ROLLBACK").await.is_err() {
                        // Unknown state: keep it out of the pool.
                        drop(c);
                        if let Ok(m) = Arc::try_unwrap(conn) {
                            drop(Object::take(m.into_inner()));
                        }
                    }
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

/// The connection pooler between Rooq and PostgreSQL, declared with
/// [`DslContext::with_pooler_mode`].
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::PoolerMode;
///
/// # fn main() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://pgbouncer:6432/app")?
///     .with_pooler_mode(PoolerMode::Transaction);
/// assert_eq!(ctx.pooler_mode(), PoolerMode::Transaction);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolerMode {
    /// A direct connection or a session pooler: everything works.
    #[default]
    Session,
    /// PgBouncer 1.21+ in transaction mode (with `max_prepared_statements`)
    /// and similar poolers. Session features are refused with
    /// `Error::Unsupported`: session advisory locks, session `SET`, dedicated
    /// connections (`with_connection`). Settings already use
    /// `set_config(…, true)`; [`PgListener`] needs a direct URL.
    Transaction,
}

/// The table of idempotency keys used by [`DslContext::idempotent`];
/// `schema! { idempotency = true }` adds it.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::runtime::IDEMPOTENCY_TABLE, "public.rooq_idempotency");
/// ```
pub const IDEMPOTENCY_TABLE: &str = "public.rooq_idempotency";

impl DslContext {
    /// Declares the pooler in front of the database. Under
    /// [`PoolerMode::Transaction`], features that need a session fail with
    /// [`Error::Unsupported`] instead of misbehaving.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::PoolerMode;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://pgbouncer:6432/app")?
    ///     .with_pooler_mode(PoolerMode::Transaction);
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_pooler_mode(&self, mode: PoolerMode) -> DslContext {
        let mut c = self.clone();
        c.pooler = mode;
        c
    }

    /// The pooler declared with [`with_pooler_mode`](Self::with_pooler_mode);
    /// [`PoolerMode::Session`] by default.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::PoolerMode;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// assert_eq!(ctx.pooler_mode(), PoolerMode::Session);
    /// # Ok(())
    /// # }
    /// ```
    pub fn pooler_mode(&self) -> PoolerMode {
        self.pooler
    }

    /// `Error::Unsupported` for a session feature under [`PoolerMode::Transaction`].
    pub(crate) fn require_session(&self, feature: &str) -> Result<()> {
        if self.pooler == PoolerMode::Transaction {
            Err(Error::Unsupported(format!(
                "{feature} needs a session; it isn't available with PoolerMode::Transaction"
            )))
        } else {
            Ok(())
        }
    }

    /// Graceful shutdown: stops new checkouts, waits up to `grace` for
    /// connections in use to come back, then cancels whatever still runs and
    /// closes the pool. Returns `true` when everything finished in time, and
    /// `false` otherwise or when this context has no pool of its own (inside
    /// a transaction).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use std::time::Duration;
    ///
    /// # async fn example(ctx: DslContext) {
    /// if !ctx.shutdown_graceful(Duration::from_secs(10)).await {
    ///     eprintln!("queries were still running at shutdown and were cancelled");
    /// }
    /// # }
    /// ```
    pub async fn shutdown_graceful(&self, grace: Duration) -> bool {
        let Some(pool) = self.pool() else {
            return false;
        };
        pool.close();
        let deadline = Instant::now() + grace;
        loop {
            if pool.status().size == 0 && self.inflight.len() == 0 {
                return true;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for t in self.inflight.tokens() {
            let _ = t.cancel_query(NoTls).await;
        }
        false
    }

    /// Runs `f` in a transaction at most once per `key`. The key and
    /// `f`'s result are stored in `rooq_idempotency` in the same transaction;
    /// a later call with the same key returns the stored result without
    /// running `f`. Retry with the same key after [`Error::CommitUnknown`].
    /// Needs `schema! { idempotency = true }`.
    ///
    /// Keys are scoped to the context's tenant ([`for_tenant`](Self::for_tenant),
    /// row-level or schema per tenant): the same key used by two tenants is
    /// two keys, so a tenant never sees another tenant's stored result.
    ///
    /// # Errors
    ///
    /// Errors of `f` (the transaction rolls back and the key stays free);
    /// [`Error::Unsupported`] when the result fails to serialize, or a stored
    /// result doesn't deserialize into `T`; [`Error::AlreadyApplied`] when the
    /// key is stored without a result.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext, request_id: &str) -> rooq::Result<()> {
    /// let updated: u64 = ctx
    ///     .idempotent(request_id, async |tx: DslContext| {
    ///         tx.execute("UPDATE books SET price = price * 0.9 WHERE id = $1", &[&42_i64]).await
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn idempotent<T, F>(&self, key: &str, f: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: AsyncFnOnce(DslContext) -> Result<T>,
    {
        let key = self.idempotency_key(key);
        self.transaction(async move |tx| {
            let fresh = tx
                .execute(
                    &format!(
                        "INSERT INTO {IDEMPOTENCY_TABLE} (key) VALUES ($1) ON CONFLICT (key) DO NOTHING"
                    ),
                    &[&key],
                )
                .await?;
            if fresh == 0 {
                let rows = tx
                    .query(
                        &format!("SELECT result FROM {IDEMPOTENCY_TABLE} WHERE key = $1"),
                        &[&key],
                    )
                    .await?;
                let stored: Option<serde_json::Value> = rows.first().and_then(|r| r.get(0));
                return match stored {
                    Some(v) => serde_json::from_value(v)
                        .map_err(|e| Error::Unsupported(format!("stored idempotent result: {e}"))),
                    None => Err(Error::AlreadyApplied(key)),
                };
            }
            let out = f(tx.clone()).await?;
            let v = serde_json::to_value(&out)
                .map_err(|e| Error::Unsupported(format!("idempotent result: {e}")))?;
            tx.execute(
                &format!("UPDATE {IDEMPOTENCY_TABLE} SET result = $2 WHERE key = $1"),
                &[&key, &postgres_types::Json(&v)],
            )
            .await?;
            Ok(out)
        })
        .await
    }

    /// The stored form of an idempotency key: `t<len>:<tenant>:<key>` in a
    /// tenant context, `g:<key>` otherwise. The length prefix keeps the
    /// encoding unambiguous, so no key of one scope equals a key of another.
    fn idempotency_key(&self, key: &str) -> String {
        match self.tenant_scope() {
            Some(t) => format!("t{}:{t}:{key}", t.len()),
            None => format!("g:{key}"),
        }
    }

    /// The tenant this context acts for: the tenant setting's value
    /// (row-level tenancy), or the mapped tenant schema (schema per tenant).
    fn tenant_scope(&self) -> Option<String> {
        let setting = self
            .tenant_setting
            .as_deref()
            .unwrap_or(crate::ops::DEFAULT_TENANT_SETTING);
        if let Some((_, v)) = self.settings().iter().rev().find(|(n, _)| n == setting) {
            return Some(v.clone());
        }
        let (template, _) = &**self.tenant_schemas.as_ref()?;
        let mapped = self.mapped_schema(template);
        (mapped != template).then(|| format!("schema:{mapped}"))
    }

    /// Deletes idempotency keys older than `age`; returns how many.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use std::time::Duration;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let week = Duration::from_secs(7 * 24 * 3600);
    /// let pruned = ctx.prune_idempotency(week).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn prune_idempotency(&self, age: Duration) -> Result<u64> {
        self.execute(
            &format!(
                "DELETE FROM {IDEMPOTENCY_TABLE} WHERE created_at < now() - $1::text::interval"
            ),
            &[&format!("{}ms", age.as_millis())],
        )
        .await
    }

    /// A context for cross-tenant work: it runs on `admin_pool` (a role with
    /// `BYPASSRLS`), without the tenant setting and its explicit filter, and
    /// records `platform_admin:<who>` as the actor, so audit and history rows
    /// name who did it. `application_name` becomes
    /// `rooq/platform_admin/<who>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://rooq_app@localhost/app")?;
    /// let admin_pool = DslContext::connect("postgres://rooq_admin@localhost/app")?
    ///     .pool()
    ///     .cloned()
    ///     .unwrap();
    /// let admin = ctx.for_tenant(1).as_platform_admin(admin_pool, "alice");
    /// assert!(admin.settings().contains(&("app.actor".into(), "platform_admin:alice".into())));
    /// assert!(!admin.settings().iter().any(|(name, _)| name == "app.tenant_id"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn as_platform_admin(&self, admin_pool: Pool, who: &str) -> DslContext {
        let tenant = self
            .tenant_setting
            .as_deref()
            .unwrap_or(crate::ops::DEFAULT_TENANT_SETTING)
            .to_string();
        let mut c = self.on_pool(admin_pool).without_setting(&tenant);
        c = c.with_actor(format!("platform_admin:{who}"));
        c.with_setting("application_name", format!("rooq/platform_admin/{who}"))
    }
}

// ---------------------------------------------------------------------------
// PgListener
// ---------------------------------------------------------------------------

/// One `NOTIFY` received by a [`PgListener`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut listener = ctx.listen(&["cache_invalidation"]).await?;
/// while let Some(n) = listener.recv().await {
///     println!("{}: {}", n.channel, n.payload);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// The channel notified.
    pub channel: String,
    /// The payload; empty for queue wake-ups.
    pub payload: String,
    /// The process id of the server backend that sent it.
    pub process_id: i32,
}

/// A dedicated connection that `LISTEN`s. Workers wake up on a notification
/// and poll as a fallback.
///
/// The connection is its own, outside the pool, so it needs a direct URL
/// (not a transaction pooler). Dropping the listener closes it.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Debug, Clone)]
/// # #[rooq(table = "email_jobs", queue(notify = "email_jobs"))]
/// # pub struct EmailJob {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     pub recipient: String,
/// # }
/// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
/// use std::time::Duration;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let mut listener = ctx.listen_queue(EMAIL_JOB).await?;
/// loop {
///     for job in ctx.claim(EMAIL_JOB, 10).await? {
///         // ... send the email ...
///         ctx.complete(&job).await?;
///     }
///     listener.wait(Duration::from_secs(5)).await; // notified, or poll anyway
/// }
/// # }
/// # fn main() {}
/// ```
pub struct PgListener {
    client: tokio_postgres::Client,
    rx: tokio::sync::mpsc::UnboundedReceiver<Notification>,
    task: tokio::task::JoinHandle<()>,
}

impl PgListener {
    /// Connects to `url` (a direct connection, not a transaction pooler).
    ///
    /// # Errors
    ///
    /// A database error when the URL is invalid or the connection fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rooq::PgListener;
    ///
    /// # async fn example() -> rooq::Result<()> {
    /// let listener = PgListener::connect("postgres://localhost/app").await?;
    /// listener.listen("cache_invalidation").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect(url: &str) -> Result<PgListener> {
        let (client, mut conn) = tokio_postgres::connect(url, NoTls).await?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            while let Some(m) = std::future::poll_fn(|cx| conn.poll_message(cx)).await {
                match m {
                    Ok(AsyncMessage::Notification(n)) => {
                        let _ = tx.send(Notification {
                            channel: n.channel().to_string(),
                            payload: n.payload().to_string(),
                            process_id: n.process_id(),
                        });
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        Ok(PgListener { client, rx, task })
    }

    /// Starts listening on `channel` (`LISTEN`, with the name quoted).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(listener: rooq::PgListener) -> rooq::Result<()> {
    /// listener.listen("cache_invalidation").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn listen(&self, channel: &str) -> Result<()> {
        self.client
            .batch_execute(&format!("LISTEN {}", crate::ident::quote_ident(channel)))
            .await?;
        Ok(())
    }

    /// Stops listening on `channel` (`UNLISTEN`).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(listener: rooq::PgListener) -> rooq::Result<()> {
    /// listener.unlisten("cache_invalidation").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn unlisten(&self, channel: &str) -> Result<()> {
        self.client
            .batch_execute(&format!("UNLISTEN {}", crate::ident::quote_ident(channel)))
            .await?;
        Ok(())
    }

    /// Waits for the next notification; `None` when the connection is gone.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(mut listener: rooq::PgListener) {
    /// while let Some(n) = listener.recv().await {
    ///     println!("{}: {}", n.channel, n.payload);
    /// }
    /// # }
    /// ```
    pub async fn recv(&mut self) -> Option<Notification> {
        self.rx.recv().await
    }

    /// The next notification, or `None` after `timeout` (poll then).
    /// Notifications already queued are drained into one wake-up.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// # async fn example(mut listener: rooq::PgListener) {
    /// match listener.wait(Duration::from_secs(5)).await {
    ///     Some(n) => println!("woken by {}", n.channel),
    ///     None => println!("timed out; polling anyway"),
    /// }
    /// # }
    /// ```
    pub async fn wait(&mut self, timeout: Duration) -> Option<Notification> {
        let first = tokio::time::timeout(timeout, self.rx.recv()).await.ok().flatten();
        while self.rx.try_recv().is_ok() {}
        first
    }
}

impl Drop for PgListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl DslContext {
    /// A [`PgListener`] on this context's URL, listening on `channels`.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the context wasn't created with
    /// [`connect`](Self::connect) (use [`PgListener::connect`] then); a
    /// database error when connecting or listening fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?;
    /// let mut listener = ctx.listen(&["cache_invalidation", "config_changed"]).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn listen(&self, channels: &[&str]) -> Result<PgListener> {
        let url = self.database_url().ok_or_else(|| {
            Error::Unsupported("listen needs a context created with connect(url); use PgListener::connect".into())
        })?;
        let l = PgListener::connect(url).await?;
        for c in channels {
            l.listen(c).await?;
        }
        Ok(l)
    }

    /// A [`PgListener`] on the `queue(notify = "…")` channel of `T`, which
    /// [`enqueue`](Self::enqueue) notifies.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when `T` has no `queue(notify = …)`, and as
    /// [`listen`](Self::listen).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "email_jobs", queue(notify = "email_jobs"))]
    /// pub struct EmailJob {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     pub recipient: String,
    /// }
    /// # rooq::schema! { pub struct Jobs; pg_version = 18; entities = [EmailJob]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut listener = ctx.listen_queue(EMAIL_JOB).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn listen_queue<T: crate::dsl::Table>(&self, _table: T) -> Result<PgListener> {
        let meta = <T::Entity as crate::entity::Entity>::META;
        let channel = meta.queue.and_then(|q| q.notify).ok_or_else(|| {
            Error::Unsupported(format!("{} has no queue(notify = …)", meta.rust_name))
        })?;
        self.listen(&[channel]).await
    }
}

// ---------------------------------------------------------------------------
// Outbox relay
// ---------------------------------------------------------------------------

/// What [`DslContext::relay_outbox`] did, by message id.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// use std::time::Duration;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.relay_outbox(100, Duration::from_secs(30), async |_m| Ok(())).await?;
/// println!("{} published, {} failed", report.published.len(), report.failed.len());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayReport {
    /// Published and deleted.
    pub published: Vec<uuid::Uuid>,
    /// The handler failed; retried after the lease.
    pub failed: Vec<uuid::Uuid>,
    /// Not handed to the handler because an earlier message with the same key failed.
    pub held_back: Vec<uuid::Uuid>,
}

impl DslContext {
    /// Relays up to `n` outbox messages: claims them in id order with
    /// `FOR UPDATE SKIP LOCKED`, holding a transaction-scoped advisory lock on
    /// each message key, so concurrent relays never interleave one key and
    /// messages with the same key are published in order. `publish` is called
    /// per message; published messages are deleted in the same transaction.
    /// A failure holds back the rest of that key and makes the failed message
    /// wait `lease` before the next attempt.
    ///
    /// Delivery is at least once: a relay that crashes after `publish`
    /// succeeded but before the commit publishes those messages again.
    ///
    /// # Errors
    ///
    /// Database errors only; failures of `publish` are reported in the
    /// [`RelayReport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::OutboxMessage;
    /// use std::time::Duration;
    ///
    /// # async fn send_to_broker(_topic: &str, _key: Option<&str>, _payload: &JsonValue) -> rooq::Result<()> { Ok(()) }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let report = ctx
    ///     .relay_outbox(100, Duration::from_secs(30), async |m: &OutboxMessage| {
    ///         send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn relay_outbox<F>(&self, n: i64, lease: Duration, mut publish: F) -> Result<RelayReport>
    where
        F: AsyncFnMut(&OutboxMessage) -> Result<()>,
    {
        let lease = format!("{}ms", lease.as_millis());
        self.transaction(async move |tx| {
            let rows = tx
                .query(
                    "SELECT o.id, o.topic, o.key, o.payload, o.headers, o.created_at
                     FROM public.rooq_outbox AS o
                     WHERE (o.locked_until IS NULL OR o.locked_until < now())
                       AND (o.key IS NULL OR pg_try_advisory_xact_lock(hashtextextended('rooq_outbox:' || o.key, 0)))
                       AND NOT EXISTS (SELECT 1 FROM public.rooq_outbox AS e
                                       WHERE e.key = o.key AND e.id < o.id AND e.locked_until >= now())
                     ORDER BY o.id LIMIT $1 FOR UPDATE SKIP LOCKED",
                    &[&n],
                )
                .await?;
            let mut report = RelayReport::default();
            let mut failed_keys: Vec<String> = Vec::new();
            for r in &rows {
                let m = OutboxMessage {
                    id: r.get(0),
                    topic: r.get(1),
                    key: r.get(2),
                    payload: r.get(3),
                    headers: r.get(4),
                    created_at: r.get(5),
                };
                if m.key.as_ref().is_some_and(|k| failed_keys.contains(k)) {
                    report.held_back.push(m.id);
                    continue;
                }
                match publish(&m).await {
                    Ok(()) => report.published.push(m.id),
                    Err(_) => {
                        report.failed.push(m.id);
                        if let Some(k) = m.key {
                            failed_keys.push(k);
                        }
                    }
                }
            }
            if !report.published.is_empty() {
                tx.execute(
                    "DELETE FROM public.rooq_outbox WHERE id = ANY($1)",
                    &[&report.published],
                )
                .await?;
            }
            if !report.failed.is_empty() {
                tx.execute(
                    "UPDATE public.rooq_outbox SET attempts = attempts + 1, locked_until = now() + $2::text::interval WHERE id = ANY($1)",
                    &[&report.failed, &lease],
                )
                .await?;
            }
            Ok(report)
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Schema mapping (schema per tenant)
// ---------------------------------------------------------------------------

/// Renames schema qualifiers in `sql`: `from.x` and `"from".x` become
/// `to.x`. A qualifier only matches after a character that can't be part of
/// an identifier, so `xfrom.y` and string contents like `'a.from.b'` that
/// aren't qualifiers of the same shape are rare; template schema names
/// should be distinctive (`tenant_template`).
///
/// [`DslContext::with_schema_mapping`] applies this to every statement.
///
/// # Examples
///
/// ```
/// use rooq::runtime::map_schemas;
///
/// let map = [("tenant_template".to_string(), "tenant_42".to_string())];
/// assert_eq!(
///     map_schemas("SELECT x FROM tenant_template.invoices JOIN my_tenant_template.a ON true", &map),
///     "SELECT x FROM tenant_42.invoices JOIN my_tenant_template.a ON true",
/// );
/// ```
/// Awaits `a` and `b` together, polling them in that order.
///
/// `tokio-postgres` sends a request the first time its future is polled, and
/// the server answers requests in the order they arrive. Polling in a fixed
/// order therefore pipelines the requests on one connection in that order:
/// one network round trip for all of them. (`tokio::join!` rotates the order
/// it polls in, so it can't be used for this.)
pub(crate) async fn join2<A: std::future::Future, B: std::future::Future>(
    a: A,
    b: B,
) -> (A::Output, B::Output) {
    let (mut a, mut b) = (std::pin::pin!(a), std::pin::pin!(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none()
            && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
        {
            ra = Some(v);
        }
        if rb.is_none()
            && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
        {
            rb = Some(v);
        }
        if ra.is_some() && rb.is_some() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    (ra.expect("polled to completion"), rb.expect("polled to completion"))
}

/// [`join2`] for four futures, polled in the order given.
pub(crate) async fn join4<A, B, C, D>(a: A, b: B, c: C, d: D) -> (A::Output, B::Output, C::Output, D::Output)
where
    A: std::future::Future,
    B: std::future::Future,
    C: std::future::Future,
    D: std::future::Future,
{
    let ((ra, rb), (rc, rd)) = join2(join2(a, b), join2(c, d)).await;
    (ra, rb, rc, rd)
}

/// [`map_schemas`], borrowing `sql` when no mapped schema occurs in it, which
/// is the common case of a statement on global tables.
pub(crate) fn map_schemas_cow<'a>(sql: &'a str, map: &[(String, String)]) -> std::borrow::Cow<'a, str> {
    if map.iter().all(|(from, _)| !sql.contains(from.as_str())) {
        std::borrow::Cow::Borrowed(sql)
    } else {
        std::borrow::Cow::Owned(map_schemas(sql, map))
    }
}

pub fn map_schemas(sql: &str, map: &[(String, String)]) -> String {
    let mut out = sql.to_string();
    for (from, to) in map {
        let to_q = crate::ident::quote_ident(to);
        for pat in [format!("{from}."), format!("\"{from}\".")] {
            let mut res = String::with_capacity(out.len());
            let mut rest = out.as_str();
            while let Some(i) = rest.find(&pat) {
                let before = res
                    .chars()
                    .last()
                    .or_else(|| rest[..i].chars().last());
                let prev = if i > 0 { rest[..i].chars().last() } else { before };
                res.push_str(&rest[..i]);
                let boundary = prev.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '"' || c == '.'));
                if boundary {
                    res.push_str(&to_q);
                    res.push('.');
                } else {
                    res.push_str(&pat);
                }
                rest = &rest[i + pat.len()..];
            }
            res.push_str(rest);
            out = res;
        }
    }
    out
}

#[cfg(test)]
mod map_tests {
    #[test]
    fn maps_qualifiers_only() {
        let m = vec![("tenant_template".to_string(), "tenant_42".to_string())];
        assert_eq!(
            super::map_schemas(
                "SELECT x FROM tenant_template.invoices JOIN \"tenant_template\".lines ON my_tenant_template.a = 1",
                &m
            ),
            "SELECT x FROM tenant_42.invoices JOIN tenant_42.lines ON my_tenant_template.a = 1"
        );
    }
}

// ---------------------------------------------------------------------------
// Retries
// ---------------------------------------------------------------------------

/// How [`DslContext::transaction_retry`] and
/// [`DslContext::idempotent_retry`] retry.
///
/// The default makes 5 attempts, pausing 20 ms before the second and
/// doubling up to 2 s.
///
/// # Examples
///
/// ```
/// use rooq::RetryPolicy;
/// use std::time::Duration;
///
/// let patient = RetryPolicy { max_attempts: 10, ..Default::default() };
/// assert_eq!(patient.base_delay, Duration::from_millis(20));
/// assert_eq!(patient.max_delay, Duration::from_secs(2));
/// ```
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Attempts in all, the first included.
    pub max_attempts: u32,
    /// Pause before the second attempt; doubled each time, up to `max_delay`.
    pub base_delay: Duration,
    /// The longest pause between two attempts.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_secs(2),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(2u32.saturating_pow(attempt))
            .min(self.max_delay)
    }
}

impl DslContext {
    /// Runs `f` in a transaction, again while it fails with a retryable error
    /// (`40001`, `40P01`, a connection lost before `COMMIT`). Never retries
    /// [`Error::CommitUnknown`]: use [`idempotent_retry`](Self::idempotent_retry).
    ///
    /// `f` may run several times, so it should only touch the database
    /// through the transaction it is given.
    ///
    /// # Errors
    ///
    /// The last error once attempts run out, or the first error that isn't
    /// retryable.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::RetryPolicy;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let moved = ctx
    ///     .transaction_retry(RetryPolicy::default(), async |tx: DslContext| {
    ///         tx.execute("UPDATE books SET author_id = $1 WHERE author_id = $2", &[&8_i64, &7_i64]).await
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn transaction_retry<T, F>(&self, policy: RetryPolicy, f: F) -> Result<T>
    where
        F: AsyncFn(DslContext) -> Result<T>,
    {
        let mut attempt = 0;
        loop {
            match self.transaction(async |tx| f(tx).await).await {
                Err(e) if e.is_retryable() && attempt + 1 < policy.max_attempts => {
                    tokio::time::sleep(policy.delay(attempt)).await;
                    attempt += 1;
                }
                r => return r,
            }
        }
    }

    /// [`idempotent`](Self::idempotent) with retries, including after
    /// [`Error::CommitUnknown`]: the key makes a second run return the first
    /// run's result if it did commit.
    ///
    /// # Errors
    ///
    /// As [`idempotent`](Self::idempotent), once attempts run out or for an
    /// error that isn't retryable.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::RetryPolicy;
    ///
    /// # async fn example(ctx: DslContext, request_id: &str) -> rooq::Result<()> {
    /// let updated: u64 = ctx
    ///     .idempotent_retry(request_id, RetryPolicy::default(), async |tx: DslContext| {
    ///         tx.execute("UPDATE books SET price = price * 0.9 WHERE id = $1", &[&42_i64]).await
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn idempotent_retry<T, F>(&self, key: &str, policy: RetryPolicy, f: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: AsyncFn(DslContext) -> Result<T>,
    {
        let mut attempt = 0;
        loop {
            match self.idempotent(key, async |tx| f(tx).await).await {
                Err(e)
                    if (e.is_retryable() || matches!(e, Error::CommitUnknown(_)))
                        && attempt + 1 < policy.max_attempts =>
                {
                    tokio::time::sleep(policy.delay(attempt)).await;
                    attempt += 1;
                }
                r => return r,
            }
        }
    }

    /// Runs `f` with transaction-local settings: outside a transaction they
    /// wrap the statements `f` runs; inside one they are set before `f` and
    /// the previous values restored after it.
    pub(crate) async fn with_local<R>(
        &self,
        settings: &[(&str, &str)],
        f: impl AsyncFnOnce(&DslContext) -> Result<R>,
    ) -> Result<R> {
        let settings: Vec<(&str, &str)> = settings
            .iter()
            .filter(|(n, _)| !self.settings().iter().any(|(m, _)| m == n))
            .copied()
            .collect();
        if settings.is_empty() {
            return f(self).await;
        }
        if !self.in_transaction() {
            let mut c = self.clone();
            for (n, v) in &settings {
                c = c.with_setting(*n, *v);
            }
            return f(&c).await;
        }
        let mut sql = String::from("SELECT ");
        let mut params: Vec<&(dyn postgres_types::ToSql + Sync)> = Vec::new();
        for (i, (n, v)) in settings.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            params.push(n);
            params.push(v);
            sql.push_str(&format!(
                "current_setting(${a}), set_config(${a}, ${b}, true)",
                a = 2 * i + 1,
                b = 2 * i + 2
            ));
        }
        let row = self.query_inner(&sql, &params).await?;
        let previous: Vec<String> = (0..settings.len()).map(|i| row[0].get(2 * i)).collect();
        let r = f(self).await;
        let mut restore = String::from("SELECT ");
        let mut rp: Vec<&(dyn postgres_types::ToSql + Sync)> = Vec::new();
        for (i, ((n, _), prev)) in settings.iter().zip(&previous).enumerate() {
            if i > 0 {
                restore.push_str(", ");
            }
            rp.push(n);
            rp.push(prev);
            restore.push_str(&format!("set_config(${}, ${}, true)", 2 * i + 1, 2 * i + 2));
        }
        if r.is_ok() {
            self.query_inner(&restore, &rp).await?;
        }
        r
    }
}

// ---------------------------------------------------------------------------
// Session locks and `rooq locks`
// ---------------------------------------------------------------------------

/// A session-scoped advisory lock, from [`DslContext::lock_session`]. It
/// holds its own pooled
/// connection; [`release`](Self::release) unlocks and returns it. Dropped
/// without `release`, the connection is closed, which also releases the lock.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// #[derive(AdvisoryLock)]
/// struct CatalogImport;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let lock = ctx.lock_session(&CatalogImport).await?;
/// // ... work spanning several transactions ...
/// lock.release().await?;
/// # Ok(())
/// # }
/// ```
pub struct SessionLock {
    conn: Option<Object>,
    key: String,
}

impl SessionLock {
    /// The lock key ([`AdvisoryLock::lock_key`](crate::AdvisoryLock::lock_key)).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let lock = ctx.lock_session(&Book::lock(42)).await?;
    /// assert_eq!(lock.key(), "public.books:42");
    /// # Ok(())
    /// # }
    /// ```
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Unlocks (`pg_advisory_unlock`) and returns the connection to the pool.
    ///
    /// # Errors
    ///
    /// A database error when the unlock fails; the connection is then
    /// closed, which releases the lock anyway.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let lock = ctx.lock_session(&Book::lock(42)).await?;
    /// lock.release().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn release(mut self) -> Result<()> {
        if let Some(c) = self.conn.take() {
            c.execute(
                "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
                &[&self.key],
            )
            .await?;
        }
        Ok(())
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            drop(Object::take(c));
        }
    }
}

/// One advisory lock held or awaited, from `pg_locks` and
/// `pg_stat_activity`, as [`DslContext::locks`] returns it.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// for l in ctx.locks(&[]).await? {
///     let what = l.name.as_deref().unwrap_or("?");
///     println!("{what} ({}) pid {} granted={}", l.key, l.pid, l.granted);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct LockInfo {
    /// The name passed to [`DslContext::locks`] whose hash matches, if any.
    pub name: Option<String>,
    /// The 64-bit advisory lock key (the hash of the name).
    pub key: i64,
    /// Whether the lock is held; `false` when it is awaited.
    pub granted: bool,
    /// The server process holding or awaiting it.
    pub pid: i32,
    /// That session's `application_name`.
    pub application_name: String,
    /// That session's state (`active`, `idle in transaction`, …).
    pub state: Option<String>,
    /// That session's current or last statement.
    pub query: Option<String>,
    /// How long the waiter has waited, in seconds, for a lock not granted.
    pub waiting_secs: Option<f64>,
}

impl DslContext {
    async fn session_conn(&self) -> Result<Object> {
        self.require_session("session advisory locks")?;
        let pool = self.pool().ok_or_else(|| {
            Error::Unsupported("session locks are taken outside a transaction".into())
        })?;
        pool.get().await.map_err(|e| Error::Pool(e.to_string()))
    }

    /// Waits for a session-scoped advisory lock on a connection of its own.
    /// Prefer the transaction-scoped [`lock`](Self::lock); this is for work
    /// spanning transactions.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] under [`PoolerMode::Transaction`] or inside a
    /// transaction; [`Error::Pool`] when no connection is available.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(AdvisoryLock)]
    /// #[rooq(key = "catalog.import")]
    /// struct CatalogImport;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let lock = ctx.lock_session(&CatalogImport).await?;
    /// // ...
    /// lock.release().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn lock_session(&self, lock: &impl crate::ops::AdvisoryLock) -> Result<SessionLock> {
        let conn = self.session_conn().await?;
        let key = lock.lock_key();
        conn.execute("SELECT pg_advisory_lock(hashtextextended($1, 0))", &[&key])
            .await?;
        Ok(SessionLock { conn: Some(conn), key })
    }

    /// Takes a session-scoped advisory lock if it is free, without waiting;
    /// `None` when another session holds it.
    ///
    /// # Errors
    ///
    /// As [`lock_session`](Self::lock_session).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(AdvisoryLock)]
    /// struct CatalogImport;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let Some(lock) = ctx.try_lock_session(&CatalogImport).await? else {
    ///     return Ok(()); // another instance is importing
    /// };
    /// // ...
    /// lock.release().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn try_lock_session(
        &self,
        lock: &impl crate::ops::AdvisoryLock,
    ) -> Result<Option<SessionLock>> {
        let conn = self.session_conn().await?;
        let key = lock.lock_key();
        let row = conn
            .query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 0))", &[&key])
            .await?;
        Ok(row.get::<_, bool>(0).then_some(SessionLock { conn: Some(conn), key }))
    }

    /// The advisory locks held and awaited on the server, granted ones first
    /// (`rooq locks`). Locks whose key matches the hash of one of `names`
    /// (lock keys such as an [`AdvisoryLock`](crate::AdvisoryLock)'s
    /// `lock_key()`) are named.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(AdvisoryLock)]
    /// #[rooq(key = "jobs.nightly_billing")]
    /// struct NightlyBilling;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let held = ctx.locks(&[NightlyBilling.lock_key()]).await?;
    /// let running = held.iter().any(|l| l.granted && l.name.as_deref() == Some("jobs.nightly_billing"));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn locks(&self, names: &[String]) -> Result<Vec<LockInfo>> {
        let rows = self
            .query(
                "WITH n AS (SELECT name, hashtextextended(name, 0) AS h FROM unnest($1::text[]) AS name)
                 SELECT n.name,
                        ((l.classid::bigint << 32) | l.objid::bigint) AS key,
                        l.granted, l.pid, COALESCE(a.application_name, ''), a.state, a.query,
                        CASE WHEN NOT l.granted THEN EXTRACT(EPOCH FROM now() - a.query_start)::float8 END
                 FROM pg_locks l
                 LEFT JOIN pg_stat_activity a ON a.pid = l.pid
                 LEFT JOIN n ON n.h = ((l.classid::bigint << 32) | l.objid::bigint)
                 WHERE l.locktype = 'advisory' AND l.objsubid = 1
                 ORDER BY l.granted DESC, l.pid",
                &[&names],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| LockInfo {
                name: r.get(0),
                key: r.get(1),
                granted: r.get(2),
                pid: r.get(3),
                application_name: r.get(4),
                state: r.get(5),
                query: r.get(6),
                waiting_secs: r.get(7),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Change events as logical decoding messages
// ---------------------------------------------------------------------------

/// The prefix of the logical decoding messages written for
/// `emit_changes(via = "logical")`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::runtime::LOGICAL_MESSAGE_PREFIX, "rooq.outbox");
/// ```
pub const LOGICAL_MESSAGE_PREFIX: &str = "rooq.outbox";

/// One `emit_changes(via = "logical")` event read from a replication slot
/// by [`DslContext::relay_logical_messages`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// use rooq::LogicalMessage;
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// ctx.relay_logical_messages("rooq_relay", "rooq_changes", 500, async |m: &LogicalMessage| {
///     println!("{} {:?} {} at {}", m.topic, m.key, m.payload["op"], m.lsn);
///     Ok(())
/// })
/// .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct LogicalMessage {
    /// The WAL position of the message.
    pub lsn: u64,
    /// The entity's `emit_changes(topic = …)`.
    pub topic: String,
    /// The changed row's primary key as text (a JSON array for composite keys).
    pub key: Option<String>,
    /// `{"op", "before", "after"}`, as outbox change events.
    pub payload: serde_json::Value,
}

/// What [`DslContext::relay_logical_messages`] did.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.relay_logical_messages("rooq_relay", "rooq_changes", 500, async |_m| Ok(())).await?;
/// if report.failed {
///     eprintln!("handler failed; slot left at {:?}", report.confirmed);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogicalRelayReport {
    /// Messages handed to the handler successfully.
    pub published: usize,
    /// The handler failed: the slot was not advanced past that transaction,
    /// so it (and every later one) is decoded again on the next call.
    pub failed: bool,
    /// The slot's new confirmed position (`X/Y`), when it moved.
    pub confirmed: Option<String>,
}

#[cfg(test)]
fn lsn_text(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn & 0xffff_ffff)
}

fn parse_lsn(s: &str) -> Option<u64> {
    let (hi, lo) = s.split_once('/')?;
    Some((u64::from_str_radix(hi, 16).ok()? << 32) | u64::from_str_radix(lo, 16).ok()?)
}

/// A pgoutput (protocol 1) `M` record: `(transactional, lsn, prefix, content)`.
fn parse_pgoutput_message(data: &[u8]) -> Option<(bool, u64, String, Vec<u8>)> {
    let rest = data.strip_prefix(b"M")?;
    let flags = *rest.first()?;
    let lsn = u64::from_be_bytes(rest.get(1..9)?.try_into().ok()?);
    let rest = rest.get(9..)?;
    let nul = rest.iter().position(|b| *b == 0)?;
    let prefix = String::from_utf8(rest[..nul].to_vec()).ok()?;
    let rest = rest.get(nul + 1..)?;
    let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let content = rest.get(4..4 + len)?.to_vec();
    Some((flags & 1 == 1, lsn, prefix, content))
}

impl DslContext {
    /// Creates the `pgoutput` logical replication slot the message relay
    /// reads (needs `wal_level = logical`). Does nothing if it exists.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.create_message_slot("rooq_relay").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_message_slot(&self, slot: &str) -> Result<()> {
        self.execute(
            "SELECT pg_create_logical_replication_slot($1, 'pgoutput')
             WHERE NOT EXISTS (SELECT 1 FROM pg_replication_slots WHERE slot_name = $1)",
            &[&slot],
        )
        .await?;
        Ok(())
    }

    /// Relays `emit_changes(via = "logical")` events from `slot`:
    /// decodes up to about `n` changes with `pgoutput` (`publication` must
    /// exist; any publication declared in `schema!` will do), hands every
    /// `rooq.outbox` message to `publish` in commit order, and advances the
    /// slot past each transaction whose messages were all handled. Delivery is
    /// at least once: after a failure the failed transaction's messages are
    /// decoded again, including those already handled.
    ///
    /// # Errors
    ///
    /// Database errors (a missing slot or publication), and
    /// [`Error::Unsupported`] for a message that isn't valid JSON. Failures
    /// of `publish` are reported in the [`LogicalRelayReport`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::LogicalMessage;
    ///
    /// # async fn send_to_broker(_m: &LogicalMessage) -> rooq::Result<()> { Ok(()) }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.create_message_slot("rooq_relay").await?;
    /// let report = ctx
    ///     .relay_logical_messages("rooq_relay", "rooq_changes", 500, async |m: &LogicalMessage| {
    ///         send_to_broker(m).await
    ///     })
    ///     .await?;
    /// println!("{} published", report.published);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn relay_logical_messages<F>(
        &self,
        slot: &str,
        publication: &str,
        n: i32,
        mut publish: F,
    ) -> Result<LogicalRelayReport>
    where
        F: AsyncFnMut(&LogicalMessage) -> Result<()>,
    {
        let rows = self
            .query(
                "SELECT lsn::text, data FROM pg_logical_slot_peek_binary_changes($1, NULL, $2,
                     'proto_version', '1', 'publication_names', $3, 'messages', 'true')",
                &[&slot, &n, &publication],
            )
            .await?;
        let mut report = LogicalRelayReport::default();
        let mut confirmed: Option<String> = None;
        for row in &rows {
            let (lsn, data): (String, Vec<u8>) = (row.get(0), row.get(1));
            match data.first() {
                Some(b'C') if !report.failed => confirmed = Some(lsn),
                Some(b'M') => {
                    let Some((_, at, prefix, content)) = parse_pgoutput_message(&data) else {
                        continue;
                    };
                    if prefix != LOGICAL_MESSAGE_PREFIX {
                        continue;
                    }
                    let v: serde_json::Value = serde_json::from_slice(&content)
                        .map_err(|e| Error::Unsupported(format!("logical message: {e}")))?;
                    let m = LogicalMessage {
                        lsn: if at != 0 { at } else { parse_lsn(&lsn).unwrap_or(0) },
                        topic: v["topic"].as_str().unwrap_or_default().to_string(),
                        key: v["key"].as_str().map(str::to_string),
                        payload: v["payload"].clone(),
                    };
                    if publish(&m).await.is_err() {
                        report.failed = true;
                        break;
                    }
                    report.published += 1;
                }
                _ => {}
            }
        }
        if let Some(lsn) = confirmed {
            self.query(
                "SELECT pg_replication_slot_advance($1, $2::text::pg_lsn)",
                &[&slot, &lsn],
            )
            .await?;
            report.confirmed = Some(lsn);
        }
        Ok(report)
    }
}

#[cfg(test)]
mod logical_tests {
    #[test]
    fn parses_message_record() {
        let mut d = vec![b'M', 1];
        d.extend(0x0000_0001_0000_00ffu64.to_be_bytes());
        d.extend(b"rooq.outbox\0");
        d.extend(2u32.to_be_bytes());
        d.extend(b"{}");
        let (tx, lsn, prefix, content) = super::parse_pgoutput_message(&d).unwrap();
        assert!(tx);
        assert_eq!(super::lsn_text(lsn), "1/FF");
        assert_eq!(super::parse_lsn("1/FF"), Some(lsn));
        assert_eq!((prefix.as_str(), content.as_slice()), ("rooq.outbox", &b"{}"[..]));
    }
}

// ---------------------------------------------------------------------------
// Database per tenant
// ---------------------------------------------------------------------------

type UrlResolver = dyn Fn(&str) -> Option<String> + Send + Sync;

/// A pool per tenant database (database-per-tenant tenancy), kept in an LRU
/// with a cap on open pools. A pool pushed out of the LRU closes its
/// connections once the contexts using it are dropped.
///
/// # Examples
///
/// ```
/// use rooq::TenantPools;
///
/// # fn main() -> rooq::Result<()> {
/// let pools = TenantPools::new(|tenant| Some(format!("postgres://localhost/tenant_{tenant}")), 100, 4);
/// let acme = pools.get("acme")?;
/// assert_eq!(acme.database_url(), Some("postgres://localhost/tenant_acme"));
/// assert_eq!(pools.open(), ["acme"]);
/// # Ok(())
/// # }
/// ```
pub struct TenantPools {
    resolve: Box<UrlResolver>,
    max_pools: usize,
    pool_size: usize,
    /// Most recently used last.
    pools: StdMutex<Vec<(String, DslContext)>>,
}

impl TenantPools {
    /// `resolve` maps a tenant id to its database URL (`None`: unknown
    /// tenant); at most `max_pools` pools of `pool_size` connections stay open.
    /// Both are at least 1. Pools open lazily, on first use.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::TenantPools;
    /// use std::collections::HashMap;
    ///
    /// let urls: HashMap<String, String> =
    ///     HashMap::from([("acme".into(), "postgres://db-1/acme".into())]);
    /// let pools = TenantPools::new(move |t| urls.get(t).cloned(), 50, 8);
    /// assert!(pools.open().is_empty());
    /// ```
    pub fn new(
        resolve: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
        max_pools: usize,
        pool_size: usize,
    ) -> Self {
        TenantPools {
            resolve: Box::new(resolve),
            max_pools: max_pools.max(1),
            pool_size: pool_size.max(1),
            pools: StdMutex::new(Vec::new()),
        }
    }

    /// The context for `tenant`'s database, opening its pool if needed (and
    /// closing the least recently used one when at the cap).
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the resolver doesn't know the tenant; an
    /// error when its URL is invalid.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::TenantPools;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let pools = TenantPools::new(|t| (t == "acme").then(|| "postgres://db-1/acme".to_string()), 50, 8);
    /// assert!(pools.get("acme").is_ok());
    /// assert!(pools.get("globex").is_err());
    /// # Ok(())
    /// # }
    /// ```
    pub fn get(&self, tenant: impl ToString) -> Result<DslContext> {
        let tenant = tenant.to_string();
        let mut pools = self.pools.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = pools.iter().position(|(t, _)| *t == tenant) {
            let entry = pools.remove(i);
            let ctx = entry.1.clone();
            pools.push(entry);
            return Ok(ctx);
        }
        let url = (self.resolve)(&tenant)
            .ok_or_else(|| Error::Unsupported(format!("unknown tenant {tenant}")))?;
        let ctx = DslContext::connect_with_size(&url, self.pool_size)?;
        if pools.len() >= self.max_pools {
            pools.remove(0);
        }
        pools.push((tenant, ctx.clone()));
        Ok(ctx)
    }

    /// Tenants with an open pool, least recently used first.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::TenantPools;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let pools = TenantPools::new(|t| Some(format!("postgres://localhost/{t}")), 2, 4);
    /// pools.get("a")?;
    /// pools.get("b")?;
    /// pools.get("a")?;
    /// pools.get("c")?; // closes the least recently used pool, b's
    /// assert_eq!(pools.open(), ["a", "c"]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn open(&self) -> Vec<String> {
        self.pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(t, _)| t.clone())
            .collect()
    }
}
