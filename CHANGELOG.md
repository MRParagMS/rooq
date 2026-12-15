# Changelog

All notable changes to Rooq are listed here. All crates in the workspace share one version.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/). Rooq is in early development: until 1.0, any
release may contain breaking changes.

## [Unreleased]

## [0.0.1-dev.6] - 2026-12-15

### Added

- `NewX::new(required…)`: the insert shape from its required columns only (no default, not
  nullable), with every other column at its default or NULL, and a chainable setter per optional or
  defaulted column (`NewBook::new(isbn, title).status(BookStatus::Published)`). An insert shape with
  no required column also implements `Default`.
- `Book::builder()`: sets columns by name, in any order (`Book::builder().isbn(…).title(…)`).
  `save(&ctx)` and `build()` exist only once every required column is set, so a missing one is a
  compile error, and two required columns of the same type can't be swapped as positional arguments
  can. Relations are set by reference: `.author(Author::reference(7))` fills the foreign key (and
  satisfies it when required), and `.genres([…])` links rows when `save` inserts, in the same
  transaction.
- `NewX::save(&ctx)` inserts and returns the record, and a record's `save()` writes its changes
  (the same as `store()`), so a row is created, changed and deleted with `save()`, `save()` and
  `delete()`.

### Fixed

- 0.0.1-dev.5 made the future of every statement about 10 KB larger (12.7 KB instead of 2.3 KB for
  `query`), because the pipelined settings transaction held four futures inline, and a future is as
  large as its largest branch, with or without settings. Code that nests many statements could
  overflow the stack in debug builds. That path is now boxed: a statement's future is back to about
  2 KB, and a test keeps it under 6 KB.

## [0.0.1-dev.5] - 2026-12-15

### Performance

- A statement on a context with settings (tenant, actor, workload class, trace id) took four to
  five network round trips: `BEGIN`, an unprepared `set_config` (parsed every time), the statement
  and `COMMIT`. They now go out pipelined in one round trip, with `set_config` prepared once per
  connection. Explicit transactions send `BEGIN` and their settings together.
- `insert_all`, batch saves and upserts of several rows bind one array per column
  (`INSERT … SELECT * FROM unnest(…)`), so every batch size uses the same prepared statement. Before,
  each row count was a new statement: one more round trip to prepare it, and one more statement kept
  on the connection and its server process for good.
- `Metrics` finds a series with borrowed keys: a query allocates only when it starts a new series.
- Statement tags (`/* rooq:op=…,src=… */`) are rendered once per context instead of once per
  statement, and schema-per-tenant mapping skips statements that name no tenant schema.

### Added

- `ConnectOptions` and `DslContext::connect_with`: pool size, checkout, create and recycle timeouts,
  and the per-connection statement cache limit.

### Changed

- Checkouts give up after 30 s by default (`ConnectOptions::wait_timeout`) with a retryable
  `Error::Pool`, instead of waiting forever while the pool is exhausted or the server is down.
  Opening a connection gives up after 10 s, recycling one after 5 s.
- Each connection keeps at most 1024 prepared statements (`ConnectOptions::statement_cache`); past
  that, its cache is cleared and refills with the statements in use
  (`rooq.pool.statement_cache_cleared`).

## [0.0.1-dev.4] - 2026-12-15

### Added

- Structured logging through the `tracing` crate (`rooq::logging`). Every statement gets a
  `rooq.query` span with OpenTelemetry database fields (`db.system.name`, `db.operation.name`,
  `db.query.text`, `error.type`, `otel.*`) and a named event: `rooq.query.finished` (DEBUG),
  `rooq.query.slow` (WARN) or `rooq.query.failed`. Transactions (`rooq.transaction` span;
  committed, rolled back, cancelled, commit outcome unknown), savepoints, connection checkouts
  (slow and failed, with pool size and waiters), `batch_execute` and migrations (applied,
  reverted, lock retries, failures) are logged too.
- `DslContext::with_logging(LogConfig)`: slow-statement and slow-checkout thresholds, SQL text
  length, and `SqlLogging::{Redacted, Full, Off}`.
- `rooq::logging::redact_sql` replaces the literals of a SQL text with `?`, and
  `rooq::logging::safe_message` renders an error without anything that can carry data.

### Security

- Logs never contain parameter values, the DETAIL / HINT of database errors, or (by default)
  literals in SQL text. The server's error message is logged only for SQLSTATEs whose message
  holds nothing but names; data exceptions, `RAISE EXCEPTION` messages and other codes are logged
  as their SQLSTATE class with table, column and constraint names
  (`rooq::logging::safe_db_message`).

## [0.0.1-dev.3] - 2026-12-14

### Security

- Completes the error-redaction fix of 0.0.1-dev.2:
  - An error that names a table outside the entity, such as a soft-delete cascade target, a
    partition or a table whose rows block a delete, is redacted, because that table's columns
    are unknown.
  - Text after the redacted key is kept only when it has exactly the form PostgreSQL writes
    (` already exists.`, ` is not present in table "t".`, ` is still referenced from table "t".`).
    A value containing those words could leak part of itself into the detail before.

## [0.0.1-dev.2] - 2026-12-14

### Security

- Personal data is removed from database error details on every write. Before, values of `pii`
  and `encrypted` columns could appear in errors when:
  - a unique index used an expression such as `lower(email)`;
  - the violation was on a join or element-collection table, or on a foreign key referencing a
    personal column;
  - the detail listed a whole row (`Failing row contains …`, from CHECK and NOT NULL
    violations);
  - the detail had an unexpected form (Rooq now redacts it when the table has personal columns);
  - the statement was `ctx.update(…)`, `ctx.delete_from(…)`, `delete_by_pk`, `restore` or a hard
    delete, which didn't scrub errors at all.

### Changed

- `ctx.update(…)` reports a new value pointing at a missing row as `Error::ReferenceNotFound`,
  like `insert_new`, `store` and `update_by_pk`.

## [0.0.1-dev.1] - 2026-12-14

First development release.

### Entities and schema

- `#[derive(Entity)]` declares tables, columns, keys, defaults, identity and generated columns,
  constraints, indexes, partitions, row-level security policies, views and foreign tables on
  Rust structs. `schema!` collects the entities into a schema.
- PostgreSQL types: enums (`PgEnum`), composites, domains, ranges, arrays, JSON documents with
  typed paths (`JsonFields`), embeddables and value converters.
- Relationships: many-to-one, one-to-many, one-to-one, many-to-many (managed, `mapped_by` and
  `through`) and element collections, with batched loading.

### Queries and data

- A typed query DSL: implicit joins along every relationship path, subqueries, `multiset`
  nesting, `DISTINCT ON`, `CASE`, aggregates with `FILTER`, JSON builders, column aliases and
  JSON output.
- `DslContext` with connection pooling, transactions, updatable records with optimistic
  locking, upserts, and inserts and saves that cascade through relationships.

### Migrations and tooling

- Migrations generated by diffing the entities against the migration history in shadow
  databases, with reversible down files, safety lints and a runner.
- Database-first code generation with the standalone `rooq-codegen` binary.
- Runtime schema verification, a migration CLI and `rooq.toml` configuration.

### Operations and security

- Multi-tenancy, read replicas, retries, observability, an outbox, queues, history,
  retention, managed partitions and advisory locks.
- Column encryption, per-subject keys for crypto-shredding and personal-data erasure.

### Crates

- `rooq` (the crate applications depend on), `rooq-types`, `rooq-dsl`, `rooq-core`,
  `rooq-exec`, `rooq-schema`, `rooq-migrate`, `rooq-entity` and `rooq-codegen`.

[Unreleased]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.6...HEAD
[0.0.1-dev.6]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.5...v0.0.1-dev.6
[0.0.1-dev.5]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.4...v0.0.1-dev.5
[0.0.1-dev.4]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.3...v0.0.1-dev.4
[0.0.1-dev.3]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.2...v0.0.1-dev.3
[0.0.1-dev.2]: https://github.com/MRParagMS/rooq/compare/v0.0.1-dev.1...v0.0.1-dev.2
[0.0.1-dev.1]: https://github.com/MRParagMS/rooq/releases/tag/v0.0.1-dev.1
