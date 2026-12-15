//! Observability and query-driven index advice.
//!
//! - [`QueryObserver`]: a hook called after every statement with its
//!   duration, label, class, route and outcome; plus pool waits, statement
//!   cache hits, batch sizes and replica routing decisions.
//! - [`Metrics`]: a ready observer that keeps Prometheus histograms and
//!   counters (`rooq_query_duration_seconds{op, class}` and friends) and
//!   renders the text exposition format.
//! - Slow-query plans: with [`DslContext::with_slow_query_plans`], a
//!   statement slower than the threshold is explained with
//!   `EXPLAIN (GENERIC_PLAN)` (no parameter values, nothing re-run) and the
//!   plan goes to [`QueryObserver::on_slow_plan`].
//! - [`QueryRecorder`]: records statement shapes for
//!   [`DslContext::advise_queries`].
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! use rooq::Metrics;
//! use std::time::Duration;
//!
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let metrics = Metrics::new();
//! let ctx = ctx
//!     .with_observer(metrics.clone())
//!     .with_slow_query_plans(Duration::from_millis(500));
//! // ... serve requests with `ctx` ...
//! let exposition = metrics.render(); // serve it at /metrics
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::Error;
use crate::exec::DslContext;

/// One finished statement, as [`QueryObserver::on_query`] receives it.
///
/// # Examples
///
/// ```
/// use rooq::{QueryEvent, QueryObserver};
/// use std::time::Duration;
///
/// let event = QueryEvent {
///     sql: "/* rooq:op=list_books */ SELECT books.title FROM public.books",
///     label: Some("list_books"),
///     class: None,
///     duration: Duration::from_millis(4),
///     rows: Some(12),
///     error: None,
///     route: "primary",
/// };
/// let metrics = rooq::Metrics::new();
/// metrics.on_query(&event);
/// assert_eq!(metrics.query_count(), 1);
/// ```
#[derive(Debug)]
pub struct QueryEvent<'a> {
    /// The SQL as sent, including the `/* rooq:… */` tag.
    pub sql: &'a str,
    /// The `.label(…)` / `labeled(…)` value.
    pub label: Option<&'a str>,
    /// The workload class, from `application_name = rooq/<class>`.
    pub class: Option<&'a str>,
    /// How long the statement took.
    pub duration: Duration,
    /// Rows returned or affected.
    pub rows: Option<u64>,
    /// The error, when the statement failed.
    pub error: Option<&'a Error>,
    /// `"primary"` or `"replica"`.
    pub route: &'static str,
}

/// Receives Rooq's runtime signals. Every method has an empty default.
///
/// Install an observer with [`DslContext::with_observer`]; it applies to the
/// context's clones, transactions and classes. Methods run on the query's
/// task, so keep them fast. [`Metrics`] and [`QueryRecorder`] are ready-made
/// observers; [`Observers`] combines several.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::{QueryEvent, QueryObserver};
/// use std::sync::Arc;
///
/// struct SlowLog;
///
/// impl QueryObserver for SlowLog {
///     fn on_query(&self, e: &QueryEvent<'_>) {
///         if e.duration.as_millis() > 100 {
///             eprintln!("slow ({:?}): {}", e.duration, e.sql);
///         }
///     }
/// }
///
/// # fn main() -> rooq::Result<()> {
/// let ctx = DslContext::connect("postgres://localhost/app")?.with_observer(Arc::new(SlowLog));
/// # Ok(())
/// # }
/// ```
pub trait QueryObserver: Send + Sync + 'static {
    /// Called after every statement, successful or not.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{QueryEvent, QueryObserver};
    ///
    /// struct Errors;
    ///
    /// impl QueryObserver for Errors {
    ///     fn on_query(&self, e: &QueryEvent<'_>) {
    ///         if let Some(err) = e.error {
    ///             eprintln!("{} failed: {err}", e.label.unwrap_or("statement"));
    ///         }
    ///     }
    /// }
    /// ```
    fn on_query(&self, event: &QueryEvent<'_>) {
        let _ = event;
    }
    /// How long a checkout waited for a pooled connection.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::QueryObserver;
    /// use std::time::Duration;
    ///
    /// struct PoolPressure;
    ///
    /// impl QueryObserver for PoolPressure {
    ///     fn on_pool_wait(&self, wait: Duration) {
    ///         if wait > Duration::from_millis(50) {
    ///             eprintln!("waited {wait:?} for a connection");
    ///         }
    ///     }
    /// }
    /// ```
    fn on_pool_wait(&self, wait: Duration) {
        let _ = wait;
    }
    /// Whether a statement was already prepared on its connection.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::QueryObserver;
    /// use std::sync::atomic::{AtomicU64, Ordering};
    ///
    /// #[derive(Default)]
    /// struct CacheMisses(AtomicU64);
    ///
    /// impl QueryObserver for CacheMisses {
    ///     fn on_statement_cache(&self, hit: bool) {
    ///         if !hit {
    ///             self.0.fetch_add(1, Ordering::Relaxed);
    ///         }
    ///     }
    /// }
    ///
    /// let misses = CacheMisses::default();
    /// misses.on_statement_cache(false);
    /// assert_eq!(misses.0.load(Ordering::Relaxed), 1);
    /// ```
    fn on_statement_cache(&self, hit: bool) {
        let _ = hit;
    }
    /// Rows written by one batch insert or save, by entity name.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::QueryObserver;
    ///
    /// struct BatchLog;
    ///
    /// impl QueryObserver for BatchLog {
    ///     fn on_batch(&self, entity: &'static str, rows: usize) {
    ///         println!("wrote {rows} {entity} rows in one batch");
    ///     }
    /// }
    /// ```
    fn on_batch(&self, entity: &'static str, rows: usize) {
        let _ = (entity, rows);
    }
    /// A read routed to `"primary"` or `"replica"`, when replicas are
    /// configured ([`DslContext::with_replicas`]).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::QueryObserver;
    ///
    /// struct Routes;
    ///
    /// impl QueryObserver for Routes {
    ///     fn on_route(&self, route: &'static str) {
    ///         if route == "primary" {
    ///             println!("no fresh replica; read from the primary");
    ///         }
    ///     }
    /// }
    /// ```
    fn on_route(&self, route: &'static str) {
        let _ = route;
    }
    /// The generic plan of a statement slower than the
    /// [`with_slow_query_plans`](DslContext::with_slow_query_plans) threshold.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::QueryObserver;
    /// use std::time::Duration;
    ///
    /// struct PlanLog;
    ///
    /// impl QueryObserver for PlanLog {
    ///     fn on_slow_plan(&self, sql: &str, duration: Duration, plan: &str) {
    ///         eprintln!("{duration:?}: {sql}\n{plan}");
    ///     }
    /// }
    /// ```
    fn on_slow_plan(&self, sql: &str, duration: Duration, plan: &str) {
        let _ = (sql, duration, plan);
    }
}

#[derive(Clone)]
pub(crate) struct Observe {
    pub(crate) observer: Arc<dyn QueryObserver>,
    pub(crate) slow: Option<Duration>,
}

impl DslContext {
    /// Sends runtime signals of this context (and its clones, transactions
    /// and classes) to `observer`, replacing any earlier one. Combine several
    /// with [`Observers`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::Metrics;
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let metrics = Metrics::new();
    /// let ctx = DslContext::connect("postgres://localhost/app")?.with_observer(metrics.clone());
    /// assert_eq!(metrics.query_count(), 0);
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_observer(&self, observer: Arc<dyn QueryObserver>) -> DslContext {
        let mut c = self.clone();
        let slow = c.observe.as_ref().and_then(|o| o.slow);
        c.observe = Some(Arc::new(Observe { observer, slow }));
        c
    }

    /// Statements slower than `threshold` get their generic plan
    /// (`EXPLAIN (GENERIC_PLAN)`, PostgreSQL 16+) sent to the observer's
    /// `on_slow_plan`. Needs [`with_observer`](Self::with_observer) first;
    /// without an observer it does nothing.
    ///
    /// The plan is taken without parameter values and without running the
    /// statement again, on the same connection settings, after the statement
    /// finished.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// use rooq::QueryObserver;
    /// use std::sync::Arc;
    /// use std::time::Duration;
    ///
    /// struct PlanLog;
    /// impl QueryObserver for PlanLog {
    ///     fn on_slow_plan(&self, sql: &str, duration: Duration, plan: &str) {
    ///         eprintln!("{duration:?}: {sql}\n{plan}");
    ///     }
    /// }
    ///
    /// # fn main() -> rooq::Result<()> {
    /// let ctx = DslContext::connect("postgres://localhost/app")?
    ///     .with_observer(Arc::new(PlanLog))
    ///     .with_slow_query_plans(Duration::from_millis(500));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_slow_query_plans(&self, threshold: Duration) -> DslContext {
        let mut c = self.clone();
        if let Some(o) = &c.observe {
            c.observe = Some(Arc::new(Observe {
                observer: o.observer.clone(),
                slow: Some(threshold),
            }));
        }
        c
    }

    pub(crate) fn observer(&self) -> Option<&Arc<dyn QueryObserver>> {
        self.observe.as_ref().map(|o| &o.observer)
    }

    pub(crate) fn class_name(&self) -> Option<&str> {
        self.settings()
            .iter()
            .find(|(n, _)| n == "application_name")
            .and_then(|(_, v)| v.strip_prefix("rooq/"))
    }

    /// Reports a finished statement; explains it when it was slow.
    pub(crate) async fn observe_query(
        &self,
        sql: &str,
        duration: Duration,
        rows: Option<u64>,
        error: Option<&Error>,
    ) {
        let Some(o) = self.observe.clone() else {
            return;
        };
        let route = if self.on_replica_pool { "replica" } else { "primary" };
        o.observer.on_query(&QueryEvent {
            sql,
            label: self.label.as_deref(),
            class: self.class_name(),
            duration,
            rows,
            error,
            route,
        });
        if let (Some(t), None) = (o.slow, error) {
            if duration >= t && explainable(sql) {
                let mut quiet = self.clone();
                quiet.observe = None;
                let explain = format!("EXPLAIN (GENERIC_PLAN) {}", strip_tag(sql));
                if let Ok(rows) = quiet.simple_text(&explain).await {
                    let plan = rows.join("\n");
                    o.observer.on_slow_plan(sql, duration, &plan);
                }
            }
        }
    }
}

/// `sql` without its leading `/* … */` tag.
///
/// # Examples
///
/// ```
/// use rooq::observe::strip_tag;
///
/// assert_eq!(strip_tag("/* rooq:op=list_books */ SELECT 1"), "SELECT 1");
/// assert_eq!(strip_tag("SELECT 1"), "SELECT 1");
/// ```
pub fn strip_tag(sql: &str) -> &str {
    let t = sql.trim_start();
    match t.strip_prefix("/*").and_then(|r| r.split_once("*/")) {
        Some((_, rest)) => rest.trim_start(),
        None => t,
    }
}

fn explainable(sql: &str) -> bool {
    let head = strip_tag(sql)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(head.as_str(), "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "WITH" | "MERGE")
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

const BUCKETS: &[f64] = &[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

#[derive(Default, Clone)]
struct Histogram {
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

impl Histogram {
    fn observe(&mut self, v: f64) {
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS.len()];
        }
        for (i, b) in BUCKETS.iter().enumerate() {
            if v <= *b {
                self.counts[i] += 1;
            }
        }
        self.sum += v;
        self.count += 1;
    }

    fn render(&self, out: &mut String, name: &str, labels: &str) {
        let sep = if labels.is_empty() { "" } else { "," };
        for (i, b) in BUCKETS.iter().enumerate() {
            let c = self.counts.get(i).copied().unwrap_or(0);
            out.push_str(&format!("{name}_bucket{{{labels}{sep}le=\"{b}\"}} {c}\n"));
        }
        out.push_str(&format!("{name}_bucket{{{labels}{sep}le=\"+Inf\"}} {}\n", self.count));
        out.push_str(&format!("{name}_sum{{{labels}}} {}\n", self.sum));
        out.push_str(&format!("{name}_count{{{labels}}} {}\n", self.count));
    }
}

/// `op → class → route → histogram`. Nested, so a series is found with
/// borrowed `&str` keys: a query allocates only the first time its series is
/// seen, and holds the lock for a few map lookups.
type QuerySeries = BTreeMap<String, BTreeMap<String, BTreeMap<&'static str, Histogram>>>;

/// Gets `map[key]`, inserting a default under an owned copy of `key` only
/// when it is missing.
fn entry<'m, V: Default>(map: &'m mut BTreeMap<String, V>, key: &str) -> &'m mut V {
    if !map.contains_key(key) {
        map.insert(key.to_string(), V::default());
    }
    map.get_mut(key).expect("inserted above")
}

#[derive(Default)]
struct MetricsState {
    queries: QuerySeries,
    errors: BTreeMap<String, BTreeMap<String, u64>>,
    pool_wait: Histogram,
    cache_hits: u64,
    cache_misses: u64,
    batches: BTreeMap<String, Histogram>,
    routes: BTreeMap<String, u64>,
}

/// A [`QueryObserver`] that keeps Prometheus metrics. Tenant ids are never
/// labels.
///
/// It keeps `rooq_query_duration_seconds{op, class, route}` (a histogram;
/// `op` is the statement label), `rooq_query_errors_total{op, sqlstate}`,
/// `rooq_pool_wait_seconds`, `rooq_statement_cache_total{result}`,
/// `rooq_batch_rows{entity}` and `rooq_read_route_total{route}`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::Metrics;
///
/// # fn main() -> rooq::Result<()> {
/// let metrics = Metrics::new();
/// let ctx = DslContext::connect("postgres://localhost/app")?.with_observer(metrics.clone());
/// // ... later, in the /metrics handler:
/// let body = metrics.render();
/// assert!(body.contains("# TYPE rooq_query_duration_seconds histogram"));
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct Metrics {
    state: Mutex<MetricsState>,
}

impl Metrics {
    /// An empty set of metrics, shared: pass a clone to
    /// [`DslContext::with_observer`] and keep one to render.
    ///
    /// # Examples
    ///
    /// ```
    /// let metrics = rooq::Metrics::new();
    /// assert_eq!(metrics.query_count(), 0);
    /// ```
    pub fn new() -> Arc<Metrics> {
        Arc::new(Metrics::default())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MetricsState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Statements counted so far.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{Metrics, QueryEvent, QueryObserver};
    /// use std::time::Duration;
    ///
    /// let metrics = Metrics::new();
    /// let e = QueryEvent { sql: "SELECT 1", label: None, class: None, duration: Duration::from_millis(1), rows: Some(1), error: None, route: "primary" };
    /// metrics.on_query(&e);
    /// metrics.on_query(&e);
    /// assert_eq!(metrics.query_count(), 2);
    /// ```
    pub fn query_count(&self) -> u64 {
        self.state()
            .queries
            .values()
            .flat_map(BTreeMap::values)
            .flat_map(BTreeMap::values)
            .map(|h| h.count)
            .sum()
    }

    /// `(hits, misses)` of the prepared-statement cache.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{Metrics, QueryObserver};
    ///
    /// let metrics = Metrics::new();
    /// metrics.on_statement_cache(true);
    /// metrics.on_statement_cache(false);
    /// metrics.on_statement_cache(true);
    /// assert_eq!(metrics.statement_cache(), (2, 1));
    /// ```
    pub fn statement_cache(&self) -> (u64, u64) {
        let s = self.state();
        (s.cache_hits, s.cache_misses)
    }

    /// The metrics in the Prometheus text exposition format.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::{Metrics, QueryEvent, QueryObserver};
    /// use std::time::Duration;
    ///
    /// let metrics = Metrics::new();
    /// metrics.on_query(&QueryEvent {
    ///     sql: "SELECT 1",
    ///     label: Some("ping"),
    ///     class: None,
    ///     duration: Duration::from_millis(3),
    ///     rows: Some(1),
    ///     error: None,
    ///     route: "primary",
    /// });
    /// let text = metrics.render();
    /// assert!(text.contains(r#"rooq_query_duration_seconds_count{op="ping",class="default",route="primary"} 1"#));
    /// ```
    pub fn render(&self) -> String {
        let s = self.state();
        let mut out = String::new();
        out.push_str("# HELP rooq_query_duration_seconds Statement duration.\n# TYPE rooq_query_duration_seconds histogram\n");
        for (op, classes) in &s.queries {
            for (class, routes) in classes {
                for (route, h) in routes {
                    h.render(
                        &mut out,
                        "rooq_query_duration_seconds",
                        &format!("op=\"{op}\",class=\"{class}\",route=\"{route}\""),
                    );
                }
            }
        }
        out.push_str("# TYPE rooq_query_errors_total counter\n");
        for (op, codes) in &s.errors {
            for (code, n) in codes {
                out.push_str(&format!("rooq_query_errors_total{{op=\"{op}\",sqlstate=\"{code}\"}} {n}\n"));
            }
        }
        out.push_str("# TYPE rooq_pool_wait_seconds histogram\n");
        s.pool_wait.render(&mut out, "rooq_pool_wait_seconds", "");
        out.push_str("# TYPE rooq_statement_cache_total counter\n");
        out.push_str(&format!("rooq_statement_cache_total{{result=\"hit\"}} {}\n", s.cache_hits));
        out.push_str(&format!("rooq_statement_cache_total{{result=\"miss\"}} {}\n", s.cache_misses));
        out.push_str("# TYPE rooq_batch_rows histogram\n");
        for (entity, h) in &s.batches {
            h.render(&mut out, "rooq_batch_rows", &format!("entity=\"{entity}\""));
        }
        out.push_str("# TYPE rooq_read_route_total counter\n");
        for (route, n) in &s.routes {
            out.push_str(&format!("rooq_read_route_total{{route=\"{route}\"}} {n}\n"));
        }
        out
    }
}

impl QueryObserver for Metrics {
    fn on_query(&self, e: &QueryEvent<'_>) {
        let op = e.label.unwrap_or("unlabeled");
        let mut s = self.state();
        entry(entry(&mut s.queries, op), e.class.unwrap_or("default"))
            .entry(e.route)
            .or_default()
            .observe(e.duration.as_secs_f64());
        if let Some(err) = e.error {
            *entry(entry(&mut s.errors, op), err.sqlstate().unwrap_or("none")) += 1;
        }
    }
    fn on_pool_wait(&self, wait: Duration) {
        self.state().pool_wait.observe(wait.as_secs_f64());
    }
    fn on_statement_cache(&self, hit: bool) {
        let mut s = self.state();
        if hit {
            s.cache_hits += 1;
        } else {
            s.cache_misses += 1;
        }
    }
    fn on_batch(&self, entity: &'static str, rows: usize) {
        entry(&mut self.state().batches, entity).observe(rows as f64);
    }
    fn on_route(&self, route: &'static str) {
        *entry(&mut self.state().routes, route) += 1;
    }
}

/// A [`QueryObserver`] that fans signals out to several observers, in order.
///
/// # Examples
///
/// ```
/// use rooq::observe::Observers;
/// use rooq::{Metrics, QueryObserver, QueryRecorder};
/// use std::sync::Arc;
///
/// let metrics = Metrics::new();
/// let recorder = QueryRecorder::new();
/// let both = Observers(vec![metrics.clone() as Arc<dyn QueryObserver>, recorder.clone()]);
/// both.on_statement_cache(true);
/// assert_eq!(metrics.statement_cache(), (1, 0));
/// ```
pub struct Observers(pub Vec<Arc<dyn QueryObserver>>);

impl QueryObserver for Observers {
    fn on_query(&self, e: &QueryEvent<'_>) {
        self.0.iter().for_each(|o| o.on_query(e));
    }
    fn on_pool_wait(&self, w: Duration) {
        self.0.iter().for_each(|o| o.on_pool_wait(w));
    }
    fn on_statement_cache(&self, hit: bool) {
        self.0.iter().for_each(|o| o.on_statement_cache(hit));
    }
    fn on_batch(&self, e: &'static str, n: usize) {
        self.0.iter().for_each(|o| o.on_batch(e, n));
    }
    fn on_route(&self, r: &'static str) {
        self.0.iter().for_each(|o| o.on_route(r));
    }
    fn on_slow_plan(&self, sql: &str, d: Duration, plan: &str) {
        self.0.iter().for_each(|o| o.on_slow_plan(sql, d, plan));
    }
}

// ---------------------------------------------------------------------------
// Query-shape recorder
// ---------------------------------------------------------------------------

/// One statement shape, recorded by a [`QueryRecorder`] or read from
/// `pg_stat_statements`, for [`DslContext::advise_queries`].
///
/// # Examples
///
/// ```
/// use rooq::QueryShape;
/// use std::time::Duration;
///
/// let shape = QueryShape {
///     sql: "SELECT books.title FROM public.books WHERE books.author_id = $1".into(),
///     label: Some("books_by_author".into()),
///     calls: 1_200,
///     total: Duration::from_secs(3),
/// };
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct QueryShape {
    /// The SQL without its tag; parameters stay `$n`.
    pub sql: String,
    /// The statement's label, if it had one.
    pub label: Option<String>,
    /// How many times it ran.
    pub calls: u64,
    /// The time spent in it, in all.
    pub total: Duration,
}

/// A [`QueryObserver`] that records statement shapes, for
/// [`DslContext::advise_queries`].
///
/// Successful `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `WITH` and `MERGE`
/// statements are grouped by their SQL without the tag; parameter values are
/// never recorded.
///
/// # Examples
///
/// ```
/// use rooq::{QueryEvent, QueryObserver, QueryRecorder};
/// use std::time::Duration;
///
/// let recorder = QueryRecorder::new();
/// let e = QueryEvent {
///     sql: "/* rooq:op=book */ SELECT * FROM public.books WHERE id = $1",
///     label: Some("book"),
///     class: None,
///     duration: Duration::from_millis(2),
///     rows: Some(1),
///     error: None,
///     route: "primary",
/// };
/// recorder.on_query(&e);
/// recorder.on_query(&e);
/// let shapes = recorder.shapes();
/// assert_eq!(shapes[0].sql, "SELECT * FROM public.books WHERE id = $1");
/// assert_eq!(shapes[0].calls, 2);
/// ```
#[derive(Default)]
pub struct QueryRecorder {
    shapes: Mutex<BTreeMap<String, QueryShape>>,
}

impl QueryRecorder {
    /// An empty recorder, shared: pass a clone to
    /// [`DslContext::with_observer`] and keep one to read the shapes.
    ///
    /// # Examples
    ///
    /// ```
    /// let recorder = rooq::QueryRecorder::new();
    /// assert!(recorder.shapes().is_empty());
    /// ```
    pub fn new() -> Arc<QueryRecorder> {
        Arc::new(QueryRecorder::default())
    }

    /// The shapes recorded so far, slowest in total first.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::QueryRecorder;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let recorder = QueryRecorder::new();
    /// let ctx = ctx.with_observer(recorder.clone());
    /// // ... run the workload ...
    /// for s in recorder.shapes().iter().take(10) {
    ///     println!("{:?} in {} calls: {}", s.total, s.calls, s.sql);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn shapes(&self) -> Vec<QueryShape> {
        let mut v: Vec<QueryShape> = self
            .shapes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.total));
        v
    }
}

impl QueryObserver for QueryRecorder {
    fn on_query(&self, e: &QueryEvent<'_>) {
        if e.error.is_some() || !explainable(e.sql) {
            return;
        }
        let sql = strip_tag(e.sql).to_string();
        let mut m = self.shapes.lock().unwrap_or_else(|e| e.into_inner());
        let s = m.entry(sql.clone()).or_insert_with(|| QueryShape {
            sql,
            label: e.label.map(str::to_string),
            calls: 0,
            total: Duration::ZERO,
        });
        s.calls += 1;
        s.total += e.duration;
    }
}

// ---------------------------------------------------------------------------
// Advice from query shapes, pg_stat_statements and hypopg
// ---------------------------------------------------------------------------

/// Columns a plan filter compares with a parameter: `(author_id = $1)`,
/// `((status)::text = $2)`, `(created_at >= $3)`; equality first.
///
/// These are the columns [`DslContext::advise_queries`] suggests an index on.
///
/// # Examples
///
/// ```
/// use rooq::observe::filter_columns;
///
/// assert_eq!(filter_columns("(author_id = $1)"), ["author_id"]);
/// assert_eq!(
///     filter_columns("(((status)::text = $1) AND (created_at >= $2))"),
///     ["status", "created_at"],
/// );
/// ```
pub fn filter_columns(filter: &str) -> Vec<String> {
    let mut eq = Vec::new();
    let mut range = Vec::new();
    let bytes: Vec<char> = filter.chars().collect();
    let text: String = bytes.iter().collect();
    for op in [" = $", " >= $", " <= $", " > $", " < $", " = ANY ($"] {
        let mut from = 0;
        while let Some(i) = text[from..].find(op) {
            let at = from + i;
            let left = text[..at].trim_end_matches(|c: char| c == ')' || c.is_whitespace());
            // `(status)::text`: drop a cast directly before the operator.
            let left = match left.rsplit_once("::") {
                Some((l, ty)) if ty.chars().all(|c| c.is_alphanumeric() || c == '_' || c == ' ') && !ty.contains(" ") => {
                    l.trim_end_matches(')')
                }
                _ => left,
            };
            let ident: String = left
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '"')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let ident = ident.trim_matches('"').to_string();
            if !ident.is_empty() && !ident.chars().all(|c| c.is_ascii_digit()) {
                let list = if op.starts_with(" = ") { &mut eq } else { &mut range };
                if !list.contains(&ident) {
                    list.push(ident);
                }
            }
            from = at + op.len();
        }
    }
    eq.extend(range.into_iter().filter(|c| !eq.contains(c)).collect::<Vec<_>>());
    eq
}

/// `(schema.table, filter, estimated rows)` of every sequential scan with a filter.
fn seq_scans(plan: &serde_json::Value, out: &mut Vec<(String, String, f64)>) {
    if plan.get("Node Type").and_then(|v| v.as_str()) == Some("Seq Scan") {
        if let (Some(rel), Some(f)) = (
            plan.get("Relation Name").and_then(|v| v.as_str()),
            plan.get("Filter").and_then(|v| v.as_str()),
        ) {
            let schema = plan.get("Schema").and_then(|v| v.as_str()).unwrap_or("public");
            out.push((format!("{schema}.{rel}"), f.to_string(), 0.0));
        }
    }
    if let Some(children) = plan.get("Plans").and_then(|v| v.as_array()) {
        for c in children {
            seq_scans(c, out);
        }
    }
}

fn uses_index(plan: &serde_json::Value) -> bool {
    let t = plan.get("Node Type").and_then(|v| v.as_str()).unwrap_or("");
    t.contains("Index") || t.contains("Bitmap")
        || plan
            .get("Plans")
            .and_then(|v| v.as_array())
            .is_some_and(|cs| cs.iter().any(uses_index))
}

impl DslContext {
    async fn generic_plan(&self, sql: &str) -> Option<serde_json::Value> {
        let rows = self
            .simple_text(&format!("EXPLAIN (GENERIC_PLAN, VERBOSE, FORMAT JSON) {}", strip_tag(sql)))
            .await
            .ok()?;
        let v: serde_json::Value = serde_json::from_str(rows.first()?).ok()?;
        v.get(0)?.get("Plan").cloned()
    }

    /// Index suggestions from statement shapes (a [`QueryRecorder`],
    /// or [`advise_from_stat_statements`](Self::advise_from_stat_statements)).
    /// Each shape's generic plan is read; a sequential scan with a filter on
    /// a table of at least `min_rows` (planner estimate) becomes a suggested
    /// `index(columns(…))`. With the `hypopg` extension installed, each
    /// suggestion is checked with a hypothetical index first: one the planner
    /// would not use is downgraded to [`Severity::Info`](crate::Severity::Info).
    ///
    /// Plans come from `EXPLAIN (GENERIC_PLAN)` (PostgreSQL 16+); statements
    /// are never executed.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// use rooq::QueryRecorder;
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let recorder = QueryRecorder::new();
    /// let ctx = ctx.with_observer(recorder.clone());
    /// // ... run the workload or the test suite ...
    /// for finding in ctx.advise_queries(&recorder.shapes(), 10_000).await? {
    ///     println!("{finding}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn advise_queries(
        &self,
        shapes: &[QueryShape],
        min_rows: i64,
    ) -> crate::error::Result<Vec<crate::ops::Finding>> {
        use crate::ops::{Finding, Severity};
        let hypopg = !self
            .query_inner("SELECT 1 FROM pg_extension WHERE extname = 'hypopg'", &[])
            .await?
            .is_empty();
        let mut out: Vec<Finding> = Vec::new();
        let mut seen: Vec<(String, Vec<String>)> = Vec::new();
        for shape in shapes {
            let Some(plan) = self.generic_plan(&shape.sql).await else {
                continue;
            };
            let mut scans = Vec::new();
            seq_scans(&plan, &mut scans);
            for (table, filter, _) in scans {
                let cols = filter_columns(&filter);
                if cols.is_empty() || seen.iter().any(|(t, c)| *t == table && *c == cols) {
                    continue;
                }
                let rows: i64 = self
                    .query_inner(
                        "SELECT GREATEST(reltuples, 0)::bigint FROM pg_class WHERE oid = to_regclass($1)",
                        &[&table],
                    )
                    .await?
                    .first()
                    .map(|r| r.get(0))
                    .unwrap_or(0);
                if rows < min_rows {
                    continue;
                }
                seen.push((table.clone(), cols.clone()));
                let mut verdict = String::new();
                let mut severity = Severity::Warning;
                if hypopg {
                    let ddl = format!(
                        "CREATE INDEX ON {table} ({})",
                        cols.iter().map(|c| crate::ident::quote_ident(c)).collect::<Vec<_>>().join(", ")
                    );
                    let made = self
                        .query_inner("SELECT * FROM hypopg_create_index($1)", &[&ddl])
                        .await
                        .is_ok();
                    let used = made
                        && self
                            .generic_plan(&shape.sql)
                            .await
                            .is_some_and(|p| uses_index(&p));
                    let _ = self.query_inner("SELECT hypopg_reset()", &[]).await;
                    if used {
                        verdict = "; hypopg: the planner uses it".into();
                    } else {
                        verdict = "; hypopg: the planner would not use it".into();
                        severity = Severity::Info;
                    }
                }
                out.push(Finding {
                    check: "query-seq-scan",
                    severity,
                    message: format!(
                        "{table} (~{rows} rows): sequential scan filtering on {filter} in `{}` ({} call(s), {:.1} ms in all); add #[rooq(index(columns({})))]{verdict}",
                        shape.sql.chars().take(160).collect::<String>(),
                        shape.calls,
                        shape.total.as_secs_f64() * 1000.0,
                        cols.join(", ")
                    ),
                });
            }
        }
        Ok(out)
    }

    /// [`advise_queries`](Self::advise_queries) over the `limit` statements of
    /// this database with the most total time in `pg_stat_statements`.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when the `pg_stat_statements` extension isn't
    /// installed in this database.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let findings = ctx.advise_from_stat_statements(50, 10_000).await?;
    /// print!("{}", rooq::ops::render_findings(&findings));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn advise_from_stat_statements(
        &self,
        limit: i64,
        min_rows: i64,
    ) -> crate::error::Result<Vec<crate::ops::Finding>> {
        let installed = !self
            .query_inner("SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements'", &[])
            .await?
            .is_empty();
        if !installed {
            return Err(Error::Unsupported(
                "the pg_stat_statements extension isn't installed in this database".into(),
            ));
        }
        let rows = self
            .query_inner(
                "SELECT query, calls, total_exec_time FROM pg_stat_statements
                 WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
                 ORDER BY total_exec_time DESC LIMIT $1",
                &[&limit],
            )
            .await?;
        let shapes: Vec<QueryShape> = rows
            .iter()
            .map(|r| QueryShape {
                sql: r.get(0),
                label: None,
                calls: r.get::<_, i64>(1) as u64,
                total: Duration::from_secs_f64(r.get::<_, f64>(2) / 1000.0),
            })
            .filter(|s| explainable(&s.sql))
            .collect();
        self.advise_queries(&shapes, min_rows).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        assert_eq!(filter_columns("(author_id = $1)"), ["author_id"]);
        assert_eq!(
            filter_columns("(((status)::text = $1) AND (created_at >= $2))"),
            ["status", "created_at"]
        );
        assert_eq!(strip_tag("/* rooq:op=x */ SELECT 1"), "SELECT 1");
    }
}
