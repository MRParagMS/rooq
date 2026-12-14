//! Rooq's entity-first proc macros. Use them through the `rooq` crate:
//! `use rooq::prelude::*;`.
//!
//! The macros emit data and thin typed wrappers only; they never perform I/O.
//! Generated code refers to the runtime by absolute paths (`::rooq::…`); a
//! crate that re-exports Rooq under another path sets
//! `#[rooq(crate = "my_reexport::rooq")]`.
//!
//! | Macro | Applies to | Generates |
//! |---|---|---|
//! | [`Entity`](derive@Entity) | struct with named fields | a table mapping: typed table, record, insert and patch shapes, metadata |
//! | [`View`](derive@View) | struct with named fields | a read-only view or materialized view |
//! | [`PgEnum`](derive@PgEnum) | enum with unit variants | a PostgreSQL `ENUM` type |
//! | [`PgComposite`](derive@PgComposite) | struct with named fields | a composite type |
//! | [`PgDomain`](derive@PgDomain) | newtype struct | a domain |
//! | [`PgRange`](derive@PgRange) | newtype over `PgRange<T>` | a custom range type |
//! | [`Embeddable`](derive@Embeddable) | struct with named fields | columns flattened into the entities that embed it |
//! | [`EntityKey`](derive@EntityKey) | struct with named fields | a composite primary key type for `embedded_id` |
//! | [`JsonFields`](derive@JsonFields) | struct or enum deriving `serde` | a typed JSON document with typed paths |
//! | [`AdvisoryLock`](derive@AdvisoryLock) | any type | an application lock key |
//! | [`DomainEvent`](derive@DomainEvent) | type deriving `Serialize` | an outbox event with a topic |
//! | [`schema!`](schema!) | — | the schema registry listing entities and types |
//!
//! All derives read `#[rooq(…)]` attributes; `JsonFields` also reads
//! `#[serde(…)]`. An unknown or misplaced attribute is a compile error.
//!
//! # Examples
//!
//! ```
//! use rooq::prelude::*;
//!
//! #[derive(PgEnum, Debug, Clone, Copy, PartialEq)]
//! pub enum Plan { Free, Pro }
//!
//! #[derive(Entity, Debug, Clone)]
//! #[rooq(table = "accounts")]
//! pub struct Account {
//!     #[rooq(primary_key, identity = "always")]
//!     pub id: i64,
//!     #[rooq(unique)]
//!     pub email: String,
//!     #[rooq(default = "'free'")]
//!     pub plan: Plan,
//! }
//!
//! rooq::schema! {
//!     pub struct AppSchema;
//!     pg_version = 18;
//!     types      = [Plan];
//!     entities   = [Account];
//! }
//!
//! # fn main() {
//! let (sql, _) = rooq::dsl::select(ACCOUNT.email).from(ACCOUNT).where_(ACCOUNT.plan.eq(Plan::Pro)).render();
//! assert_eq!(sql, "SELECT accounts.email FROM public.accounts WHERE accounts.plan = $1");
//! # }
//! ```

use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

mod attrs;
mod custom_types;
mod embed;
mod entity;
mod features;
mod json_fields;
mod names;
mod ops_derive;
mod pg_enum;
mod relations;
mod schema;

/// Maps a struct to a PostgreSQL table.
///
/// The struct is the row type: every field is a column, except `Rel<…>`
/// relation fields and `#[rooq(skip)]` fields. The table is named after the
/// struct in snake case (`table = "…"` overrides it) and each column after its
/// field. Doc comments on the struct and its fields become
/// `COMMENT ON TABLE` / `COMMENT ON COLUMN`. Every entity must be listed in a
/// [`schema!`](schema!); the derive checks it at compile time.
///
/// # What it generates
///
/// For `struct Book` in table `books`:
///
/// | Item | Description |
/// |---|---|
/// | `impl Entity for Book` | metadata (`Book::META`), row decoding, keys |
/// | `struct BookTable<N>` and `const BOOK: BookTable` | the typed table: one public `Column` field per column (`BOOK.title`), path methods per relationship (`BOOK.author()`, `AUTHOR.books()`), and `BOOK.genres_link()` for managed join tables |
/// | `struct BookRecord` | an updatable record (derefs to `Book`): `set_<field>(…)` setters, `store()`, `delete()`, `hard_delete()`, `restore()`, `refresh()`, `changed_columns()` |
/// | `struct NewBook` | the insert shape: every writable column; columns with a default, identity or version are `Defaultable<T>` |
/// | `struct BookPatch` | the partial-update shape: an `Option<T>` per writable column |
/// | `struct BookKey` | the key type, for a composite primary key only |
/// | `Book::reference(key)` | a `Ref<Book>` without a query |
/// | `Book::lock(key)` | a transaction-scoped advisory lock on one key (entities with a primary key) |
/// | `Book::author`, `Book::genres` | relation constants, for `.load(…)`, link writes and `mapped_by` |
/// | `Book::PKEY`, `Book::ISBN_KEY`, … | constraint names, for matching violations |
/// | `struct BookGenresRow` | the row entity of each managed join table (`book_genres`) |
/// | `struct BookPriceColumns` | the column group of each embedded field |
///
/// It also emits compile-time checks: foreign-key types match the referenced
/// keys, relation cardinalities agree with column nullability, and
/// `Entity::MIN_PG_VERSION` covers the PostgreSQL features in use.
///
/// # Rust types and columns
///
/// A field's type gives its SQL type (`i64` → `bigint`, `String` → `text`,
/// `Decimal` → `numeric`, `DateTime<Utc>` → `timestamptz`, `Vec<T>` → `T[]`,
/// a `#[derive(PgEnum)]` type → its enum, …). `Option<T>` makes the column
/// nullable; every other column is `NOT NULL`. Unsigned integers other than
/// `u32` have no PostgreSQL type and are rejected.
///
/// # Container attributes
///
/// `#[rooq(…)]` on the struct. Several attributes may share one `#[rooq(…)]`,
/// and list attributes (`index`, `unique`, `check`, …) may repeat.
///
/// **Naming and mapping**
///
/// | Attribute | Meaning |
/// |---|---|
/// | `table = "name"` | The table name. Default: the struct name in snake case. |
/// | `schema = "name"` | The PostgreSQL schema. Default: `public`. |
/// | `comment = "…"` | `COMMENT ON TABLE`. Default: the struct's doc comment. |
/// | `renamed_from = "old"` | Migrations rename the table `old` instead of dropping it and creating a new one. |
/// | `external` | Mapped, verified and queried, but never created, altered or dropped by migrations. |
/// | `table_type = "Name"` | The name of the generated table type. Default: `<Struct>Table`. |
/// | `const_name = "NAME"` | The name of the table constant. Default: the struct name in upper snake case. |
/// | `crate = "path"` | The path generated code uses for the `rooq` crate (for re-exports). |
/// | `debug` | Generates `Debug` with `pii` and `encrypted` fields redacted (don't also derive `Debug`). |
/// | `implements(Trait, …)` | Implements column traits on the table type: `SoftDelete`, `Timestamps`, `Versioned`, or your own trait (an empty impl). |
/// | `link_table` | Internal: marks the generated row entity of a join table. |
///
/// **Keys and constraints**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `primary_key(a, b, …)` | `PRIMARY KEY (a, b)`, a composite key over fields `a`, `b`. Options: `name = "…"`, `include(c, …)`, `without_overlaps` (temporal key, PG18+), `with_(k = v, …)`, `tablespace = "…"`, `deferrable`, `initially_deferred`. |
/// | `no_primary_key` | The table has no primary key (`Key = ()`; no `fetch_by_pk`, no records). |
/// | `unique(columns(a, b), …)` | `UNIQUE (a, b)`. Options: `name`, `nulls_not_distinct` / `nulls_distinct`, `deferrable`, `initially_deferred`, `include(…)`, `without_overlaps`, `with_(…)`, `tablespace`. |
/// | `check = "SQL"` or `check(sql = "SQL", …)` | `CHECK (SQL)`. Options: `name`, `not_valid`, `not_enforced` (PG18+), `no_inherit`. |
/// | `foreign_key(columns(a, b), references = Entity, …)` | A composite `FOREIGN KEY (a, b) REFERENCES …`. Options: `ref_columns(x, y)` (default: the target's primary key), `on_delete`, `on_update`, `match_ = "full" \| "simple"`, `name`, `deferrable`, `initially_deferred`, `not_valid`, `not_enforced`, `period` (temporal, PG18+). |
/// | `exclude(elements("col WITH op", …), …)` | `EXCLUDE USING gist (col WITH op, …)`. Options: `using = "method"`, `include(…)`, `where_ = "SQL"`, `name`, `deferrable`, `initially_deferred`. |
///
/// Referential actions (`on_delete`, `on_update`) are `"no action"`,
/// `"restrict"`, `"cascade"`, `"set null"` or `"set default"`;
/// `on_delete = set_null(col, …)` / `set_default(col, …)` limits the action to
/// some columns (PG15+).
///
/// **Indexes and statistics**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `index(columns(a, b), …)` | `CREATE INDEX ON t (a, b)`. Instead of `columns`: `expr = "SQL"` (expression index) or `json_path(field, key, …)` (a typed JSON path). Options: `name`, `method = "btree" \| "hash" \| "gin" \| "gist" \| "spgist" \| "brin"`, `unique`, `where_ = "SQL"` (partial), `include(…)`, `nulls_not_distinct`, `opclass = "…"`, `with_(k = v, …)`, `tablespace`, `concurrently` (accepted; indexes on existing tables are always built concurrently). |
/// | `statistics(columns(a, b), …)` | `CREATE STATISTICS`. Options: `name`, `kinds(ndistinct, dependencies, mcv)` (default: all), `exprs("SQL", …)`. |
///
/// **Storage and durability**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `with_(k = v, …)` | Table storage parameters: `WITH (fillfactor = 90, …)`. Booleans render `on`/`off`. |
/// | `profile = "…"` | Storage parameters for a workload: `update_heavy`, `append_only`, `queue` or `general`. |
/// | `storage(k = v, …)` | Overrides individual parameters of the profile. |
/// | `layout = "packed" \| "declared"` | `packed` orders columns by alignment in `CREATE TABLE` to save space. |
/// | `durability = "relaxed" \| "strict"` | `relaxed`: transactions that write only relaxed entities may commit without waiting for the WAL flush. |
/// | `unlogged` | `CREATE UNLOGGED TABLE`. |
///
/// **Partitioning**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `partition_by = "range (col)"` | `PARTITION BY RANGE (col)` (also `list (…)`, `hash (…)`). |
/// | `partition(name = "…", values = "…")` | A partition created with the table: `values = "FROM (…) TO (…)"` / `"IN (…)"` (`FOR VALUES` is added), or `default` for the default partition. |
/// | `partitions(interval = "1 month", …)` | Range partitions created ahead and expired by Rooq. Options: `premake = n` (default 3), `retention = "12 months"`, `on_expire = "detach" \| "drop"`, `default`, `modulus = n` (hash partitions instead of `interval`), `require_key_filter` (queries must constrain the partition key), `external` (partitions are managed outside Rooq). |
///
/// **Security**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `rls(enable)` / `rls(enable, force)` / `rls` | `ENABLE` (and `FORCE`) `ROW LEVEL SECURITY`. `rls(disabled)` keeps the policies but leaves security off. |
/// | `policy(name = "…", …)` | `CREATE POLICY`. Options: `for_ = "all" \| "select" \| "insert" \| "update" \| "delete"`, `to = "role, …"` or `to("a", "b")`, `using = "SQL"`, `with_check = "SQL"`, `permissive` (default) / `restrictive`. |
/// | `grants(readonly = "none" \| "select")` | `none` hides the table from the schema's readonly role. |
///
/// **Foreign tables**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `foreign_table(server = "…", options(k = "v", …))` | `CREATE FOREIGN TABLE … SERVER … OPTIONS (…)`. |
///
/// **Operations and governance**
///
/// | Attribute | Meaning |
/// |---|---|
/// | `tenant_scoped` | Rows belong to a tenant: the field marked `#[rooq(tenant)]` is filtered and set automatically. |
/// | `global` | The entity is shared by all tenants (opts out of tenancy). |
/// | `history` / `history(…)` | Records every change. Options: `mode = "system_versioned"` (default: a `<table>_history` table and a `sys_period` column) or `"changes"` (changed columns in the shared `rooq_audit` table), `actor_setting = "app.actor"`, `retention = "7 years"`. |
/// | `soft_delete` / `soft_delete(…)` | Deletes set a timestamp column instead of removing the row, and queries skip deleted rows. Options: `column = "deleted_at"`, `cascade = [Entity::relation, …]`, `mode = "column" \| "archive"` (`archive` moves deleted rows to `<table>_archive`). |
/// | `queue` / `queue(…)` | The table is a job queue. Options: `lease = "5 minutes"`, `max_attempts = 8`, `backoff = "exponential(30s, 1h)"`, `notify = "channel"`. |
/// | `emit_changes(topic = "…", …)` | Every write emits a change event to the outbox. Options: `via = "app" \| "trigger" \| "logical"`, `include_pii(field, …)`. |
/// | `retention(keep = "90 days", by = field)` | Rows older than `keep` (by timestamp `field`) are removed by `enforce_retention`. |
/// | `erase = "delete" \| "anonymize"` | What `erase_subject` does with the subject's own row. |
/// | `replica_identity = "…"` | `REPLICA IDENTITY`: `"default"`, `"full"`, `"nothing"` or `"index(name)"`. |
/// | `publication = "name"` / `publication = ["a", "b"]` | Publications that list the table. |
/// | `warm` | CRUD statements are prepared on every new connection. |
/// | `lock_timeout = "1s"` | `SET LOCAL lock_timeout` for every statement that writes the table (`ms`, `s`, `min`). |
/// | `read_from = "primary" \| "replica"` | Where reads of the table go when replicas are configured. |
///
/// Interval values (`"5 minutes"`, `"30s"`, `"1h"`, `"7 years"`) take the units
/// `s`, `min`, `h`, `day`, `week`, `month` and `year`, with their long forms.
///
/// # Field attributes
///
/// `#[rooq(…)]` on a field.
///
/// **Column**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `column = "name"` | The column name. Default: the field name. |
/// | `skip` | Not a column: the field is left out of every statement and set to `Default::default()` when a row is read. |
/// | `comment = "…"` | `COMMENT ON COLUMN`. Default: the field's doc comment. |
/// | `renamed_from = "old"` | Migrations rename column `old` instead of dropping it. |
/// | `default = "SQL"` | `DEFAULT SQL`; the field becomes `Defaultable<T>` in the insert shape. |
/// | `generated = "SQL"` with `stored` or `virtual` | `GENERATED ALWAYS AS (SQL) STORED` / `VIRTUAL` (PG18+). Not writable. |
/// | `identity = "always" \| "by_default"` | `GENERATED ALWAYS / BY DEFAULT AS IDENTITY`. |
/// | `identity(always \| by_default, …)` | With sequence options: `start`, `increment`, `minvalue`, `maxvalue`, `cache`, `cycle`, `sequence_name = "…"` (`no_minvalue`, `no_maxvalue` and `no_cycle` are accepted and do nothing). |
/// | `collate = "…"` | `COLLATE "…"`. |
/// | `nullable_in_db` | The column is nullable in the database although the field isn't an `Option`. |
/// | `backfill = "SQL"` | The value existing rows get when the column is added as `NOT NULL`. |
/// | `using = "SQL"` | The `USING` conversion when a migration changes the column's type. |
/// | `not_null(name = "…", not_valid, no_inherit)` | Options of the column's `NOT NULL` constraint (named, unvalidated, `NO INHERIT`; PG18+). |
///
/// **Type**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `len = n` | `varchar(n)` |
/// | `char_len = n` | `char(n)` |
/// | `numeric(p)` / `numeric(p, s)` | `numeric(p)` / `numeric(p,s)` |
/// | `precision = p` | `timestamp(p)`, `time(p)`, `interval(p)` |
/// | `fields = "day to second"` | `interval day to second` (any interval field list) |
/// | `bits = n` / `bits(n, varying)` | `bit(n)` / `bit varying(n)` |
/// | `dims = n` | `vector(n)` and other extension types with a dimension |
/// | `array_dims = n` | An `n`-dimensional array type (`int4[][]`). |
/// | `enforce_dims` | `CHECK (array_ndims(col) = n)`. |
/// | `array_len = k` | `CHECK (cardinality(col) = k)`. |
/// | `sql_type = "…"` | The SQL type, verbatim. |
/// | `convert = Converter` | Maps the field through a `Converter` to a database type. |
/// | `jsonb` / `json` | A JSON document: `jsonb`, or `json` (text). Options: `object` / `array` (require that JSON type), `shape_check = "none" \| "keys" \| "types"` (a `CHECK` for typed documents), `depth = n` (default 2), `update = "document" \| "paths"` (`paths`: updates write only the changed paths; `jsonb` only), `upgrade = path::to::fn` (converts old documents when read), `json_schema` (a `pg_jsonschema` check). |
///
/// **Keys, constraints and indexes**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `primary_key` / `primary_key(…)` | Part of the primary key (on several fields: a composite key, in field order). Options: `name`, `include(…)`, `with_(…)`, `tablespace`, `deferrable`, `initially_deferred`. |
/// | `unique` / `unique(…)` | `UNIQUE (col)`. Options as for the container form, without `columns` and `without_overlaps`. |
/// | `check = "SQL"` / `check(…)` | `CHECK (SQL)` on the column. Options as for the container form. |
/// | `index` / `index(…)` | `CREATE INDEX ON t (col)`. Options as for the container form, without `columns` and `expr`. |
/// | `references = Entity` | `FOREIGN KEY (col) REFERENCES entity` (its primary key), plus a to-one path on the table type named after the field without `_id` (`BOOK.author()`). `Self` references the entity itself. |
/// | `references(Entity, …)` | With options: `ref_column = "…"` (a referenced column other than the primary key), `path = "name"` (the path method's name), `inverse = "name"` (adds a to-many path on the target's table), `on_delete`, `on_update`, `match_`, `name`, `deferrable`, `initially_deferred`, `not_valid`, `not_enforced`, `period`. These options may also stand next to `references = Entity` in the same field. |
/// | `version` | Optimistic locking: an integer counter checked and incremented by every record write. |
/// | `timestamp` | Optimistic locking by a timestamp set to `clock_timestamp()` on every write. |
/// | `numbered(within = parent)` / `numbered(within = (a, b), counter = "table.column")` | A number that restarts per parent (line 1, 2, 3 of each order), allocated on insert; `counter` keeps the next value in a column of the parent table. |
/// | `key_allocation = "batched" \| "pooled" \| "client_generated"` | How keys are obtained before an insert: one `nextval` each, blocks of the identity's `increment`, or UUIDv7 made in the client. |
///
/// **Storage and statistics**
///
/// | Attribute | PostgreSQL |
/// |---|---|
/// | `storage = "plain" \| "external" \| "extended" \| "main" \| "default"` | `ALTER COLUMN … SET STORAGE` |
/// | `compression = "pglz" \| "lz4" \| "default"` | `COMPRESSION …` |
/// | `statistics = n` | `SET STATISTICS n` (0 to 10000) |
/// | `n_distinct = x`, `n_distinct_inherited = x` | `ALTER COLUMN … SET (n_distinct = x)`: a positive value is a count of distinct values, a negative one a fraction of the row count. |
/// | `security_label(provider = "…", label = "…")` | `SECURITY LABEL FOR provider ON COLUMN …` |
/// | `grant(select("role", …), update(…), insert(…), references(…))` | Column privileges: `GRANT SELECT (col) ON t TO role`. |
/// | `fdw_options(column_name = "…")` | Column options of a foreign table. |
///
/// **Privacy and encryption**
///
/// | Attribute | Meaning |
/// |---|---|
/// | `pii` / `pii(erase = "null" \| "redact" \| "hash")` | Personal data: redacted in logs and change events, marked in the catalog; `erase` says how `erase_subject` clears it. |
/// | `encrypted(key = "name")` | Encrypted in the client (AES-256-GCM) and stored as `bytea`, with keys from the installed `KeyProvider`. The table column becomes opaque: no comparisons. |
/// | `encrypted(key = per_subject(Entity::field))` | One key per subject (crypto-shredding): erasing the subject makes its values unreadable. |
/// | `encrypted(key = "…", searchable)` / `searchable(normalize = "lowercase,trim")` | Adds a blind-index column `<col>_bidx`, so equality filters work. Normalization steps: `lowercase`, `uppercase`, `trim`, `digits`, `alphanumeric`, `collapse_spaces`. `searchable` may also follow `encrypted(…)` as its own attribute. |
/// | `erase = "delete" \| "anonymize" \| "keep"` | On a foreign-key field: what `erase_subject` does with rows that point at an erased subject. |
/// | `tenant` | The tenant column of a `tenant_scoped` entity. |
/// | `skewed` | Values are unevenly distributed: queries filtering on the column use custom plans. |
///
/// **Embedding**
///
/// | Attribute | Meaning |
/// |---|---|
/// | `embed` / `embed(prefix = "…")` | The field's type derives [`Embeddable`](derive@Embeddable); its fields become columns named `<prefix><name>`. Default prefix: `<field>_`. |
/// | `embedded_id` / `embedded_id(prefix = "…")` | The field's type derives [`EntityKey`](derive@EntityKey) and is the primary key. Default prefix: none. |
///
/// # Relation attributes
///
/// A `Rel<T>` field takes exactly one relation attribute. `T` is the
/// cardinality: `E`, `Option<E>`, `Vec<E>`, or `BTreeMap<K, E>` with
/// `map_key`. Relations are loaded only on request (`.load(Author::books)`).
///
/// | Attribute | Options |
/// |---|---|
/// | `many_to_one(join_column = fk_field)` | The foreign key is on this entity: `join_column = field` or `join_columns(a, b)`; `fetch`, `strategy`. |
/// | `one_to_one(join_column = fk_field)` / `one_to_one(mapped_by = Target::fk_field)` | The owning side (foreign key here) or the inverse side (foreign key on the target); `fetch`, `strategy`. |
/// | `one_to_many(mapped_by = Child::fk_field)` | The children's foreign key points here. Options: `order_by = "SQL"`, `order_column = "position"` (list order kept by link writes), `orphan_removal` (children removed from the list are deleted), `fetch`, `strategy`. |
/// | `one_to_many(join_table(…))` | Children linked through a join table; `order_by`, `fetch`, `strategy`. |
/// | `many_to_many` / `many_to_many(join_table(…))` | Through a join table Rooq creates and manages. `join_table` options: `name` (default `<owner table>_<field>`), `schema`, `join_column`, `inverse_join_column`, `join_columns(key_field = "col", …)`, `inverse_join_columns(…)`, `shared(col, …)` (columns both keys contain, stored once). |
/// | `many_to_many(mapped_by = Target::field)` | The inverse side of another entity's `many_to_many`. |
/// | `many_to_many(through = Junction)` / `through(Junction, from = field, to = field)` | Through a junction entity you declare (for link columns your code writes). |
///
/// More `many_to_many` options: `order_by`, `ordered(column = "position")`,
/// `column(name = "…", ty = Type, default = "SQL")` (an extra join-table
/// column filled by the database), `no_reverse_index`, `no_self_link`,
/// `on_delete = "…"` / `inverse_on_delete = "…"` (actions of the join table's
/// foreign keys), `deferrable`, `map_key = Target::field`, `fetch`,
/// `strategy`.
///
/// `element_collection` stores scalar values in a table of their own
/// (`Rel<Vec<String>>`, `Rel<BTreeMap<String, i32>>`). Options: `table`,
/// `schema`, `join_column`, `column` (the value column), `ordered(column = "…")`,
/// `len = n` (`varchar(n)` values), `map_key` / `map_key(column = "…", len = n)`,
/// `fetch`.
///
/// Common options: `fetch = "explicit" | "always"` (`always` loads the
/// relation whenever the owner is fetched) and
/// `strategy = "auto" | "batch" | "subquery" | "join_aggregate"` (the shape of
/// the loading statement).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// /// A library member.
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "members")]
/// pub struct Member {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(unique, len = 200)]
///     pub email: String,
///     #[rooq(default = "now()")]
///     pub joined_at: DateTime<Utc>,
/// }
///
/// rooq::schema! { pub struct Library; pg_version = 18; entities = [Member]; }
///
/// # fn main() {
/// // The typed table.
/// let (sql, _) = rooq::dsl::select(MEMBER.email).from(MEMBER).render();
/// assert_eq!(sql, "SELECT members.email FROM public.members");
///
/// // Metadata and constraint names.
/// assert_eq!(Member::META.comment, Some("A library member."));
/// assert_eq!(Member::EMAIL_KEY, "members_email_key");
///
/// // The insert shape: `id` is generated, `joined_at` may be left to its default.
/// let new = NewMember { email: "ann@example.com".into(), joined_at: Defaultable::Default };
/// # let _ = new;
/// # }
/// ```
///
/// Relationships, from the schema used throughout Rooq's documentation:
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "authors")]
/// pub struct Author {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub name: String,
///     #[rooq(one_to_many(mapped_by = Book::author_id, order_by = "title"))]
///     pub books: Rel<Vec<Book>>,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "books", index(columns(author_id)))]
/// pub struct Book {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub title: String,
///     #[rooq(references = Author, on_delete = "set null")]
///     pub author_id: Option<i64>,
///     #[rooq(numeric(10, 2), check = "price >= 0")]
///     pub price: Decimal,
///     #[rooq(version)]
///     pub version: i32,
///     #[rooq(many_to_one(join_column = author_id))]
///     pub author: Rel<Option<Author>>,
/// }
///
/// rooq::schema! { pub struct Store; pg_version = 18; entities = [Author, Book]; }
///
/// # fn main() {
/// // Authors with at least one book over 50: a semi-join on the to-many path.
/// let (sql, _) = rooq::dsl::select(AUTHOR.name)
///     .from(AUTHOR)
///     .where_(AUTHOR.books().exists(|b| b.price.gt(Decimal::new(50, 0))))
///     .render();
/// assert_eq!(sql, "SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.price > $1)");
/// assert_eq!(Book::AUTHOR_ID_FKEY, "books_author_id_fkey");
/// # }
/// ```
#[proc_macro_derive(Entity, attributes(rooq))]
pub fn derive_entity(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    entity::derive(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Maps a Rust enum to a PostgreSQL `ENUM` type.
///
/// Each unit variant becomes one label, in declaration order (PostgreSQL
/// orders enum values that way, so `<`, `>` and `ORDER BY` follow it). List the
/// enum in `types = [...]` of [`schema!`](macro@schema) so migrations create
/// `CREATE TYPE … AS ENUM (…)` and add, rename and reorder labels.
///
/// # What it generates
///
/// - `ToSql` and `FromSql`, so the enum is a column type, a bind value and a
///   query result. Reading a label the enum doesn't know is an error.
/// - `PgType` (the qualified type name and its definition for migrations) and
///   `ArrayElement`, so `Vec<YourEnum>` maps to `your_enum[]`.
/// - The DSL value conversions, so `COLUMN.eq(YourEnum::Variant)` works, and
///   `KeyValue`, so the enum can be a primary or foreign key.
///
/// The enum needs unit variants only and must implement `Clone` and `Debug`.
///
/// # Container attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `name = "…"` | The type name. Default: the enum name in snake case. | `CREATE TYPE name` |
/// | `schema = "…"` | The schema of the type. Default: `public`. | `CREATE TYPE schema.name` |
/// | `rename_all = "…"` | How variant names become labels: `snake_case` (default), `lowercase`, `UPPERCASE`, `SCREAMING_SNAKE_CASE`, `kebab-case`, `camelCase`, `PascalCase`, or `none` (the variant name as written). | the labels |
/// | `renamed_from = "old"` | Migrations rename the type `old` instead of creating a new one. | `ALTER TYPE old RENAME TO name` |
///
/// # Variant attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `rename = "label"` | The label of this variant, overriding `rename_all`. | the label |
/// | `renamed_from = "old"` | Migrations rename the label `old` instead of adding a new one. | `ALTER TYPE … RENAME VALUE 'old' TO 'label'` |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
/// #[rooq(name = "order_state", rename_all = "SCREAMING_SNAKE_CASE")]
/// pub enum OrderState {
///     New,
///     Paid,
///     #[rooq(rename = "SHIPPED_OUT", renamed_from = "SENT")]
///     Shipped,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "orders")]
/// pub struct Order {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(default = "'NEW'")]
///     pub state: OrderState,
/// }
///
/// rooq::schema! { pub struct Shop; pg_version = 18; types = [OrderState]; entities = [Order]; }
///
/// # fn main() {
/// let ddl = rooq::schema::ddl::render_schema(&Shop::model(), true);
/// assert!(ddl.contains("CREATE TYPE public.order_state AS ENUM ('NEW', 'PAID', 'SHIPPED_OUT');"));
///
/// let (sql, _) = rooq::dsl::select(ORDER.id).from(ORDER).where_(ORDER.state.ne(OrderState::Shipped)).render();
/// assert_eq!(sql, "SELECT orders.id FROM public.orders WHERE orders.state <> $1");
/// # }
/// ```
#[proc_macro_derive(PgEnum, attributes(rooq))]
pub fn derive_pg_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    pg_enum::derive(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Maps a struct to a PostgreSQL composite type.
///
/// The struct's named fields become the attributes of
/// `CREATE TYPE name AS (…)`, in declaration order, with SQL types derived
/// from the Rust types as for entity columns (`Option<T>` attributes may be
/// `NULL`). Use the struct as a column type (`pub billing: Option<Address>`)
/// and list it in `types = [...]` of [`schema!`](macro@schema) so migrations
/// create and alter the type. Composites travel in PostgreSQL's binary record
/// format.
///
/// # What it generates
///
/// - `ToSql` and `FromSql` for the binary record format.
/// - `PgType` (the qualified type name and its definition for migrations) and
///   `ArrayElement`, so `Vec<Address>` maps to `address[]`.
///
/// The struct needs at least one named field.
///
/// # Container attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `name = "…"` | The type name. Default: the struct name in snake case. | `CREATE TYPE name AS (…)` |
/// | `schema = "…"` | The schema of the type. Default: `public`. | `CREATE TYPE schema.name` |
///
/// # Field attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `rename = "…"` | The attribute name. Default: the field name. | the attribute name |
/// | `sql_type = "…"` | The attribute type, verbatim. Default: derived from the field type. | the attribute type |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(PgComposite, Debug, Clone, PartialEq)]
/// #[rooq(name = "address")]
/// pub struct Address {
///     pub street: String,
///     pub city: String,
///     #[rooq(rename = "postal_code", sql_type = "varchar(10)")]
///     pub zip: Option<String>,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "customers")]
/// pub struct Customer {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub billing: Option<Address>,
/// }
///
/// rooq::schema! { pub struct Crm; pg_version = 18; types = [Address]; entities = [Customer]; }
///
/// # fn main() {
/// let ddl = rooq::schema::ddl::render_schema(&Crm::model(), true);
/// assert!(ddl.contains("CREATE TYPE public.address AS (street text, city text, postal_code varchar(10));"));
/// # }
/// ```
#[proc_macro_derive(PgComposite, attributes(rooq))]
pub fn derive_pg_composite(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    custom_types::derive_composite(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Maps a newtype to a PostgreSQL domain.
///
/// A domain is a base type with constraints: `CREATE DOMAIN email AS text
/// CHECK (…)`. The derive goes on a tuple struct with one field
/// (`struct Email(pub String)`); the field's type gives the base type unless
/// `base` names one. Use the newtype as a column type and list it in
/// `types = [...]` of [`schema!`](macro@schema) so migrations create the
/// domain and keep its default and constraints in step.
///
/// # What it generates
///
/// - `ToSql` and `FromSql`, delegating to the inner type.
/// - `PgType` (the qualified domain name and its definition for migrations)
///   and `ArrayElement`.
/// - The DSL value conversions, so `COLUMN.eq(Email(…))` works, and
///   `KeyValue`, so the newtype can be a key (it must implement `Clone` and
///   `Debug`).
///
/// # Container attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `name = "…"` | The domain name. Default: the struct name in snake case. | `CREATE DOMAIN name` |
/// | `schema = "…"` | The schema of the domain. Default: `public`. | `CREATE DOMAIN schema.name` |
/// | `base = "…"` | The base type, verbatim. Default: the SQL type of the inner field. | `AS base` |
/// | `not_null` | The domain rejects `NULL`. | `NOT NULL` |
/// | `default = "SQL"` | The default of columns of this type. | `DEFAULT SQL` |
/// | `collate = "…"` | The collation of a text domain. | `COLLATE "…"` |
/// | `check = "SQL"` | A constraint over `VALUE`; may repeat. The constraints are named `<name>_check`, `<name>_check1`, … | `CONSTRAINT … CHECK (SQL)` |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(PgDomain, Debug, Clone, PartialEq, Eq)]
/// #[rooq(name = "email", check = "VALUE ~ '^[^@]+@[^@]+$'", check = "length(VALUE) <= 320")]
/// pub struct Email(pub String);
///
/// #[derive(PgDomain, Debug, Clone, Copy, PartialEq)]
/// #[rooq(base = "numeric(5,2)", not_null, default = "0", check = "VALUE BETWEEN 0 AND 100")]
/// pub struct Percentage(pub Decimal);
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "customers")]
/// pub struct Customer {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub email: Email,
///     pub discount: Percentage,
/// }
///
/// rooq::schema! { pub struct Crm; pg_version = 18; types = [Email, Percentage]; entities = [Customer]; }
///
/// # fn main() {
/// let ddl = rooq::schema::ddl::render_schema(&Crm::model(), true);
/// assert!(ddl.contains("CREATE DOMAIN public.percentage AS numeric(5,2)"), "{ddl}");
///
/// let (sql, _) = rooq::dsl::select(CUSTOMER.id)
///     .from(CUSTOMER)
///     .where_(CUSTOMER.email.eq(Email("ada@example.com".into())))
///     .render();
/// assert_eq!(sql, "SELECT customers.id FROM public.customers WHERE customers.email = $1");
/// # }
/// ```
#[proc_macro_derive(PgDomain, attributes(rooq))]
pub fn derive_pg_domain(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    custom_types::derive_domain(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Maps a newtype over `PgRange<T>` to a custom PostgreSQL range type.
///
/// PostgreSQL's built-in ranges (`int4range`, `tstzrange`, `daterange`, …)
/// need no derive: use `PgRange<T>` directly. Derive `PgRange` on a tuple
/// struct with one `PgRange<T>` field to declare a range over another
/// subtype, `CREATE TYPE name AS RANGE (SUBTYPE = …)`. List the newtype in
/// `types = [...]` of [`schema!`](macro@schema) so migrations create it.
///
/// # What it generates
///
/// - `ToSql` and `FromSql`, delegating to the inner `PgRange<T>`.
/// - `PgType` (the qualified type name and its definition for migrations),
///   `ArrayElement`, and `RangeType`, so the range operators of the DSL
///   (`contains`, `overlaps`, …) apply to columns of this type.
///
/// # Container attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `subtype = "…"` | Required. The SQL type of the bounds, written as PostgreSQL spells it. | `SUBTYPE = …` (verbatim) |
/// | `name = "…"` | The type name. Default: the struct name in snake case. | `CREATE TYPE name AS RANGE` |
/// | `schema = "…"` | The schema of the type. Default: `public`. | `CREATE TYPE schema.name` |
/// | `multirange = "…"` | The name of the matching multirange type. | `MULTIRANGE_TYPE_NAME = …` |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(PgRange, Debug, Clone, PartialEq)]
/// #[rooq(name = "floatrange", subtype = "float8", multirange = "floatmultirange")]
/// pub struct FloatRange(pub PgRange<f64>);
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "bands")]
/// pub struct Band {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub score: FloatRange,
/// }
///
/// rooq::schema! { pub struct Scores; pg_version = 18; types = [FloatRange]; entities = [Band]; }
///
/// # fn main() {
/// let ddl = rooq::schema::ddl::render_schema(&Scores::model(), true);
/// assert!(ddl.contains(
///     "CREATE TYPE public.floatrange AS RANGE (SUBTYPE = float8, MULTIRANGE_TYPE_NAME = public.floatmultirange);"
/// ));
/// let _ = FloatRange(PgRange::closed_open(0.5, 1.5));
/// # }
/// ```
#[proc_macro_derive(PgRange, attributes(rooq))]
pub fn derive_pg_range(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    custom_types::derive_range(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `AdvisoryLock`: a named application lock backed by a
/// PostgreSQL advisory lock.
///
/// The type names one lock. `ctx.lock(&L)` and `ctx.try_lock(&L)` take it for
/// the rest of the transaction (`pg_advisory_xact_lock`), and
/// `ctx.lock_session(&L)` / `ctx.try_lock_session(&L)` hold it across
/// transactions until released. Rooq hashes the lock key to the 64-bit
/// number PostgreSQL locks on.
///
/// # What it generates
///
/// `impl AdvisoryLock` with `fn lock_key(&self) -> String`, returning the
/// `key` attribute, or `module_path::TypeName` when there is none.
///
/// # Container attributes
///
/// | Attribute | Meaning |
/// |---|---|
/// | `key = "…"` | The lock key. Default: the type's module path and name, such as `"my_app::jobs::NightlyReport"`. Give an explicit key when other programs take the same lock or the type might move. |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::AdvisoryLock;
///
/// /// Only one instance runs the nightly report.
/// #[derive(AdvisoryLock)]
/// #[rooq(key = "nightly-report")]
/// pub struct NightlyReport;
///
/// assert_eq!(NightlyReport.lock_key(), "nightly-report");
/// ```
///
/// Taking it in a transaction:
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(rooq::AdvisoryLock)]
/// # #[rooq(key = "nightly-report")]
/// # pub struct NightlyReport;
/// # async fn run(ctx: DslContext) -> rooq::Result<()> {
/// ctx.transaction(async |tx: DslContext| {
///     if !tx.try_lock(&NightlyReport).await? {
///         return Ok(()); // another instance is running it
///     }
///     // … the report …
///     Ok(())
/// })
/// .await?;
/// # Ok(())
/// # }
/// ```
#[proc_macro_derive(AdvisoryLock, attributes(rooq))]
pub fn derive_advisory_lock(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    ops_derive::derive_advisory_lock(input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Implements `DomainEvent`: a message published through the transactional
/// outbox.
///
/// `tx.publish(&event)` writes the serialized event to the outbox table in
/// the same transaction as the business change, so the event exists exactly
/// when the change commits. The schema needs `outbox = true` in
/// [`schema!`](macro@schema). The type must implement `serde::Serialize`;
/// its JSON form is the payload.
///
/// # What it generates
///
/// `impl DomainEvent` with `const TOPIC: &str`, and, when `key` is given,
/// `fn event_key(&self) -> Option<String>` returning that field as a string
/// (without `key`, events have no key).
///
/// # Container attributes
///
/// | Attribute | Meaning |
/// |---|---|
/// | `topic = "…"` | Required. The topic the event is published to. |
/// | `key = "field"` | The field whose `to_string()` is the event key (consumers use it for ordering and partitioning). |
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq::DomainEvent;
///
/// /// Published in the transaction that places the order.
/// #[derive(DomainEvent, serde::Serialize)]
/// #[rooq(topic = "shop.order_placed", key = "customer_id")]
/// pub struct OrderPlaced {
///     pub order_id: i64,
///     pub customer_id: i64,
/// }
///
/// let e = OrderPlaced { order_id: 7, customer_id: 42 };
/// assert_eq!(OrderPlaced::TOPIC, "shop.order_placed");
/// assert_eq!(e.event_key(), Some("42".to_string()));
/// ```
///
/// Publishing it:
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(rooq::DomainEvent, serde::Serialize)]
/// # #[rooq(topic = "shop.order_placed", key = "customer_id")]
/// # pub struct OrderPlaced { pub order_id: i64, pub customer_id: i64 }
/// # async fn run(ctx: DslContext) -> rooq::Result<()> {
/// ctx.transaction(async |tx: DslContext| {
///     // … insert the order …
///     tx.publish(&OrderPlaced { order_id: 7, customer_id: 42 }).await?;
///     Ok(())
/// })
/// .await?;
/// # Ok(())
/// # }
/// ```
#[proc_macro_derive(DomainEvent, attributes(rooq))]
pub fn derive_domain_event(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as syn::DeriveInput);
    ops_derive::derive_domain_event(input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Describes the shape of a typed JSON document: typed paths into it, shape
/// checks, and its `jsonb` mapping.
///
/// Derive it, together with `serde::Serialize` and `serde::Deserialize`, on
/// the type stored in a JSON column. The column field then has the type
/// itself (`pub specs: Specs`, stored as `jsonb`; add `#[rooq(jsonb(…))]`
/// for options) and `COLUMN.fields()` gives typed paths: `specs.fields().weight_g()`
/// is a typed expression over `specs -> 'weightG'`. Paths nest through fields
/// whose types also derive `JsonFields`.
///
/// The derive reads the `serde` attributes, so paths and checks use the keys
/// `serde` writes: `rename_all`, `rename`, `alias`, `default`, `flatten`,
/// `skip` / `skip_serializing` / `skip_deserializing`, and `tag` on enums.
/// It takes no `#[rooq(…)]` attributes of its own.
///
/// # What it generates
///
/// - `struct <Name>JsonPaths`, with one method per field returning the typed
///   path; for an enum, one `is_<variant>()` condition per variant.
/// - `JsonType` and `JsonFields`, which give columns of the type their
///   `fields()` method and the shape used by `jsonb(shape_check = …)`.
/// - `ToSql`, `FromSql` and `PgType`: the type maps to `jsonb`.
///
/// Supported shapes: structs with named fields, and internally tagged enums
/// (`#[serde(tag = "type")]`). Generic types aren't supported.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
/// #[serde(rename_all = "camelCase")]
/// pub struct Specs {
///     pub weight_g: i32,
///     pub color: Option<String>,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "products")]
/// pub struct Product {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(jsonb(shape_check = "types"))]
///     pub specs: Specs,
/// }
///
/// rooq::schema! { pub struct Catalog; pg_version = 18; entities = [Product]; }
///
/// # fn main() {
/// let s = PRODUCT.specs.fields();
/// let (sql, _) = rooq::dsl::select(PRODUCT.id)
///     .from(PRODUCT)
///     .where_(s.weight_g().gt(400) & s.color().eq("red"))
///     .render();
/// assert_eq!(sql, "SELECT products.id FROM public.products WHERE ((products.specs ->> 'weightG')::int4 > $1 AND (products.specs ->> 'color') = $2)");
/// # }
/// ```
#[proc_macro_derive(JsonFields, attributes(serde, rooq))]
pub fn derive_json_fields(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    json_fields::derive(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// A group of fields stored as columns of the entities that embed it.
///
/// An entity field marked `#[rooq(embed)]` (or `embed(prefix = "…")`) whose
/// type derives `Embeddable` becomes one column per field of that type,
/// named `<prefix><field>` (default prefix: the entity field's name and
/// `_`). Records set and read the group as one value, and the table type
/// exposes the group's columns: `ORDER.total.amount`.
///
/// An embeddable must be defined in the same crate as the entities that
/// embed it.
///
/// # What it generates
///
/// - `impl Embeddable`, with `FIELDS`, the field names in order.
/// - A hidden macro under the type's name, which hands the field list to
///   the entities that embed the type (import the type and the macro comes
///   with it).
///
/// # Container attributes
///
/// | Attribute | Meaning |
/// |---|---|
/// | `crate = "path"` | The path generated code uses for the `rooq` crate. |
///
/// # Field attributes
///
/// Fields take the column attributes of [`Entity`](derive@Entity) fields:
/// `column`, `len`, `numeric(…)`, `char_len`, `sql_type`, `check`, `unique`,
/// `index`, `references`, `collate`, `comment`, `pii`, `encrypted`, and so on.
/// Not allowed: `primary_key`, `identity`, `generated`, `default`, `version`,
/// `timestamp`, relations, nested `embed`, `numbered`, `skip` and
/// `key_allocation`. Generic types aren't supported.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// /// An amount with its currency.
/// #[derive(Embeddable, Debug, Clone, PartialEq)]
/// pub struct Money {
///     #[rooq(numeric(12, 2))]
///     pub amount: Decimal,
///     #[rooq(char_len = 3)]
///     pub currency: String,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "orders")]
/// pub struct Order {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(embed)]
///     pub total: Money,
///     #[rooq(embed(prefix = "ship_"))]
///     pub shipping: Money,
/// }
///
/// rooq::schema! { pub struct Shop; pg_version = 18; entities = [Order]; }
///
/// # fn main() {
/// let (sql, _) = rooq::dsl::select(ORDER.id)
///     .from(ORDER)
///     .where_(ORDER.total.currency.eq("EUR") & ORDER.shipping.amount.gt(Decimal::ZERO))
///     .render();
/// assert_eq!(sql, "SELECT orders.id FROM public.orders WHERE (orders.total_currency = $1 AND orders.ship_amount > $2)");
/// # }
/// ```
#[proc_macro_derive(Embeddable, attributes(rooq))]
pub fn derive_embeddable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    embed::derive_embeddable(input, false)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// A composite primary key type, for an entity field marked
/// `#[rooq(embedded_id)]`.
///
/// The fields of the key type become the entity's key columns (without a
/// prefix, unless `embedded_id(prefix = "…")` gives one), and the type is the
/// entity's `Key`: `ctx.fetch_by_pk(ENROLLMENT, EnrollmentId { … })`. Use it
/// when the key is a value of its own that code passes around; for a plain
/// multi-column key, `#[rooq(primary_key)]` on several fields generates a
/// `<Entity>Key` struct instead.
///
/// Like an [`Embeddable`](derive@Embeddable), the key type must be defined in
/// the same crate as the entity.
///
/// # What it generates
///
/// Everything `Embeddable` generates, plus:
///
/// - `KeyValue`, so the type binds as a key (one parameter per field);
/// - `From<(A, B, …)>`, building the key from a tuple of its fields in order.
///
/// # Attributes
///
/// The same as [`Embeddable`](derive@Embeddable): `crate = "…"` on the
/// struct, column attributes on the fields.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(EntityKey, Debug, Clone, PartialEq)]
/// pub struct EnrollmentId {
///     pub student_id: i64,
///     pub course_id: i64,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "enrollments")]
/// pub struct Enrollment {
///     #[rooq(embedded_id)]
///     pub id: EnrollmentId,
///     pub grade: Option<String>,
/// }
///
/// rooq::schema! { pub struct School; pg_version = 18; entities = [Enrollment]; }
///
/// # fn main() {
/// let key = EnrollmentId::from((7, 12));
/// assert_eq!(key, EnrollmentId { student_id: 7, course_id: 12 });
/// assert_eq!(Enrollment::META.primary_key(), &["student_id", "course_id"]);
/// # }
/// ```
#[proc_macro_derive(EntityKey, attributes(rooq))]
pub fn derive_entity_key(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    embed::derive_embeddable(input, true)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[doc(hidden)]
#[proc_macro]
pub fn __embed_step(input: TokenStream) -> TokenStream {
    embed::embed_step(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[doc(hidden)]
#[proc_macro]
pub fn __entity_resolved(input: TokenStream) -> TokenStream {
    embed::entity_resolved(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Maps a struct to a read-only view or materialized view, defined by raw SQL
/// or by a Rooq query.
///
/// The struct's fields are the view's columns, typed and named as for an
/// [`Entity`](derive@Entity). Register the type in `views = [...]` of
/// [`schema!`](macro@schema) so migrations create it and keep its
/// definition up to date. Query it like a
/// table (`ctx.select_from(ACTIVE_CUSTOMER).fetch_into()`), and refresh a
/// materialized view with `ctx.refresh_materialized(VIEW)`.
///
/// # What it generates
///
/// The table type, its constant and `Entity`, as for an entity, with no
/// primary key (`Key = ()`): no records, no `fetch_by_pk`, no writes.
///
/// # Container attributes
///
/// | Attribute | Meaning | PostgreSQL |
/// |---|---|---|
/// | `view = "name"` | Required. The view name. | `CREATE VIEW name` |
/// | `sql = "…"` | The defining query as SQL (any expression that yields a string, such as `include_str!(…)`). | `AS …` |
/// | `query = path::to::fn` | The defining query as a function returning a Rooq `Select`; its SQL is rendered at migration time. | `AS …` |
/// | `materialized` | A materialized view. | `CREATE MATERIALIZED VIEW` |
/// | `index(…)` | An index; materialized views only. Options as for entities. | `CREATE INDEX` |
/// | `schema`, `comment`, `crate`, … | As for entities. | |
///
/// Exactly one of `sql` and `query` is required. Views can't have keys,
/// constraints, partitions, statistics, row-level security, `unlogged`,
/// embedded fields, or the operations features of entities (`soft_delete`,
/// `history`, `queue`, …).
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "customers")]
/// pub struct Customer {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub city: String,
///     pub active: bool,
/// }
///
/// /// A view from raw SQL.
/// #[derive(View, Debug, Clone)]
/// #[rooq(view = "active_customers", sql = "SELECT id, city FROM public.customers WHERE active")]
/// pub struct ActiveCustomer {
///     pub id: i64,
///     pub city: String,
/// }
///
/// /// A materialized view from a Rooq query, with a unique index.
/// #[derive(View, Debug, Clone)]
/// #[rooq(view = "customer_cities", materialized, query = customer_cities, index(columns(id), unique))]
/// pub struct CustomerCity {
///     pub id: i64,
///     pub city: String,
/// }
///
/// pub fn customer_cities() -> rooq::Select<(rooq::Column<i64>, rooq::Column<String>)> {
///     rooq::select((CUSTOMER.id, CUSTOMER.city)).from(CUSTOMER).where_(CUSTOMER.active.eq(true))
/// }
///
/// rooq::schema! {
///     pub struct Crm;
///     pg_version = 18;
///     entities   = [Customer];
///     views      = [ActiveCustomer, CustomerCity];
/// }
///
/// # fn main() {
/// let (sql, _) = rooq::dsl::select(ACTIVE_CUSTOMER.city).from(ACTIVE_CUSTOMER).render();
/// assert_eq!(sql, "SELECT active_customers.city FROM public.active_customers");
/// assert!(CustomerCity::META.view.unwrap().materialized);
/// # }
/// ```
#[proc_macro_derive(View, attributes(rooq))]
pub fn derive_view(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    entity::derive_view(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Declares the schema registry: the entities, views, types and other
/// database objects Rooq creates and migrates.
///
/// `schema!` defines a unit struct and implements `SchemaDef` for it.
/// Migrations diff `SchemaDef::model()` against the database; `rooq doctor`
/// and the runtime checks read the same model. Every entity and view listed
/// also gets `Registered`, so relation loading can find the other entities
/// of its schema.
///
/// The `pg_version` you target is checked at compile time: an entity that
/// uses a feature of a newer PostgreSQL (`Entity::MIN_PG_VERSION`) fails to
/// compile.
///
/// # Syntax
///
/// ```text
/// rooq::schema! {
///     #[outer attributes]            // optional, applied to the struct
///     pub struct Name;               // any visibility
///     key = value;                   // in any order; each ends with `;`
///     …
/// }
/// ```
///
/// # Keys
///
/// | Key | Value | Meaning |
/// |---|---|---|
/// | `pg_version` | `14` to `19` | Required. The oldest PostgreSQL the schema must run on; SQL and DDL are generated for it. |
/// | `entities` | `[Entity, …]` | Types deriving [`Entity`](derive@Entity). Join tables of their relations come with them. |
/// | `views` | `[View, …]` | Types deriving [`View`](derive@View). |
/// | `types` | `[Type, …]` | Types deriving [`PgEnum`](derive@PgEnum), [`PgComposite`](derive@PgComposite), [`PgDomain`](derive@PgDomain) or [`PgRange`](derive@PgRange). |
/// | `schemas` | `["name", …]` | Schemas to create (`CREATE SCHEMA`), for objects declared with `schema = "…"`. |
/// | `extensions` | `["name", …]` | `CREATE EXTENSION IF NOT EXISTS name`. |
/// | `collations` | `[name(locale = "…", …), …]` | `CREATE COLLATION`. Options: `locale` (required), `provider = "icu" \| "libc" \| "builtin"` (default `icu`), `deterministic = false` (default `true`), `schema = "…"`. |
/// | `sequences` | `[name(…), …]` | Standalone `CREATE SEQUENCE`. Options: `start`, `increment` (default 1, not 0), `min`, `max`, `cycle`, `cache` (default 1), `schema = "…"`. |
/// | `partitions` | `[Entity in name for "bound", …]` | Extra partitions of a partitioned entity: `Orders in orders_2026 for "FROM ('2026-01-01') TO ('2027-01-01')"`. A bound without `FOR VALUES` gets it added; `"DEFAULT"` declares the default partition. |
/// | `raw_sql` | `["SQL", …]` | Statements applied after the generated ones, for objects the model can't express. Rooq doesn't parse them. |
/// | `tenancy` | see below | How tenants are separated. |
/// | `roles` | `{ owner = "…", runtime = "…", readonly = "…" }` | The roles that receive generated grants (any subset). Rooq never creates roles; `rooq doctor` checks their privileges. |
/// | `publications` | `{ name = { … }, … }` | Logical replication publications, see below. |
/// | `outbox` | `true` / `false` | Adds the `rooq_outbox` table that [`DomainEvent`](derive@DomainEvent)s and `emit_changes` write to. |
/// | `idempotency` | `true` / `false` | Adds the `rooq_idempotency` table used by `ctx.idempotent`. |
/// | `subject_keys` | `true` / `false` | Adds the `rooq_subject_keys` table, where per-subject encryption keys are stored (crypto-shredding). |
///
/// The braces of `roles` and `publications` may omit the trailing `;`.
///
/// **Tenancy**
///
/// | Value | Meaning |
/// |---|---|
/// | `shared(ty = Type, column = "tenant_id", setting = "app.tenant_id")` | All tenants share the tables. `tenant_scoped` entities get a tenant column of type `Type` (required; default name `tenant_id`), filled and filtered from the transaction setting `setting` (default `app.tenant_id`). |
/// | `schema_per_tenant(template = "tenant_template", prefix = "tenant_")` | Each tenant has its own schema, created from the template schema (default `tenant_template`) and named `prefix` + tenant id (default `tenant_`). |
/// | `database_per_tenant` | Each tenant has its own database with the full schema. |
///
/// **Publications**
///
/// Each publication is `name = { entities = [E, …], columns(E) = [field, …],
/// where_(E) = "SQL" }`: the tables it lists, optionally a column list
/// (PG15+) and a row filter (PG15+) per table. `columns` and `where_` may
/// only name entities listed in `entities`.
///
/// # Panics
///
/// `SchemaDef::model()` panics when the declarations contradict each other
/// in ways the macro can't see, for example a publication row filter that
/// uses a column outside the table's replica identity (set
/// `replica_identity = "full"` on the entity).
///
/// # What it generates
///
/// - `struct Name;` and `impl SchemaDef for Name`: `PG_VERSION`,
///   `TENANT_SETTING`, `RUNTIME_ROLE`, `TENANT_SCHEMAS`,
///   `DATABASE_PER_TENANT`, `model()` (the full schema model) and
///   `entities()` (the metadata of every entity and view).
/// - `impl Registered` for every listed entity and view.
/// - A compile-time check that every entity's `MIN_PG_VERSION` is at most
///   `pg_version`.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
/// pub enum OrderState { New, Paid }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "orders", replica_identity = "full")]
/// pub struct Order {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     pub state: OrderState,
///     pub total_cents: i64,
/// }
///
/// rooq::schema! {
///     /// The shop database.
///     pub struct Shop;
///     pg_version   = 17;
///     extensions   = ["pg_trgm"];
///     collations   = [german(locale = "de-DE")];
///     sequences    = [invoice_no(start = 1000)];
///     types        = [OrderState];
///     entities     = [Order];
///     roles        = { owner = "shop_owner", runtime = "shop_app", readonly = "shop_ro" }
///     publications = { orders_feed = { entities = [Order], where_(Order) = "total_cents > 0" } }
///     outbox       = true;
/// }
///
/// # fn main() {
/// assert_eq!(Shop::PG_VERSION, 17);
/// assert_eq!(Shop::RUNTIME_ROLE, Some("shop_app"));
/// let ddl = rooq::schema::ddl::render_schema(&Shop::model(), true);
/// assert!(ddl.contains("CREATE TYPE public.order_state AS ENUM ('new', 'paid');"), "{ddl}");
/// assert!(ddl.contains("CREATE SEQUENCE public.invoice_no"), "{ddl}");
/// # }
/// ```
#[proc_macro]
pub fn schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as schema::SchemaInput);
    schema::expand(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
