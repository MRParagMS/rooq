# Rooq

[![crates.io](https://img.shields.io/crates/v/rooq.svg)](https://crates.io/crates/rooq)
[![docs.rs](https://img.shields.io/docsrs/rooq)](https://docs.rs/rooq)
[![license](https://img.shields.io/crates/l/rooq.svg)](#license)

**Entity-first PostgreSQL for Rust.** Define your tables as Rust structs. Rooq gives you a typed,
compile-checked SQL DSL, updatable records and relationship paths, and it generates reviewed SQL
migrations from those structs.

```rust
use rooq::prelude::*;

#[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[rooq(name = "book_status", rename_all = "snake_case")]
pub enum BookStatus { Draft, Published, OutOfPrint }

#[derive(Entity, Debug, Clone, PartialEq)]
#[rooq(table = "authors")]
pub struct Author {
    #[rooq(primary_key, identity = "always")] pub id: i64,
    pub name: String,
    #[rooq(unique)] pub email: Option<String>,
}

#[derive(Entity, Debug, Clone, PartialEq)]
#[rooq(table = "books")]
#[rooq(index(columns(author_id)))]
pub struct Book {
    #[rooq(primary_key, identity = "always")] pub id: i64,
    #[rooq(unique, len = 17)] pub isbn: String,
    pub title: String,
    #[rooq(references = Author, on_delete = "set null", inverse = "books")]
    pub author_id: Option<i64>,
    #[rooq(numeric(10, 2), default = "0")] pub price: Decimal,
    #[rooq(default = "'draft'")] pub status: BookStatus,
    #[rooq(version)] pub version: i32,
}

rooq::schema! {
    pub struct AppSchema;
    pg_version = 18;
    types      = [BookStatus];
    entities   = [Author, Book];
}

async fn demo(ctx: DslContext) -> rooq::Result<()> {
    // A typed query. `BOOK.author()` is an implicit LEFT JOIN (the FK is nullable),
    // so the author's name comes back as Option<String>.
    let rows: Vec<(String, Option<String>)> = ctx
        .select((BOOK.title, BOOK.author().name))
        .from(BOOK)
        .where_(BOOK.price.lt(Decimal::new(1000, 2)))
        .order_by(BOOK.title.asc())
        .fetch()
        .await?;

    // A record with change tracking and optimistic locking on `version`.
    let mut book = ctx.fetch_by_pk(BOOK, 1).await?;
    book.set_status(BookStatus::Published);
    book.store().await?; // Err(StaleRecord) if someone else stored it first

    // The inverse path as a semi-join: authors without any book.
    let idle: Vec<String> = ctx
        .select(AUTHOR.name)
        .from(AUTHOR)
        .where_(AUTHOR.books().is_empty())
        .fetch()
        .await?;
    Ok(())
}
```

## Highlights

- **Entities are the source of truth.** One `#[derive(Entity)]` gives you typed columns
  (`BOOK.title`), insert and patch shapes (`NewBook`, `BookPatch`), an updatable record
  (`BookRecord`) and a path for every relationship. There is no code-generation step: everything
  comes from macro expansion, so completion works in rust-analyzer.
- **SQL, typed.** Queries read like the SQL they produce: joins, subqueries, `DISTINCT ON`,
  `CASE`, aggregates with `FILTER`, JSON operators and `MULTISET` nested collections. Types are
  checked at compile time, including nullability through outer joins. Nothing runs behind your
  back: no lazy loading, no identity map.
- **Implicit joins for every relationship.** `BOOK.author().name`, `AUTHOR.books().title`,
  `AUTHOR.books().exists(|b| b.price.gt(…))`, chained paths, and paths as the `FROM` of a
  correlated subquery.
- **Migrations you review.** `migrate diff` compares your entities with your migration files in
  throwaway databases and writes plain `.sql` files. It uses safe recipes (`NOT VALID` then
  `VALIDATE`, `CREATE INDEX CONCURRENTLY`) and comments destructive steps out.
- **Database-first too.** `rooq-codegen` generates entities from an existing database, either
  once or on every schema change.
- **All of PostgreSQL.** Enums, composites, domains, ranges, arrays, JSONB, identity and generated
  columns, partial and expression indexes, exclusion constraints, partitions, views, row-level
  security, grants and publications.
- **Ready for production.** Transactions with retries, savepoints, read replicas, structured
  `tracing` logs and spans that keep data out, query observers, multi-tenancy, soft delete, history and audit, an outbox, job queues, retention, and
  column encryption with crypto-shredding.

## Installation

```toml
[dependencies]
rooq = "0.0.1-dev.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Requirements:

- Rust 1.88 or newer (edition 2024).
- PostgreSQL 14 to 19. Some features need a newer server: `schema! { pg_version = … }` declares
  your target, and the macros reject what that version doesn't support. Rooq is tested against
  PostgreSQL 19.

Cargo features of `rooq`:

| Feature | Default | What it adds |
|---|---|---|
| `cli` | yes | `rooq::cli`: the migration and maintenance CLI you run from your own binary |
| `dev-sync` | no | `ctx.sync_schema::<AppSchema>(…)`: additive schema sync for tests and prototypes |

## Getting started in five steps

1. Add `rooq` and `tokio` to `Cargo.toml` (above).
2. Define your entities and a `rooq::schema!`, as in the example at the top.
3. Add a migration binary to your crate:

   ```rust,ignore
   // src/bin/rooq.rs
   fn main() { rooq::cli::run::<my_app::AppSchema>(); }
   ```

4. Create and apply the first migration:

   ```text
   export DATABASE_URL=postgres://postgres:secret@localhost/app
   cargo run --bin rooq -- migrate diff --name init    # writes migrations/<timestamp>_init.up.sql and .down.sql
   cargo run --bin rooq -- migrate apply
   ```

5. Connect and query:

   ```rust,ignore
   let ctx = DslContext::connect(&std::env::var("DATABASE_URL")?)?;
   let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
   ```

The [Getting started](docs/getting-started.md) guide walks through each step.

## Documentation

### User guide

| Guide | What it covers |
|---|---|
| [Getting started](docs/getting-started.md) | Installation, a first schema, the first migration, connecting, the first queries |
| [Entities](docs/entities.md) | `#[derive(Entity)]` and `schema!`: tables, columns, keys, constraints, indexes, views, every attribute |
| [Types](docs/types.md) | Rust ⇄ PostgreSQL type mapping, enums, composites, domains, ranges, embeddables, JSON, converters |
| [Relationships](docs/relationships.md) | Every relationship kind, `Rel<T>` and loading, `Ref<T>`, paths and implicit joins |
| [Queries](docs/queries.md) | `select`, conditions, operators, functions, joins, subqueries, `multiset`, aliases, JSON output |
| [Writing data](docs/writing-data.md) | Inserts, records, updates, deletes, upserts, saving relationships, transactions, errors |
| [Migrations](docs/migrations.md) | The CLI, `migrate diff` and its safe recipes, lints, CI checks, runtime schema verification |
| [Database-first](docs/database-first.md) | `rooq-codegen`, `rooq.toml`, scaffold and managed modes |
| [Runtime](docs/runtime.md) | `DslContext`, pools, transactions and retries, replicas, structured logging, observers, labels, multi-tenancy |
| [Operations](docs/operations.md) | Soft delete, history and audit, outbox, job queues, retention, partitions, locks, health checks |
| [Security](docs/security.md) | PII, column encryption, erasure, row-level security, roles and grants |

### Developer guide

| Guide | What it covers |
|---|---|
| [Architecture](docs/architecture.md) | The crates and how they fit together, what the macros generate, how migrations are computed |
| [Development](docs/development.md) | Building, the test database, running and blessing tests, conventions, releasing |

### API reference

Every public item is documented, with examples, on [docs.rs/rooq](https://docs.rs/rooq).

## Crates

Applications depend on `rooq` only; it re-exports everything below.

| Crate | Contents |
|---|---|
| [`rooq`](https://crates.io/crates/rooq) | The facade: `prelude`, re-exports, schema verification and the `cli` module |
| [`rooq-entity`](https://crates.io/crates/rooq-entity) | The derive macros (`Entity`, `PgEnum`, `PgComposite`, `PgDomain`, `PgRange`, `Embeddable`, `View`, …) and `schema!` |
| [`rooq-types`](https://crates.io/crates/rooq-types) | `PgType` mapping, PostgreSQL value types, converters, identifiers, errors |
| [`rooq-dsl`](https://crates.io/crates/rooq-dsl) | The expression language: columns, conditions, functions, select lists, SQL rendering |
| [`rooq-core`](https://crates.io/crates/rooq-core) | The entity model: `Entity` and `Table` traits, metadata, relationships, paths |
| [`rooq-exec`](https://crates.io/crates/rooq-exec) | Execution: `DslContext`, statements, records, relation loading, operational features |
| [`rooq-schema`](https://crates.io/crates/rooq-schema) | Schema model, DDL renderer, catalog introspection, diff engine, entity generator |
| [`rooq-migrate`](https://crates.io/crates/rooq-migrate) | Migration files, shadow databases, the diff pipeline, the runner, lints |
| [`rooq-codegen`](https://crates.io/crates/rooq-codegen) | The standalone database-first generator: `cargo install rooq-codegen --version 0.0.1-dev.5` |

## Project status

Rooq is in early development (`0.0.1-dev.5`). The API may change in any release until 1.0, and
every release is described in the [changelog](CHANGELOG.md). Each guide ends with the known
limitations of the features it covers. Depend on an exact development version:

```toml
rooq = "=0.0.1-dev.5"
```

## Contributing

Bug reports and pull requests are welcome. [Development](docs/development.md) explains how to
build the workspace, start the test database and run the test suite.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
Rooq by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any
additional terms or conditions.
