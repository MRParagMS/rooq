# Security and privacy

Rooq can keep personal data out of logs and error messages, encrypt columns on the client so
neither keys nor plaintext reach SQL, erase a person's data across related tables, and declare
row-level security, policies and role grants next to the entities so they are migrated, verified
and checked like the rest of the schema. This guide covers each of these and how they fit
together. Multi-tenancy itself (connecting per tenant, schema- and database-per-tenant) is
described in the [runtime guide](runtime.md#multi-tenancy); this guide covers its isolation
guarantees.

## Contents

- [Marking personal data](#marking-personal-data)
- [Redaction in `Debug` and errors](#redaction-in-debug-and-errors)
- [Column encryption](#column-encryption)
  - [Key providers](#key-providers)
  - [Searchable fields and blind indexes](#searchable-fields-and-blind-indexes)
  - [Key rotation](#key-rotation)
- [Per-subject keys and crypto-shredding](#per-subject-keys-and-crypto-shredding)
- [The right to erasure](#the-right-to-erasure)
- [Row-level security and policies](#row-level-security-and-policies)
- [Roles and grants](#roles-and-grants)
  - [Checking the runtime role](#checking-the-runtime-role)
- [Tenant isolation](#tenant-isolation)
- [Limitations](#limitations)

## Marking personal data

`#[rooq(pii)]` marks a field as personal data. It changes nothing about how the value is stored;
it drives redaction, erasure and the catalog marker:

```rust,ignore
use rooq::prelude::*;

#[derive(Entity, Clone)]
#[rooq(table = "customers", debug)]
pub struct Customer {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub display_name: String,
    #[rooq(pii, unique)]
    pub email: String,
    #[rooq(pii(erase = "null"))]
    pub phone: Option<String>,
    #[rooq(pii(erase = "hash"))]
    pub legal_name: String,
}
```

Each `pii` column gets a comment in the database, so tools that read the catalog (and people)
can find personal data:

```sql
COMMENT ON COLUMN public.customers.email IS 'rooq:pii';
COMMENT ON COLUMN public.customers.phone IS 'rooq:pii';
COMMENT ON COLUMN public.customers.legal_name IS 'rooq:pii';
```

`pii(erase = "null" | "redact" | "hash")` says how the value is cleared when a row is
anonymized; see [the right to erasure](#the-right-to-erasure). Fields marked
[`encrypted`](#column-encryption) count as personal data too.

## Redaction in `Debug` and errors

**`Debug`.** With `#[rooq(debug)]` on the entity, Rooq generates its `Debug` implementation and
prints `[redacted]` for every `pii` and `encrypted` field. Don't also `#[derive(Debug)]`: the two
implementations would conflict.

```text
Customer { id: 1, display_name: "Ada", email: "[redacted]", phone: "[redacted]", legal_name: "[redacted]", .. }
```

The generated insert and patch types (`NewCustomer`, `CustomerPatch`) always have a redacting
`Debug`, with or without `#[rooq(debug)]`.

**Errors.** PostgreSQL copies row values into the DETAIL of a constraint violation
(`Key (email)=(ada@example.com) already exists.`, `Failing row contains (…)`). Rooq replaces such
an error with
[`Error::Redacted`](https://docs.rs/rooq/latest/rooq/enum.Error.html#variant.Redacted), which keeps
the SQLSTATE, constraint name and message but shows `Key (email)=([redacted]) already exists.`
This applies to every write (inserts, updates including `ctx.update(…)`, deletes, restores,
upserts, saves and links) when:

- the key names a `pii` or `encrypted` column anywhere, also inside an expression such as
  `lower(email)`, or a foreign-key column that references one;
- the detail lists a whole row (`Failing row contains …`) of a table with personal columns;
- the detail names a table outside the entity, its join and element-collection tables and the
  entities its foreign keys point at: a cascade target, a partition, or a table whose rows block
  a delete (its columns are unknown, so Rooq fails closed);
- the detail can't be parsed, and the table has personal columns (Rooq fails closed again).

Details about the entity's own tables, when they have no personal columns, are kept unchanged. Helpers such as `is_unique_violation` still work on a
redacted error:

```rust,ignore
let result = ctx
    .insert_new(NewCustomer {
        display_name: "Eve".into(),
        email: "ada@example.com".into(),
        phone: None,
        legal_name: "Eve Example".into(),
    })
    .await;
match result {
    Err(e) if e.is_unique_violation("customers_email_key") => {
        // e.to_string() shows `Key (email)=([redacted]) already exists.`
        eprintln!("{e}");
    }
    other => {
        other?;
    }
}
```

Errors from decoding JSON results and multisets into structs keep the field names but replace
the values with `[redacted]` as well.

## Column encryption

`#[rooq(encrypted(key = "…"))]` encrypts a field in Rust before it is bound and decrypts it after
it is fetched. The column is `bytea` and holds a version byte, the key id, a random nonce and the
AES-256-GCM ciphertext. Neither the key nor the plaintext appears in SQL, in `pg_stat_statements`
or in the server log.

```rust,ignore
use rooq::prelude::*;

#[derive(Entity, Clone)]
#[rooq(table = "users", debug)]
pub struct User {
    #[rooq(primary_key)]
    pub id: Uuid,
    pub name: String,
    #[rooq(encrypted(key = "pii", searchable), unique)]
    pub email: String,
    #[rooq(encrypted(key = "pii"))]
    pub national_id: Option<String>,
    #[rooq(encrypted(key = per_subject(User::id)))]
    pub diary: Option<String>,
}
```

```sql
CREATE TABLE public.users (
    id          uuid NOT NULL,
    name        text NOT NULL,
    email       bytea NOT NULL,
    email_bidx  bytea NOT NULL,
    national_id bytea,
    diary       bytea,
    CONSTRAINT users_pkey PRIMARY KEY (id),
    CONSTRAINT users_email_bidx_key UNIQUE (email_bidx)
);
```

- `key = "pii"` names a key; the [key provider](#key-providers) supplies it.
- `searchable` adds a blind index column (`email_bidx`); see
  [below](#searchable-fields-and-blind-indexes). A `unique` constraint on a searchable field is
  placed on the blind index.
- `key = per_subject(User::id)` encrypts with a separate key for each user; see
  [crypto-shredding](#per-subject-keys-and-crypto-shredding).

An encrypted field can be `String`, `Vec<u8>`, `i16`, `i32`, `i64`, `Uuid`, `NaiveDate`,
`Decimal` or `serde_json::Value`, or an `Option` of one of these. In Rust you read and write the
plain value; the struct, the insert type and the patch type all use it:

```rust,ignore
let ada = ctx
    .insert_new(NewUser {
        id: Uuid::now_v7(),
        name: "Ada".into(),
        email: "ada@example.com".into(),
        national_id: Some("010190-12345".into()),
        diary: None,
    })
    .await?;
let found: Vec<User> = ctx
    .select_from(USER)
    .where_(USER.email.eq("ada@example.com".to_string()))
    .fetch_into()
    .await?;
assert_eq!(found[0].id, ada.id);
```

A value that can't be decrypted (wrong key, tampered bytes) is reported as
[`Error::Convert`](https://docs.rs/rooq/latest/rooq/enum.Error.html#variant.Convert) for that
column.

### Key providers

Keys come from a process-wide
[`KeyProvider`](https://docs.rs/rooq/latest/rooq/crypto/trait.KeyProvider.html), installed once at
startup with
[`set_key_provider`](https://docs.rs/rooq/latest/rooq/crypto/fn.set_key_provider.html). Using an
encrypted field without one is an error (and building a query on a searchable field panics).

| Provider | Use |
|---|---|
| [`EnvKeys`](https://docs.rs/rooq/latest/rooq/crypto/struct.EnvKeys.html) | Keys from environment variables. Per-subject keys are not supported. |
| [`StaticKeys`](https://docs.rs/rooq/latest/rooq/crypto/struct.StaticKeys.html) | Keys held in memory, for tests and as a template for your own provider. Per-subject keys live only as long as the process. |
| [`TableKeys`](https://docs.rs/rooq/latest/rooq/crypto/struct.TableKeys.html) | Per-subject keys stored wrapped in the database; named keys from another provider. See [below](#per-subject-keys-and-crypto-shredding). |
| your own | Implement `KeyProvider` over a KMS or Vault. |

```rust,ignore
// Production: keys from ROOQ_KEY_<NAME>_<ID> environment variables.
rooq::crypto::set_key_provider(rooq::crypto::EnvKeys);
```

```rust,ignore
// Tests: a random key held in memory.
let k1 = rooq::crypto::StaticKeys::generate();
rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, k1));
```

`EnvKeys` reads, for a key named `pii` (the name upper-cased, with `-`, `.` and `:` replaced by
`_`):

| Variable | Meaning |
|---|---|
| `ROOQ_KEY_PII_<ID>` | Key `<ID>`: 64 hex characters (256 bits). One variable per id. |
| `ROOQ_KEY_PII_CURRENT` | The id that encrypts new values. Default: the highest id present. |
| `ROOQ_INDEX_KEY_PII` | The blind-index key. Default: derived from key 1. |

```text
ROOQ_KEY_PII_1=8f1c…(64 hex characters)
ROOQ_KEY_PII_2=03ab…
ROOQ_KEY_PII_CURRENT=2
```

A provider implements `current(name)` (the id and key that encrypt new values) and `key(name, id)`
(any older key, to decrypt values written before a rotation). `index_key`, `subject_key` and
`forget_subject` have default implementations; override them to support a stable blind-index key
and per-subject keys.

### Searchable fields and blind indexes

An encrypted value can't be compared in SQL. `searchable` adds a `<column>_bidx` column holding an
HMAC-SHA256 of the value, so equality can be answered from an index. On a searchable field,
`eq`, `ne`, `in_` and `is_null` compile and compare the blind index:

```sql
SELECT users.id, users.name, users.email, users.email_bidx, users.national_id, users.diary
FROM public.users WHERE users.email_bidx = $1
```

Ordering, ranges and `LIKE` aren't available. On an encrypted field that isn't searchable, no
comparison compiles.

`searchable(normalize = "…")` normalizes the value before hashing it, so differently written
equal values match. The stored ciphertext keeps the value as written. The steps, applied in
order and separated by commas, are `lowercase`, `uppercase`, `trim`, `digits` (keep only digits),
`alphanumeric` (keep letters and digits) and `collapse_spaces`:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "patients", erase = "delete")]
pub struct Patient {
    #[rooq(primary_key)]
    pub id: i64,
    #[rooq(encrypted(key = "pii", searchable(normalize = "trim,lowercase")), unique)]
    pub email: String,
    #[rooq(encrypted(key = "pii", searchable(normalize = "digits")))]
    pub phone: String,
    #[rooq(encrypted(key = per_subject(Patient::id)))]
    pub notes: String,
}
```

Here `PATIENT.phone.eq("15550109999".to_string())` finds a row stored as `+1 (555) 010-9999`, and
the unique constraint rejects `ADA@example.com  ` when ` Ada@Example.com` exists.

A blind index reveals which rows share a value, and its HMAC key must stay the same for the
lifetime of the data: a new index key would make existing blind indexes unmatchable.

### Key rotation

To rotate, add a new key id and make it current; keep the old ids, which still decrypt existing
values:

```rust,ignore
rooq::crypto::set_key_provider(
    rooq::crypto::StaticKeys::new()
        .with_key("pii", 1, k1)
        .with_key("pii", 2, k2),
);
```

New writes now use key 2. To re-encrypt existing values under the current key, run
[`rotate_keys`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.rotate_keys) or the
CLI. Both work in keyset batches, one transaction per batch, skip values already under the current
key and leave per-subject values alone:

```rust,ignore
let n = ctx.rotate_keys(USER, "email", 500).await?;
println!("{n} values re-encrypted");
```

```text
cargo run --bin rooq -- rotate-keys --entity User --field email --batch 500
```

`--entity` takes the Rust name or the table name, `--field` the field or column name, and
`--batch` (default 500) the rows per transaction. The CLI reads keys from the environment with
`EnvKeys`; with another provider, call `rotate_keys` from your own code.

Blind indexes survive a rotation as long as the index key doesn't change. With `EnvKeys` it is
derived from key 1 by default, so either keep `ROOQ_KEY_<NAME>_1` or set `ROOQ_INDEX_KEY_<NAME>`
explicitly.

## Per-subject keys and crypto-shredding

`encrypted(key = per_subject(User::id))` encrypts the field with a data key that belongs to one
subject, identified by the value of `User::id` (for a field of another entity, such as
`Order::shipping_address`, the subject is the user the row belongs to). When that subject is
erased, the provider forgets the key, and every copy of the data becomes unreadable: live rows,
[history](operations.md) rows, replicas and backups.

Per-subject keys must outlive the process, so production needs a provider that stores them.
[`TableKeys`](https://docs.rs/rooq/latest/rooq/crypto/struct.TableKeys.html) keeps them in the
`rooq_subject_keys` table, each wrapped (AES-256-GCM) by a master key from another provider, as a
KMS would. Declare the table in `schema!`:

```rust,ignore
rooq::schema! {
    pub struct KeysSchema;
    pg_version = 18;
    subject_keys = true;
    entities = [Patient];
}
```

```sql
CREATE TABLE public.rooq_subject_keys (
    key_name     text NOT NULL,
    subject      text NOT NULL,
    master_id    integer NOT NULL,
    wrapped      bytea,
    created_at   timestamptz NOT NULL DEFAULT now(),
    forgotten_at timestamptz,
    CONSTRAINT rooq_subject_keys_pkey PRIMARY KEY (key_name, subject)
);
```

and install the provider:

```rust,ignore
let master = rooq::crypto::EnvKeys;
let provider = rooq::crypto::TableKeys::connect(database_url, master, "master")?
    .with_cache_ttl(std::time::Duration::from_secs(10));
rooq::crypto::set_key_provider(provider);
```

`TableKeys::connect(url, master, "master")` opens its own connection on a background thread and
wraps subject keys with the master provider's key `master`; named keys (`pii`) also come from the
master provider.

- Forgetting a subject replaces its wrapped key with `NULL`, a tombstone: the subject never gets
  a fresh key, and its ciphertexts can't be decrypted once backups holding the old row expire.
- Encryption always re-reads the row, so once any process forgets a subject, no process writes new
  data under its key. Keys are cached for decryption for
  [`with_cache_ttl`](https://docs.rs/rooq/latest/rooq/crypto/struct.TableKeys.html#method.with_cache_ttl)
  (30 seconds by default; `Duration::ZERO` disables the cache), which bounds how long other
  processes keep decrypting a forgotten subject.
- A key is committed on the provider's own connection when first needed, so a write that rolls
  back leaves an unused key behind.

Fetching a shredded value fails with `Error::Convert` ("the subject's key was erased
(crypto-shredded)"); the low-level
[`decrypt_bytes`](https://docs.rs/rooq/latest/rooq/crypto/fn.decrypt_bytes.html) returns
[`Shredded`](https://docs.rs/rooq/latest/rooq/crypto/struct.Shredded.html). The runtime role is
granted `INSERT`, `SELECT` and `UPDATE` on `rooq_subject_keys` when
[roles](#roles-and-grants) are declared.

## The right to erasure

[`erase_subject`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.erase_subject)
removes or anonymizes one subject's data, following the relationships of the schema, in one
transaction:

```rust,ignore
let report = ctx.erase_subject(USER, user_id).await?;
for t in &report.tables {
    println!("{}: {} deleted, {} anonymized", t.table, t.deleted, t.anonymized);
}
println!("{} subject key(s) shredded", report.shredded_keys);
```

What happens to each table is declared on the entities:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders")]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = User, erase = "delete")]
    pub user_id: Uuid,
    #[rooq(encrypted(key = per_subject(User::id)))]
    pub shipping_address: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "reviews")]
pub struct Review {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = User, erase = "anonymize", on_delete = "set null")]
    pub user_id: Option<Uuid>,
    #[rooq(pii(erase = "hash"))]
    pub author_name: String,
    pub body: String,
}
```

1. **Rows that reference the subject** are handled as their foreign-key field says:
   `erase = "delete"`, `"anonymize"` or `"keep"` (the default). A deleted row's own dependents are
   visited the same way.
2. **The subject row** is deleted, or anonymized when the entity has `#[rooq(erase = "anonymize")]`
   (`#[rooq(erase = "delete")]` states the default).
3. **Anonymizing** a row clears its `pii` and `encrypted` columns, as `pii(erase = …)` says:

   | `erase` | SQL | Default for |
   |---|---|---|
   | `"null"` | `NULL` (nullable columns only) | nullable columns |
   | `"redact"` | `'[redacted]'` (text columns) | NOT NULL columns |
   | `"hash"` | `encode(sha256(convert_to(col, 'UTF8')), 'hex')` (text columns) | |

   A NOT NULL column that isn't text can't be cleared; it keeps its value and is listed in the
   table's `kept` field of the report. Anonymizing doesn't change the foreign key itself: give it
   `on_delete = "set null"` (as above) when the subject row is deleted.
4. **Per-subject keys** of the subject are forgotten by the key provider (crypto-shredding). This
   is the way to make data unreadable that can't be deleted or cleared, including copies in
   history tables and backups.

The report lists, per table, the rows deleted and anonymized, the fields cleared and the fields
kept, and the number of keys shredded. A subject that doesn't exist is
[`Error::NotFound`](https://docs.rs/rooq/latest/rooq/enum.Error.html#variant.NotFound).
History retention, retention policies and the rest of the data lifecycle are in the
[operations guide](operations.md).

## Row-level security and policies

`rls` enables row-level security on a table, and each `policy(…)` declares a policy. Both are
part of the schema: `migrate diff` creates, alters and drops them, and `schema verify` reports a
missing policy or RLS that isn't enabled.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "documents")]
#[rooq(
    rls(force),
    policy(
        name = "documents_owner",
        using = "owner = current_setting('app.user_id', true)",
        with_check = "owner = current_setting('app.user_id', true)"
    ),
    policy(
        name = "documents_public_read",
        for_ = "select",
        to("app_readonly"),
        using = "is_public"
    )
)]
pub struct Document {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub owner: String,
    pub is_public: bool,
    pub body: String,
}
```

```sql
ALTER TABLE public.documents ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.documents FORCE ROW LEVEL SECURITY;

CREATE POLICY documents_owner ON public.documents AS PERMISSIVE FOR ALL TO PUBLIC USING (owner = current_setting('app.user_id', true)) WITH CHECK (owner = current_setting('app.user_id', true));

CREATE POLICY documents_public_read ON public.documents AS PERMISSIVE FOR SELECT TO app_readonly USING (is_public);
```

| Option | Meaning |
|---|---|
| `rls` | `ENABLE ROW LEVEL SECURITY` |
| `rls(force)` | also `FORCE ROW LEVEL SECURITY`, so the table owner is subject to the policies |
| `rls(disabled)` | RLS is declared off (generated for existing tables that have policies but no RLS) |
| `policy(name = "…")` | the policy name (required) |
| `for_ = "all" \| "select" \| "insert" \| "update" \| "delete"` | the command (default `all`) |
| `to("role", …)` or `to = "a, b"` | the roles (default `PUBLIC`) |
| `using = "…"` | the `USING` expression: which existing rows are visible |
| `with_check = "…"` | the `WITH CHECK` expression: which new rows are accepted |
| `restrictive` / `permissive` | `AS RESTRICTIVE` or `AS PERMISSIVE` (the default) |

The macro rejects combinations PostgreSQL would reject: an `insert` policy takes only
`with_check`, `select` and `delete` policies take only `using`.

Policies read per-request values from settings. Set them on a context with
[`with_setting`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.with_setting):
every transaction of that context (and every single statement, which then runs in one) starts
with `set_config(name, value, true)`. The value is transaction-local, so a pooled connection never
carries it to another request:

```rust,ignore
let as_user = ctx.with_setting("app.user_id", user_id.to_string());
```

Superusers and roles with `BYPASSRLS` ignore every policy, and so does the table owner unless RLS
is forced; the application must therefore not connect as any of them.
[Checking the runtime role](#checking-the-runtime-role) verifies this.

## Roles and grants

`schema! { roles { … } }` names the database roles of the application, and Rooq generates the
grants for them:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "accounts")]
pub struct Account {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
    #[rooq(grant(select("app_support")))]
    pub plan: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "api_tokens", grants(readonly = "none"))]
pub struct ApiToken {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub account_id: i64,
    pub token_hash: Vec<u8>,
}

rooq::schema! {
    pub struct RolesSchema;
    pg_version = 18;
    roles { owner = "app_owner", runtime = "app_runtime", readonly = "app_readonly" }
    entities = [Account, ApiToken];
}
```

| Role | Gets |
|---|---|
| `owner` | Runs the migrations and owns the objects. `ALTER DEFAULT PRIVILEGES FOR ROLE <owner>` gives the other roles access to objects it creates later. |
| `runtime` | The application. `SELECT`, `INSERT`, `UPDATE`, `DELETE` on every table, `USAGE` on the schemas and sequences. |
| `readonly` | `SELECT` on every table, except entities with `grants(readonly = "none")`, and `USAGE` on the schemas. |

```sql
GRANT DELETE ON public.accounts TO app_runtime;
GRANT INSERT ON public.accounts TO app_runtime;
GRANT SELECT ON public.accounts TO app_readonly;
GRANT SELECT ON public.accounts TO app_runtime;
GRANT SELECT (plan) ON public.accounts TO app_support;
GRANT UPDATE ON public.accounts TO app_runtime;

GRANT DELETE ON public.api_tokens TO app_runtime;
-- … no grant on api_tokens to app_readonly

GRANT USAGE ON SCHEMA public TO app_readonly;
GRANT USAGE ON SCHEMA public TO app_runtime;

ALTER DEFAULT PRIVILEGES FOR ROLE app_owner IN SCHEMA public GRANT USAGE ON SEQUENCES TO app_runtime;
ALTER DEFAULT PRIVILEGES FOR ROLE app_owner IN SCHEMA public GRANT SELECT ON TABLES TO app_runtime;
-- … DELETE, INSERT and UPDATE likewise
```

- `#[rooq(grant(select("role"), update("role")))]` on a field adds column privileges (`select`,
  `insert`, `update`, `references`).
- Companion tables (archive and dead-letter tables, the outbox, idempotency keys, subject keys)
  get the privileges the runtime role needs; history tables get no direct grants, since triggers
  write them.
- Grants, schema `USAGE` and default privileges are introspected and diffed like the rest of the
  schema, so a changed role list produces a migration.
- Rooq doesn't create the roles. Create them (for example as `NOLOGIN` group roles that your login
  roles are members of) before applying the migrations, and apply the migrations as the owner.

### Checking the runtime role

[`check_runtime_role`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.check_runtime_role)
inspects the role the context connects as and reports, as
[`Finding`](https://docs.rs/rooq/latest/rooq/struct.Finding.html)s, anything that would defeat
row-level security or grants: a superuser, `BYPASSRLS`, ownership of tables, or `CREATE` on a
schema.
[`verify_runtime_role`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.verify_runtime_role)
returns the same problems as an error, for a startup check:

```rust,ignore
// Errors if the role is a superuser, has BYPASSRLS, owns tables or can CREATE.
ctx.verify_runtime_role().await?;
for finding in ctx.check_runtime_role().await? {
    eprintln!("{finding}");
}
```

[`check_role_privileges`](https://docs.rs/rooq/latest/rooq/schema/fn.check_role_privileges.html)
compares the table privileges a role actually holds with the grants the model declares. A missing
privilege is an error; a privilege the model doesn't grant (directly, through `PUBLIC` or a role
membership) is a warning; a schema the role can't use is reported too:

```rust,ignore
let model = <RolesSchema as SchemaDef>::model();
if let Some(role) = <RolesSchema as SchemaDef>::RUNTIME_ROLE {
    for finding in rooq::schema::check_role_privileges(&ctx, &model, role).await? {
        eprintln!("{finding}");
    }
}
```

`rooq doctor` runs both checks: the role check against its own (usually administrative)
connection, reported as information, and `check_role_privileges` for the declared runtime role.
See the [operations guide](operations.md) and [migrations guide](migrations.md) for the CLI.

## Tenant isolation

With shared-table tenancy, `tenancy = shared(column = …, ty = …, setting = …)` in `schema!` and
`tenant_scoped` on an entity make the database enforce isolation. Entities shared by every tenant
can be marked `global`; an entity can't be both.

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

rooq::schema! {
    pub struct TenantSchema;
    pg_version = 18;
    tenancy = shared(column = "tenant_id", ty = i64, setting = "app.tenant_id");
    entities = [Store, Project];
}
```

```sql
CREATE TABLE public.projects (
    id        bigint GENERATED ALWAYS AS IDENTITY,
    tenant_id bigint NOT NULL DEFAULT NULLIF(current_setting('app.tenant_id', true), '')::bigint,
    name      text NOT NULL,
    CONSTRAINT projects_pkey PRIMARY KEY (id),
    CONSTRAINT projects_tenant_id_id_key UNIQUE (tenant_id, id)
);

ALTER TABLE public.projects ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.projects FORCE ROW LEVEL SECURITY;

CREATE POLICY tenant_isolation ON public.projects AS PERMISSIVE FOR ALL TO PUBLIC USING ((tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::bigint)) WITH CHECK ((tenant_id = NULLIF(current_setting('app.tenant_id', true), '')::bigint));
```

What this guarantees:

- **Fail closed.** RLS is forced, so it applies to the owner too, and the `tenant_isolation`
  policy compares with the tenant setting: a session without a tenant sees no rows and can insert
  none.
- **No cross-tenant references.** Each tenant-scoped table gets `UNIQUE (tenant, pk)`, and foreign
  keys between tenant-scoped tables include the tenant column, so a row can't point at another
  tenant's row. Join tables of tenant-scoped owners are tenant-scoped too.
- **Companion tables inherit the policy.** `_archive`, `_dead` and `_history` tables get the same
  RLS policy, and `rooq_audit` and `rooq_outbox` get a tenant column with RLS. Run `rooq relay` as
  the owner or a `BYPASSRLS` role, since it reads every tenant's messages.
- **Indexes lead with the tenant.** Generated non-unique indexes put the tenant column first, and
  the `index-without-tenant` lint flags hand-written ones that don't (see the
  [migrations guide](migrations.md)).

At runtime, [`for_tenant`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.for_tenant)
sets the tenant for every transaction of the returned context. Inserts fill the tenant column from
the setting, and queries on tenant-scoped entities also carry an explicit tenant predicate, so the
planner can use the tenant indexes:

```rust,ignore
let ctx = ctx.with_tenant_setting(<TenantSchema as SchemaDef>::TENANT_SETTING);
let t1 = ctx.for_tenant(1);
let p = t1
    .insert_new(NewProject { tenant_id: Defaultable::Default, name: "apollo".into() })
    .await?;
assert_eq!(p.tenant_id, 1);
let mine: Vec<Project> = t1.select_from(PROJECT).fetch_into().await?;
assert!(mine.iter().all(|p| p.tenant_id == 1));
```

```sql
SELECT projects.id, projects.tenant_id, projects.name FROM public.projects
WHERE projects.tenant_id = current_setting('app.tenant_id')::bigint
```

`with_tenant_setting` is needed only when the setting isn't the default `app.tenant_id`.

For work across tenants,
[`as_platform_admin`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.as_platform_admin)
returns a context on a separate pool (a role with `BYPASSRLS`), without the tenant setting and
filter, that records `platform_admin:<who>` as the actor in audit and history rows:

```rust,ignore
let admin_ctx = DslContext::connect(admin_url)?; // a role with BYPASSRLS
let admin = ctx.as_platform_admin(admin_ctx.pool().unwrap().clone(), "ops");
let all: Vec<Project> = admin.select_from(PROJECT).fetch_into().await?;
println!("{} projects across all tenants", all.len());
```

Isolation holds only if the application's role can't bypass it: connect as the `runtime` role and
[check it](#checking-the-runtime-role) at startup. With `schema_per_tenant` and
`database_per_tenant`, isolation comes from separate schemas or databases instead of RLS; see the
[runtime guide](runtime.md#multi-tenancy).

## Limitations

- There is no cloud KMS provider. `KeyProvider` is the extension point: implement it over your KMS
  or Vault, or use `TableKeys` with a master key from one.
- Encrypted columns can be compared only through the equality of a `searchable` blind index; no
  ordering, ranges or pattern matching.
- With `TableKeys`, a write that rolls back leaves an unused subject key in `rooq_subject_keys`.
- `StaticKeys` keeps per-subject keys in memory only, and `EnvKeys` doesn't support them; use
  `TableKeys` or your own provider for per-subject keys in production.
- `rooq rotate-keys` uses `EnvKeys`; other providers rotate through `DslContext::rotate_keys`.
- Error redaction covers the DETAIL of database errors raised by Rooq's write operations. Errors
  from raw SQL you run yourself, and values you put into your own error messages, are your
  responsibility.
