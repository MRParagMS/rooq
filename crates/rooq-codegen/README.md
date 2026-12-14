# rooq-codegen

The database-first generator for [Rooq](https://crates.io/crates/rooq). It reads a PostgreSQL
catalog and writes `#[derive(Entity)]` structs, the `schema!` registry, relations and typed
routine wrappers.

```text
cargo install rooq-codegen --version 0.0.1-dev.3

rooq-codegen --database-url postgres://user@host/db --out src/db                 # scaffold once
rooq-codegen --database-url postgres://user@host/db --out src/db --mode managed  # regenerate on every change
rooq-codegen --help
```

- `--database-url` falls back to `DATABASE_URL`, then to `[source]` in `rooq.toml`.
- **scaffold** (default) generates once; from then on the entities own the schema
  (`rooq migrate diff --baseline`).
- **managed** keeps the database as the source of truth: files carry an `@generated` header and are
  overwritten, and stale generated files are deleted.

Inside a crate that already depends on `rooq`, the same generator is available as
`cargo run --bin rooq -- entities scaffold`.
