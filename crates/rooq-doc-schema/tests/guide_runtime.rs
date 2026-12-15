//! Compile checks for the Rust snippets in `docs/runtime.md`.

use std::sync::Arc;
use std::time::Duration;

use rooq::prelude::*;
use rooq::{Error, Metrics, PgListener, PoolerMode, QueryEvent, QueryObserver, RetryPolicy, TenantPools};
use rooq::replica::{Consistency, OnStale, ReplicaPolicy};
use rooq_doc_schema::*;

// ---- Connecting ----------------------------------------------------------------

#[allow(dead_code)]
fn snippet_connect() -> rooq::Result<()> {
    let ctx = DslContext::connect("postgres://app:secret@db.internal:5432/shop")?;
    let small = DslContext::connect_with_size("postgres://app:secret@db.internal/shop", 4)?;
    let warm = DslContext::connect_warm(
        "postgres://app:secret@db.internal/shop",
        16,
        <AppSchema as SchemaDef>::entities(),
    )?;
    let _ = (ctx, small, warm);
    Ok(())
}

#[allow(dead_code)]
fn snippet_multi_host() -> rooq::Result<()> {
    let ctx = DslContext::connect(
        "postgres://app:secret@db-a,db-b,db-c/shop?target_session_attrs=read-write",
    )?;
    let _ = ctx;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_raw(ctx: DslContext) -> rooq::Result<()> {
    let rows = ctx.query("SELECT title FROM books WHERE price < $1", &[&Decimal::new(1000, 2)]).await?;
    let titles: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    let n = ctx.execute("UPDATE books SET tags = '{}' WHERE tags IS NULL", &[]).await?;
    ctx.batch_execute("ANALYZE books; ANALYZE authors").await?;
    let _ = (titles, n);
    Ok(())
}

// ---- Transactions --------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_transaction(ctx: DslContext) -> rooq::Result<()> {
    let author_id = ctx
        .transaction(async |tx| {
            let author = tx
                .insert_new(NewAuthor { name: "Ursula K. Le Guin".into(), email: None })
                .await?;
            tx.update(BOOK)
                .set(BOOK.author_id, Some(author.id))
                .where_(BOOK.isbn.eq("978-0441478125"))
                .execute()
                .await?;
            Ok(author.id)
        })
        .await?;
    let _ = author_id;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_savepoint(ctx: DslContext) -> rooq::Result<()> {
    ctx.transaction(async |tx| {
        tx.insert_new(NewGenre { name: "Science fiction".into() }).await?;
        // An inner transaction is a savepoint: its failure rolls back only its own work.
        let inner: rooq::Result<()> = tx
            .transaction(async |sp| {
                sp.insert_new(NewGenre { name: "Science fiction".into() }).await?; // duplicate
                Ok(())
            })
            .await;
        if let Err(e) = inner {
            assert!(e.is_unique_violation("genres_name_key"));
        }
        Ok(())
    })
    .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_records_in_tx(ctx: DslContext) -> rooq::Result<()> {
    ctx.transaction(async |tx| {
        let mut book = tx.fetch_by_pk(BOOK, 42).await?;
        book.set_status(BookStatus::Published);
        book.store().await?; // runs on the transaction's connection
        Ok(())
    })
    .await?;
    Ok(())
}

// ---- Retries -------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_retry(ctx: DslContext) -> rooq::Result<()> {
    let policy = RetryPolicy {
        max_attempts: 5,
        base_delay: Duration::from_millis(20),
        max_delay: Duration::from_secs(2),
    };
    let ctx = ctx.with_setting("default_transaction_isolation", "serializable");
    let total: Decimal = ctx
        .transaction_retry(policy, async |tx| {
            let prices: Vec<Decimal> = tx.select(BOOK.price).from(BOOK).fetch().await?;
            Ok(prices.into_iter().sum())
        })
        .await?;
    let _ = total;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_commit_unknown(ctx: DslContext) -> rooq::Result<()> {
    let result = ctx
        .transaction(async |tx| {
            tx.update(BOOK).set(BOOK.status, BookStatus::OutOfPrint).where_(BOOK.id.eq(42)).execute().await
        })
        .await;
    match result {
        Ok(_) => {}
        Err(Error::CommitUnknown(msg)) => {
            // The transaction may or may not have committed: check, or make it idempotent.
            eprintln!("outcome unknown: {msg}");
        }
        Err(e) if e.is_retryable() => { /* safe to run the whole transaction again */ }
        Err(e) => return Err(e),
    }
    Ok(())
}

// ---- Idempotency keys ----------------------------------------------------------

#[allow(dead_code)]
mod idempotency {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub customer: String,
        pub total: i64,
    }

    rooq::schema! {
        pub struct Shop;
        pg_version = 18;
        idempotency = true;
        entities = [Order];
    }

    async fn snippet_idempotent(ctx: DslContext) -> rooq::Result<()> {
        // `request_id` comes from the client, e.g. an `Idempotency-Key` header.
        let request_id = "7f9c2ba4-e88f-11ee-a951-0242ac120002";
        let order_id: i64 = ctx
            .idempotent(request_id, async |tx| {
                let order = tx.insert_new(NewOrder { customer: "c-17".into(), total: 4200 }).await?;
                Ok(order.id)
            })
            .await?;
        let _ = order_id;
        Ok(())
    }

    async fn snippet_idempotent_retry(ctx: DslContext) -> rooq::Result<()> {
        let order_id: i64 = ctx
            .idempotent_retry("req-7f9c2ba4", rooq::RetryPolicy::default(), async |tx| {
                let order = tx.insert_new(NewOrder { customer: "c-17".into(), total: 4200 }).await?;
                Ok(order.id)
            })
            .await?;
        // A nightly job removes old keys.
        ctx.prune_idempotency(std::time::Duration::from_secs(7 * 24 * 3600)).await?;
        let _ = order_id;
        Ok(())
    }
}

// ---- Settings, labels and tracing ----------------------------------------------

#[allow(dead_code)]
async fn snippet_setting(ctx: DslContext) -> rooq::Result<()> {
    let ctx = ctx.with_setting("statement_timeout", "5s");
    let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
    let _ = titles;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_labels(ctx: DslContext) -> rooq::Result<()> {
    // One statement.
    let titles: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Published))
        .label("catalog.list")
        .fetch()
        .await?;
    // Every statement of a context, with the call site.
    let checkout = ctx.labeled("checkout");
    checkout.fetch_by_pk(BOOK, 42).await?;
    // The call site only.
    ctx.here().select_from(AUTHOR).fetch_into().await?;
    let _ = titles;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_trace(ctx: DslContext, traceparent: &str) -> rooq::Result<()> {
    let ctx = ctx.with_trace("api", traceparent);
    ctx.fetch_by_pk(BOOK, 42).await?;
    Ok(())
}

// ---- Observers -----------------------------------------------------------------

#[allow(dead_code)]
struct SlowLog;

impl QueryObserver for SlowLog {
    fn on_query(&self, e: &QueryEvent<'_>) {
        if e.duration > Duration::from_millis(200) {
            eprintln!("slow {} ({:?}, {}): {}", e.label.unwrap_or("-"), e.duration, e.route, e.sql);
        }
    }

    fn on_slow_plan(&self, sql: &str, duration: Duration, plan: &str) {
        eprintln!("{duration:?} {sql}\n{plan}");
    }
}

#[allow(dead_code)]
async fn snippet_observer(ctx: DslContext) -> rooq::Result<()> {
    let ctx = ctx
        .with_observer(Arc::new(SlowLog))
        .with_slow_query_plans(Duration::from_millis(500));
    ctx.select_from(BOOK).fetch_into().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_metrics(ctx: DslContext) -> rooq::Result<()> {
    let metrics = Metrics::new();
    let ctx = ctx.with_observer(Arc::new(rooq::observe::Observers(vec![
        metrics.clone(),
        Arc::new(SlowLog),
    ])));
    ctx.select_from(BOOK).fetch_into().await?;
    // Serve this from your /metrics endpoint.
    let body: String = metrics.render();
    let (hits, misses) = metrics.statement_cache();
    let _ = (body, hits, misses);
    Ok(())
}

// ---- Workload classes ----------------------------------------------------------

#[allow(dead_code)]
async fn snippet_classes(ctx: DslContext) -> rooq::Result<()> {
    let report_pool = DslContext::connect_with_size("postgres://app:secret@db.internal/shop", 4)?
        .pool()
        .cloned();
    let ctx = ctx
        .register_class(
            QueryClass::Interactive,
            ClassSettings {
                statement_timeout: Some(Duration::from_secs(2)),
                lock_timeout: Some(Duration::from_millis(500)),
                ..Default::default()
            },
        )
        .register_class(
            QueryClass::Report,
            ClassSettings {
                statement_timeout: Some(Duration::from_secs(120)),
                work_mem: Some("256MB".into()),
                pool: report_pool,
                read_from: Some(rooq::ReadFrom::Replica),
                ..Default::default()
            },
        );

    let reports = ctx.class(QueryClass::Report);
    let per_author: Vec<(String, i64)> = reports
        .select((AUTHOR.name, count_of(BOOK.id)))
        .from(AUTHOR)
        .left_join(BOOK)
        .on(BOOK.author_id.eq(AUTHOR.id))
        .group_by(AUTHOR.name)
        .fetch()
        .await?;
    let _ = per_author;
    Ok(())
}

#[allow(dead_code)]
fn snippet_custom_class(ctx: &DslContext) -> DslContext {
    ctx.with_class(
        &QueryClass::Custom("exports".into()),
        &ClassSettings {
            transaction_timeout: Some(Duration::from_secs(600)),
            extra: vec![("jit".into(), "off".into())],
            ..Default::default()
        },
    )
}

// ---- Read replicas -------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_replicas() -> rooq::Result<()> {
    let primary = DslContext::connect("postgres://app:secret@db-primary/shop")?;
    let r1 = DslContext::connect("postgres://app:secret@db-replica-1/shop")?;
    let r2 = DslContext::connect("postgres://app:secret@db-replica-2/shop")?;
    let ctx = primary.with_replicas(
        [r1.pool().unwrap().clone(), r2.pool().unwrap().clone()],
        ReplicaPolicy {
            max_lag: Duration::from_secs(2),
            on_stale: OnStale::Wait(Duration::from_millis(200)),
            poll_interval: Duration::from_millis(100),
        },
    );

    let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?; // a replica
    ctx.insert_new(NewGenre { name: "Poetry".into() }).await?; // the primary
    let genres: Vec<String> = ctx.select(GENRE.name).from(GENRE).fetch().await?; // sees "Poetry"
    let _ = (titles, genres);
    Ok(())
}

#[allow(dead_code)]
async fn snippet_consistency(ctx: DslContext, cookie: Option<String>) -> rooq::Result<String> {
    // Request 1: after the write, hand the token to the client.
    ctx.insert_new(NewGenre { name: "Essays".into() }).await?;
    let token: Consistency = ctx.last_write().await?;
    let cookie_value = token.to_string(); // e.g. "16/B374D848"

    // Request 2 (maybe another server): reads wait for, or skip, replicas behind the token.
    let ctx = match cookie.as_deref().and_then(Consistency::parse) {
        Some(t) => ctx.with_consistency(t),
        None => ctx,
    };
    let _genres: Vec<String> = ctx.select(GENRE.name).from(GENRE).fetch().await?;
    Ok(cookie_value)
}

#[allow(dead_code)]
async fn snippet_routing(ctx: DslContext) -> rooq::Result<()> {
    let fresh = ctx.on_primary().fetch_by_pk(BOOK, 42).await?;
    let report: Vec<String> = ctx.on_replica().select(AUTHOR.name).from(AUTHOR).fetch().await?;
    for (lsn, lag_ms, healthy) in ctx.replica_status() {
        println!("{lsn} lag {lag_ms} ms healthy {healthy}");
    }
    let _ = (fresh, report);
    Ok(())
}

#[allow(dead_code)]
mod read_from {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "payments", read_from = "primary", lock_timeout = "1s")]
    pub struct Payment {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub amount: i64,
    }

    rooq::schema! {
        pub struct Billing;
        pg_version = 18;
        entities = [Payment];
    }
}

// ---- Poolers and shutdown ------------------------------------------------------

#[allow(dead_code)]
fn snippet_pooler() -> rooq::Result<DslContext> {
    let ctx = DslContext::connect("postgres://app:secret@pgbouncer:6432/shop")?
        .with_pooler_mode(PoolerMode::Transaction);
    Ok(ctx)
}

#[allow(dead_code)]
async fn snippet_shutdown(ctx: DslContext) -> rooq::Result<()> {
    // After the HTTP server stopped accepting requests:
    let drained = ctx.shutdown_graceful(Duration::from_secs(10)).await;
    if !drained {
        eprintln!("cancelled statements still running after 10 s");
    }
    Ok(())
}

#[allow(dead_code)]
async fn snippet_cancel(ctx: DslContext) -> rooq::Result<()> {
    let slow = tokio::time::timeout(
        Duration::from_secs(1),
        ctx.select(BOOK.title).from(BOOK).fetch(),
    )
    .await;
    if slow.is_err() {
        // The future was dropped: the server cancels the statement.
    }
    Ok(())
}

// ---- Multi-tenancy -------------------------------------------------------------

#[allow(dead_code)]
mod shared {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "projects", tenant_scoped)]
    pub struct Project {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(tenant)]
        pub tenant_id: i64,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "plans", global)]
    pub struct Plan {
        #[rooq(primary_key)]
        pub id: i64,
        pub name: String,
    }

    rooq::schema! {
        pub struct Saas;
        pg_version = 18;
        tenancy = shared(column = "tenant_id", ty = i64, setting = "app.tenant_id");
        entities = [Project, Plan];
    }

    async fn snippet_for_tenant(ctx: DslContext, tenant_id: i64) -> rooq::Result<()> {
        let t = ctx
            .with_tenant_setting(<Saas as SchemaDef>::TENANT_SETTING)
            .for_tenant(tenant_id);
        t.insert_new(NewProject { tenant_id: Defaultable::Default, name: "apollo".into() })
            .await?;
        let mine: Vec<Project> = t.select_from(PROJECT).fetch_into().await?;
        let _ = mine;
        Ok(())
    }

    async fn snippet_platform_admin(ctx: DslContext, admin_ctx: DslContext) -> rooq::Result<()> {
        let admin = ctx.as_platform_admin(admin_ctx.pool().unwrap().clone(), "alice");
        let all: Vec<Project> = admin.select_from(PROJECT).fetch_into().await?;
        let _ = all;
        Ok(())
    }

    #[test]
    fn tenant_predicate() {
        let ctx = DslContext::connect("postgres://app@localhost/saas").unwrap();
        let (sql, _) = ctx.for_tenant(1).select_from(PROJECT).render();
        assert_eq!(
            sql,
            "SELECT projects.id, projects.tenant_id, projects.name FROM public.projects \
             WHERE projects.tenant_id = current_setting('app.tenant_id')::bigint"
        );
    }
}

#[allow(dead_code)]
mod per_schema {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "notes", schema = "tenant_template")]
    pub struct Note {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub body: String,
    }

    rooq::schema! {
        pub struct PerSchema;
        pg_version = 18;
        tenancy = schema_per_tenant(template = "tenant_template", prefix = "tenant_");
        entities = [Note];
    }

    async fn snippet_schema_per_tenant(ctx: DslContext) -> rooq::Result<()> {
        let ctx = ctx.with_tenant_schemas(<PerSchema as SchemaDef>::TENANT_SCHEMAS);
        let acme = ctx.for_tenant("acme"); // tenant_template.notes -> tenant_acme.notes
        acme.insert_new(NewNote { body: "hello".into() }).await?;
        assert_eq!(acme.mapped_schema("tenant_template"), "tenant_acme");
        Ok(())
    }
}

#[allow(dead_code)]
async fn snippet_tenant_pools() -> rooq::Result<()> {
    let pools = TenantPools::new(
        |tenant| Some(format!("postgres://app:secret@db.internal/tenant_{tenant}")),
        50, // at most 50 open pools
        4,  // of 4 connections each
    );
    let ctx = pools.get("acme")?;
    let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
    let _ = (titles, pools.open());
    Ok(())
}

// ---- LISTEN / NOTIFY -----------------------------------------------------------

#[allow(dead_code)]
async fn snippet_listen(ctx: DslContext) -> rooq::Result<()> {
    let mut listener = PgListener::connect("postgres://app:secret@db.internal/shop").await?;
    listener.listen("catalog_changed").await?;
    while let Some(n) = listener.recv().await {
        println!("{} from pid {}: {}", n.channel, n.process_id, n.payload);
    }
    // Or from a context created with `connect(url)`:
    let _l = ctx.listen(&["catalog_changed", "prices_changed"]).await?;
    ctx.execute("SELECT pg_notify('catalog_changed', $1)", &[&"42"]).await?;
    Ok(())
}

#[allow(dead_code)]
mod queue {
    use std::time::Duration;

    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "emails", queue(lease = "1 minute", max_attempts = 5, notify = "emails"))]
    pub struct Email {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub recipient: String,
    }

    rooq::schema! {
        pub struct Mail;
        pg_version = 18;
        entities = [Email];
    }

    async fn snippet_worker(ctx: DslContext) -> rooq::Result<()> {
        let mut wake = ctx.listen_queue(EMAIL).await?;
        loop {
            for job in ctx.claim(EMAIL, 10).await? {
                // send job.row.recipient an email …
                ctx.complete(&job).await?;
            }
            wake.wait(Duration::from_secs(5)).await; // a NOTIFY, or poll anyway
        }
    }
}


// ---- Snippets as written in the guide (variants of the ones above) -------------

#[allow(dead_code)]
async fn snippet_derive(ctx: DslContext, tenant_id: i64, user_id: String) -> rooq::Result<()> {
    struct App {
        ctx: DslContext,
    }
    let app = App { ctx };
    let request_ctx = app.ctx.for_tenant(tenant_id).with_actor(user_id).labeled("orders.create");
    let _ = request_ctx;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_commit_unknown_doc(ctx: DslContext) -> rooq::Result<()> {
    match ctx.transaction(async |tx| { let _ = tx; /* … */ Ok(()) }).await {
        Ok(()) => {}
        Err(Error::CommitUnknown(msg)) => {
            // The transaction may or may not have committed.
            eprintln!("outcome unknown: {msg}");
        }
        Err(e) if e.is_retryable() => { /* safe to run the whole transaction again */ }
        Err(e) => return Err(e),
    }
    Ok(())
}

#[allow(dead_code)]
async fn snippet_metrics_doc(ctx: DslContext) -> rooq::Result<()> {
    use rooq::observe::Observers;

    let metrics = Metrics::new();
    let ctx = ctx.with_observer(Arc::new(Observers(vec![metrics.clone(), Arc::new(SlowLog)])));
    ctx.select_from(BOOK).fetch_into().await?;
    let body: String = metrics.render(); // serve this from your /metrics endpoint
    let _ = body;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_class_pool_doc(url: &str) -> rooq::Result<()> {
    let report_pool = DslContext::connect_with_size(url, 4)?.pool().cloned();
    let _ = report_pool;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_consistency_doc(ctx: DslContext, cookie: Option<String>) -> rooq::Result<String> {
    // Request 1: after the write, hand the token to the client.
    ctx.insert_new(NewGenre { name: "Essays".into() }).await?;
    let cookie_value = ctx.last_write().await?.to_string(); // e.g. "16/B374D848"

    // Request 2, maybe on another server: replicas behind the token are skipped.
    let ctx = match cookie.as_deref().and_then(Consistency::parse) {
        Some(token) => ctx.with_consistency(token),
        None => ctx,
    };
    let genres: Vec<String> = ctx.select(GENRE.name).from(GENRE).fetch().await?;
    let _ = genres;
    Ok(cookie_value)
}

#[allow(dead_code)]
async fn snippet_shutdown_doc(ctx: DslContext) -> rooq::Result<()> {
    if !ctx.shutdown_graceful(Duration::from_secs(10)).await {
        eprintln!("cancelled statements still running after 10 s");
    }
    Ok(())
}

#[allow(dead_code)]
async fn snippet_labels_doc(ctx: DslContext) -> rooq::Result<()> {
    let titles: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .label("catalog.list")
        .fetch()
        .await?;
    let _ = titles;
    Ok(())
}

#[allow(dead_code)]
fn snippet_connect_with() -> rooq::Result<()> {
    use rooq::ConnectOptions;

    let ctx = DslContext::connect_with(
        "postgres://app:secret@db.internal/shop",
        ConnectOptions::new()
            .max_size(32)
            .wait_timeout(Some(Duration::from_secs(5)))
            .create_timeout(Some(Duration::from_secs(3)))
            .statement_cache(512),
    )?;
    let _ = ctx;
    Ok(())
}

#[test]
fn connect_options_defaults_match_the_guide() {
    let o = rooq::ConnectOptions::new();
    assert_eq!(o.pool_size(), 16);
    assert_eq!(o.checkout_timeout(), Some(Duration::from_secs(30)));
    assert_eq!(o.statement_cache_size(), 1024);
}

// ---- Logging -------------------------------------------------------------------

#[allow(dead_code)]
fn snippet_logging(ctx: DslContext) -> DslContext {
    use rooq::logging::{LogConfig, SqlLogging};

    ctx.with_logging(
        LogConfig::new()
            .slow_statement(Some(Duration::from_millis(250)))
            .slow_checkout(Some(Duration::from_millis(50)))
            .sql(SqlLogging::Redacted)
            .max_sql_len(1024),
    )
}

#[allow(dead_code)]
async fn snippet_safe_message(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    if let Err(e) = book.store().await {
        tracing::warn!(error.message = %rooq::logging::safe_message(&e), "store failed");
    }
    Ok(())
}

#[test]
fn logging_defaults_match_the_guide() {
    use rooq::logging::{LogConfig, SqlLogging, redact_sql};

    let c = LogConfig::default();
    assert_eq!(c.sql_logging(), SqlLogging::Redacted);
    assert_eq!(c.slow_statement_threshold(), Some(Duration::from_secs(1)));
    assert_eq!(c.slow_checkout_threshold(), Some(Duration::from_millis(100)));
    assert_eq!(c.sql_len_limit(), 2048);
    assert_eq!(
        redact_sql("SELECT * FROM authors WHERE email = 'ada@example.com' AND id = $1"),
        "SELECT * FROM authors WHERE email = ? AND id = $1"
    );
}

// ---- Runnable checks of documented values --------------------------------------

#[test]
fn label_renders_a_tag() {
    let (sql, _) = rooq::select(BOOK.title).from(BOOK).label("catalog.list").render();
    assert_eq!(sql, "/* rooq:op=catalog.list */ SELECT books.title FROM public.books");
}

#[test]
fn retry_policy_defaults() {
    let p = RetryPolicy::default();
    assert_eq!(
        (p.max_attempts, p.base_delay, p.max_delay),
        (5, Duration::from_millis(20), Duration::from_secs(2))
    );
    let r = ReplicaPolicy::default();
    assert_eq!((r.max_lag, r.on_stale), (Duration::from_secs(2), OnStale::Primary));
    assert!(!Error::CommitUnknown("lost".into()).is_retryable());
}

#[test]
fn consistency_tokens() {
    let t = Consistency::parse("16/B374D848").unwrap();
    assert_eq!(t.to_string(), "16/B374D848");
}
