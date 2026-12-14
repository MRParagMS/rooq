# Operations

Rooq covers the data-lifecycle and production features that most applications end up writing by
hand: soft delete, row history and audit trails, a transactional outbox, job queues, retention,
partition maintenance, advisory locks, cheap counts, and a health report. Each feature is declared
on the entity, rendered into the schema by `migrate diff` (see [Migrations](./migrations.md)), and
used at runtime through [`DslContext`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html).
Every helper runs plain SQL that shows up in traces and `pg_stat_activity` like any other statement.

The examples use the bookstore schema (`Author`, `Book`, `Genre`) where it fits, and small
dedicated entities where a feature needs its own table. Runtime topics such as connecting,
transactions, replicas and tenancy are in [Runtime](./runtime.md); PII, encryption and erasure are
in [Security](./security.md).

## Contents

- [Soft delete](#soft-delete)
- [Column traits: timestamps and versions](#column-traits-timestamps-and-versions)
- [History and audit](#history-and-audit)
- [Outbox and domain events](#outbox-and-domain-events)
- [Job queues](#job-queues)
- [Retention](#retention)
- [Partitions](#partitions)
- [Advisory and row locks](#advisory-and-row-locks)
- [Counting](#counting)
- [Durability and plan modes](#durability-and-plan-modes)
- [Health and advice](#health-and-advice)
- [Command reference](#command-reference)

## Soft delete

`soft_delete` turns deletes into `UPDATE … SET deleted_at = now()` and hides deleted rows from
reads. The entity needs an `Option<DateTime<Utc>>` field for the column (`deleted_at` by default,
another name with `soft_delete(column = "removed_at")`).

```rust,ignore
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
```

### Deleting, reading and restoring

```rust,ignore
let account_id = 7;
ctx.delete_by_pk(ACCOUNT, account_id).await?; // UPDATE … SET deleted_at = now()
let live: Vec<Account> = ctx.select_from(ACCOUNT).fetch_into().await?; // deleted rows are hidden
let all: Vec<Account> = ctx.select_from(ACCOUNT).with_deleted().fetch_into().await?;
let gone: Vec<Account> = ctx.select_from(ACCOUNT).only_deleted().fetch_into().await?;
ctx.restore(ACCOUNT, account_id).await?;
ctx.hard_delete(ACCOUNT, account_id).await?; // a real DELETE
```

The three reads render:

```sql
SELECT accounts.id, accounts.email, accounts.deleted_at FROM public.accounts WHERE accounts.deleted_at IS NULL
SELECT accounts.id, accounts.email, accounts.deleted_at FROM public.accounts
SELECT accounts.id, accounts.email, accounts.deleted_at FROM public.accounts WHERE accounts.deleted_at IS NOT NULL
```

The filter also applies to `ctx.select(…).from(ACCOUNT)`, `fetch_by_pk` / `fetch_by_pk_opt`
(a deleted row is not found), implicit joins along relationship paths, and upserts. Records
take the same path:

```rust,ignore
let mut account = ctx.fetch_by_pk(ACCOUNT, 7).await?;
account.delete().await?; // soft: deleted_at is set on the record too
assert!(account.deleted_at.is_some());
account.restore().await?;
```

[`delete_by_pk`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.delete_by_pk),
[`restore`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.restore) and
[`hard_delete`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.hard_delete) return
the number of rows affected. The statement builder `ctx.delete(ACCOUNT).where_(…)` is a plain
`DELETE`, also on a soft-delete entity: use `delete_by_pk` or the record's `delete` for a soft
delete.

### Unique constraints

A unique constraint on a soft-delete entity becomes a partial unique index over live rows, so a
deleted account doesn't block a new account with the same email:

```sql
CREATE UNIQUE INDEX accounts_email_key ON public.accounts (email) WHERE (deleted_at IS NULL);
```

### Cascades and live children

`soft_delete(cascade = [Account::sessions])` soft-deletes the account's live sessions in the same
transaction, with the same timestamp. Restoring the account brings back only the rows that cascade
deleted: a session that was deleted on its own earlier stays deleted.

Any other declared `one_to_many` relation that still has live rows stops the delete with
[`Error::LiveChildren`](https://docs.rs/rooq/latest/rooq/enum.Error.html):

```rust,ignore
let account_id = 7;
match ctx.delete_by_pk(ACCOUNT, account_id).await {
    Err(rooq::Error::LiveChildren { relation, count }) => {
        println!("{count} live rows in {relation}; delete them first");
    }
    other => {
        other?;
    }
}
```

### Archive mode

`soft_delete(mode = "archive")` moves deleted rows to `<table>_archive` instead of marking them,
so the live table holds only live rows and needs no `deleted_at` column. `restore` moves a row
back. Archive mode can't be combined with `cascade`.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "tickets", soft_delete(mode = "archive"))]
pub struct Ticket {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub title: String,
}
```

```sql
CREATE TABLE public.tickets_archive (
    id          bigint NOT NULL,
    title       text NOT NULL,
    archived_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT tickets_archive_pkey PRIMARY KEY (id)
);
```

**Limitations.** The live-children check covers declared `one_to_many` relations only, not
foreign keys that have no relation field.

## Column traits: timestamps and versions

`implements(…)` makes an entity's table type implement Rooq's column traits, so code can be
written once for every entity that follows a column convention. The macro checks the fields at
compile time:

| Trait | Needs | Conditions |
|---|---|---|
| [`SoftDelete`](https://docs.rs/rooq/latest/rooq/trait.SoftDelete.html) | the soft-delete column (`deleted_at` by default) | `live()`, `deleted()` |
| [`Timestamps`](https://docs.rs/rooq/latest/rooq/trait.Timestamps.html) | `created_at` and `updated_at`, `DateTime<Utc>` | `created_since(t)`, `updated_since(t)` |
| [`Versioned`](https://docs.rs/rooq/latest/rooq/trait.Versioned.html) | a `#[rooq(version)]` field of type `i64` | `at_version(v)` |

Any other trait path gets an empty impl, which is enough for marker traits and traits made only of
default methods.

```rust,ignore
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

/// Works for any entity that implements the traits.
async fn recently_touched<T>(ctx: &DslContext, table: T, since: DateTime<Utc>) -> rooq::Result<Vec<T::Entity>>
where
    T: Timestamps + SoftDelete,
{
    ctx.select_from(table)
        .where_(table.updated_since(since).and(table.live()))
        .fetch_into()
        .await
}

let since = Utc::now() - Duration::from_secs(3_600);
let posts = recently_touched(&ctx, POST, since).await?;
let v3: Vec<Post> = ctx.select_from(POST).where_(POST.at_version(3)).fetch_into().await?;
```

The traits only read columns; they don't fill them. Two field attributes keep a column current:

- `#[rooq(version)]` is an optimistic-locking counter (`DEFAULT 0`). `store()` adds
  `version = version + 1` and fails with `Error::StaleRecord` when someone else stored first.
- `#[rooq(timestamp)]` is the same lock with a timestamp: `DEFAULT now()`, set to
  `clock_timestamp()` on every store. Put it on `updated_at` to keep that column current:

```rust,ignore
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
```

**Limitations.** `Versioned` needs an `i64` version column; an `i32` one (such as `Book::version`)
can't implement it.

## History and audit

`history(…)` keeps the past of a table. There are two modes:

| Mode | Stores | Read with |
|---|---|---|
| `system_versioned` (default) | every old row version in `<table>_history`, with its validity period | `ctx.history`, `.as_of(t)`, `T.sys_period()` |
| `changes` | one `rooq_audit` row per inserted, updated or deleted row, with only the changed columns for updates | `ctx.audit_log` |

Both are written by statement-level triggers, so raw SQL is recorded too, and both record the
actor from a setting (`app.actor` by default, `history(actor_setting = "…")` to change it).
`history(retention = "90 days")` prunes old history rows when retention runs (see
[Retention](#retention)).

### System-versioned tables

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "invoices", history(mode = "system_versioned"))]
pub struct Invoice {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub status: String,
    pub total_cents: i64,
}

rooq::schema! {
    pub struct HistSchema;
    pg_version = 18;
    extensions = ["btree_gist"];
    entities   = [Invoice, Payment];
}
```

The table gets a `sys_period` column (not a struct field), and a history table with the same
columns plus the transaction, the actor and the operation:

```sql
CREATE TABLE public.invoices (
    id          bigint GENERATED ALWAYS AS IDENTITY,
    status      text NOT NULL,
    total_cents bigint NOT NULL,
    sys_period  tstzrange NOT NULL DEFAULT tstzrange(now(), NULL::timestamp with time zone),
    CONSTRAINT invoices_pkey PRIMARY KEY (id)
);

CREATE TABLE public.invoices_history (
    id          bigint NOT NULL,
    status      text NOT NULL,
    total_cents bigint NOT NULL,
    sys_period  tstzrange NOT NULL,
    txid        xid8 NOT NULL,
    actor       text,
    op          "char" NOT NULL
);

CREATE INDEX invoices_history_period_idx ON public.invoices_history USING gist (id, sys_period);

CREATE TRIGGER invoices_history_upd AFTER UPDATE ON public.invoices REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION public.invoices_history_upd();
```

plus an `AFTER DELETE` trigger and a `BEFORE UPDATE` trigger that starts the new period. The GiST
index over the key and the period is created when the `btree_gist` extension is declared in
`schema!`. The trigger functions are `SECURITY DEFINER`, and the history table gets no grants:
only the owner reads it.

Reading the past:

```rust,ignore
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
```

[`ctx.history`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.history) returns
[`HistoryEntry`](https://docs.rs/rooq/latest/rooq/struct.HistoryEntry.html) values: the row,
`valid_from`, `valid_to` (`None` for the live version), the actor, and `op`: `'U'` (replaced by an
update), `'D'` (deleted) or `'L'` (the live row). `as_of(t)` reads the live and history tables
together:

```sql
SELECT invoices.id, invoices.status, invoices.total_cents FROM (SELECT id, status, total_cents FROM public.invoices WHERE sys_period @> $1::timestamptz UNION ALL SELECT id, status, total_cents FROM public.invoices_history WHERE sys_period @> $1::timestamptz) AS invoices
```

[`with_actor`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_actor) sets the
actor setting for the returned context's transactions; set it once per request, for example from
the authenticated user.

### Change audit

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "payments", history(mode = "changes", retention = "90 days"))]
pub struct Payment {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub amount_cents: i64,
    #[rooq(pii)]
    pub payer_email: String,
}
```

`changes` mode adds no column and no per-table history table. All audited tables share
`rooq_audit`:

```sql
CREATE TABLE public.rooq_audit (
    id         bigint GENERATED ALWAYS AS IDENTITY,
    at         timestamptz NOT NULL DEFAULT now(),
    table_name text NOT NULL,
    op         "char" NOT NULL,
    row_key    jsonb NOT NULL,
    changed    jsonb,
    actor      text,
    txid       xid8 NOT NULL,
    CONSTRAINT rooq_audit_pkey PRIMARY KEY (id)
);
```

Inserted and deleted rows are stored whole, updates as the changed columns only. `pii`, encrypted
and blind-index columns are always left out (the trigger stores `to_jsonb(n) - '{payer_email}'`).

```rust,ignore
for e in ctx.audit_log(PAYMENT, 1).await? {
    println!("{} {} {:?} {:?}", e.at, e.op, e.actor, e.changed);
}
```

[`audit_log`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.audit_log) returns
[`AuditEntry`](https://docs.rs/rooq/latest/rooq/struct.AuditEntry.html) values, oldest first, with
`op` `'I'`, `'U'` or `'D'`. A `changes` entity has no row versions: `ctx.history` and `as_of`
return `Error::Unsupported` for it.

With row-level tenancy, history and audit rows keep the tenant column and the tenant policy (see
[Security](./security.md)).

## Outbox and domain events

The transactional outbox makes "write to the database and tell the rest of the system" atomic: an
event is a row in `rooq_outbox`, written in the same transaction as the change, and a relay
publishes committed rows to your broker afterwards. Turn it on in `schema!`:

```rust,ignore
rooq::schema! {
    pub struct EventSchema;
    pg_version = 18;
    outbox     = true;
    entities   = [Order, Refund, Shipment];
}
```

```sql
CREATE TABLE public.rooq_outbox (
    id           uuid NOT NULL DEFAULT uuidv7(),
    topic        text NOT NULL,
    key          text,
    payload      jsonb NOT NULL,
    headers      jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at   timestamptz NOT NULL DEFAULT now(),
    locked_until timestamptz,
    attempts     integer NOT NULL DEFAULT 0,
    CONSTRAINT rooq_outbox_pkey PRIMARY KEY (id)
) WITH (autovacuum_vacuum_cost_delay = 0, autovacuum_vacuum_scale_factor = 0.01, fillfactor = 70);
```

Ids are UUIDv7 (`uuidv7()` on PostgreSQL 18 and later), so id order is publication order.

### Domain events

A domain event is a serializable struct with a topic and, optionally, a key field. Messages with
the same key are published in order.

```rust,ignore
/// Published in the transaction that places the order.
#[derive(DomainEvent, serde::Serialize)]
#[rooq(topic = "shop.order_placed", key = "customer_id")]
pub struct OrderPlaced {
    pub order_id: i64,
    pub customer_id: i64,
}

ctx.transaction(async |tx: DslContext| {
    let order = tx
        .insert_new(NewOrder { customer_id: 42, total_cents: 1999, delivery_address: "…".into() })
        .await?;
    tx.publish(&OrderPlaced { order_id: order.id, customer_id: 42 }).await?;
    Ok(())
})
.await?;
```

[`publish`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.publish) inserts the
event; if the transaction rolls back, the event never existed. See
[`DomainEvent`](https://docs.rs/rooq/latest/rooq/trait.DomainEvent.html) to implement the trait by
hand.

### Change events

`emit_changes(topic = "…")` writes an event for every insert, update and delete of an entity, with
the primary key as the event key and the payload `{"op", "before", "after"}`. `via` chooses who
writes it:

| `via` | Written by | Catches |
|---|---|---|
| `"app"` (default) | Rooq, in the same statement as the write (a data-modifying CTE) | writes made through Rooq |
| `"trigger"` | statement-level triggers | every write, raw SQL included |
| `"logical"` | Rooq, with `pg_logical_emit_message`, instead of an outbox row | writes made through Rooq; relayed from a replication slot |

```rust,ignore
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
```

`pii` and encrypted columns are left out of `before` and `after` unless listed in
`include_pii(…)`: `emit_changes(topic = "shop.shipment", include_pii(recipient))`. The trigger mode
renders, for inserts:

```sql
INSERT INTO public.rooq_outbox (topic, key, payload)
SELECT 'shop.refund', n.id::text, jsonb_build_object('op', 'insert', 'before', NULL, 'after', to_jsonb(n)) FROM new_rows AS n;
```

### Relaying

[`relay_outbox`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.relay_outbox)
claims up to `n` messages in id order with `FOR UPDATE SKIP LOCKED`, holding a transaction-scoped
advisory lock per message key, and calls your handler for each one. Published messages are deleted
in the same transaction. When the handler fails, the rest of that key is held back and the failed
message waits `lease` before its next attempt, so per-key order survives failures and concurrent
relays never interleave one key.

```rust,ignore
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
```

The [`RelayReport`](https://docs.rs/rooq/latest/rooq/struct.RelayReport.html) lists the ids
`published`, `failed` and `held_back`. For full control, claim and acknowledge yourself with
[`claim_outbox`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.claim_outbox) and
[`ack_outbox`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.ack_outbox) (these
don't take the per-key locks):

```rust,ignore
let batch = ctx.claim_outbox(50, Duration::from_secs(30)).await?;
for m in &batch {
    send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await?;
}
ctx.ack_outbox(&batch.iter().map(|m| m.id).collect::<Vec<_>>()).await?;
```

Or run the relay from the migration binary. Each message is written as one JSON line to stdout,
or piped to a command on stdin with `--exec` (exit status 0 means published):

```text
rooq relay                                   # poll forever, 100 messages per transaction
rooq relay --once                            # relay what is there and exit
rooq relay --exec "./publish.sh" --batch 500 --lease 60 --interval 1000
```

```text
{"created_at":"2026-12-14T09:30:00+00:00","headers":{},"id":"0193c6…","key":"42","payload":{"customer_id":42,"order_id":1},"topic":"shop.order_placed"}
```

With row-level tenancy the outbox has a tenant column and a tenant policy; run the relay as the
owner or a `BYPASSRLS` role so it sees every tenant.

### Logical decoding messages

`emit_changes(via = "logical")` writes each event into the WAL with
`pg_logical_emit_message(true, 'rooq.outbox', …)` instead of a table row: nothing to vacuum, and
the event still commits or rolls back with the write. A relay reads them from a `pgoutput` logical
replication slot. The server needs `wal_level = logical`, and the slot needs a publication (any
publication declared in `schema!` will do).

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "shipments", emit_changes(topic = "shop.shipment", via = "logical", include_pii(recipient)))]
pub struct Shipment {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub order_id: i64,
    #[rooq(pii)]
    pub recipient: String,
}
```

```rust,ignore
ctx.create_message_slot("rooq_events").await?;
let report = ctx
    .relay_logical_messages("rooq_events", "analytics", 500, async |m| {
        send_to_broker(&m.topic, m.key.as_deref(), &m.payload).await
    })
    .await?;
println!("{} published, slot at {:?}", report.published, report.confirmed);
```

[`relay_logical_messages`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.relay_logical_messages)
hands messages over in commit order and advances the slot past each transaction whose messages
were all handled. Delivery is at least once: after a failure, the failed transaction's messages
are decoded again, including those already handled. From the CLI:

```text
rooq relay --slot rooq_events --publication analytics
```

**Limitations.** App-mode (and logical) events cover writes made through Rooq's entity API, not
raw SQL or link-table writes; use `via = "trigger"` to catch those. A soft delete is reported as an
`update`.

## Job queues

`queue(…)` makes an entity a job queue: Rooq adds scheduling columns, a dead-letter table and an
index, and gives you `enqueue`, `claim`, `complete` and `fail`. Workers claim with
`FOR UPDATE SKIP LOCKED`, so any number of them can share a queue without blocking each other.

```rust,ignore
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
```

| Option | Default | Meaning |
|---|---|---|
| `lease` | `"5 minutes"` | how long a claimed job is reserved; a worker that dies loses its jobs to others after this |
| `max_attempts` | `8` | claims before a failing job moves to the dead-letter table |
| `backoff` | `"exponential(30s, 1h)"` | wait after a failure: the first value, doubled per attempt, capped at the second |
| `notify` | none | a `NOTIFY` channel for waking workers |

```sql
CREATE TABLE public.email_jobs (
    id           bigint GENERATED ALWAYS AS IDENTITY,
    recipient    text NOT NULL,
    template     text NOT NULL,
    run_at       timestamptz NOT NULL DEFAULT now(),
    attempts     integer NOT NULL DEFAULT 0,
    locked_until timestamptz,
    last_error   text,
    CONSTRAINT email_jobs_pkey PRIMARY KEY (id)
) WITH (autovacuum_vacuum_cost_delay = 0, autovacuum_vacuum_scale_factor = 0.01, fillfactor = 70);

CREATE INDEX email_jobs_run_at_idx ON public.email_jobs (run_at);
```

`email_jobs_dead` has the same columns plus `failed_at`. The storage parameters come from the
`queue` profile, which `queue(…)` selects unless the entity sets another `profile`.

Producers enqueue; with `notify`, the `pg_notify` runs in the same transaction, so workers wake
only for committed jobs:

```rust,ignore
ctx.enqueue(NewEmailJob { recipient: "ada@example.com".into(), template: "welcome".into() })
    .await?;
```

A worker claims a batch, handles each job, and completes or fails it:

```rust,ignore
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
```

- [`claim`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.claim) takes up to `n`
  due jobs (`run_at <= now()`, no live lease) in `run_at` order, sets the lease and increments
  `attempts`. It returns [`Job`](https://docs.rs/rooq/latest/rooq/struct.Job.html) values: the row
  and the attempt number.
- [`complete`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.complete) deletes
  the job.
- [`fail`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.fail) records the error
  and reschedules the job after the backoff, or, at `max_attempts`, moves it to `<table>_dead` in
  one statement.
- [`listen_queue`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.listen_queue)
  opens a [`PgListener`](https://docs.rs/rooq/latest/rooq/struct.PgListener.html) on the queue's
  `notify` channel. `wait(timeout)` returns on a notification (several queued notifications count
  as one wake-up) or after the timeout, so the worker also polls. A listener holds its own
  connection and needs a direct URL, not a transaction pooler (see [Runtime](./runtime.md)).

## Retention

`retention(keep, by)` deletes rows once the timestamp field `by` is older than `keep`:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "page_views", retention(keep = "30 days", by = viewed_at))]
pub struct PageView {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub path: String,
    pub viewed_at: DateTime<Utc>,
}
```

Nothing is deleted until you run retention, from your code or from cron with the CLI:

```rust,ignore
let deleted = ctx
    .with_retention_lag_limit(Duration::from_secs(2))
    .enforce_retention(PAGE_VIEW, 5_000)
    .await?;
println!("{deleted} page views expired");
```

```text
rooq retention run --chunk 5000
```

[`enforce_retention`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.enforce_retention)
deletes in key-ordered chunks, one statement (and one commit) per chunk, skipping rows locked by
others:

```sql
DELETE FROM public.page_views WHERE (id) IN (
    SELECT id FROM public.page_views WHERE viewed_at < now() - $1::text::interval
    ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED)
```

Between chunks it waits while replicas are further behind than the lag limit (5 seconds unless set
with `with_retention_lag_limit`; it gives up waiting after a minute), so a large purge doesn't run
away from the standbys. Inside a transaction it runs one chunk only. `rooq retention run` processes
every entity with `retention(…)` and prints the count per table.

Retention also covers two related cases:

- An entity whose managed partitions use the same column and set a partition `retention` expires
  by detaching partitions (see [Partitions](#partitions)) rather than deleting rows.
- `history(retention = "…")` prunes `<table>_history` or `rooq_audit` rows older than that, in the
  same `enforce_retention` call. `rooq retention run` only visits entities that also declare
  `retention(…)`; for an entity with history retention alone, call `ctx.enforce_retention` from
  your own job.

The right to erasure (`erase_subject`) is a different tool, covered in [Security](./security.md).

## Partitions

### Declared partitions

`partition_by` makes a partitioned table; `schema! { partitions = […] }` declares fixed
partitions, which migrations create and diff like tables:

```rust,ignore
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
```

```sql
CREATE TABLE public.logs_2026 PARTITION OF public.logs FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
```

### Managed partitions

`partitions(…)` lets Rooq create and expire partitions itself.

```rust,ignore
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
```

| Option | Meaning |
|---|---|
| `interval = "1 month"` | range partitions of this width (days, weeks, months or years) |
| `premake = N` | partitions created ahead of the current one (default 3) |
| `retention = "12 months"` | partitions entirely older than this are detached |
| `on_expire = "detach"` / `"drop"` | keep detached partitions as plain tables (default), or drop them |
| `default` | also create a `DEFAULT` partition |
| `modulus = N` | hash partitioning into `N` partitions, all created up front |
| `external` | partitions are created by another tool; Rooq creates none |
| `require_key_filter` | refuse queries without a filter on the partition key |

The first migration creates the current interval's partition and `premake` more, named after their
lower bound; hash partitions are all created at once:

```sql
CREATE TABLE public.events (
    id         bigint NOT NULL,
    created_at timestamptz NOT NULL,
    kind       text NOT NULL,
    CONSTRAINT events_pkey PRIMARY KEY (id, created_at)
) PARTITION BY range (created_at);

CREATE TABLE public.events_p20261201 PARTITION OF public.events FOR VALUES FROM ('2026-12-01') TO ('2027-01-01');
CREATE TABLE public.events_p20270101 PARTITION OF public.events FOR VALUES FROM ('2027-01-01') TO ('2027-02-01');
CREATE TABLE public.events_p20270201 PARTITION OF public.events FOR VALUES FROM ('2027-02-01') TO ('2027-03-01');

CREATE TABLE public.shards_p0 PARTITION OF public.shards FOR VALUES WITH (MODULUS 4, REMAINDER 0);
-- … shards_p1 to shards_p3
```

After that, run maintenance regularly (daily is plenty for monthly partitions). It creates the
partitions that are now due, detaches expired ones with `DETACH PARTITION … CONCURRENTLY` and, with
`on_expire = "drop"`, drops them. It is idempotent, and a session advisory lock keeps two instances
from racing. Because `DETACH … CONCURRENTLY` can't run in a transaction, call it outside one:

```rust,ignore
let report = ctx.maintain_partitions(EVENT).await?;
println!("created {:?}, detached {:?}, dropped {:?}", report.created, report.detached, report.dropped);
```

```text
rooq partitions maintain
public.events: created [events_p20270301], detached [], dropped []
```

The command maintains every entity with `partitions(interval = …)`. See
[`maintain_partitions`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.maintain_partitions)
and [`PartitionReport`](https://docs.rs/rooq/latest/rooq/struct.PartitionReport.html).

### External partitions and key filters

```rust,ignore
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
```

With `external`, Rooq creates no partitions and `maintain_partitions` returns
`Error::Unsupported`. `require_key_filter` makes a select without a condition on the partition key
fail with `Error::MissingPartitionKey` before it reaches the server, so no query scans every
partition by accident:

```rust,ignore
let since = Utc::now() - Duration::from_secs(3_600);
// Without a filter on `at`, this fails with Error::MissingPartitionKey.
let recent: Vec<Click> = ctx.select_from(CLICK).where_(CLICK.at.ge(since)).fetch_into().await?;
```

**Limitations.** `require_key_filter` looks for the key column in the rendered `WHERE` text.
Intervals are whole days, weeks, months or years.

## Advisory and row locks

### Typed advisory locks

`#[derive(AdvisoryLock)]` turns a type into a named PostgreSQL advisory lock; the name is hashed
with `hashtextextended`. Without `#[rooq(key = "…")]` the name is the type's module path and name.
Every entity also has `Entity::lock(key)`, a lock on one primary key value (`public.books:42`).

```rust,ignore
/// Only one instance runs the nightly report.
#[derive(AdvisoryLock)]
#[rooq(key = "nightly-report")]
pub struct NightlyReport;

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
```

[`lock`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.lock) waits
(`pg_advisory_xact_lock`) and
[`try_lock`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.try_lock) returns
`false` instead of waiting (`pg_try_advisory_xact_lock`). Both are transaction-scoped: they are
released at commit or rollback, and outside a transaction they return `Error::Unsupported`.

### Row locks

[`fetch_for_update`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.fetch_for_update)
reads one row by primary key with `SELECT … FOR UPDATE` and returns a record, so a
read-modify-write can't lose an update. It also needs a transaction, and returns
`Error::NotFound` when the row doesn't exist.

### Session locks

For work that spans several transactions, a session lock holds a pooled connection until it is
released (dropping it closes the connection, which releases the lock too):

```rust,ignore
if let Some(lock) = ctx.try_lock_session(&NightlyReport).await? {
    // … several transactions …
    lock.release().await?;
}
```

`lock_session` waits instead. Session locks are refused under `PoolerMode::Transaction` (see
[Runtime](./runtime.md)). Prefer the transaction-scoped locks when they fit.

### Seeing who holds what

[`ctx.locks`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.locks) lists advisory
locks held and awaited, from `pg_locks` and `pg_stat_activity`, naming the ones whose key you pass:

```rust,ignore
for l in ctx.locks(&["nightly-report".to_string()]).await? {
    println!("{:?} pid {} granted {}", l.name, l.pid, l.granted);
}
```

```text
rooq locks --name nightly-report
held    nightly-report pid 48213 (worker-2)
waiting nightly-report pid 48377 (worker-5), waiting 12.4s
    SELECT pg_advisory_xact_lock(hashtextextended($1, 0))
```

## Counting

`count(*)` over a large table is slow. [`ctx.count`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.count)
lets you choose:

```rust,ignore
let q = ctx.select_from(BOOK).where_(BOOK.status.eq(BookStatus::Published));
let n = ctx.count(&q, Count::Auto { exact_below: 10_000 }).await?;
if n.is_estimate() {
    println!("about {} books", n.value());
} else {
    println!("{} books", n.value());
}
```

| [`Count`](https://docs.rs/rooq/latest/rooq/enum.Count.html) | How |
|---|---|
| `Exact` | `SELECT count(*) FROM (<query>) AS q` |
| `Estimated` | `reltuples` for a whole table (summed over its partitions), else the planner's row estimate from `EXPLAIN` |
| `Auto { exact_below }` | the estimate, or an exact count when the estimate is below the threshold |

The result is a [`CountResult`](https://docs.rs/rooq/latest/rooq/enum.CountResult.html) that says
which kind of number it is. A whole table that was never analyzed has no `reltuples` estimate, so
it is counted exactly.

## Durability and plan modes

### Relaxed durability

`durability = "relaxed"` marks data you can afford to lose a fraction of a second of in a crash,
such as metrics or page views. A transaction (or single statement) that writes only relaxed
entities commits with `synchronous_commit = off`, so it doesn't wait for the WAL flush; the first
write to a normal entity in the same transaction restores the server setting. A crash can lose the
last few hundred milliseconds of such commits, never half a transaction.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "page_hits", durability = "relaxed")]
pub struct PageHit {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub path: String,
}

// Writes only `durability = "relaxed"` entities: commits with synchronous_commit = off.
ctx.insert_new(NewPageHit { path: "/".into() }).await?;
// Explicitly, for one context.
let fast = ctx.with_durability(Durability::Relaxed);
fast.insert_new(NewPageHit { path: "/about".into() }).await?;
```

[`Durability`](https://docs.rs/rooq/latest/rooq/enum.Durability.html) also has `Strict` (`on`) and
`ReplicaVisible` (`remote_apply`: the commit returns once synchronous standbys can serve it).

### Plan modes

PostgreSQL caches a generic plan for a prepared statement after a few executions. For a column
with a skewed distribution (a `status` where `'open'` is 1% of rows and `'closed'` 99%), one plan
fits neither value. Mark the field `#[rooq(skewed)]` and DSL selects that filter on it run with
`plan_cache_mode = force_custom_plan`, planned with the actual value:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "tickets")]
pub struct Ticket {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(skewed)]
    pub status: String,
}

// A filter on a skewed column runs with plan_cache_mode = force_custom_plan.
let open: Vec<Ticket> = ctx.select_from(TICKET).where_(TICKET.status.eq("open")).fetch_into().await?;
// Or choose for a whole context (and inside transactions).
let custom = ctx.with_plan(PlanMode::Custom);
```

[`PlanMode`](https://docs.rs/rooq/latest/rooq/enum.PlanMode.html) has `Auto`, `Custom`
(`force_custom_plan`) and `Generic` (`force_generic_plan`).

**Limitations.** The automatic custom plan applies to DSL selects outside transactions; inside a
transaction, use `with_plan`.

## Health and advice

### `doctor`

[`ctx.doctor()`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.doctor) reads the
catalog and statistics views and returns [`Finding`](https://docs.rs/rooq/latest/rooq/struct.Finding.html)s,
most severe first:

| Check | Severity | Finds |
|---|---|---|
| `sequence-near-max` | warning above 75% used, error above 90% | sequences running out of values |
| `xid-wraparound` | error | tables with a `relfrozenxid` age over one billion |
| `invalid-index` | error | invalid indexes, typically from a failed `CREATE INDEX CONCURRENTLY` |
| `fk-without-index`, `unused-index`, `duplicate-index` | warning / info | the index advice below |
| `long-session` | warning | sessions active, or idle in a transaction, for over five minutes |
| `replication-slot` | warning | inactive slots, or slots retaining more than 1 GB of WAL |

```rust,ignore
let findings = ctx.doctor().await?;
print!("{}", rooq::ops::render_findings(&findings));
if findings.iter().any(|f| f.severity == rooq::Severity::Error) {
    std::process::exit(1);
}
```

`rooq doctor` runs the same checks and adds schema drift (the entities compared with the database,
as `schema verify --mode compatible` does), the connecting role's checks (reported as information,
since the CLI usually connects as an admin), and, when `schema!` declares `roles { … }`, an exact
comparison of the runtime role's privileges (see [Security](./security.md)). It exits with status
1 when there is an error, so it can gate a deploy or page someone from cron:

```text
rooq doctor
warning [fk-without-index] public.invoices: foreign key invoices_customer_id_fkey has no index; add #[rooq(index(columns(customer_id)))]
info [unused-index] public.books: books_title_idx has 0 scans since statistics were reset on this server (check replicas before dropping it)
```

### Index advice

[`advise_indexes`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.advise_indexes)
(`rooq advise indexes`) reports foreign keys without an index, written as the entity attribute to
add, indexes with no scans, and identical indexes.

Advice from your actual queries comes in two forms. A
[`QueryRecorder`](https://docs.rs/rooq/latest/rooq/struct.QueryRecorder.html) is a query observer
that collects statement shapes as the application runs;
[`advise_queries`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.advise_queries)
reads each shape's generic plan and suggests an `index(columns(…))` for every sequential scan with
a filter on a table of at least `min_rows` rows.
[`advise_from_stat_statements`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.advise_from_stat_statements)
does the same for the slowest statements in `pg_stat_statements` (`rooq advise queries --top 50
--min-rows 10000`). When the `hypopg` extension is installed, each suggestion is first checked with
a hypothetical index.

```rust,ignore
let recorder = rooq::QueryRecorder::new();
let app = ctx.with_observer(recorder.clone());
// … run the workload through `app` …
let _ = app.select_from(BOOK).where_(BOOK.title.eq("Dune")).fetch_into().await?;
let advice = ctx.advise_queries(&recorder.shapes(), 10_000).await?;
let from_stats = ctx.advise_from_stat_statements(50, 10_000).await?;
for f in advice.iter().chain(&from_stats) {
    println!("{f}");
}
```

Observers, metrics and slow-query plans are described in [Runtime](./runtime.md).

### Column layout

`rooq analyze layout` lists tables whose rows would shrink if their columns were reordered to
avoid alignment padding, with the suggested order. New tables can get that order automatically
with `#[rooq(layout = "packed")]`.

**Limitations.** Padding is computed over the fixed-width prefix of a row; fixed-width columns
after variable-length ones are counted, not sized.

## Command reference

These subcommands of the migration binary (see [Migrations](./migrations.md) for setting it up)
connect to `DATABASE_URL` / `--database-url`:

| Command | Does |
|---|---|
| `rooq doctor` | health report, drift and role checks; exit status 1 on an error |
| `rooq advise indexes` | index advice from the catalog |
| `rooq advise queries [--top 50] [--min-rows 10000]` | index advice from `pg_stat_statements` |
| `rooq analyze layout` | tables that would shrink with the packed column order |
| `rooq partitions maintain` | create due partitions and expire old ones, for every managed entity |
| `rooq retention run [--chunk 5000]` | delete expired rows of every `retention(…)` entity |
| `rooq relay [--batch 100] [--lease 30] [--once] [--interval 500] [--exec CMD]` | relay the outbox |
| `rooq relay --slot SLOT --publication PUB` | relay `emit_changes(via = "logical")` messages |
| `rooq locks [--name KEY]…` | advisory locks held and awaited |

`--lease` is in seconds and `--interval` (the poll interval when the outbox is empty) in
milliseconds. `rooq rotate-keys` and `rooq tenants` are described in [Security](./security.md) and
[Runtime](./runtime.md).
