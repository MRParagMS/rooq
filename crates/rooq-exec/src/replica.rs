//! Read replicas with read-your-writes.
//!
//! - **Primary:** writes, transactions, `FOR UPDATE` / `FOR SHARE`, reads of
//!   entities marked `read_from = "primary"`, and anything under `.on_primary()`.
//! - **Replica:** plain reads outside a transaction, and anything under `.on_replica()`.
//!
//! After a write, the next read first takes the primary's
//! `pg_current_wal_insert_lsn()` as a [`Consistency`] token (also available
//! through [`DslContext::last_write`], e.g. for a session cookie). A replica
//! serves a read only when its last polled replay LSN is at or past the token
//! and it lags less than `max_lag`; otherwise [`OnStale`] decides.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::replica::ReplicaPolicy;
//!
//! # async fn example() -> rooq::Result<()> {
//! let primary = DslContext::connect("postgres://primary/app")?;
//! let replica = DslContext::connect("postgres://replica/app")?;
//! let ctx = primary.with_replicas(replica.pool().cloned(), ReplicaPolicy::default());
//!
//! // A plain read outside a transaction goes to a fresh replica.
//! let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
//! # Ok(())
//! # }
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use deadpool_postgres::Pool;
use tokio_postgres::Row;

use crate::dsl::Bind;
use crate::error::Result;
use crate::exec::DslContext;

/// What a read does when no replica is fresh enough
/// ([`ReplicaPolicy::on_stale`]).
///
/// # Examples
///
/// ```
/// use rooq::replica::{OnStale, ReplicaPolicy};
/// use std::time::Duration;
///
/// let policy = ReplicaPolicy {
///     on_stale: OnStale::Wait(Duration::from_millis(200)),
///     ..Default::default()
/// };
/// assert_eq!(policy.on_stale, OnStale::Wait(Duration::from_millis(200)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnStale {
    /// Read from the primary.
    Primary,
    /// Wait up to this long for a replica to catch up, then use the primary.
    Wait(Duration),
}

/// How [`DslContext::with_replicas`] picks a replica for a read.
///
/// The default skips replicas more than 2 seconds behind, reads from the
/// primary when no replica is fresh enough, and polls replica positions every
/// 100 ms.
///
/// # Examples
///
/// ```
/// use rooq::replica::{OnStale, ReplicaPolicy};
/// use std::time::Duration;
///
/// let policy = ReplicaPolicy { max_lag: Duration::from_millis(500), ..Default::default() };
/// assert_eq!(policy.on_stale, OnStale::Primary);
/// assert_eq!(policy.poll_interval, Duration::from_millis(100));
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ReplicaPolicy {
    /// Replicas further behind than this are skipped until they catch up.
    pub max_lag: Duration,
    /// What a read does when no replica is fresh enough.
    pub on_stale: OnStale,
    /// How often replica positions are polled (100 ms by default).
    pub poll_interval: Duration,
}

impl Default for ReplicaPolicy {
    fn default() -> Self {
        ReplicaPolicy {
            max_lag: Duration::from_secs(2),
            on_stale: OnStale::Primary,
            poll_interval: Duration::from_millis(100),
        }
    }
}

/// A WAL position used as a read-your-writes token: reads carrying it see
/// every write before it.
///
/// It displays in PostgreSQL's `pg_lsn` form (`16/B374D848`), so it can
/// travel in a cookie or header between requests; see
/// [`DslContext::last_write`] and [`DslContext::with_consistency`].
///
/// # Examples
///
/// ```
/// use rooq::replica::Consistency;
///
/// let token = Consistency::parse("16/B374D848").unwrap();
/// assert_eq!(token.to_string(), "16/B374D848");
/// assert!(Consistency::parse("0/1").unwrap() < token);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Consistency(pub u64);

impl Consistency {
    /// Parses a `pg_lsn` such as `16/B374D848` into the 64-bit position;
    /// `None` when it isn't one.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::replica::Consistency;
    ///
    /// assert_eq!(Consistency::parse("1/FF"), Some(Consistency((1 << 32) | 0xFF)));
    /// assert_eq!(Consistency::parse("not an lsn"), None);
    /// ```
    pub fn parse(lsn: &str) -> Option<Consistency> {
        let (hi, lo) = lsn.split_once('/')?;
        let hi = u64::from_str_radix(hi, 16).ok()?;
        let lo = u64::from_str_radix(lo, 16).ok()?;
        Some(Consistency((hi << 32) | lo))
    }
}

impl std::fmt::Display for Consistency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:X}/{:X}", self.0 >> 32, self.0 & 0xFFFF_FFFF)
    }
}

/// Where a context sends its reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Route {
    #[default]
    Auto,
    Primary,
    Replica,
}

struct ReplicaState {
    pool: Pool,
    lsn: AtomicU64,
    lag_ms: AtomicU64,
    healthy: AtomicBool,
}

pub(crate) struct Replicas {
    states: Vec<ReplicaState>,
    policy: ReplicaPolicy,
    next: AtomicUsize,
}

/// Per-session write tracking, shared by a context and its clones.
#[derive(Default)]
pub(crate) struct WriteToken {
    /// A write happened since the token was last taken.
    dirty: AtomicBool,
    lsn: AtomicU64,
}

const POLL_SQL: &str = "SELECT (CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END)::text, \
     CASE WHEN pg_is_in_recovery() THEN COALESCE((EXTRACT(EPOCH FROM now() - pg_last_xact_replay_timestamp()) * 1000)::bigint, 0) ELSE 0 END";

impl Replicas {
    async fn poll_one(s: &ReplicaState, max_lag: Duration) {
        let r: Result<(Option<String>, i64)> = async {
            let c = s
                .pool
                .get()
                .await
                .map_err(|e| crate::error::Error::Pool(e.to_string()))?;
            let row = c.query_one(POLL_SQL, &[]).await?;
            Ok((row.get(0), row.get(1)))
        }
        .await;
        match r {
            Ok((lsn, lag)) => {
                if let Some(c) = lsn.as_deref().and_then(Consistency::parse) {
                    s.lsn.store(c.0, Ordering::Relaxed);
                }
                let lag = lag.max(0) as u64;
                s.lag_ms.store(lag, Ordering::Relaxed);
                s.healthy
                    .store(lag <= max_lag.as_millis() as u64, Ordering::Relaxed);
            }
            Err(_) => s.healthy.store(false, Ordering::Relaxed),
        }
    }

    async fn poll(&self) {
        for s in &self.states {
            Self::poll_one(s, self.policy.max_lag).await;
        }
    }

    /// A replica at or past `token`, round-robin among the fresh ones.
    fn pick(&self, token: u64) -> Option<&Pool> {
        let n = self.states.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed);
        (0..n)
            .map(|i| &self.states[(start + i) % n])
            .find(|s| s.healthy.load(Ordering::Relaxed) && s.lsn.load(Ordering::Relaxed) >= token)
            .map(|s| &s.pool)
    }
}

impl DslContext {
    /// Adds read replicas. Positions are polled every
    /// `policy.poll_interval` by a background task (when a Tokio runtime is
    /// running) and before a read finds none fresh enough.
    ///
    /// Plain reads outside a transaction then go to a replica, round-robin
    /// among the fresh ones; writes, transactions, locking reads and
    /// entities marked `read_from = "primary"` stay on the primary. The
    /// returned context starts a new read-your-writes session.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::replica::{OnStale, ReplicaPolicy};
    /// use std::time::Duration;
    ///
    /// # async fn example() -> rooq::Result<()> {
    /// let primary = DslContext::connect("postgres://primary/app")?;
    /// let replicas = ["postgres://replica-1/app", "postgres://replica-2/app"]
    ///     .into_iter()
    ///     .map(|url| Ok(DslContext::connect(url)?.pool().cloned().unwrap()))
    ///     .collect::<rooq::Result<Vec<_>>>()?;
    /// let policy = ReplicaPolicy { on_stale: OnStale::Wait(Duration::from_millis(100)), ..Default::default() };
    /// let ctx = primary.with_replicas(replicas, policy);
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_replicas(&self, pools: impl IntoIterator<Item = Pool>, policy: ReplicaPolicy) -> DslContext {
        let replicas = Arc::new(Replicas {
            states: pools
                .into_iter()
                .map(|pool| ReplicaState {
                    pool,
                    lsn: AtomicU64::new(0),
                    lag_ms: AtomicU64::new(0),
                    healthy: AtomicBool::new(false),
                })
                .collect(),
            policy,
            next: AtomicUsize::new(0),
        });
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let weak: Weak<Replicas> = Arc::downgrade(&replicas);
            rt.spawn(async move {
                loop {
                    let Some(r) = weak.upgrade() else { break };
                    r.poll().await;
                    let every = r.policy.poll_interval;
                    drop(r);
                    tokio::time::sleep(every).await;
                }
            });
        }
        let mut ctx = self.clone();
        ctx.replicas = Some(replicas);
        ctx.write_token = Arc::default();
        ctx
    }

    /// Reads through the returned context go to a replica, even those that
    /// would stay on the primary by default. Reads still see this session's
    /// writes; without a fresh replica, [`OnStale`] decides.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let authors = ctx.on_replica().select_from(AUTHOR).fetch_into().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_replica(&self) -> DslContext {
        let mut ctx = self.clone();
        ctx.route = Route::Replica;
        ctx
    }

    pub(crate) fn with_route(&self, route: Route) -> DslContext {
        let mut ctx = self.clone();
        ctx.route = route;
        ctx
    }

    /// Reads through the returned context go to the primary.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let book = ctx.on_primary().fetch_by_pk(BOOK, 42).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn on_primary(&self) -> DslContext {
        let mut ctx = self.clone();
        ctx.route = Route::Primary;
        ctx
    }

    /// Reads through this context carry `token`: a replica serves them only
    /// once it has replayed every write up to it. Use it with a token from
    /// [`last_write`](Self::last_write) carried across requests, such as in a
    /// cookie.
    ///
    /// The token is shared with the context's clones (one session); it only
    /// ever moves forward.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::replica::Consistency;
    ///
    /// # async fn example(ctx: DslContext, cookie: &str) -> rooq::Result<()> {
    /// let token = Consistency::parse(cookie).unwrap_or_default();
    /// let book = ctx.with_consistency(token).fetch_by_pk(BOOK, 42).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_consistency(&self, token: Consistency) -> DslContext {
        let ctx = self.clone();
        ctx.write_token.lsn.fetch_max(token.0, Ordering::Relaxed);
        ctx
    }

    /// The position of this session's last write, as a read-your-writes
    /// token.
    ///
    /// After a write it reads `pg_current_wal_insert_lsn()` from the primary
    /// once. Hand the token to the next request (a cookie, a header) and pass
    /// it to [`with_consistency`](Self::with_consistency) there.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    /// book.set_title("Second edition");
    /// book.store().await?;
    /// let cookie = ctx.last_write().await?.to_string();
    /// # Ok(())
    /// # }
    /// ```
    pub async fn last_write(&self) -> Result<Consistency> {
        self.take_token().await?;
        Ok(Consistency(self.write_token.lsn.load(Ordering::Relaxed)))
    }

    /// Marks a write: the next replica read first takes the primary's position.
    pub(crate) fn note_write(&self) {
        if self.replicas.is_some() {
            self.write_token.dirty.store(true, Ordering::Relaxed);
        }
    }

    async fn take_token(&self) -> Result<()> {
        if self.write_token.dirty.swap(false, Ordering::Relaxed) {
            let rows = self
                .query("SELECT pg_current_wal_insert_lsn()::text", &[])
                .await?;
            if let Some(c) = rows[0].get::<_, Option<String>>(0).as_deref().and_then(Consistency::parse) {
                self.write_token.lsn.fetch_max(c.0, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Runs a read: on a fresh replica when the routing allows it.
    pub(crate) async fn read_binds(&self, sql: &str, binds: &[Bind], primary_only: bool) -> Result<Vec<Row>> {
        self.read(sql, &crate::exec::refs(binds), primary_only).await
    }

    /// [`read_binds`](Self::read_binds) with plain parameters.
    pub(crate) async fn read(
        &self,
        sql: &str,
        params: &[&(dyn postgres_types::ToSql + Sync)],
        primary_only: bool,
    ) -> Result<Vec<Row>> {
        let replicas = match &self.replicas {
            Some(r) if !self.in_transaction() && self.route != Route::Primary && (!primary_only || self.route == Route::Replica) => r.clone(),
            _ => return self.query(sql, params).await,
        };
        self.take_token().await?;
        let token = self.write_token.lsn.load(Ordering::Relaxed);
        let mut pool = replicas.pick(token).cloned();
        if pool.is_none() {
            replicas.poll().await;
            pool = replicas.pick(token).cloned();
        }
        if pool.is_none() {
            if let OnStale::Wait(d) = replicas.policy.on_stale {
                let deadline = tokio::time::Instant::now() + d;
                while pool.is_none() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    replicas.poll().await;
                    pool = replicas.pick(token).cloned();
                }
            }
        }
        if let Some(o) = self.observer() {
            o.on_route(if pool.is_some() { "replica" } else { "primary" });
        }
        match pool {
            Some(p) => {
                let mut on = self.on_pool(p);
                on.replicas = None;
                on.on_replica_pool = true;
                on.query(sql, params).await
            }
            None => self.query(sql, params).await,
        }
    }

    /// `(replay position, lag in ms, healthy)` per replica, as last polled.
    /// A replica is healthy when it answered and lags at most `max_lag`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::replica::{Consistency, ReplicaPolicy};
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let primary = DslContext::connect("postgres://primary/app")?;
    /// let replica = DslContext::connect("postgres://replica/app")?;
    /// let ctx = primary.with_replicas(replica.pool().cloned(), ReplicaPolicy::default());
    /// // Not polled yet: no position, not healthy.
    /// assert_eq!(ctx.replica_status(), [(Consistency(0), 0, false)]);
    /// # Ok(())
    /// # }
    /// ```
    pub fn replica_status(&self) -> Vec<(Consistency, u64, bool)> {
        self.replicas
            .iter()
            .flat_map(|r| r.states.iter())
            .map(|s| {
                (
                    Consistency(s.lsn.load(Ordering::Relaxed)),
                    s.lag_ms.load(Ordering::Relaxed),
                    s.healthy.load(Ordering::Relaxed),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsn_round_trip() {
        let c = Consistency::parse("16/B374D848").unwrap();
        assert_eq!(c.0, (0x16 << 32) | 0xB374_D848);
        assert_eq!(c.to_string(), "16/B374D848");
        assert!(Consistency::parse("0/1").unwrap() < c);
    }
}
