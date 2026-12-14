# Architecture

This page is for contributors and for anyone who wants to know what happens under the hood.
To learn how to *use* Rooq, start with the [Getting started](getting-started.md) guide.

- [Design goals](#design-goals)
- [Crates](#crates)
- [What the macros generate](#what-the-macros-generate)
- [Query building and execution](#query-building-and-execution)
- [Records and relationship loading](#records-and-relationship-loading)
- [The schema model](#the-schema-model)
- [The migration pipeline](#the-migration-pipeline)
- [Database-first code generation](#database-first-code-generation)

## Design goals

- **The Rust structs are the schema.** Entities declare tables, columns, constraints, indexes,
  relationships and policies. The database schema, the query DSL and the migrations all come
  from those declarations.
- **No build step.** All generated code comes from proc macros at compile time. No `build.rs`,
  no checked-in generated files, no database connection needed to compile.
- **PostgreSQL does the hard parts.** Migrations come from comparing two real databases rather
  than from parsing SQL. Defaults, types and constraint definitions are normalized by
  PostgreSQL itself, so the diff never guesses.
- **Type-checked SQL.** A wrong column type, a foreign key to the wrong entity or a comparison
  between incompatible types is a compile error.
- **The macros don't do I/O.** Generated code holds data (metadata constants) and thin typed
  wrappers. Everything that talks to a database lives in ordinary library code.

## Crates

Rooq is a workspace of layered crates. Each layer depends only on the ones below it.

```text
                        rooq            (facade: prelude, schema!, CLI, config, dev helpers)
                       /  |  \
           rooq-migrate   |   rooq-codegen (binary)
                 |        |
            rooq-schema   |
                  \       |
                   rooq-exec           (DslContext, execution, records, operations)
                       |
                   rooq-core           (Entity, metadata, tables, relationships)
                       |
                   rooq-dsl            (expressions, functions, select lists, multiset)
                       |
                   rooq-types          (identifiers, errors, PostgreSQL type mapping)

   rooq-entity (proc macros) is used through `rooq` and emits `::rooq::…` paths only.
```

| Crate | Contents |
|---|---|
| `rooq-types` | Quoted identifiers, `Error`/`Result`, the `PgType` mapping between Rust and PostgreSQL types, nullability markers (`NotNull`, `Nullable`), value converters. |
| `rooq-dsl` | `Expr` and `Field`, operators and predicates, the SQL function catalog, select lists and aliases, array and JSON expressions, the `Multiset` type. Pure query building, no I/O. |
| `rooq-core` | The `Entity` trait and its metadata (`EntityMeta`, `ColumnMeta`, …), the `Table` trait, relationship types (`Rel`, `Ref`), to-one and to-many paths, column encryption. |
| `rooq-exec` | `DslContext` and everything that runs SQL: `Select`, `Update`, `Delete`, upserts, records, relationship loading, links, operational features (outbox, queues, retention, partitions), the runtime pool, replicas and observability. |
| `rooq-schema` | `SchemaModel`, the entity → model builder, the DDL renderer, the catalog introspector, the diff engine and runtime schema verification. |
| `rooq-migrate` | Migration files, shadow databases, the diff pipeline, safety lints, the runner and multi-tenant fan-out. |
| `rooq-entity` | The proc macros: `#[derive(Entity)]`, `View`, `PgEnum`, `PgComposite`, `PgDomain`, `PgRange`, `Embeddable`, `EntityKey`, `JsonFields`, `DomainEvent`, `AdvisoryLock` and `schema!`. |
| `rooq` | The crate applications depend on. Re-exports everything, adds `prelude`, the migration CLI (`cli` feature), `rooq.toml` config, dev helpers and `verify_schema`. |
| `rooq-codegen` | A standalone binary: generates entity sources from an existing database. |

A few rules keep the layers honest:

- **Re-exports, not duplicates.** Each upper crate's `dsl`, `rel` and `json` modules
  glob-re-export the lower crate's module and add their own items. `rooq_exec::dsl::Expr` and
  `rooq_dsl::dsl::Expr` are the same type.
- **Only `rooq-exec` and above touch the network.** `deadpool-postgres` appears nowhere below
  `rooq-exec` in the dependency tree.
- **Cross-crate internals are `#[doc(hidden)] pub`.** An item that an upper crate needs but
  users shouldn't call is public and hidden from the docs. It isn't covered by semver.

### Type erasure across the layer boundary

An entity's record type (`BookRecord`) holds a `DslContext`, which lives in `rooq-exec`. The
`Entity` trait lives in `rooq-core`, which can't name `DslContext`. Two hidden trait methods
bridge the gap:

- `Entity::__record(state: Box<dyn Any + Send>) -> Self::Record` turns an erased
  `(DslContext, entity)` pair into the record. `rooq-exec` builds the pair; the macro-generated
  body calls `::rooq::__private::record_from` to unpack it.
- `Entity::__eager_loads()` returns the entity's `eager` relationship loaders as erased boxes.
  `rooq-exec` downcasts them back to its loader type.

Both are implemented by `#[derive(Entity)]`. Users never call them.

## What the macros generate

For an entity `Book` in table `books`, `#[derive(Entity)]` generates:

| Item | Purpose |
|---|---|
| `impl Entity for Book` | Row decoding (`from_row`), column binds, the key type, and `const META: &EntityMeta` (columns, constraints, indexes, relationships, policies, partitioning, …). |
| `BookTable<N>` and `const BOOK` | The table handle. One public field per column, typed `Field<T, N>`. The nullability parameter `N` becomes `Nullable` when the table is reached through an optional join. |
| `NewBook` | Insert shape. Columns with a default, an identity or a generated value are `Option`s. |
| `BookPatch` | Partial update: every column is an `Option`. |
| `BookRecord` | An updatable record: `Deref<Target = Book>`, typed setters (`set_title`), change tracking, `store`, `delete`, `refresh`, and relationship loaders. |
| Path methods | `BOOK.author()` (to-one, an implicit join) and `AUTHOR.books()` (to-many, used in `EXISTS` subqueries, multisets and `select_from`). |
| `const` assertions | Compile-time checks that foreign keys point to registered entities with compatible key types, that identity columns are integers, and that every field type maps to a PostgreSQL type. |

`schema!` generates a unit struct implementing `SchemaDef` (the `SchemaModel`, the PostgreSQL
version, tenancy settings) and `Registered` for each listed entity. That is what the CLI,
`verify_schema` and the dev helpers take as a type parameter.

The macros reject invalid combinations with spanned errors (for example `convert = …` together
with `encrypted(…)`). Those errors are covered by trybuild UI tests.

## Query building and execution

Building and running a query are separate steps.

1. **Building** (`rooq-dsl`, `rooq-core`): `ctx.select(…).from(BOOK).where_(…)` builds a tree of
   typed expressions. The Rust types carry the SQL type and nullability of every expression, so
   `BOOK.price.eq("x")` does not compile.
2. **Rendering**: the tree renders to SQL text with numbered placeholders (`$1`, `$2`, …) and a
   list of binds. Identifiers are quoted whenever they need it (mixed case, reserved words,
   special characters). Values are always bound, never spliced into the SQL. `Select::render()` shows the result without a database.
3. **Execution** (`rooq-exec`): `DslContext` takes a connection from its pool (or uses the open
   transaction), prepares the statement and decodes rows into the selected Rust types. Each
   statement emits a `tracing` span with timing and slow-query reporting.

Implicit joins come from paths. Each `BOOK.author()` in a query adds a `LEFT JOIN` (or an
`INNER JOIN` when the foreign key is `NOT NULL`) to the `FROM` clause, once per distinct path.
To-many paths render as correlated subqueries (`EXISTS`, `multiset`) or as the `FROM` of
`select_from`.

## Records and relationship loading

`fetch_by_pk`, `fetch_records` and the like return records. A record keeps the original row
and a set of changed columns. `store()` writes only the changed columns and, for entities with a
`#[rooq(version)]` column, adds `WHERE version = <old>`. If no row matches, `store()` fails with
`Error::StaleRecord`.

Relationships are loaded in batches. Loading `books` for 100 authors runs one query that
receives all 100 keys and returns the children tagged with their parent, never 100 queries. `eager` relationships are loaded right after
the parent rows; the others are loaded on demand. Loaded values are kept when a record is
refreshed.

## The schema model

`rooq-schema` holds one model, `SchemaModel` (schemas, extensions, enum and composite types,
sequences, tables, columns, constraints, indexes, triggers, functions, views, policies,
grants, publications). Both directions use it:

```text
entities (EntityMeta) ──ModelBuilder──▶ SchemaModel ──ddl::render_schema──▶ SQL
database catalogs    ──introspect────▶ SchemaModel ──codegen::generate──▶ entity sources
```

`diff(current, desired)` compares two models and returns a `Plan`: ordered steps, each with its
SQL, a flag for destructive steps and any lint findings. Steps that cannot run inside a
transaction (`CREATE INDEX CONCURRENTLY`) are kept in a separate list. Renames are never
inferred: a column or table is renamed only when the entity says `renamed_from = "…"`.

`verify(model, live, mode)` compares the entity model with a live database at startup and
reports missing tables, columns, type mismatches and constraint differences.

## The migration pipeline

`migrate diff` writes the next migration by comparing two shadow databases:

```text
entities          ─render DDL──▶ shadow A ─introspect─▶ desired
migrations/*.sql  ─apply all───▶ shadow B ─introspect─▶ current

renames (renamed_from) are executed in B, which is introspected again
diff(current, desired)        ─▶ up plan
up plan applied to B, B diffed again: anything left over is reported
renames reversed in B, diff(B, current) ─▶ down plan
```

Because both sides go through a real PostgreSQL server, defaults such as `now()`, type aliases
such as `int8` and expressions in `CHECK` constraints are compared in their normalized form.
Applying the up plan to B and diffing again proves that the generated file really reaches the
desired schema. Deriving the down plan the same way means the down file undoes exactly what the
up file does.

Shadow databases run on a server you name (`shadow_database_url` or `ROOQ_SHADOW_DATABASE_URL`),
where Rooq creates and drops uniquely named databases, or in a temporary Docker container
running `postgres:<pg_version>`.

The rest of `rooq-migrate`:

- **Files**: `migrations/<UTC timestamp>_<name>.up.sql` and `.down.sql`, plain SQL. The
  layouts of sqlx, refinery, Flyway and dbmate can be read and written too.
- **Lints**: table rewrites, long-held locks, indexes created without `CONCURRENTLY`,
  destructive statements. A lint is silenced per file with
  `-- rooq:allow(<lint>) reason: …`.
- **Runner**: the history lives in `public.rooq_schema_migrations`. An advisory lock stops two
  deployments from migrating at once. Each file runs in its own transaction unless it contains
  `-- rooq:no-transaction`. Checksums detect files edited after they were applied.
- **Tenants**: with schema-per-tenant or database-per-tenant tenancy, the runner applies each
  migration to every tenant.

## Database-first code generation

`rooq-codegen` (also available as `entities scaffold` in the CLI) introspects a live database
into a `SchemaModel` and renders one Rust source file per table, with `#[derive(Entity)]`
structs, `PgEnum` enums for PostgreSQL enum types, relationships inferred from foreign keys and
a `schema!` block. The output is ordinary source code that you own and edit. From then on the
project is entity-first. See [Database-first projects](database-first.md).
