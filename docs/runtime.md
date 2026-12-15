# The runtime: `DslContext`

Every query, record and transaction in Rooq runs through a
[`DslContext`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html): a connection pool plus the
settings that apply to the statements it sends. This guide covers what you configure on a context
in a production service: connecting, transactions and retries, idempotency keys, statement labels
and tracing, structured logging, observers and metrics, workload classes, read replicas, connection poolers, shutdown,
multi-tenancy and `LISTEN`/`NOTIFY`.

The examples use the bookstore schema (`Author`, `Book`, `Genre`) from the other guides. Features
that need extra declarations show them next to the example.

## Contents

- [Connecting](#connecting)
- [Contexts are cheap to derive](#contexts-are-cheap-to-derive)
- [Plain SQL](#plain-sql)
- [Transactions and savepoints](#transactions-and-savepoints)
- [Retries and `CommitUnknown`](#retries-and-commitunknown)
- [Idempotency keys](#idempotency-keys)
- [Transaction-local settings](#transaction-local-settings)
- [Labels and tracing](#labels-and-tracing)
- [Logging](#logging)
- [Observers, metrics and slow queries](#observers-metrics-and-slow-queries)
- [Workload classes](#workload-classes)
- [Read replicas](#read-replicas)
- [Connection poolers](#connection-poolers)
- [Cancellation and graceful shutdown](#cancellation-and-graceful-shutdown)
- [Multi-tenancy](#multi-tenancy)
- [LISTEN and NOTIFY](#listen-and-notify)
- [Limitations](#limitations)

## Connecting

[`DslContext::connect`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.connect)
creates a pool of up to 16 connections for a `postgres://` URL.
[`connect_with_size`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.connect_with_size)
sets the pool size yourself. Neither call opens a connection: the pool connects on first use, so a
wrong password shows up on the first query, not here.

```rust,ignore
use rooq::prelude::*;

let ctx = DslContext::connect("postgres://app:secret@db.internal:5432/shop")?;
let small = DslContext::connect_with_size("postgres://app:secret@db.internal/shop", 4)?;
```

[`connect_with`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.connect_with)
takes [`ConnectOptions`](https://docs.rs/rooq/latest/rooq/struct.ConnectOptions.html) for the rest
of the pool:

```rust,ignore
use std::time::Duration;
use rooq::ConnectOptions;

let ctx = DslContext::connect_with(
    "postgres://app:secret@db.internal/shop",
    ConnectOptions::new()
        .max_size(32)                                  // default 16
        .wait_timeout(Some(Duration::from_secs(5)))    // default 30 s
        .create_timeout(Some(Duration::from_secs(3)))  // default 10 s
        .statement_cache(512),                         // default 1024 per connection
)?;
```

| Option | Default | What happens at the limit |
|---|---|---|
| `max_size` | 16 | Checkouts wait for a connection to come back. |
| `wait_timeout` | 30 s | The checkout fails with `Error::Pool` (retryable) instead of waiting forever, and `rooq.pool.checkout_failed` is logged. |
| `create_timeout` | 10 s | Opening a connection fails with `Error::Pool`. |
| `recycle_timeout` | 5 s | The returned connection is dropped and a new one opened. |
| `statement_cache` | 1024 | The connection's prepared statements are cleared, and the ones in use are prepared again on their next run. |

The statement cache limit bounds memory on both sides: every prepared statement also lives in the
server process behind its connection. SQL built from data (labels, schema-per-tenant schemas,
varying `IN` lists) would otherwise grow it for as long as the connection lives.

The URL is parsed by `tokio-postgres`, so every option it understands works, including several
hosts. With `target_session_attrs=read-write` the pool connects to whichever host accepts writes,
which is how a client follows a failover:

```rust,ignore
let ctx = DslContext::connect(
    "postgres://app:secret@db-a,db-b,db-c/shop?target_session_attrs=read-write",
)?;
```

### Warm connections

Entities marked `#[rooq(warm)]` can have their fetch-by-key and delete statements prepared on every
new connection, all pipelined in one round trip, so the first request on a fresh connection doesn't
pay for parsing and planning.
[`connect_warm`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.connect_warm)
takes the schema's entities and prepares the statements of the `warm` ones:

```rust,ignore
let ctx = DslContext::connect_warm(
    "postgres://app:secret@db.internal/shop",
    16,
    <AppSchema as SchemaDef>::entities(),
)?;
```

### Your own pool (TLS, timeouts)

`connect`, `connect_with` and the others open plain (non-TLS) connections. For TLS or other pool
settings, build a `deadpool_postgres::Pool` (deadpool-postgres 0.14) with the TLS
connector you use, and wrap it with
[`DslContext::new`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.new). A context
created this way doesn't know its URL
([`database_url`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.database_url)
returns `None`), so features that open a separate connection from the URL, such as
[`ctx.listen`](#listen-and-notify), need the URL passed explicitly.

## Contexts are cheap to derive

`DslContext` is `Clone`, and cloning it doesn't copy the pool. Every configuration method
(`with_setting`, `for_tenant`, `labeled`, `class`, `with_replicas`, …) returns a new context that
shares the pool and adds one thing. Create one root context at startup, keep it in your application
state, and derive per-request contexts from it:

```rust,ignore
let request_ctx = app.ctx.for_tenant(tenant_id).with_actor(user_id).labeled("orders.create");
```

## Plain SQL

The DSL covers most queries, and the context runs plain SQL too:
[`query`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.query) returns rows,
[`execute`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.execute) returns the
number of affected rows, and
[`batch_execute`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.batch_execute)
runs one or more statements without parameters. All of them get the context's settings, labels and
tenant mapping.

```rust,ignore
let rows = ctx.query("SELECT title FROM books WHERE price < $1", &[&Decimal::new(1000, 2)]).await?;
let titles: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
let n = ctx.execute("UPDATE books SET tags = '{}' WHERE tags IS NULL", &[]).await?;
ctx.batch_execute("ANALYZE books; ANALYZE authors").await?;
```

[`with_connection`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_connection)
hands you a dedicated pooled `tokio_postgres::Client` outside any transaction, for the rare
statement that needs a whole session.

## Transactions and savepoints

[`transaction`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.transaction) runs an
async closure in a transaction. It commits when the closure returns `Ok` and rolls back when it
returns `Err`. The closure receives a transaction context: use it, not the outer `ctx`, for every
statement that belongs to the transaction.

```rust,ignore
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
```

```sql
BEGIN;
-- SELECT set_config($1, $2, true), …   (only when the context has settings)
INSERT INTO public.authors (name, email) VALUES ($1, $2) RETURNING …;
UPDATE public.books SET author_id = $1 WHERE books.isbn = $2;
COMMIT;
```

Calling `transaction` on a transaction context opens a savepoint. An error inside it rolls back to
the savepoint, and the outer transaction carries on:

```rust,ignore
ctx.transaction(async |tx| {
    tx.insert_new(NewGenre { name: "Science fiction".into() }).await?;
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
```

```sql
BEGIN;
INSERT INTO public.genres …;
SAVEPOINT rooq_sp_1;
INSERT INTO public.genres …;          -- fails: unique violation
ROLLBACK TO SAVEPOINT rooq_sp_1;
COMMIT;                               -- the first genre is kept
```

Records fetched inside the closure are bound to the transaction's connection, so `store()`,
`refresh()` and `delete()` on them run in the transaction. Store them before the closure returns:

```rust,ignore
ctx.transaction(async |tx| {
    let mut book = tx.fetch_by_pk(BOOK, 42).await?;
    book.set_status(BookStatus::Published);
    book.store().await?; // runs on the transaction's connection
    Ok(())
})
.await?;
```

If the future returned by `transaction` is dropped before it completes (a request timeout, a
cancelled task), the running statement is cancelled on the server and the transaction is rolled back
before its connection returns to the pool. See
[Cancellation and graceful shutdown](#cancellation-and-graceful-shutdown).

## Retries and `CommitUnknown`

Some failures mean "run the whole transaction again": serialization failures (`40001`) under
`REPEATABLE READ` or `SERIALIZABLE`, deadlocks (`40P01`), and a connection lost before `COMMIT` was
sent. [`Error::is_retryable`](https://docs.rs/rooq/latest/rooq/enum.Error.html#method.is_retryable)
recognises them.
[`transaction_retry`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.transaction_retry)
runs a transaction and repeats it while it fails with a retryable error, with exponential backoff
from a [`RetryPolicy`](https://docs.rs/rooq/latest/rooq/struct.RetryPolicy.html):

```rust,ignore
use std::time::Duration;
use rooq::RetryPolicy;

let policy = RetryPolicy {
    max_attempts: 5,                       // attempts in all, the first included
    base_delay: Duration::from_millis(20), // doubled after each attempt …
    max_delay: Duration::from_secs(2),     // … up to this
};
let ctx = ctx.with_setting("default_transaction_isolation", "serializable");
let total: Decimal = ctx
    .transaction_retry(policy, async |tx| {
        let prices: Vec<Decimal> = tx.select(BOOK.price).from(BOOK).fetch().await?;
        Ok(prices.into_iter().sum())
    })
    .await?;
```

`RetryPolicy::default()` is exactly the policy above. The closure may run several times, so it must
not have side effects outside the database that can't be repeated.

There is one failure no retry can fix: the connection drops while `COMMIT` is in flight. The server
may or may not have committed, and the client can't tell. Rooq reports this as
[`Error::CommitUnknown`](https://docs.rs/rooq/latest/rooq/enum.Error.html#variant.CommitUnknown),
which is deliberately *not* retryable: running a non-idempotent transaction again could apply it
twice. Check the outcome yourself, or make the transaction idempotent with an
[idempotency key](#idempotency-keys).

```rust,ignore
use rooq::Error;

match ctx.transaction(async |tx| { /* … */ Ok(()) }).await {
    Ok(()) => {}
    Err(Error::CommitUnknown(msg)) => {
        // The transaction may or may not have committed.
        eprintln!("outcome unknown: {msg}");
    }
    Err(e) if e.is_retryable() => { /* safe to run the whole transaction again */ }
    Err(e) => return Err(e),
}
```

`Error` has more helpers for classifying failures:
[`sqlstate`](https://docs.rs/rooq/latest/rooq/enum.Error.html#method.sqlstate),
[`constraint`](https://docs.rs/rooq/latest/rooq/enum.Error.html#method.constraint),
[`is_unique_violation`](https://docs.rs/rooq/latest/rooq/enum.Error.html#method.is_unique_violation)
and
[`is_connection_lost`](https://docs.rs/rooq/latest/rooq/enum.Error.html#method.is_connection_lost)
(closed connection, server shutdown `57P01`–`57P03`, connection failures `08000`/`08003`/`08006`, or
a pool error).

## Idempotency keys

An idempotency key makes a transaction run at most once, however often the client retries. Declare
the key table in `schema!`:

```rust,ignore
rooq::schema! {
    pub struct AppSchema;
    pg_version  = 18;
    idempotency = true;   // adds public.rooq_idempotency (key, result, created_at)
    entities    = [Order];
}
```

[`idempotent`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.idempotent) runs the
closure in a transaction and stores the key and the closure's result (as JSON) in the same
transaction. A later call with the same key returns the stored result without running the closure:

```rust,ignore
// `request_id` comes from the client, e.g. an `Idempotency-Key` header.
let order_id: i64 = ctx
    .idempotent(request_id, async |tx| {
        let order = tx.insert_new(NewOrder { customer: "c-17".into(), total: 4200 }).await?;
        Ok(order.id)
    })
    .await?;
```

```sql
BEGIN;
INSERT INTO public.rooq_idempotency (key) VALUES ($1) ON CONFLICT (key) DO NOTHING;
-- inserted: run the closure, then
UPDATE public.rooq_idempotency SET result = $2 WHERE key = $1;
COMMIT;
-- already there: SELECT result FROM public.rooq_idempotency WHERE key = $1
```

The result type must implement `Serialize` and `Deserialize`. A concurrent call with the same key
waits on the key's row until the first transaction finishes, then returns its result.

Because the key commits together with the work, an idempotent transaction can be retried after
`CommitUnknown`.
[`idempotent_retry`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.idempotent_retry)
does that for you: it retries retryable errors *and* `CommitUnknown`, and if the first attempt did
commit, the retry returns its result.

```rust,ignore
let order_id: i64 = ctx
    .idempotent_retry("req-7f9c2ba4", RetryPolicy::default(), async |tx| {
        let order = tx.insert_new(NewOrder { customer: "c-17".into(), total: 4200 }).await?;
        Ok(order.id)
    })
    .await?;

// A nightly job removes old keys.
ctx.prune_idempotency(Duration::from_secs(7 * 24 * 3600)).await?;
```

Keys are scoped to the context's tenant (see [Multi-tenancy](#multi-tenancy)): the same key used by
two tenants is two keys, and one tenant never receives another tenant's stored result. The stored
form is `g:<key>` without a tenant and `t<len>:<tenant>:<key>` with one.

## Transaction-local settings

[`with_setting`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_setting)
returns a context whose transactions start with `set_config(name, value, true)`. A statement run
outside an explicit transaction is wrapped in a short transaction of its own, so the setting applies
to it too.

```rust,ignore
let ctx = ctx.with_setting("statement_timeout", "5s");
let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
```

```sql
BEGIN;
SELECT set_config($1, $2, true);    -- 'statement_timeout', '5s'
SELECT books.title FROM public.books;
COMMIT;
```

The four statements go out pipelined, in one network round trip, so a statement with settings costs
about as much as one without. The statement is prepared before `BEGIN` is sent, so it can't run
after the `COMMIT`. When a step fails, PostgreSQL refuses the rest of the transaction and the
`COMMIT` rolls it back, and the first error is returned: a refused setting reports the setting's
error, not `current transaction is aborted`. Explicit transactions send `BEGIN` and their settings
together the same way.

The third argument `true` makes the value transaction-local: it ends with the transaction, so a
pooled connection never carries one request's tenant, actor or timeout into the next request, and
the mechanism works behind transaction-mode poolers. Tenants, actors, workload classes,
[durability and plan modes](operations.md), and trace ids are all built on these settings.
[`settings`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.settings) lists them and
[`without_setting`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.without_setting)
removes one.

## Labels and tracing

A label tags SQL with a comment, so a statement in `pg_stat_activity`, the server log or a slow-query
report points back to the code that sent it.

[`.label(…)`](https://docs.rs/rooq/latest/rooq/struct.Select.html#method.label) tags one query:

```rust,ignore
let titles: Vec<String> = ctx
    .select(BOOK.title)
    .from(BOOK)
    .label("catalog.list")
    .fetch()
    .await?;
```

```sql
/* rooq:op=catalog.list */ SELECT books.title FROM public.books
```

[`ctx.labeled(…)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.labeled) tags
every statement of the returned context, and adds the caller's file and line (captured with
`#[track_caller]`).
[`ctx.here()`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.here) adds only the
call site:

```rust,ignore
let checkout = ctx.labeled("checkout");
checkout.fetch_by_pk(BOOK, 42).await?;
ctx.here().select_from(AUTHOR).fetch_into().await?;
```

```sql
/* rooq:op=checkout,src=src/orders.rs:88 */ SELECT … FROM public.books WHERE …
/* rooq:src=src/orders.rs:90 */ SELECT … FROM public.authors
```

Labels are filtered to letters, digits and `_ - . : / = ,` and cut at 120 characters. Use stable
values (an operation name, not a user id), so each call site stays a single prepared statement.
`pg_stat_statements` ignores the comment when it groups statements.

[`with_trace`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_trace) puts a
W3C `traceparent` (or any trace id) into `application_name` as `<app>/<traceparent>`, truncated to
PostgreSQL's 63 bytes. The id then shows in `pg_stat_activity` and, with `%a` in
`log_line_prefix`, in every server log line of the request:

```rust,ignore
let ctx = ctx.with_trace("api", traceparent);
ctx.fetch_by_pk(BOOK, 42).await?;
```

## Logging

Rooq logs through the [`tracing`](https://docs.rs/tracing) crate. Install any subscriber in the
application (text or JSON output from `tracing-subscriber`, `tracing-opentelemetry`, a vendor
layer) and Rooq's spans and events go there. Without a subscriber nothing is recorded, and a
disabled level costs one atomic load.

```rust,ignore
// main.rs: JSON lines, with Rooq's statements at DEBUG and the rest at INFO.
tracing_subscriber::fmt()
    .json()
    .with_env_filter("info,rooq::query=debug")
    .init();
```

| Target | Spans | Events |
|---|---|---|
| `rooq::query` | `rooq.query` (INFO), one per statement | `rooq.query.finished` (DEBUG), `rooq.query.slow` (WARN), `rooq.query.failed` |
| `rooq::transaction` | `rooq.transaction` (INFO), one per top-level transaction | `rooq.transaction.committed`, `.rolled_back`, `.cancelled` (DEBUG), `.commit_unknown` (ERROR), `rooq.savepoint.*` (TRACE) |
| `rooq::pool` | | `rooq.pool.checkout` (TRACE), `rooq.pool.checkout_slow` (WARN), `rooq.pool.checkout_failed` (ERROR) |
| `rooq::batch` | | `rooq.batch.finished` (TRACE), `rooq.batch.failed` (WARN): `batch_execute`, `BEGIN`, `COMMIT`, … |
| `rooq::migrate` | | `rooq.migration.applied`, `.reverted` (INFO), `.lock_retry` (WARN), `.failed` (ERROR), `rooq.migrations.done` (INFO) |

A failed statement is logged at `ERROR` when the connection or the pool failed, at `INFO` for
constraint violations (SQLSTATE class `23`) and serialization failures or deadlocks (class `40`),
which applications usually handle, and at `WARN` otherwise.

Spans use the OpenTelemetry database conventions (`db.system.name`, `db.operation.name`,
`db.query.text`, `db.response.status_code`, `error.type`, `otel.name`, `otel.kind`,
`otel.status_code`), so `tracing-opentelemetry` exports them as client spans of the request that
sent them. Rooq adds `rooq.label`, `rooq.class`, `rooq.route` (`primary` or `replica`), `rooq.src`
(the call site of `labeled` / `here`), `rooq.rows` and `duration_ms`. Events carry the same fields,
so a filter that drops spans still gets complete lines:

```json
{"level":"WARN","target":"rooq::query","fields":{"message":"slow {db.operation.name} {rooq.label}: {duration_ms} ms (threshold {threshold_ms} ms)","db.operation.name":"SELECT","db.query.text":"/* rooq:op=catalog.list */ SELECT books.title FROM public.books WHERE books.status = $1","rooq.label":"catalog.list","rooq.class":"default","rooq.route":"replica","rooq.rows":1200,"duration_ms":1534.2,"threshold_ms":1000.0}}
```

[`with_logging`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_logging)
sets what Rooq puts in the log, for the context and everything derived from it:

```rust,ignore
use std::time::Duration;
use rooq::logging::{LogConfig, SqlLogging};

let ctx = ctx.with_logging(
    LogConfig::new()
        .slow_statement(Some(Duration::from_millis(250))) // default 1 s; None turns it off
        .slow_checkout(Some(Duration::from_millis(50)))   // default 100 ms
        .sql(SqlLogging::Redacted)                        // the default; also Off and Full
        .max_sql_len(1024),                               // default 2048 characters
);
```

### What stays out of the log

- **Parameter values.** Rooq binds every value as a parameter, and parameters are never recorded.
- **Literals in SQL text.** With the default `SqlLogging::Redacted`, string, numeric and
  dollar-quoted literals in the SQL become `?`
  ([`redact_sql`](https://docs.rs/rooq/latest/rooq/logging/fn.redact_sql.html)), so values written
  into raw SQL or DDL stay out too. `SqlLogging::Full` keeps them; `SqlLogging::Off` logs no SQL.
- **Error details.** PostgreSQL copies row values into the DETAIL of constraint errors
  (`Key (email)=(ada@example.com) already exists`) and into the message of others
  (`invalid input syntax for type integer: "…"`, or whatever a `RAISE EXCEPTION` says). Logs never
  carry DETAIL, HINT or WHERE, and keep the server's message only for SQLSTATEs whose message holds
  nothing but names (constraint, lock, permission, missing-object and connection errors). Any
  other error is logged as its SQLSTATE class (`data exception (SQLSTATE 22P02; column isbn)`).
  Free text in Rooq's own errors (converter and `Unsupported` messages, idempotency keys) is left
  out the same way. Use
  [`safe_message`](https://docs.rs/rooq/latest/rooq/logging/fn.safe_message.html) to log Rooq
  errors the same way in your own code:

  ```rust,ignore
  if let Err(e) = book.store().await {
      tracing::warn!(error.message = %rooq::logging::safe_message(&e), "store failed");
  }
  ```

- **Tenant ids, actors and other transaction settings.**

Logging and [observers](#observers-metrics-and-slow-queries) are independent: logging needs no
observer, and an observer sees the full SQL and error as before.

## Observers, metrics and slow queries

A [`QueryObserver`](https://docs.rs/rooq/latest/rooq/trait.QueryObserver.html) receives Rooq's
runtime signals. Every method has an empty default, so implement only what you need:

| Method | Called with |
|---|---|
| `on_query` | a [`QueryEvent`](https://docs.rs/rooq/latest/rooq/struct.QueryEvent.html): SQL as sent, label, workload class, duration, rows, error, `"primary"` or `"replica"` |
| `on_pool_wait` | how long a checkout waited for a pooled connection |
| `on_statement_cache` | whether the statement was already prepared on its connection |
| `on_batch` | rows written by one batch insert or save, per entity |
| `on_route` | where a read was routed (`"primary"` or `"replica"`) |
| `on_slow_plan` | the generic plan of a statement slower than the threshold |

```rust,ignore
use std::sync::Arc;
use std::time::Duration;
use rooq::{QueryEvent, QueryObserver};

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

let ctx = ctx
    .with_observer(Arc::new(SlowLog))
    .with_slow_query_plans(Duration::from_millis(500));
```

[`with_observer`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_observer)
covers the context and everything derived from it: clones, transactions and classes.
[`with_slow_query_plans`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_slow_query_plans)
(call it after `with_observer`) explains every statement slower than the threshold with
`EXPLAIN (GENERIC_PLAN)` (PostgreSQL 16+). The generic plan needs no parameter values, so nothing is
run twice and no data reaches the log.

[`Metrics`](https://docs.rs/rooq/latest/rooq/struct.Metrics.html) is a ready observer that keeps
Prometheus histograms and counters and renders the text exposition format.
[`Observers`](https://docs.rs/rooq/latest/rooq/observe/struct.Observers.html) fans signals out to
several observers:

```rust,ignore
use rooq::Metrics;
use rooq::observe::Observers;

let metrics = Metrics::new();
let ctx = ctx.with_observer(Arc::new(Observers(vec![metrics.clone(), Arc::new(SlowLog)])));
// …
let body: String = metrics.render(); // serve this from your /metrics endpoint
```

| Metric | Type | Labels |
|---|---|---|
| `rooq_query_duration_seconds` | histogram | `op` (the label), `class`, `route` |
| `rooq_query_errors_total` | counter | `op`, `sqlstate` |
| `rooq_pool_wait_seconds` | histogram | |
| `rooq_statement_cache_total` | counter | `result` (`hit`, `miss`) |
| `rooq_batch_rows` | histogram | `entity` |
| `rooq_read_route_total` | counter | `route` |

Tenant ids are never metric labels. A
[`QueryRecorder`](https://docs.rs/rooq/latest/rooq/struct.QueryRecorder.html) is a third built-in
observer: it records statement shapes for index advice (see [Operations](operations.md)).

## Workload classes

A workload class bundles the settings of one kind of work: short interactive requests, reports,
batch jobs. Register classes once on the root context, then pick one per request:

```rust,ignore
use rooq::ReadFrom;

let report_pool = DslContext::connect_with_size(url, 4)?.pool().cloned();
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
            pool: report_pool,                 // a bulkhead: reports can't starve requests
            read_from: Some(ReadFrom::Replica),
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
```

[`ClassSettings`](https://docs.rs/rooq/latest/rooq/struct.ClassSettings.html) fields, each applied
as a transaction-local setting:

| Field | Effect |
|---|---|
| `statement_timeout`, `lock_timeout`, `idle_in_transaction_session_timeout` | the PostgreSQL settings, in milliseconds |
| `transaction_timeout` | PostgreSQL 17+ |
| `work_mem` | e.g. `"256MB"` |
| `application_name` | defaults to `rooq/<class>`, so `pg_stat_activity` shows the class |
| `extra` | any other `(setting, value)` pairs |
| `pool` | a separate pool for the class (not switched inside a transaction) |
| `read_from` | `Primary`, `Replica` or `Auto` routing for the class's reads (see [Read replicas](#read-replicas)) |

[`QueryClass`](https://docs.rs/rooq/latest/rooq/enum.QueryClass.html) has `Interactive`, `Report`,
`Batch` and `Custom(name)`. [`class`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.class)
returns the context unchanged when the class isn't registered;
[`with_class`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_class) applies
settings directly, without registering them:

```rust,ignore
let exports = ctx.with_class(
    &QueryClass::Custom("exports".into()),
    &ClassSettings {
        transaction_timeout: Some(Duration::from_secs(600)),
        extra: vec![("jit".into(), "off".into())],
        ..Default::default()
    },
);
```

An entity can cap the lock wait of writes to it with `#[rooq(lock_timeout = "1s")]`: an insert,
update or delete of that entity runs with `lock_timeout` set to the entity's value, unless a lower
timeout is already in effect. This keeps a migration or a long transaction holding a lock on a busy
table from stalling every writer behind it.

## Read replicas

[`with_replicas`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_replicas)
adds replica pools to a context. Reads go to a replica that is fresh enough; writes and everything
that needs the primary go to the primary.

```rust,ignore
use rooq::replica::{OnStale, ReplicaPolicy};

let primary = DslContext::connect("postgres://app:secret@db-primary/shop")?;
let r1 = DslContext::connect("postgres://app:secret@db-replica-1/shop")?;
let r2 = DslContext::connect("postgres://app:secret@db-replica-2/shop")?;
let ctx = primary.with_replicas(
    [r1.pool().unwrap().clone(), r2.pool().unwrap().clone()],
    ReplicaPolicy {
        max_lag: Duration::from_secs(2),                    // skip replicas further behind
        on_stale: OnStale::Wait(Duration::from_millis(200)), // or OnStale::Primary
        poll_interval: Duration::from_millis(100),
    },
);

let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;  // a replica
ctx.insert_new(NewGenre { name: "Poetry".into() }).await?;                    // the primary
let genres: Vec<String> = ctx.select(GENRE.name).from(GENRE).fetch().await?; // sees "Poetry"
```

Routing rules:

- **Primary:** writes, every statement inside a transaction, `FOR UPDATE` / `FOR SHARE`, reads of
  entities declared with `#[rooq(read_from = "primary")]`, and anything under
  [`on_primary()`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.on_primary).
- **Replica:** plain reads outside a transaction, and anything under
  [`on_replica()`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.on_replica).

A background task (started when `with_replicas` is called inside a Tokio runtime) polls each
replica's replay position and lag every `poll_interval`. Replicas are used round-robin among the
healthy ones. `ReplicaPolicy::default()` is a 2 s `max_lag`, `OnStale::Primary` and a 100 ms poll.

### Read-your-writes

A context remembers that it wrote. On the next read it takes the primary's WAL position
(`SELECT pg_current_wal_insert_lsn()`) as a
[`Consistency`](https://docs.rs/rooq/latest/rooq/replica/struct.Consistency.html) token, and only a
replica that has replayed past the token may serve the read. When none has, `on_stale` decides:
read from the primary, or wait up to the given time for a replica to catch up.

The token is shared by a context and its clones. To carry it across requests or servers, for example
in a session cookie, use
[`last_write`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.last_write) and
[`with_consistency`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_consistency):

```rust,ignore
use rooq::replica::Consistency;

// Request 1: after the write, hand the token to the client.
ctx.insert_new(NewGenre { name: "Essays".into() }).await?;
let cookie_value = ctx.last_write().await?.to_string(); // e.g. "16/B374D848"

// Request 2, maybe on another server: replicas behind the token are skipped.
let ctx = match cookie.as_deref().and_then(Consistency::parse) {
    Some(token) => ctx.with_consistency(token),
    None => ctx,
};
let genres: Vec<String> = ctx.select(GENRE.name).from(GENRE).fetch().await?;
```

[`replica_status`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.replica_status)
returns each replica's last polled `(position, lag in ms, healthy)`, for a health endpoint:

```rust,ignore
for (lsn, lag_ms, healthy) in ctx.replica_status() {
    println!("{lsn} lag {lag_ms} ms healthy {healthy}");
}
```

## Connection poolers

Rooq works behind PgBouncer and similar poolers. In session mode nothing changes. In transaction
mode, a server connection is shared between clients between transactions, so anything that lives in
a session breaks. Declare the pooler with
[`with_pooler_mode`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_pooler_mode),
and Rooq refuses those features with `Error::Unsupported` instead of misbehaving at random:

```rust,ignore
use rooq::PoolerMode;

let ctx = DslContext::connect("postgres://app:secret@pgbouncer:6432/shop")?
    .with_pooler_mode(PoolerMode::Transaction);
```

Under [`PoolerMode::Transaction`](https://docs.rs/rooq/latest/rooq/enum.PoolerMode.html):

- refused: session `SET` and session advisory locks sent through `batch_execute` outside a
  transaction, session-scoped locks (`lock_session`), and dedicated connections (`with_connection`);
- unaffected: settings, tenants, actors and classes, which all use transaction-local
  `set_config(…, true)`;
- Rooq uses prepared statements, so the pooler must support them in transaction mode (PgBouncer
  1.21+ with `max_prepared_statements` set);
- [`PgListener`](#listen-and-notify) needs a direct connection URL, not the pooler's.

## Cancellation and graceful shutdown

When the future of a query is dropped before it completes (a `tokio::time::timeout`, a cancelled
request), Rooq cancels the statement on the server with PostgreSQL's cancel protocol. The connection
is closed instead of being returned to the pool, so a late cancel can never hit another request's
query. A dropped transaction is cancelled and rolled back in the background, and its connection goes
back to the pool clean.

```rust,ignore
let slow = tokio::time::timeout(
    Duration::from_secs(1),
    ctx.select(BOOK.title).from(BOOK).fetch(),
)
.await;
// On timeout the future is dropped and the server stops the statement.
```

To stop a service,
[`shutdown_graceful`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.shutdown_graceful)
refuses new checkouts, waits up to `grace` for the connections in use to come back, then cancels
whatever still runs and closes the pool. It returns `true` when everything finished in time.
[`shutdown`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.shutdown) closes the
pool at once.

```rust,ignore
// After the HTTP server stopped accepting requests:
if !ctx.shutdown_graceful(Duration::from_secs(10)).await {
    eprintln!("cancelled statements still running after 10 s");
}
```

## Multi-tenancy

Rooq supports three tenancy models, declared with `tenancy = …` in `schema!`. The model decides how
[`for_tenant`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.for_tenant) isolates
a tenant. Row-level security policies, grants and the isolation guarantees are covered in
[Security](security.md); applying migrations to tenant schemas and databases is covered in
[Migrations](migrations.md).

### Shared tables (`shared`)

All tenants share the tables, and a tenant column on each tenant-scoped table tells the rows apart:

```rust,ignore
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
#[rooq(table = "plans", global)]   // the same rows for every tenant
pub struct Plan {
    #[rooq(primary_key)]
    pub id: i64,
    pub name: String,
}

rooq::schema! {
    pub struct Saas;
    pg_version = 18;
    tenancy    = shared(column = "tenant_id", ty = i64, setting = "app.tenant_id");
    entities   = [Project, Plan];
}
```

`column` defaults to `tenant_id` and `setting` to `app.tenant_id`; `ty` is required. Rooq generates a
forced row-level security policy that fails closed, a `UNIQUE (tenant, pk)` constraint, composite
foreign keys, indexes that lead with the tenant column, and a default that fills the tenant column
from the setting.

`for_tenant(id)` writes the tenant into the setting at the start of every transaction, and adds an
explicit tenant predicate to the context's queries (so the planner can use the tenant-leading
indexes; row-level security enforces the same rule underneath):

```rust,ignore
let t = ctx
    .with_tenant_setting(<Saas as SchemaDef>::TENANT_SETTING) // only needed for a non-default setting
    .for_tenant(tenant_id);
t.insert_new(NewProject { tenant_id: Defaultable::Default, name: "apollo".into() }).await?;
let mine: Vec<Project> = t.select_from(PROJECT).fetch_into().await?;
```

```sql
BEGIN;
SELECT set_config($1, $2, true);   -- 'app.tenant_id', '1'
SELECT projects.id, projects.tenant_id, projects.name FROM public.projects
  WHERE projects.tenant_id = current_setting('app.tenant_id')::bigint;
COMMIT;
```

The insert leaves `tenant_id` to its default, which reads the setting. Without `for_tenant`, the
row-level security policy shows no rows of tenant-scoped tables and accepts no writes to them.

Cross-tenant work (support tools, billing runs) goes through
[`as_platform_admin`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.as_platform_admin).
It runs on a pool whose role has `BYPASSRLS`, drops the tenant setting and predicate, and records
`platform_admin:<who>` as the actor, so audit and history rows name who did it:

```rust,ignore
let admin = ctx.as_platform_admin(admin_ctx.pool().unwrap().clone(), "alice");
let all: Vec<Project> = admin.select_from(PROJECT).fetch_into().await?;
```

### A schema per tenant (`schema_per_tenant`)

Tenant-scoped entities are declared in a template schema, and every tenant gets a copy named
`<prefix><tenant>`:

```rust,ignore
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
    tenancy    = schema_per_tenant(template = "tenant_template", prefix = "tenant_");
    entities   = [Note];
}
```

Both options default to the values shown. Tell the context about the template with
[`with_tenant_schemas`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_tenant_schemas);
`for_tenant` then renders the template schema as the tenant's schema in every statement, raw SQL
included:

```rust,ignore
let ctx = ctx.with_tenant_schemas(<PerSchema as SchemaDef>::TENANT_SCHEMAS);
let acme = ctx.for_tenant("acme"); // tenant_template.notes -> tenant_acme.notes
acme.insert_new(NewNote { body: "hello".into() }).await?;
assert_eq!(acme.mapped_schema("tenant_template"), "tenant_acme");
```

Entities outside the template schema are shared by all tenants and are not mapped. Rooq always
qualifies names with their schema and never relies on `search_path`. A tenant id here must be
non-empty and made of ASCII letters, digits and `_`; `for_tenant` panics otherwise (validate ids
from requests before calling it). Create tenant schemas with `rooq tenants provision <tenant>` and
migrate them all with `rooq migrate apply --all-tenants`.

### A database per tenant (`database_per_tenant`)

With `tenancy = database_per_tenant` in `schema!`, each tenant has its own database.
[`TenantPools`](https://docs.rs/rooq/latest/rooq/struct.TenantPools.html) keeps one pool per tenant
in an LRU with a cap on open pools:

```rust,ignore
use rooq::TenantPools;

let pools = TenantPools::new(
    |tenant| Some(format!("postgres://app:secret@db.internal/tenant_{tenant}")),
    50, // at most 50 open pools …
    4,  // … of 4 connections each
);
let ctx = pools.get("acme")?;
let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
```

The resolver returns `None` for an unknown tenant, and `get` then fails with `Error::Unsupported`.
A pool pushed out of the LRU closes its connections once the contexts using it are dropped.
[`open`](https://docs.rs/rooq/latest/rooq/struct.TenantPools.html#method.open) lists the tenants
with an open pool. Apply migrations to every tenant database with
`rooq migrate apply --tenant-database-url <url>` (repeatable).

## LISTEN and NOTIFY

[`PgListener`](https://docs.rs/rooq/latest/rooq/struct.PgListener.html) is a dedicated connection
that `LISTEN`s and delivers notifications as they arrive:

```rust,ignore
use rooq::PgListener;

let mut listener = PgListener::connect("postgres://app:secret@db.internal/shop").await?;
listener.listen("catalog_changed").await?;
while let Some(n) = listener.recv().await {
    println!("{} from pid {}: {}", n.channel, n.process_id, n.payload);
}
```

[`recv`](https://docs.rs/rooq/latest/rooq/struct.PgListener.html#method.recv) returns `None` when
the connection is gone. [`wait(timeout)`](https://docs.rs/rooq/latest/rooq/struct.PgListener.html#method.wait)
returns the next notification or `None` after the timeout, and folds notifications that are already
queued into one wake-up, which suits a worker that polls anyway.
[`unlisten`](https://docs.rs/rooq/latest/rooq/struct.PgListener.html#method.unlisten) stops
listening on a channel.

A context created with `connect(url)` opens a listener on its own URL with
[`ctx.listen`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.listen). Sending is
plain SQL; a `NOTIFY` sent inside a transaction is delivered when the transaction commits:

```rust,ignore
let _listener = ctx.listen(&["catalog_changed", "prices_changed"]).await?;
ctx.execute("SELECT pg_notify('catalog_changed', $1)", &[&"42"]).await?;
```

For job queues declared with `queue(notify = "…")`,
[`listen_queue`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.listen_queue)
listens on the queue's channel. `enqueue` notifies in the same transaction as the insert, so workers
wake only for committed jobs, and the timeout keeps them polling if a notification is missed:

```rust,ignore
let mut wake = ctx.listen_queue(EMAIL).await?;
loop {
    for job in ctx.claim(EMAIL, 10).await? {
        // send job.row.recipient an email …
        ctx.complete(&job).await?;
    }
    wake.wait(Duration::from_secs(5)).await; // a NOTIFY, or poll anyway
}
```

Queues themselves (`enqueue`, `claim`, `complete`, `fail`, leases and dead letters) are described in
[Operations](operations.md).

## Limitations

- **Read-your-writes** costs one query on the primary (`pg_current_wal_insert_lsn()`) for the first
  read after a write. Replica routing has been tested with a second database on the same server
  standing in for a replica, not with a streaming replica.
- **Warm connections** prepare the fetch-by-key and delete statements of `warm` entities, not
  insert or update statements.
- **`PoolerMode::Transaction`** recognises session `SET` and session advisory locks in
  `batch_execute` by looking at the statement text.
- `connect`, `connect_with_size`, `connect_warm` and `PgListener::connect` open connections without
  TLS. For TLS, build the pool yourself and use `DslContext::new`; `PgListener` has no TLS option.
