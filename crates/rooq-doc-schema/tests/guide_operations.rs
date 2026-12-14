//! Compile checks for the snippets of `docs/operations.md`, plus checks that
//! the SQL quoted in the guide is what Rooq renders.

#![allow(clippy::all)]

use std::time::Duration;

use rooq::prelude::*;
use rooq_doc_schema::*;

// ---- Soft delete ---------------------------------------------------------------------------

mod soft {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "accounts", soft_delete(cascade = [Account::sessions]))]
    pub struct Account {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique)]
        pub email: String,
        pub deleted_at: Option<DateTime<Utc>>,
        #[rooq(one_to_many(mapped_by = Session::account_id, orphan_removal))]
        pub sessions: Rel<Vec<Session>>,
        #[rooq(one_to_many(mapped_by = Note::account_id, orphan_removal))]
        pub notes: Rel<Vec<Note>>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "sessions", soft_delete)]
    pub struct Session {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = Account, on_delete = "cascade")]
        pub account_id: i64,
        pub deleted_at: Option<DateTime<Utc>>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "notes")]
    pub struct Note {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = Account, on_delete = "cascade")]
        pub account_id: i64,
        pub body: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "tickets", soft_delete(mode = "archive"))]
    pub struct Ticket {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
    }

    rooq::schema! {
        pub struct SoftSchema;
        pg_version = 18;
        entities   = [Account, Session, Note, Ticket];
    }
}

#[allow(dead_code)]
async fn snippet_soft_delete(ctx: DslContext) -> rooq::Result<()> {
    use soft::*;
    let account_id = 7;
    ctx.delete_by_pk(ACCOUNT, account_id).await?; // UPDATE … SET deleted_at = now()
    let live: Vec<Account> = ctx.select_from(ACCOUNT).fetch_into().await?; // deleted rows are hidden
    let all: Vec<Account> = ctx.select_from(ACCOUNT).with_deleted().fetch_into().await?;
    let gone: Vec<Account> = ctx.select_from(ACCOUNT).only_deleted().fetch_into().await?;
    ctx.restore(ACCOUNT, account_id).await?;
    ctx.hard_delete(ACCOUNT, account_id).await?; // a real DELETE
    let _ = (live, all, gone);
    Ok(())
}

#[allow(dead_code)]
async fn snippet_soft_delete_record(ctx: DslContext) -> rooq::Result<()> {
    use soft::*;
    let mut account = ctx.fetch_by_pk(ACCOUNT, 7).await?;
    account.delete().await?; // soft: deleted_at is set on the record too
    assert!(account.deleted_at.is_some());
    account.restore().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_live_children(ctx: DslContext) -> rooq::Result<()> {
    use soft::*;
    let account_id = 7;
    match ctx.delete_by_pk(ACCOUNT, account_id).await {
        Err(rooq::Error::LiveChildren { relation, count }) => {
            println!("{count} live rows in {relation}; delete them first");
        }
        other => {
            other?;
        }
    }
    Ok(())
}

// ---- Column traits -------------------------------------------------------------------------

mod stamps {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "posts", soft_delete, implements(SoftDelete, Timestamps, Versioned))]
    pub struct Post {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
        #[rooq(default = "now()")]
        pub created_at: DateTime<Utc>,
        #[rooq(default = "now()")]
        pub updated_at: DateTime<Utc>,
        pub deleted_at: Option<DateTime<Utc>>,
        #[rooq(version)]
        pub version: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "drafts", implements(Timestamps))]
    pub struct Draft {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub body: String,
        #[rooq(default = "now()")]
        pub created_at: DateTime<Utc>,
        #[rooq(timestamp)]
        pub updated_at: DateTime<Utc>,
    }

    rooq::schema! {
        pub struct StampSchema;
        pg_version = 18;
        entities   = [Post, Draft];
    }
}

/// Works for any entity that implements the traits.
#[allow(dead_code)]
async fn recently_touched<T>(ctx: &DslContext, table: T, since: DateTime<Utc>) -> rooq::Result<Vec<T::Entity>>
where
    T: Timestamps + SoftDelete,
{
    ctx.select_from(table)
        .where_(table.updated_since(since).and(table.live()))
        .fetch_into()
        .await
}

#[allow(dead_code)]
async fn snippet_traits(ctx: DslContext) -> rooq::Result<()> {
    use stamps::*;
    let since = Utc::now() - Duration::from_secs(3_600);
    let posts = recently_touched(&ctx, POST, since).await?;
    let v3: Vec<Post> = ctx.select_from(POST).where_(POST.at_version(3)).fetch_into().await?;
    let _ = (posts, v3);
    Ok(())
}

// ---- History and audit ---------------------------------------------------------------------

mod hist {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "invoices", history(mode = "system_versioned"))]
    pub struct Invoice {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub status: String,
        pub total_cents: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "payments", history(mode = "changes", retention = "90 days"))]
    pub struct Payment {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub amount_cents: i64,
        #[rooq(pii)]
        pub payer_email: String,
    }

    rooq::schema! {
        pub struct HistSchema;
        pg_version = 18;
        extensions = ["btree_gist"];
        entities   = [Invoice, Payment];
    }
}

#[allow(dead_code)]
async fn snippet_history(ctx: DslContext) -> rooq::Result<()> {
    use hist::*;
    let id = 1;
    // Name who makes the change; it lands in the history row.
    let mut inv = ctx.with_actor("user:7").fetch_by_pk(INVOICE, id).await?;
    inv.set_status("paid");
    inv.store().await?;

    // Every version, oldest first.
    for v in ctx.history(INVOICE, id).await? {
        println!("{} {:?} {:?} {}", v.op, v.valid_from, v.actor, v.row.status);
    }

    // The table as it was at a point in time.
    let yesterday = Utc::now() - Duration::from_secs(86_400);
    let then: Vec<Invoice> = ctx.select_from(INVOICE).as_of(yesterday).fetch_into().await?;

    // The period of the live rows.
    let periods = ctx.select((INVOICE.id, INVOICE.sys_period())).from(INVOICE).fetch().await?;
    let _ = (then, periods);
    Ok(())
}

#[allow(dead_code)]
async fn snippet_audit(ctx: DslContext) -> rooq::Result<()> {
    use hist::*;
    for e in ctx.audit_log(PAYMENT, 1).await? {
        println!("{} {} {:?} {:?}", e.at, e.op, e.actor, e.changed);
    }
    Ok(())
}

// ---- Outbox and events ---------------------------------------------------------------------

mod events {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders", emit_changes(topic = "shop.order"))]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub customer_id: i64,
        pub total_cents: i64,
        #[rooq(pii)]
        pub delivery_address: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "refunds", emit_changes(topic = "shop.refund", via = "trigger"))]
    pub struct Refund {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub order_id: i64,
        pub amount_cents: i64,
    }

    /// Published in the transaction that places the order.
    #[derive(DomainEvent, serde::Serialize)]
    #[rooq(topic = "shop.order_placed", key = "customer_id")]
    pub struct OrderPlaced {
        pub order_id: i64,
        pub customer_id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "shipments", emit_changes(topic = "shop.shipment", via = "logical", include_pii(recipient)))]
    pub struct Shipment {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub order_id: i64,
        #[rooq(pii)]
        pub recipient: String,
    }

    rooq::schema! {
        pub struct EventSchema;
        pg_version = 18;
        outbox     = true;
        entities   = [Order, Refund, Shipment];
    }
}

#[allow(dead_code)]
async fn snippet_publish(ctx: DslContext) -> rooq::Result<()> {
    use events::*;
    ctx.transaction(async |tx: DslContext| {
        let order = tx
            .insert_new(NewOrder { customer_id: 42, total_cents: 1999, delivery_address: "…".into() })
            .await?;
        tx.publish(&OrderPlaced { order_id: order.id, customer_id: 42 }).await?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[allow(dead_code)]
async fn send_to_broker(_topic: &str, _key: Option<&str>, _payload: &JsonValue) -> rooq::Result<()> {
    Ok(())
}

#[allow(dead_code)]
async fn snippet_relay(ctx: DslContext) -> rooq::Result<()> {
    loop {
        let report = ctx
            .relay_outbox(100, Duration::from_secs(30), async |m| {
                send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await
            })
            .await?;
        if report.published.is_empty() && report.failed.is_empty() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[allow(dead_code)]
async fn snippet_claim_outbox(ctx: DslContext) -> rooq::Result<()> {
    let batch = ctx.claim_outbox(50, Duration::from_secs(30)).await?;
    for m in &batch {
        send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await?;
    }
    ctx.ack_outbox(&batch.iter().map(|m| m.id).collect::<Vec<_>>()).await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_logical(ctx: DslContext) -> rooq::Result<()> {
    ctx.create_message_slot("rooq_events").await?;
    let report = ctx
        .relay_logical_messages("rooq_events", "analytics", 500, async |m| {
            send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await
        })
        .await?;
    println!("{} published, slot at {:?}", report.published, report.confirmed);
    Ok(())
}

// ---- Job queues ----------------------------------------------------------------------------

mod jobs {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(
        table = "email_jobs",
        queue(lease = "5 minutes", max_attempts = 5, backoff = "exponential(30s, 1h)", notify = "email_jobs")
    )]
    pub struct EmailJob {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub recipient: String,
        pub template: String,
    }

    rooq::schema! {
        pub struct JobSchema;
        pg_version = 18;
        entities   = [EmailJob];
    }
}

#[allow(dead_code)]
async fn send_email(_job: &jobs::EmailJob) -> Result<(), String> {
    Ok(())
}

#[allow(dead_code)]
async fn snippet_enqueue(ctx: DslContext) -> rooq::Result<()> {
    use jobs::*;
    ctx.enqueue(NewEmailJob { recipient: "ada@example.com".into(), template: "welcome".into() })
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_worker(ctx: DslContext) -> rooq::Result<()> {
    use jobs::*;
    let mut listener = ctx.listen_queue(EMAIL_JOB).await?;
    loop {
        for job in ctx.claim(EMAIL_JOB, 10).await? {
            match send_email(&job.row).await {
                Ok(()) => ctx.complete(&job).await?,
                Err(e) => ctx.fail(&job, &e).await?,
            };
        }
        // Woken by NOTIFY, or after 5 seconds to poll anyway.
        listener.wait(Duration::from_secs(5)).await;
    }
}

// ---- Retention -----------------------------------------------------------------------------

mod keep {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "page_views", retention(keep = "30 days", by = viewed_at))]
    pub struct PageView {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub path: String,
        pub viewed_at: DateTime<Utc>,
    }

    rooq::schema! {
        pub struct KeepSchema;
        pg_version = 18;
        entities   = [PageView];
    }
}

#[allow(dead_code)]
async fn snippet_retention(ctx: DslContext) -> rooq::Result<()> {
    use keep::*;
    let deleted = ctx
        .with_retention_lag_limit(Duration::from_secs(2))
        .enforce_retention(PAGE_VIEW, 5_000)
        .await?;
    println!("{deleted} page views expired");
    Ok(())
}

// ---- Partitions ----------------------------------------------------------------------------

mod parts {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(
        table = "events",
        partition_by = "range (created_at)",
        partitions(interval = "1 month", premake = 2, retention = "12 months", on_expire = "drop")
    )]
    pub struct Event {
        #[rooq(primary_key)]
        pub id: i64,
        #[rooq(primary_key)]
        pub created_at: DateTime<Utc>,
        pub kind: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "shards", partition_by = "hash (id)", partitions(modulus = 4))]
    pub struct Shard {
        #[rooq(primary_key)]
        pub id: i64,
        pub value: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(
        table = "clicks",
        partition_by = "range (at)",
        partitions(interval = "1 month", external, require_key_filter)
    )]
    pub struct Click {
        #[rooq(primary_key)]
        pub id: i64,
        #[rooq(primary_key)]
        pub at: DateTime<Utc>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "logs", partition_by = "range (logged_at)")]
    pub struct Log {
        #[rooq(primary_key)]
        pub id: i64,
        #[rooq(primary_key)]
        pub logged_at: DateTime<Utc>,
        pub line: String,
    }

    rooq::schema! {
        pub struct PartSchema;
        pg_version = 18;
        entities   = [Event, Shard, Click, Log];
        partitions = [Log in logs_2026 for "VALUES FROM ('2026-01-01') TO ('2027-01-01')"];
    }
}

#[allow(dead_code)]
async fn snippet_partitions(ctx: DslContext) -> rooq::Result<()> {
    use parts::*;
    let report = ctx.maintain_partitions(EVENT).await?;
    println!("created {:?}, detached {:?}, dropped {:?}", report.created, report.detached, report.dropped);
    Ok(())
}

#[allow(dead_code)]
async fn snippet_key_filter(ctx: DslContext) -> rooq::Result<()> {
    use parts::*;
    let since = Utc::now() - Duration::from_secs(3_600);
    // Without a filter on `at`, this fails with Error::MissingPartitionKey.
    let recent: Vec<Click> = ctx.select_from(CLICK).where_(CLICK.at.ge(since)).fetch_into().await?;
    let _ = recent;
    Ok(())
}

// ---- Locks ---------------------------------------------------------------------------------

/// Only one instance runs the nightly report.
#[derive(AdvisoryLock)]
#[rooq(key = "nightly-report")]
pub struct NightlyReport;

#[allow(dead_code)]
async fn snippet_tx_locks(ctx: DslContext) -> rooq::Result<()> {
    ctx.transaction(async |tx: DslContext| {
        if !tx.try_lock(&NightlyReport).await? {
            return Ok(()); // another instance is running it
        }
        tx.lock(&Book::lock(42)).await?; // one book, by key
        let mut book = tx.fetch_for_update(BOOK, 42).await?; // SELECT … FOR UPDATE
        book.set_price(Decimal::new(1999, 2));
        book.store().await?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_session_lock(ctx: DslContext) -> rooq::Result<()> {
    if let Some(lock) = ctx.try_lock_session(&NightlyReport).await? {
        // … several transactions …
        lock.release().await?;
    }
    for l in ctx.locks(&["nightly-report".to_string()]).await? {
        println!("{:?} pid {} granted {}", l.name, l.pid, l.granted);
    }
    Ok(())
}

// ---- Counting, durability, plans -----------------------------------------------------------

#[allow(dead_code)]
async fn snippet_count(ctx: DslContext) -> rooq::Result<()> {
    let q = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Published));
    let n = ctx.count(&q, Count::Auto { exact_below: 10_000 }).await?;
    if n.is_estimate() {
        println!("about {} books", n.value());
    } else {
        println!("{} books", n.value());
    }
    Ok(())
}

mod metrics {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "page_hits", durability = "relaxed")]
    pub struct PageHit {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub path: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "tickets")]
    pub struct Ticket {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(skewed)]
        pub status: String,
    }

    rooq::schema! {
        pub struct MetricSchema;
        pg_version = 18;
        entities   = [PageHit, Ticket];
    }
}

#[allow(dead_code)]
async fn snippet_durability(ctx: DslContext) -> rooq::Result<()> {
    use metrics::*;
    // Writes only `durability = "relaxed"` entities: commits with synchronous_commit = off.
    ctx.insert_new(NewPageHit { path: "/".into() }).await?;
    // Explicitly, for one context.
    let fast = ctx.with_durability(Durability::Relaxed);
    fast.insert_new(NewPageHit { path: "/about".into() }).await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_plans(ctx: DslContext) -> rooq::Result<()> {
    use metrics::*;
    // A filter on a skewed column runs with plan_cache_mode = force_custom_plan.
    let open: Vec<Ticket> = ctx.select_from(TICKET).where_(TICKET.status.eq("open")).fetch_into().await?;
    // Or choose for a whole context (and inside transactions).
    let custom = ctx.with_plan(PlanMode::Custom);
    let _ = (open, custom);
    Ok(())
}

// ---- Health and advice ---------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_doctor(ctx: DslContext) -> rooq::Result<()> {
    let findings = ctx.doctor().await?;
    print!("{}", rooq::ops::render_findings(&findings));
    if findings.iter().any(|f| f.severity == rooq::Severity::Error) {
        std::process::exit(1);
    }
    Ok(())
}

#[allow(dead_code)]
async fn snippet_advise(ctx: DslContext) -> rooq::Result<()> {
    let recorder = rooq::QueryRecorder::new();
    let app = ctx.with_observer(recorder.clone());
    // … run the workload through `app` …
    let _ = app.select_from(BOOK).where_(BOOK.title.eq("Dune")).fetch_into().await?;
    let advice = ctx.advise_queries(&recorder.shapes(), 10_000).await?;
    let from_stats = ctx.advise_from_stat_statements(50, 10_000).await?;
    for f in advice.iter().chain(&from_stats) {
        println!("{f}");
    }
    Ok(())
}

// ---- The SQL quoted in the guide -----------------------------------------------------------

fn ddl<S: SchemaDef>() -> String {
    rooq::schema::ddl::render_schema(&S::model(), false)
}

fn contains_all(text: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !text.contains(**n)).collect();
    assert!(missing.is_empty(), "missing {missing:#?} in\n{text}");
}

#[test]
fn soft_delete_sql() {
    contains_all(
        &ddl::<soft::SoftSchema>(),
        &[
            "CREATE UNIQUE INDEX accounts_email_key ON public.accounts (email) WHERE (deleted_at IS NULL);",
            "CREATE TABLE public.tickets_archive (\n    id          bigint NOT NULL,\n    title       text NOT NULL,\n    archived_at timestamptz NOT NULL DEFAULT now(),",
        ],
    );
    let ctx = DslContext::connect("postgres://localhost/doc").unwrap();
    let cols = "SELECT accounts.id, accounts.email, accounts.deleted_at FROM public.accounts";
    assert_eq!(ctx.select_from(soft::ACCOUNT).render().0, format!("{cols} WHERE accounts.deleted_at IS NULL"));
    assert_eq!(ctx.select_from(soft::ACCOUNT).with_deleted().render().0, cols);
    assert_eq!(
        ctx.select_from(soft::ACCOUNT).only_deleted().render().0,
        format!("{cols} WHERE accounts.deleted_at IS NOT NULL")
    );
}

#[test]
fn version_columns_sql() {
    contains_all(&ddl::<stamps::StampSchema>(), &["version    bigint NOT NULL DEFAULT 0,"]);
    contains_all(&ddl::<stamps::StampSchema>(), &["updated_at timestamptz NOT NULL DEFAULT now(),"]);
}

#[test]
fn history_sql() {
    contains_all(
        &ddl::<hist::HistSchema>(),
        &[
            "sys_period  tstzrange NOT NULL DEFAULT tstzrange(now(), NULL::timestamp with time zone),",
            "CREATE TABLE public.invoices_history (\n    id          bigint NOT NULL,\n    status      text NOT NULL,\n    total_cents bigint NOT NULL,\n    sys_period  tstzrange NOT NULL,\n    txid        xid8 NOT NULL,\n    actor       text,\n    op          \"char\" NOT NULL\n);",
            "CREATE INDEX invoices_history_period_idx ON public.invoices_history USING gist (id, sys_period);",
            "CREATE TRIGGER invoices_history_upd AFTER UPDATE ON public.invoices REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION public.invoices_history_upd();",
            "CREATE TRIGGER invoices_history_del AFTER DELETE ON public.invoices",
            "CREATE TRIGGER invoices_sys_period BEFORE UPDATE ON public.invoices",
            "CREATE TABLE public.rooq_audit (\n    id         bigint GENERATED ALWAYS AS IDENTITY,\n    at         timestamptz NOT NULL DEFAULT now(),\n    table_name text NOT NULL,\n    op         \"char\" NOT NULL,\n    row_key    jsonb NOT NULL,\n    changed    jsonb,\n    actor      text,\n    txid       xid8 NOT NULL,",
            "current_setting('app.actor', true)",
            "(to_jsonb(n) - '{payer_email}'::text[])",
        ],
    );
    let ctx = DslContext::connect("postgres://localhost/doc").unwrap();
    assert_eq!(
        ctx.select_from(hist::INVOICE).as_of(Utc::now()).render().0,
        "SELECT invoices.id, invoices.status, invoices.total_cents FROM (SELECT id, status, total_cents FROM public.invoices WHERE sys_period @> $1::timestamptz UNION ALL SELECT id, status, total_cents FROM public.invoices_history WHERE sys_period @> $1::timestamptz) AS invoices"
    );
}

#[test]
fn outbox_sql() {
    let d = ddl::<events::EventSchema>();
    contains_all(
        &d,
        &[
            "CREATE TABLE public.rooq_outbox (\n    id           uuid NOT NULL DEFAULT uuidv7(),\n    topic        text NOT NULL,\n    key          text,\n    payload      jsonb NOT NULL,\n    headers      jsonb NOT NULL DEFAULT '{}'::jsonb,\n    created_at   timestamptz NOT NULL DEFAULT now(),\n    locked_until timestamptz,\n    attempts     integer NOT NULL DEFAULT 0,",
            "SELECT 'shop.refund', n.id::text, jsonb_build_object('op', 'insert', 'before', NULL, 'after', to_jsonb(n)) FROM new_rows AS n;",
            "CREATE TRIGGER refunds_changes_ins AFTER INSERT ON public.refunds",
        ],
    );
    // Rooq writes order events itself: no triggers on orders.
    assert!(!d.contains("orders_changes"), "{d}");
}

#[test]
fn queue_sql() {
    contains_all(
        &ddl::<jobs::JobSchema>(),
        &[
            "    run_at       timestamptz NOT NULL DEFAULT now(),\n    attempts     integer NOT NULL DEFAULT 0,\n    locked_until timestamptz,\n    last_error   text,",
            "CREATE TABLE public.email_jobs_dead (",
            "    failed_at    timestamptz NOT NULL DEFAULT now(),",
            "CREATE INDEX email_jobs_run_at_idx ON public.email_jobs (run_at);",
            ") WITH (autovacuum_vacuum_cost_delay = 0, autovacuum_vacuum_scale_factor = 0.01, fillfactor = 70);",
        ],
    );
}

#[test]
fn partitions_sql() {
    contains_all(
        &ddl::<parts::PartSchema>(),
        &[
            ") PARTITION BY range (created_at);",
            "PARTITION OF public.events FOR VALUES FROM (",
            "CREATE TABLE public.shards_p3 PARTITION OF public.shards FOR VALUES WITH (MODULUS 4, REMAINDER 3);",
            "CREATE TABLE public.logs_2026 PARTITION OF public.logs FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');",
        ],
    );
    // Three initial partitions: the current month and `premake = 2` more.
    assert_eq!(ddl::<parts::PartSchema>().matches("PARTITION OF public.events").count(), 3);
    // External partitions are created by someone else.
    assert!(!ddl::<parts::PartSchema>().contains("PARTITION OF public.clicks"));
}

#[test]
fn label_sql() {
    let ctx = DslContext::connect("postgres://localhost/doc").unwrap();
    let (sql, _) = ctx.select_from(GENRE).label("list_genres").render();
    assert_eq!(sql, "/* rooq:op=list_genres */ SELECT genres.id, genres.name FROM public.genres");
    assert_eq!(NightlyReport.lock_key(), "nightly-report");
    assert_eq!(Book::lock(42).lock_key(), "public.books:42");
}
