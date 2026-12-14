# Migrations and the schema lifecycle

Rooq derives the PostgreSQL schema from your entities and writes it down as plain SQL migration
files that you review and commit. A small binary in your crate runs the `rooq` command line:
`migrate diff` compares the entities with the migrations you already have and writes the next
one, `migrate apply` runs pending files against a database, `migrate check` fails CI when the two
disagree, and `schema verify` or `ctx.verify_schema` compares the entities with a live database.
This guide covers that lifecycle from the first migration to production, plus the other commands
the same binary offers.

## Contents

- [The migration binary](#the-migration-binary)
- [Settings](#settings)
- [Command reference](#command-reference)
- [Writing a migration: `migrate diff`](#writing-a-migration-migrate-diff)
- [Renames](#renames)
- [Changes to existing tables](#changes-to-existing-tables)
- [Destructive changes](#destructive-changes)
- [Migration files](#migration-files)
- [Applying, reverting and status](#applying-reverting-and-status)
- [Lints](#lints)
- [Continuous integration](#continuous-integration)
- [Verifying the schema at runtime](#verifying-the-schema-at-runtime)
- [Tests and local prototyping](#tests-and-local-prototyping)
- [Adopting an existing database: baselines](#adopting-an-existing-database-baselines)
- [Other migration runners](#other-migration-runners)
- [Multi-tenant databases](#multi-tenant-databases)
- [Operational commands](#operational-commands)
- [Limitations](#limitations)

## The migration binary

The CLI is a library function, `rooq::cli::run`, generic over your `schema!` struct. It needs the
`cli` feature of `rooq`, which is on by default. Add a binary to your crate:

```rust,ignore
// src/bin/rooq.rs
fn main() {
    rooq::cli::run::<my_app::AppSchema>();
}
```

and run it through Cargo:

```text
cargo run --bin rooq -- schema print
cargo run --bin rooq -- migrate diff --name add_publishers
```

Because the binary is compiled with your entities, every command sees exactly the schema your
application uses; there is no separate schema file to keep in sync. `run` parses the process
arguments, runs the command on a Tokio runtime and exits with:

| Exit code | Meaning |
|---|---|
| `0` | success |
| `1` | failure, drift, lint findings, or a check that didn't pass |
| `2` | invalid arguments |

[`rooq::cli::run_with_args`](https://docs.rs/rooq/latest/rooq/cli/fn.run_with_args.html) takes the
arguments explicitly and returns the exit code instead of exiting, which is useful in tests:

```rust,ignore
let code = rooq::cli::run_with_args::<AppSchema, _, _>([
    "rooq",
    "--migrations-dir",
    "migrations",
    "migrate",
    "check",
]);
assert_eq!(code, 0, "entities and migrations disagree");
```

## Settings

Four settings are global: they can be given before or after the subcommand, as a flag or as an
environment variable.

| Setting | Flag | Environment | Default |
|---|---|---|---|
| Directory holding the migration files | `--migrations-dir` | `ROOQ_MIGRATIONS_DIR` | `migrations` |
| The database to migrate, verify or inspect | `--database-url` | `DATABASE_URL` | none |
| A server where Rooq may create and drop shadow databases | `--shadow-database-url` | `ROOQ_SHADOW_DATABASE_URL` | none |
| Docker image for the shadow container when no shadow server is given | `--pg-image` | `ROOQ_PG_IMAGE` | `postgres:<pg_version>` |

`<pg_version>` is the `pg_version` of your `schema!`. Values of `DATABASE_URL` and
`ROOQ_SHADOW_DATABASE_URL` are hidden in `--help` output, and passwords are masked when a
connection string appears in a message.

`migrate diff` and `migrate check` need a shadow server, not `DATABASE_URL`. Without
`--shadow-database-url`, Rooq starts a throwaway container with `docker run -d --rm` and removes
it afterwards, so Docker must be installed. A shadow server needs the `CREATEDB` privilege; never
point it at a server whose databases matter.

## Command reference

| Command | What it does | Needs |
|---|---|---|
| `schema print` | Prints the full DDL for the entities | nothing |
| `schema verify [--mode strict\|compatible\|warn\|off]` | Compares the entities with the live database (default mode `compatible`) | `DATABASE_URL` |
| `migrate diff --name <name> [--allow-destructive] [--format <f>] [--baseline]` | Writes the next migration from the entities-vs-migrations diff | shadow server; `DATABASE_URL` with `--baseline` |
| `migrate apply [--target <version>] [--all-tenants] [--parallel <n>] [--tenant-database-url <url>]…` | Applies pending migrations | `DATABASE_URL` |
| `migrate revert [--steps <n>]` | Runs the down files of the latest applied migrations (default 1) | `DATABASE_URL` |
| `migrate status` | Lists applied, pending, modified and missing migrations | `DATABASE_URL` |
| `migrate check` | CI gate: entities and migrations agree, and no applied file was edited | shadow server; `DATABASE_URL` optional |
| `migrate lint [--all]` | Safety lints on pending migrations | `DATABASE_URL` optional |
| `entities scaffold [options]` | Generates entity sources from a database ([database-first guide](./database-first.md)) | `DATABASE_URL` or `rooq.toml` |
| `doctor` | Health report, including schema drift and the runtime role | `DATABASE_URL` |
| `advise indexes` | Index suggestions from the catalog, as entity attributes | `DATABASE_URL` |
| `advise queries [--top <n>] [--min-rows <n>]` | Index suggestions from `pg_stat_statements` (defaults 50 and 10000) | `DATABASE_URL` |
| `analyze layout` | Tables whose rows would shrink with the packed column order | `DATABASE_URL` |
| `locks [--name <key>]…` | Advisory locks held and awaited | `DATABASE_URL` |
| `partitions maintain` | Creates future partitions and expires old ones | `DATABASE_URL` |
| `retention run [--chunk <n>]` | Deletes expired rows (default 5000 rows per `DELETE`) | `DATABASE_URL` |
| `relay [options]` | Publishes outbox messages | `DATABASE_URL` |
| `rotate-keys --entity <E> --field <f> [--batch <n>]` | Re-encrypts a column with the current key (default batch 500) | `DATABASE_URL` |
| `tenants list` / `tenants provision <tenant>` | Lists or creates tenant schemas | `DATABASE_URL` |

`cargo run --bin rooq -- help <command>` prints the flags of any command. The operational commands
are summarized [at the end of this guide](#operational-commands).

## Writing a migration: `migrate diff`

Start with the entities of the example schema (`Author`, `Book`, `Genre`, the `book_status` enum)
and an empty `migrations/` directory:

```text
$ cargo run --bin rooq -- migrate diff --name init
wrote migrations/20261214044225_init.up.sql
wrote migrations/20261214044225_init.down.sql
```

The up file holds the whole schema; the down file drops it again:

```sql
-- 20261214044225_init.up.sql — generated by rooq-migrate; review before committing
CREATE TYPE public.book_status AS ENUM ('draft', 'published', 'out_of_print');

CREATE TABLE public.authors (
    id    bigint GENERATED ALWAYS AS IDENTITY,
    name  text NOT NULL,
    email text,
    CONSTRAINT authors_pkey PRIMARY KEY (id),
    CONSTRAINT authors_email_key UNIQUE (email)
);
-- … books, genres, book_genres, indexes and comments
```

Running `migrate diff` again prints `No changes: the migrations already match the entities.` and
writes nothing.

### How the diff works

Rooq never compares SQL text. It lets PostgreSQL execute both sides and compares what the server
stored:

1. The entities' DDL is executed in shadow database **A**; every migration file in the directory
   is executed, in order, in shadow database **B**.
2. Both databases are introspected from the catalog and the two models are diffed. Defaults, types
   and constraint definitions are compared in the form PostgreSQL normalized them to, so
   formatting can't cause phantom differences.
3. Renames come only from `renamed_from` declarations ([Renames](#renames)); they are executed in
   B first. A dropped column plus a new one is never guessed to be a rename.
4. The generated up migration is applied to B and B is diffed against A again. Anything left over
   (usually destructive steps that were commented out) is reported after the files are written.
5. The down file is computed from the state the up file actually leaves behind, so it undoes
   exactly what the up file does.

The shadow databases are dropped afterwards. The migration version is a `YYYYMMDDHHMMSS`
timestamp, later than every existing migration; the name is lower-cased and reduced to
`[a-z0-9_]`.

### A second migration

Suppose version 2 of the entities adds a `Publisher` entity and a required `publisher_id` on
`Book`, adds an `Archived` status, widens `price` to `numeric(12, 2)`, makes author names unique
and removes `Author::email`. `migrate check` now fails, and `migrate diff` writes two migrations:

```text
$ cargo run --bin rooq -- migrate diff --name book_publisher
wrote migrations/20261214044252_book_publisher.up.sql
wrote migrations/20261214044252_book_publisher.down.sql
wrote migrations/20261214044253_book_publisher_indexes.up.sql
wrote migrations/20261214044253_book_publisher_indexes.down.sql
  lint not-null-without-default: books may have rows; publisher_id needs a value
  lint destructive: drops column authors.email and its data
note: after this migration the schema still differs from the entities:
  (commented) ALTER TABLE public.authors DROP COLUMN email;
  (only steps that are commented out for review; re-run with --allow-destructive to emit them)
```

The main file (abridged):

```sql
-- 20261214044252_book_publisher.up.sql — generated by rooq-migrate; review before committing
ALTER TYPE public.book_status ADD VALUE 'archived' AFTER 'published';

ALTER TABLE public.authors DROP CONSTRAINT authors_email_key;

CREATE TABLE public.publishers (
    id   bigint GENERATED ALWAYS AS IDENTITY,
    name text NOT NULL,
    CONSTRAINT publishers_pkey PRIMARY KEY (id)
);

ALTER TABLE public.books ALTER COLUMN price TYPE numeric(12,2);

-- rooq: lint not-null-without-default — books may have rows; publisher_id needs a value
-- Provide #[rooq(backfill = "…")] or edit this migration. Generated as a 3-step recipe:
ALTER TABLE public.books ADD COLUMN publisher_id bigint;

-- UPDATE public.books SET publisher_id = … ;            -- ← fill in (rooq: review)

ALTER TABLE public.books ADD CONSTRAINT books_publisher_id_not_null NOT NULL publisher_id NOT VALID;

ALTER TABLE public.books VALIDATE CONSTRAINT books_publisher_id_not_null;

ALTER TABLE public.books ADD CONSTRAINT books_publisher_id_fkey FOREIGN KEY (publisher_id) REFERENCES public.publishers (id) NOT VALID;

ALTER TABLE public.books VALIDATE CONSTRAINT books_publisher_id_fkey;

-- rooq: lint destructive — drops column authors.email and its data
-- rooq: review — destructive; re-run with --allow-destructive to emit it live
-- ALTER TABLE public.authors DROP COLUMN email;
```

and the companion file, which runs outside a transaction:

```sql
-- 20261214044253_book_publisher_indexes.up.sql — generated by rooq-migrate; review before committing
-- rooq:no-transaction
CREATE UNIQUE INDEX CONCURRENTLY authors_name_key ON public.authors (name);

ALTER TABLE public.authors ADD CONSTRAINT authors_name_key UNIQUE USING INDEX authors_name_key;

CREATE INDEX CONCURRENTLY books_publisher_id_idx ON public.books (publisher_id);
```

Generated files are a starting point. Review them like code: here the `UPDATE` must be filled in
before `migrate apply` can succeed on a table with rows (applied as generated, the `NOT NULL`
validation fails, the file is rolled back and nothing is recorded). After you edit a file,
`migrate check` confirms the migrations still reproduce the entities exactly.

## Renames

Declare renames on the entity, field or enum variant with `renamed_from`. The diff executes them
as `RENAME` statements and keeps the data:

```rust,ignore
#[derive(Entity, Debug, Clone, PartialEq)]
#[rooq(table = "writers", renamed_from = "authors")]
pub struct Writer {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(renamed_from = "name")]
    pub full_name: String,
}

#[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[rooq(name = "book_status", rename_all = "snake_case")]
pub enum BookStatus {
    Draft,
    Published,
    #[rooq(renamed_from = "out_of_print")]
    Retired,
}
```

```sql
ALTER TYPE public.book_status RENAME VALUE 'out_of_print' TO 'retired';
ALTER TABLE public.authors RENAME TO writers;
ALTER TABLE public.writers RENAME COLUMN name TO full_name;
```

A `PgEnum` type can also carry `renamed_from` for the type name. Once every database has applied
the rename, the attribute can stay (it is ignored when the old name no longer exists) or be
removed.

## Changes to existing tables

A statement that is harmless on an empty table can lock a busy one for minutes. When a table
already exists in the migrations, the diff uses lock-friendly recipes:

| Change | Generated SQL |
|---|---|
| New `NOT NULL` column | Added nullable, then a backfill `UPDATE`, then `NOT NULL` set without a long scan. On PostgreSQL 18+: `ADD CONSTRAINT … NOT NULL … NOT VALID` and `VALIDATE CONSTRAINT`. Before 18: a `CHECK (col IS NOT NULL) NOT VALID`, validated, then `SET NOT NULL` and the check dropped. |
| Foreign keys and checks | Added `NOT VALID`, then `VALIDATE CONSTRAINT` (which takes a weaker lock) |
| Unique constraints and primary keys | `CREATE UNIQUE INDEX CONCURRENTLY`, then `ADD CONSTRAINT … USING INDEX` |
| Indexes | `CREATE INDEX CONCURRENTLY` in a `-- rooq:no-transaction` companion migration |
| Enum values | `ALTER TYPE … ADD VALUE … BEFORE/AFTER`, keeping the declared order |
| Type changes PostgreSQL makes without a rewrite (wider `varchar`, `numeric` or time precision) | A plain `ALTER COLUMN … TYPE` |
| Type changes that convert data | `ALTER COLUMN … TYPE … USING …` with a `table-rewrite` lint |

The backfill of a new `NOT NULL` column can come from the entity, so the generated migration needs
no editing:

```rust,ignore
#[derive(Entity, Debug, Clone, PartialEq)]
#[rooq(table = "books")]
pub struct Book {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub title: String,
    #[rooq(backfill = "'en'")]
    pub language: String,
}
```

```sql
-- rooq: lint not-null-without-default — books may have rows; language needs a value
-- Provide #[rooq(backfill = "…")] or edit this migration. Generated as a 3-step recipe:
ALTER TABLE public.books ADD COLUMN language text;

UPDATE public.books SET language = 'en' WHERE language IS NULL;

ALTER TABLE public.books ADD CONSTRAINT books_language_not_null NOT NULL language NOT VALID;

ALTER TABLE public.books VALIDATE CONSTRAINT books_language_not_null;
```

A new enum value that the same migration also uses (as a default, say) is flagged: PostgreSQL
rejects using a value added in the same transaction, so move the `ADD VALUE` to its own migration.
Removing or reordering enum values rebuilds the type: the old type is renamed, the new one created,
every column converted through `text`, and the old type dropped. Rows holding a removed value make
the conversion fail, so the rebuild counts as destructive and is commented out unless you pass
`--allow-destructive`.

Statements on tables created in the same migration don't need any of this and are emitted
plainly.

## Destructive changes

Steps that lose data or objects in the up file (dropping a table, a column or a type, for
example) are written commented out in the up file, preceded by a `destructive` lint and a review note:

```sql
-- rooq: lint destructive — drops column authors.email and its data
-- rooq: review — destructive; re-run with --allow-destructive to emit it live
-- ALTER TABLE public.authors DROP COLUMN email;
```

Until the step is enabled, the migrations don't reproduce the entities, so `migrate diff` reports
the leftover and `migrate check` fails. You have two ways to accept it:

- uncomment the statement in the reviewed file, or
- delete the generated files and run `migrate diff --name <name> --allow-destructive`, which emits
  the drops live.

This makes the decision to drop data explicit, and lets you split it into a later release (expand
first, contract once no running code reads the column).

Down files are different: they exist to undo what the up file created, so their drops are live
(each still carries a `destructive` lint comment). Read a down file before you run
`migrate revert` on a database with data you care about.

## Migration files

By default a migration is two files in the migrations directory:

```text
migrations/
  20261214044225_init.up.sql
  20261214044225_init.down.sql
  20261214044252_book_publisher.up.sql
  20261214044252_book_publisher.down.sql
  20261214044253_book_publisher_indexes.up.sql
  20261214044253_book_publisher_indexes.down.sql
```

They are plain SQL, and you may edit them or write migrations by hand: add a data migration, a
function, a grant. `migrate check` tells you whether the result still matches the entities.

- **Ordering.** Files run in version order; versions sort numerically. Two up files with the same
  version are an error.
- **Transactions.** Each file runs in its own transaction, with a short `lock_timeout`; when a
  statement can't get its lock in time, the file is rolled back and retried with a growing pause
  (5 s timeout, 5 retries starting at 500 ms). The schema is never left half-migrated by a failed
  file.
- **`-- rooq:no-transaction`.** A file containing this line, on a line of its own, runs statement
  by statement in autocommit mode, which `CREATE INDEX CONCURRENTLY` requires. A failure there can
  leave earlier statements applied, so keep such files small; the diff puts only concurrent index
  builds in them. They are not retried on lock timeouts.
- **History.** Applied migrations are recorded in `public.rooq_schema_migrations` (version, name,
  SHA-256 checksum of the up file, applied time, duration). Line endings are normalized before
  hashing, so Windows and Unix checkouts agree.
- **Editing applied files.** An applied file whose checksum changed is reported as `MODIFIED`;
  `migrate apply` refuses to continue and `migrate check` fails. Write a new migration instead.
- **Concurrency.** `apply` and `revert` hold an advisory lock, so two deploys can't migrate the
  same database at once.

Applying migrations from your own code (at startup, or from a deploy tool) uses
[`rooq::migrate::runner::apply`](https://docs.rs/rooq/latest/rooq/migrate/runner/fn.apply.html) or
[`apply_with`](https://docs.rs/rooq/latest/rooq/migrate/runner/fn.apply_with.html), which takes a
[`LockRetry`](https://docs.rs/rooq/latest/rooq/migrate/runner/struct.LockRetry.html) to tune the
`lock_timeout` behavior; both take a `tokio_postgres::Client`.

## Applying, reverting and status

```text
$ cargo run --bin rooq -- migrate apply
applied 20261214044225_init

$ cargo run --bin rooq -- migrate apply --target 20261214044252
applied 20261214044252_book_publisher

$ cargo run --bin rooq -- migrate status
20261214044225  applied       2026-12-14 04:43:10  init
20261214044252  applied       2026-12-14 04:51:02  book_publisher
20261214044253  pending                            book_publisher_indexes

$ cargo run --bin rooq -- migrate revert --steps 2
reverted 20261214044252_book_publisher
reverted 20261214044225_init
```

- `apply` runs every pending migration in order, or up to and including `--target`.
- `revert` runs the down files of the latest `--steps` applied migrations, newest first. It fails
  if a migration has no file or no down file.
- `status` exits with `1` when a migration is `MODIFIED` (edited after it was applied) or
  `MISSING FILE` (recorded as applied, but the file is gone).

## Lints

Lints flag statements that are correct but risky on a large, busy table. They run when
`migrate diff` generates a file (as `-- rooq: lint …` comments and in the command output) and
over files on disk with `migrate lint`, which checks hand-written SQL too:

```text
$ cargo run --bin rooq -- migrate lint
migrations/20261214050000_tag_index.up.sql:3: missing-concurrently — CREATE INDEX on existing table PUBLIC.BOOKS blocks writes while it builds; use CONCURRENTLY in a `-- rooq:no-transaction` file
1 finding(s). Silence one with `-- rooq:allow(<lint>) reason: …` in the file.
```

With `DATABASE_URL` set, `migrate lint` checks the migrations not yet applied to that database;
without it, or with `--all`, every file. It exits with `1` when there are findings.

| Lint | Flags |
|---|---|
| `table-rewrite` | a column type change, or an added stored generated or identity column, on an existing table |
| `access-exclusive-lock` | a `CHECK`, unique or primary key constraint added in one step, scanning under `ACCESS EXCLUSIVE` |
| `missing-concurrently` | `CREATE INDEX` on an existing table without `CONCURRENTLY` |
| `concurrently-in-transaction` | `CREATE` / `DROP INDEX CONCURRENTLY` in a file not marked `-- rooq:no-transaction` |
| `fk-without-not-valid` | a foreign key added without `NOT VALID` |
| `not-null-without-validation` | `SET NOT NULL` without a validated `CHECK (… IS NOT NULL)` first |
| `not-null-without-default` | a `NOT NULL` column without a default added to an existing table |
| `destructive` | `DROP TABLE` / `SCHEMA` / `TYPE`, `TRUNCATE`, `DROP COLUMN` |
| `volatile-default` | an added column whose default is volatile, which rewrites the table |
| `index-without-tenant` | an index on a tenant-scoped table that doesn't lead with the tenant column |

Statements on a table created earlier in the same file are not flagged. After reviewing a finding,
silence that lint for the whole file with a comment that says why:

```sql
-- rooq:allow(missing-concurrently) reason: books has 200 rows
CREATE INDEX books_title_idx ON books (title);
```

The lints are also a library:
[`rooq::migrate::lint::lint_sql`](https://docs.rs/rooq/latest/rooq/migrate/lint/fn.lint_sql.html)
and `lint_sql_with_model`, which adds the lints that need the entities:

```rust,ignore
let sql = std::fs::read_to_string("migrations/20260101000000_add_index.up.sql").unwrap();
for f in rooq::migrate::lint::lint_sql_with_model(&sql, &AppSchema::model()) {
    println!("line {}: {} ({})", f.line, f.message, f.lint);
}
```

## Continuous integration

`migrate check` is the CI gate. It builds the entities and the migrations in shadow databases and
fails when they differ, printing the migration `migrate diff` would generate:

```text
$ cargo run --bin rooq -- migrate check
The entities differ from the migrations. Run `migrate diff --name <name>`; it would generate:

ALTER TYPE public.book_status ADD VALUE 'archived' AFTER 'published';
…
```

On success it prints `OK: 3 migration(s) match the entities.` With `DATABASE_URL` set it also
fails when a migration applied to that database was edited or deleted.

A typical job, with a PostgreSQL service container standing in for Docker:

```text
export ROOQ_SHADOW_DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres
cargo run --bin rooq -- migrate check
cargo run --bin rooq -- migrate lint --all
```

Run `migrate apply` followed by `schema verify --mode strict` against a scratch database to test
the files end to end.

## Verifying the schema at runtime

Migrations and the running database can still drift: a hotfix applied by hand, a deploy that
skipped `migrate apply`, a different service's migration. Check at startup with
[`VerifySchema::verify_schema`](https://docs.rs/rooq/latest/rooq/trait.VerifySchema.html), which
introspects the database and compares it with the entities:

```rust,ignore
use rooq::prelude::*;

let report = ctx.verify_schema::<AppSchema>(VerifyMode::Compatible).await?;
for warning in &report.warnings {
    eprintln!("schema warning: {warning}");
}
if !report.is_ok() {
    panic!("the database doesn't match the entities:\n{report}");
}
```

`verify_schema_or_fail` turns a report with errors into `Err(Error::SchemaMismatch)`:

```rust,ignore
ctx.verify_schema_or_fail::<AppSchema>(VerifyMode::Strict).await?;
```

[`VerifyMode`](https://docs.rs/rooq/latest/rooq/schema/enum.VerifyMode.html) decides what counts
as an error:

| Mode | Behavior |
|---|---|
| `Strict` | Every difference is an error. Use it in CI after `migrate apply`. |
| `Compatible` (default) | Only differences that break decoding or queries are errors; missing or extra indexes, extra nullable columns, missing constraints and differing sequence options are warnings. |
| `Warn` | Every difference is a warning and the report is always OK: log drift without refusing to start. |
| `Off` | No catalog query runs; the report is empty. |

The report also warns about a collation whose recorded version differs from the library's (after
an ICU or operating system upgrade), which can make indexes order differently from comparisons.

The command-line equivalent is `schema verify [--mode …]`, which exits with `1` when the report has
errors. `rooq doctor` includes the same drift check in its health report.

## Tests and local prototyping

[`rooq::dev::fresh_db`](https://docs.rs/rooq/latest/rooq/dev/fn.fresh_db.html) creates a throwaway
database straight from the entities' DDL, without migration files. It uses the server in
`ROOQ_TEST_DATABASE_URL` or `ROOQ_SHADOW_DATABASE_URL`, or a `postgres:<pg_version>` container when
neither is set:

```rust,ignore
let db = rooq::dev::fresh_db::<AppSchema>().await?;
let titles: Vec<String> = db.ctx.select(BOOK.title).from(BOOK).fetch().await?;
assert!(titles.is_empty());
db.drop().await?;
```

For local prototyping, the `dev-sync` feature adds `sync_schema`, which brings a development
database up to date with the entities without writing a migration:

```toml
[dependencies]
rooq = { version = "0.0.1-dev.2", features = ["dev-sync"] }
```

```rust,ignore
use rooq::dev::{SyncPolicy, SyncSchema};

let report = ctx.sync_schema::<AppSchema>(SyncPolicy::AdditiveOnly).await?;
for statement in &report.applied {
    println!("{statement}");
}
```

`SyncPolicy::AdditiveOnly` is the only policy: it applies creates and additions, and if any step
would drop, rename or change a type, it applies nothing and returns `Error::SchemaMismatch`
listing the refused steps. It needs a context created with `DslContext::connect(url)` and the right
to create databases on that server. Never enable `dev-sync` in production builds; production
schemas change only through reviewed migrations.

## Adopting an existing database: baselines

To bring a database that already exists under Rooq's migrations, first make the entities describe
it, usually by generating them (see the [database-first guide](./database-first.md)) and checking
`schema verify --mode strict`. Then write the first migration as a baseline:

```text
$ cargo run --bin rooq -- migrate diff --name baseline --baseline
wrote migrations/20261214060000_baseline.up.sql
wrote migrations/20261214060000_baseline.down.sql
baseline: recorded 20261214060000_baseline as applied (not executed)
```

`--baseline` writes the full schema as the first migration and records it in the history table of
`DATABASE_URL` without executing it, because that database already has the schema. It is refused
when the migrations directory isn't empty. New environments get the schema by applying the
baseline normally; from then on, `migrate diff` owns the schema.

Run the baseline with `DATABASE_URL` set to the most important existing database, usually
production. Other databases that already have the schema (staging, say) must record the baseline
without executing it too; the CLI has no command for that, so call
[`rooq::migrate::runner::mark_applied`](https://docs.rs/rooq/latest/rooq/migrate/runner/fn.mark_applied.html)
from a small program, or insert the row `migrate status` expects into `rooq_schema_migrations`.
Running `migrate apply` there would execute the baseline and fail on the existing tables.

## Other migration runners

Teams that keep sqlx, refinery, Flyway or dbmate as their runner can still let Rooq write the
files. `migrate diff --format <format>` writes that tool's layout, and every command reads all
layouts, so the directory may even mix them:

| `--format` | Files |
|---|---|
| `rooq` (default) | `<version>_<name>.up.sql` and `<version>_<name>.down.sql` |
| `sqlx` | the same files (sqlx's reversible layout) |
| `refinery` | `V<version>__<name>.sql` (refinery has no down migrations) |
| `flyway` | `V<version>__<name>.sql` and the undo file `U<version>__<name>.sql` |
| `dbmate` | `<version>_<name>.sql` with `-- migrate:up` and `-- migrate:down` sections; a no-transaction file gets `-- migrate:up transaction:false` |

Rooq's runner (`migrate apply`) records its own history in `rooq_schema_migrations`; when another
tool applies the files, use that tool's commands for apply and status, and keep `migrate diff`,
`migrate check` and `migrate lint` from Rooq.

## Multi-tenant databases

With `tenancy = schema_per_tenant(template = "tenant_template", prefix = "tenant_")` in
`schema!`, tenant-scoped entities live in the template schema and migrations are written against
it. For each tenant schema (`tenant_acme`, …) the runner keeps the statements that name the
template schema, renames that qualifier to the tenant's schema, and records the file in a history
table of that schema (`tenant_acme.rooq_schema_migrations`):

```text
cargo run --bin rooq -- tenants list                    # the tenant schemas
cargo run --bin rooq -- tenants provision acme          # create <prefix>acme and apply every migration
cargo run --bin rooq -- migrate apply --all-tenants --parallel 8
```

`migrate apply --all-tenants` first migrates `DATABASE_URL` as usual, then brings every tenant
schema up to date, `--parallel` at a time (default 4).

With one database per tenant, repeat `--tenant-database-url` for each tenant database; the same
files are applied to each, also `--parallel` at a time:

```text
cargo run --bin rooq -- migrate apply \
  --tenant-database-url postgres://app@db/tenant_acme \
  --tenant-database-url postgres://app@db/tenant_globex
```

A failure in one tenant is reported (with the password masked) and doesn't stop the others; the
command then exits with `1`. The runtime side of tenancy is in the [runtime guide](./runtime.md#multi-tenancy).

## Operational commands

The same binary runs the operational tasks of a Rooq schema. Each is described in its own guide.

| Command | Purpose | Guide |
|---|---|---|
| `doctor` | Sequences near their maximum, transaction ID wraparound, invalid and duplicate indexes, foreign keys without an index, long-running sessions, replication slots, schema drift, and the runtime role's privileges; exits with `1` on an error finding | [Operations](./operations.md) |
| `advise indexes`, `advise queries` | Index suggestions from the catalog or from `pg_stat_statements` (checked with `hypopg` when installed) | [Operations](./operations.md) |
| `analyze layout` | Padding per row now and with the packed column order | [Operations](./operations.md) |
| `locks [--name <key>]` | Advisory locks held and awaited; `--name` gives a lock key to recognize (an `AdvisoryLock`'s `lock_key()`) | [Operations](./operations.md) |
| `partitions maintain` | Creates and expires partitions of every `partitions(interval = …)` entity; run it from cron | [Operations](./operations.md) |
| `retention run [--chunk <n>]` | Deletes expired rows of every `retention(…)` entity | [Operations](./operations.md) |
| `relay` | Publishes `rooq_outbox` messages as JSON lines on stdout, or with `--exec <cmd>` by piping each one to a command; `--batch` (100), `--lease` seconds (30), `--interval` ms (500), `--once`; `--slot <slot> --publication <pub>` relays logical-decoding messages instead | [Operations](./operations.md) |
| `rotate-keys --entity <E> --field <f>` | Re-encrypts an `encrypted` column with the current key; keys come from `ROOQ_KEY_<NAME>_<ID>` environment variables | [Security](./security.md) |

## Limitations

- Lints read the SQL text, not the catalog. `table-rewrite` therefore also flags type changes that
  don't rewrite the table, such as widening `numeric(10,2)` to `numeric(12,2)`; silence it with
  `-- rooq:allow(table-rewrite) reason: …` after review.
- Files marked `-- rooq:no-transaction` run in autocommit mode: a failure can leave the statements
  before it applied, and they are not retried on lock timeouts.
- `migrate diff` and `migrate check` need either Docker or a shadow server with `CREATEDB`.
- `dev-sync` supports only `SyncPolicy::AdditiveOnly`.
- `rotate-keys` always uses the environment key provider (`EnvKeys`); a custom key provider must
  rotate from application code (see the [security guide](./security.md)).
