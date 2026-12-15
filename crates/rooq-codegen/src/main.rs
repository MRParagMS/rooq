//! Generate Rooq entity sources from an existing PostgreSQL database.
//!
//! `rooq-codegen` is the database-first entry point of
//! [Rooq](https://docs.rs/rooq). It introspects a database (or a shadow
//! database built from another tool's migration files) and writes a Rust module
//! with one `#[derive(Entity)]` struct per table, the enums, composites and
//! domains, the views, and the `schema!` block.
//!
//! ```text
//! cargo install rooq-codegen --version 0.0.1-dev.6
//! rooq-codegen --database-url postgres://user:pass@localhost/app --out src/db
//! rooq-codegen --out src/db --mode managed --schema sales --exclude audit_log
//! ```
//!
//! Two modes:
//!
//! - `--mode scaffold` (default): generate once; the code is yours from then on,
//!   and the entities own the schema through `rooq migrate diff`. Refuses to
//!   overwrite existing scaffolded code.
//! - `--mode managed`: the schema is owned elsewhere; entities are `external`
//!   and regenerated on every run, and stale generated files are removed.
//!
//! Options: `--database-url` (or `DATABASE_URL`), `--out` (default `src/db`),
//! `--mode`, `--schema` and `--exclude` (repeatable), `--relations
//! auto|to_one_only|off`, `--no-inverse-fields`, `--schema-struct` (default
//! `AppSchema`) and `--config` (default `rooq.toml`). Naming, relationships,
//! type overrides and the source of the schema are configured in `rooq.toml`;
//! see [`rooq::config`](https://docs.rs/rooq/latest/rooq/config/index.html).
//! Exit code 0 on success, 1 on failure, 2 on a usage error.
//!
//! The same generator runs inside a crate as `rooq entities scaffold` (see
//! [`rooq::cli`](https://docs.rs/rooq/latest/rooq/cli/index.html)); this
//! binary exists for crates whose entities don't exist yet, so there is no
//! schema to compile. The [database-first guide](https://github.com/MRParagMS/rooq/blob/main/docs/database-first.md)
//! covers both.

fn main() {
    std::process::exit(rooq::cli::run_codegen(std::env::args_os()));
}
