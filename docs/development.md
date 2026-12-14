# Development

How to build Rooq, run its checks and cut a release. For how the crates fit together, read
[Architecture](architecture.md) first.

- [Prerequisites](#prerequisites)
- [Building](#building)
- [Checks](#checks)
- [Tests that need PostgreSQL](#tests-that-need-postgresql)
- [Documentation](#documentation)
- [Conventions](#conventions)
- [Releasing](#releasing)

## Prerequisites

- **Rust 1.88 or newer.** The workspace uses edition 2024.
- **Docker**, for the migration commands' temporary shadow databases and for a local test
  server. Any PostgreSQL 14–19 server works instead of Docker if you point Rooq at it.
- **PostgreSQL 19 client tools** (optional), for poking at the test database with `psql`.

## Building

```sh
git clone https://github.com/MRParagMS/rooq.git
cd rooq
cargo build --workspace --all-targets
```

The repository layout:

```text
crates/
  rooq-types/      identifiers, errors, PostgreSQL type mapping
  rooq-dsl/        query-building expressions and functions
  rooq-core/       Entity, metadata, tables, relationship paths
  rooq-exec/       DslContext, execution, records, operations
  rooq-schema/     schema model, DDL, introspection, diff, verification
  rooq-migrate/    migration files, shadow databases, lints, runner
  rooq-entity/     proc macros
  rooq/            the facade crate users depend on
  rooq-codegen/    the database-first code generator binary
  rooq-doc-schema/ example entities for documentation (not published)
docs/              the user and developer guides
```

## Checks

Run these before opening a pull request.

```sh
cargo build  --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test   --workspace                 # unit tests, doctests and guide checks
cargo doc    --workspace --no-deps       # must build without warnings
```

`cargo test --workspace` covers:

- **Unit tests** inside the crates: SQL rendering, the diff engine, DDL, introspection
  queries, migration file parsing, lints and the SQL statement splitter. They don't need a
  database.
- **Doctests**: every example in the API documentation, and the example at the top of
  `README.md`, which is compiled as a doctest of the `rooq` crate.
- **Guide checks**: `crates/rooq-doc-schema/tests/guide_*.rs` hold the Rust snippets from
  `docs/*.md`, so the guides can't drift from the API. When you change a snippet in a guide,
  change its copy there too.

## Tests that need PostgreSQL

Database tests use `rooq::dev::fresh_db::<AppSchema>()`, which creates a uniquely named database,
applies the entities' DDL and hands back a connected `DslContext`. It uses the server in
`ROOQ_TEST_DATABASE_URL` (or `ROOQ_SHADOW_DATABASE_URL`), and starts a temporary
`postgres:<pg_version>` Docker container when neither is set. Each test gets its own database,
so tests can run in parallel and leave nothing behind.

A shared local server is faster than a container per run:

```sh
docker run -d --name rooq-pg -e POSTGRES_PASSWORD=rooq -p 55432:5432 postgres:19
export ROOQ_TEST_DATABASE_URL=postgres://postgres:rooq@127.0.0.1:55432/postgres
cargo test --workspace --no-fail-fast
```

| Variable | Effect |
|---|---|
| `ROOQ_TEST_DATABASE_URL` | Server where `fresh_db` creates test databases. Unset: a Docker container is started. |
| `ROOQ_TEST_SHOW` | Print the generated SQL and migration files while the tests run. |
| `ROOQ_SHADOW_DATABASE_URL` | Server for the migration pipeline's shadow databases, instead of a Docker container. |
| `ROOQ_BLESS` | Rewrite golden files (generated entity sources, scaffold output) from the current output instead of comparing. Review the diff before committing. |
| `TRYBUILD=overwrite` | Rewrite the expected compiler errors of the macro UI tests. |

Never commit credentials. Pass connection strings through the environment only.

## Documentation

**API documentation** lives in doc comments. Every public item gets a summary line and, where
it helps, an example. Examples are compiled:

- Prefer runnable examples. Query builders can show their SQL without a database:

  ```rust,ignore
  let (sql, binds) = ctx.select(BOOK.title).from(BOOK).render();
  assert_eq!(sql, "SELECT books.title FROM books");
  ```

- Use `no_run` for examples that need a database connection.
- Use `ignore` only when an example can't compile on its own, and say why next to it.

Examples import the shared entities from `rooq-doc-schema` (`Author`, `Book`, `Genre`,
`BookStatus` and `AppSchema`), so they don't each declare their own:

```rust,ignore
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let book = ctx.fetch_by_pk(BOOK, 42).await?;
/// # Ok(()) }
```

`rooq-doc-schema` is a path-only dev-dependency of each crate. `cargo publish` drops path-only
dev-dependencies, so the published crates don't depend on it.

**Guides** live in `docs/`. Keep them task-oriented: one page per topic, short sections, a
compiled check for every Rust snippet (see [Checks](#checks)).

Build and open the API docs locally:

```sh
cargo doc --workspace --no-deps --open
```

## Conventions

- Don't reformat code you aren't changing. Keep diffs focused.
- Library errors are values of `rooq::Error`. Don't panic on bad input or database state;
  panics are for broken invariants only.
- SQL text is built from identifiers passed through `quote_ident` and bound parameters only. Never format a value
  into SQL.
- Items one crate needs from another but users shouldn't call are `#[doc(hidden)] pub`. Don't
  build on them from outside the workspace; they aren't covered by semver.
- Proc macros emit absolute `::rooq::…` paths and no I/O.
- A new user-facing feature comes with a guide section, API docs with an example, and tests.

## Releasing

All published crates share one version, set once in the workspace `Cargo.toml`.

1. Bump `version` in `[workspace.package]` and in every `rooq-*` entry of
   `[workspace.dependencies]`.
2. Re-bless golden files that embed the version (`ROOQ_BLESS=1`).
3. Add the release to `CHANGELOG.md`.
4. Run every check above, including the database tests.
5. Check that every crate packages:

   ```sh
   cargo package --workspace --exclude rooq-doc-schema
   ```

6. Commit, tag (`git tag v0.0.1-dev.3`) and push the tag.
7. Publish. Cargo publishes the crates in dependency order:

   ```sh
   cargo publish --workspace --exclude rooq-doc-schema
   ```
