# Entities

An entity is a Rust struct that maps to a PostgreSQL table. `#[derive(Entity)]` reads the struct and
its `#[rooq(…)]` attributes, generates the typed table, record and insert types, and describes the
table to the migration engine. `rooq::schema!` lists the entities and the other database objects of
your application. This guide covers every attribute the derive and `schema!` accept, grouped by
task, with the DDL each one produces.

- [A first entity](#a-first-entity)
- [What the derive generates](#what-the-derive-generates)
- [Names, schemas and comments](#names-schemas-and-comments)
- [Primary keys](#primary-keys)
- [Composite keys](#composite-keys)
- [Generated values: identity, defaults, generated columns](#generated-values-identity-defaults-generated-columns)
- [Optimistic locking](#optimistic-locking)
- [Column types](#column-types)
- [Constraints](#constraints)
- [Foreign keys](#foreign-keys)
- [Indexes](#indexes)
- [Table options](#table-options)
- [Views](#views)
- [Operational features](#operational-features)
- [The `schema!` macro](#the-schema-macro)
- [Attribute reference](#attribute-reference)
- [Limitations](#limitations)

## A first entity

```rust,ignore
use rooq::prelude::*;

#[derive(Entity, Debug, Clone)]
#[rooq(table = "authors")]
pub struct Author {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
    #[rooq(unique)]
    pub email: Option<String>,
}

rooq::schema! {
    pub struct AppSchema;
    pg_version = 18;
    entities   = [Author];
}
```

Every field is a column with the field's name, and its Rust type gives the column type (see
[Types](types.md)). `Option<T>` is nullable, everything else `NOT NULL`. Attributes go in
`#[rooq(…)]`, on the struct (container attributes) or on a field (field attributes); several can
share one `#[rooq(…)]`, and list attributes such as `index` and `check` can repeat.

Every entity must be listed in a `schema!`; the derive checks this at compile time. An attribute
Rooq doesn't know is a compile error that names it.

## What the derive generates

The examples use the `Book` entity from [Getting started](getting-started.md). For `struct Book`
in table `books`, the derive generates:

| Item | Use |
|---|---|
| `const BOOK: BookTable` | The table in queries: one typed column per field (`BOOK.title`) and a path method per relationship (`BOOK.author()`). |
| `BookRecord` | A fetched row with change tracking. It derefs to `Book` and has `set_<field>` setters, `save()` (also called `store()`), `delete()`, `refresh()` and `changed_columns()`. |
| `NewBook` | The insert shape: every writable column. Columns with a default, an identity or a version are `Defaultable<T>`. `Book::builder()` sets columns by name and checks at compile time that the required ones are set; `NewBook::new(…)` takes them as arguments. `save(&ctx)` inserts. |
| `BookBuilder` | The builder from `Book::builder()`. |
| `BookPatch` | A partial update: one `Option<T>` per writable column. |
| `BookKey` | The key type, for a composite primary key. |
| `Book::reference(key)` | A [`Ref<Book>`](relationships.md#references-reft) without a query. |
| `Book::author`, `Book::genres` | Relationship constants for `.load(…)` and links. |
| `Book::PKEY`, `Book::ISBN_KEY`, … | Constraint names, for matching errors. |
| `Book::META` | The table's metadata. |

```rust,ignore
// BOOK: the table constant (type BookTable), with one typed column per field.
let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;

// NewBook: the insert shape. Defaulted columns are `Defaultable`.
let mut book: BookRecord = ctx
    .insert_new(NewBook {
        isbn: "978-0441013593".into(),
        title: "Dune".into(),
        author_id: None,
        price: Decimal::new(9_99, 2).into(),
        status: Defaultable::Default,
        tags: Defaultable::Default,
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    })
    .await?;

// BookRecord: the row plus change tracking.
book.set_title("Dune (1965)");
book.store().await?;

// BookPatch: a partial update by key, without fetching.
let patch = BookPatch { status: Some(BookStatus::Published), ..Default::default() };
ctx.update_by_pk(book.id, &patch).await?;

// Constraint names, for matching errors.
let dup = ctx
    .insert_new(NewBook {
        isbn: "978-0441013593".into(),
        title: "Dune again".into(),
        author_id: None,
        price: Defaultable::Default,
        status: Defaultable::Default,
        tags: Defaultable::Default,
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    })
    .await;
if let Err(e) = dup {
    if e.constraint() == Some(Book::ISBN_KEY) {
        println!("that ISBN exists already");
    }
}
```

Constraint and index names follow PostgreSQL's conventions: `books_pkey`, `books_isbn_key`,
`books_author_id_fkey`, `books_<column>_check`, `books_<columns>_idx` (`_key` for a unique index). The constants drop the table
prefix: `Book::PKEY == "books_pkey"`, `Book::AUTHOR_ID_FKEY == "books_author_id_fkey"`.

## Names, schemas and comments

```rust,ignore
/// A customer of the shop.
#[derive(Entity, Debug, Clone)]
#[rooq(table = "customers", schema = "sales", renamed_from = "clients")]
pub struct Customer {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    /// The name printed on invoices.
    #[rooq(column = "display_name", renamed_from = "name")]
    pub name: String,
    #[rooq(char_len = 2, comment = "ISO 3166-1 alpha-2 code")]
    pub country: String,
    #[rooq(skip)]
    pub score: Option<f64>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "order_lines", const_name = "LINES", table_type = "LinesTable")]
pub struct OrderLine {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub sku: String,
}

rooq::schema! {
    pub struct S;
    pg_version = 18;
    schemas    = ["sales"];
    entities   = [Customer, OrderLine];
}
```

```sql
CREATE SCHEMA IF NOT EXISTS sales;

CREATE TABLE sales.customers (
    id           bigint GENERATED ALWAYS AS IDENTITY,
    display_name text NOT NULL,
    country      char(2) NOT NULL,
    CONSTRAINT customers_pkey PRIMARY KEY (id)
);

CREATE TABLE public.order_lines (
    id  bigint GENERATED ALWAYS AS IDENTITY,
    sku text NOT NULL,
    CONSTRAINT order_lines_pkey PRIMARY KEY (id)
);

COMMENT ON TABLE sales.customers IS 'A customer of the shop.';

COMMENT ON COLUMN sales.customers.display_name IS 'The name printed on invoices.';

COMMENT ON COLUMN sales.customers.country IS 'ISO 3166-1 alpha-2 code';
```

- `table` and `schema` set the table name (default: the struct name in snake case) and schema
  (default `public`). A schema other than `public` must be listed in `schemas = [...]` of `schema!`.
- `column = "…"` renames the column; in Rust you still write the field name (`CUSTOMER.name`).
- Doc comments on the struct and fields become `COMMENT ON TABLE` / `COMMENT ON COLUMN`;
  `comment = "…"` overrides them.
- `renamed_from = "old"`, on the struct or a field, tells `migrate diff` to rename instead of
  dropping and recreating. Remove it once the rename has been applied everywhere.
- `skip` excludes a field from the table; it is filled with `Default::default()` when a row is
  read.
- `const_name` and `table_type` rename the generated table constant and type, for example to avoid
  a clash with another item.

## Primary keys

Mark one field `primary_key` for a single-column key. Primary key fields can't be `Option`s.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "documents")]
pub struct Document {
    #[rooq(primary_key(name = "documents_pk", include(title), with_(fillfactor = 90)))]
    pub id: Uuid,
    pub title: String,
}
```

```sql
CREATE TABLE public.documents (
    id    uuid NOT NULL,
    title text NOT NULL,
    CONSTRAINT documents_pk PRIMARY KEY (id) INCLUDE (title) WITH (fillfactor = 90)
);
```

`primary_key(…)` options: `name`, `include(columns…)`, `with_(k = v, …)`, `tablespace = "…"`,
`deferrable` and `initially_deferred`.

An entity without a primary key needs `no_primary_key`. It can be queried and inserted, but has no
records, no `fetch_by_pk` and no relationships to it:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "page_hits", no_primary_key)]
pub struct PageHit {
    pub path: String,
    pub at: DateTime<Utc>,
}
```

## Composite keys

There are three ways to declare a key over several columns. Each generates a key type for
`fetch_by_pk`, `delete_by_pk` and `Ref<T>`.

`primary_key` on several fields makes a key in field order, with a generated `<Entity>Key`
struct:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "regions")]
pub struct Region {
    #[rooq(primary_key)]
    pub country: String,
    #[rooq(primary_key)]
    pub code: String,
    pub name: String,
}
```

A container-level `primary_key(a, b, …)` lists the columns explicitly and takes the same options as
the field form, plus `without_overlaps` (see [Constraints](#constraints)):

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "order_lines", primary_key(order_id, line_no, name = "order_lines_pk"))]
pub struct OrderLine {
    pub order_id: i64,
    pub line_no: i32,
    pub sku: String,
}
```

`#[derive(EntityKey)]` defines the key as a struct of your own, embedded with `embedded_id`. Its
fields become the key columns (without a prefix, unless you give `embedded_id(prefix = "…")`):

```rust,ignore
#[derive(EntityKey, Debug, Clone, PartialEq)]
pub struct EnrollmentId {
    pub student_id: i64,
    pub course_id: i64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "enrollments")]
pub struct Enrollment {
    #[rooq(embedded_id)]
    pub id: EnrollmentId,
    pub grade: Option<String>,
}
```

```rust,ignore
let bavaria = ctx
    .fetch_by_pk(REGION, RegionKey { country: "DE".into(), code: "BY".into() })
    .await?;
let line = ctx.fetch_by_pk(ORDER_LINE, OrderLineKey { order_id: 7, line_no: 1 }).await?;
let enrollment = ctx
    .fetch_by_pk(ENROLLMENT, EnrollmentId { student_id: 1, course_id: 42 })
    .await?;
```

```sql
CREATE TABLE public.regions (
    country text NOT NULL,
    code    text NOT NULL,
    name    text NOT NULL,
    CONSTRAINT regions_pkey PRIMARY KEY (country, code)
);

CREATE TABLE public.order_lines (
    order_id bigint NOT NULL,
    line_no  integer NOT NULL,
    sku      text NOT NULL,
    CONSTRAINT order_lines_pk PRIMARY KEY (order_id, line_no)
);

CREATE TABLE public.enrollments (
    student_id bigint NOT NULL,
    course_id  bigint NOT NULL,
    grade      text,
    CONSTRAINT enrollments_pkey PRIMARY KEY (student_id, course_id)
);
```

Use one style per entity: the derive rejects a mix.

## Generated values: identity, defaults, generated columns

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "invoices")]
pub struct Invoice {
    #[rooq(primary_key, identity(by_default, start = 1000, increment = 1, cache = 20))]
    pub id: i64,
    #[rooq(default = "now()")]
    pub issued_at: DateTime<Utc>,
    #[rooq(numeric(12, 2))]
    pub net: Decimal,
    #[rooq(numeric(12, 2))]
    pub tax: Decimal,
    #[rooq(numeric(12, 2), generated = "net + tax", stored)]
    pub gross: Decimal,
    #[rooq(generated = "upper(currency)", virtual)]
    pub currency_code: String,
    #[rooq(char_len = 3)]
    pub currency: String,
    #[rooq(version)]
    pub version: i32,
}
```

```sql
CREATE TABLE public.invoices (
    id            bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 1000 INCREMENT BY 1 CACHE 20),
    issued_at     timestamptz NOT NULL DEFAULT now(),
    net           numeric(12,2) NOT NULL,
    tax           numeric(12,2) NOT NULL,
    gross         numeric(12,2) GENERATED ALWAYS AS (net + tax) STORED NOT NULL,
    currency_code text GENERATED ALWAYS AS (upper(currency)) VIRTUAL NOT NULL,
    currency      char(3) NOT NULL,
    version       integer NOT NULL DEFAULT 0,
    CONSTRAINT invoices_pkey PRIMARY KEY (id)
);
```

| Attribute | Column | In `NewX` |
|---|---|---|
| `identity = "always"` | `GENERATED ALWAYS AS IDENTITY` | absent: the database always assigns it |
| `identity = "by_default"` | `GENERATED BY DEFAULT AS IDENTITY` | `Defaultable<T>` |
| `identity(always \| by_default, start, increment, minvalue, maxvalue, cache, cycle, sequence_name)` | with sequence options | as above |
| `default = "SQL"` | `DEFAULT SQL` (raw SQL, so quote strings: `"'draft'"`) | `Defaultable<T>` |
| `generated = "SQL", stored` | `GENERATED ALWAYS AS (SQL) STORED` | absent |
| `generated = "SQL", virtual` | `GENERATED ALWAYS AS (SQL) VIRTUAL` (PostgreSQL 18+) | absent |

`no_minvalue`, `no_maxvalue` and `no_cycle` are accepted in `identity(…)` and have no effect, since
they are PostgreSQL's defaults. A generated column can't have a default, an identity column can't
have a default or be generated, and a virtual generated column can't be part of a key, a unique
constraint, an index or a foreign key.

`Defaultable::Default` leaves the column out of the `INSERT`; `value.into()` sends a value:

```rust,ignore
let inv = ctx
    .insert_new(NewInvoice {
        id: Defaultable::Default,
        issued_at: Defaultable::Default,
        net: Decimal::new(100_00, 2),
        tax: Decimal::new(19_00, 2),
        currency: "eur".into(),
        version: Defaultable::Default,
    })
    .await?;
assert_eq!(inv.gross, Decimal::new(119_00, 2)); // filled in by PostgreSQL
```

### Keys allocated before the insert

`key_allocation` decides how a key is obtained before the row is inserted:

| Value | Meaning |
|---|---|
| `"batched"` | One `nextval` per row, fetched in one round trip for a batch. |
| `"pooled"` | Blocks of the identity's `increment`, handed out by the client. |
| `"client_generated"` | A UUIDv7 made in the client (for `Uuid` keys). |

### Numbers within a parent

`numbered(within = parent_column)` numbers rows per parent: line 1, 2, 3 of each order. The number
is allocated on insert, so the field is `Defaultable` in `NewX`. `within = (a, b)` numbers per pair
of columns, and `counter = "table.column"` keeps the next value in a column of the parent table
instead of computing it.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "tickets")]
pub struct Ticket {
    #[rooq(primary_key, key_allocation = "client_generated")]
    pub id: Uuid,
    pub subject: String,
    #[rooq(timestamp)]
    pub updated_at: DateTime<Utc>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders")]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "order_lines", primary_key(order_id, line_no))]
pub struct OrderLine {
    #[rooq(references = Order, on_delete = "cascade")]
    pub order_id: i64,
    #[rooq(numbered(within = order_id))]
    pub line_no: i32,
    pub sku: String,
}
```

```rust,ignore
let order = ctx.insert_new(NewOrder {}).await?;
let lines = ctx
    .insert_all(vec![
        NewOrderLine { order_id: order.id, line_no: Defaultable::Default, sku: "A".into() },
        NewOrderLine { order_id: order.id, line_no: Defaultable::Default, sku: "B".into() },
    ])
    .await?;
assert_eq!(lines.iter().map(|l| l.line_no).collect::<Vec<_>>(), [1, 2]);

let ticket = ctx
    .insert_new(NewTicket {
        id: Defaultable::Default, // a UUIDv7 generated by Rooq
        subject: "Printer on fire".into(),
        updated_at: Defaultable::Default,
    })
    .await?;
```

## Optimistic locking

A field marked `version` (an integer) or `timestamp` (a `DateTime<Utc>`) protects records from lost
updates. Every `store()` checks that the column still has the value that was read, and writes a
new one: `version + 1`, or `clock_timestamp()` for `timestamp`. When another writer got there
first, `store()` returns `Error::StaleRecord` (see
[Getting started](getting-started.md#update-a-record)).

## Column types

Attributes that change the column type or its storage:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "products")]
pub struct Product {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(len = 40, collate = "C")]
    pub sku: String,
    #[rooq(char_len = 3)]
    pub currency: String,
    #[rooq(numeric(10, 2))]
    pub price: Decimal,
    #[rooq(precision = 3)]
    pub listed_at: DateTime<Utc>,
    #[rooq(fields = "day to second", precision = 0)]
    pub warranty: Option<PgInterval>,
    #[rooq(bits(8, varying))]
    pub flags: Option<PgBits>,
    #[rooq(sql_type = "citext")]
    pub label: Option<String>,
    #[rooq(array_len = 3)]
    pub rgb: Option<Vec<i16>>,
    #[rooq(array_dims = 2, enforce_dims)]
    pub matrix: Option<PgArray<i32>>,
    #[rooq(storage = "external", compression = "lz4", statistics = 500)]
    pub description: Option<String>,
    #[rooq(not_null(name = "products_region_nn"))]
    pub region: String,
    #[rooq(backfill = "'eu'")]
    pub market: String,
}

rooq::schema! {
    pub struct S;
    pg_version = 18;
    extensions = ["citext"];
    entities   = [Product];
}
```

```sql
CREATE EXTENSION IF NOT EXISTS citext;

CREATE TABLE public.products (
    id          bigint GENERATED ALWAYS AS IDENTITY,
    sku         varchar(40) COLLATE "C" NOT NULL,
    currency    char(3) NOT NULL,
    price       numeric(10,2) NOT NULL,
    listed_at   timestamptz(3) NOT NULL,
    warranty    interval day to second(0),
    flags       bit varying(8),
    label       citext,
    rgb         smallint[],
    matrix      integer[][],
    description text COMPRESSION lz4,
    region      text CONSTRAINT products_region_nn NOT NULL,
    market      text NOT NULL,
    CONSTRAINT products_pkey PRIMARY KEY (id),
    CONSTRAINT products_rgb_len CHECK (cardinality(rgb) = 3),
    CONSTRAINT products_matrix_dims CHECK (array_ndims(matrix) = 2)
);

ALTER TABLE public.products ALTER COLUMN description SET STORAGE EXTERNAL;

ALTER TABLE public.products ALTER COLUMN description SET STATISTICS 500;
```

| Attribute | Effect |
|---|---|
| `len = n` | `varchar(n)` |
| `char_len = n` | `char(n)` |
| `numeric(p)`, `numeric(p, s)` | `numeric(p)`, `numeric(p,s)` |
| `precision = p` | `timestamptz(p)`, `timestamp(p)`, `time(p)`, `interval(p)` |
| `fields = "…"` | An interval field list: `interval day to second` |
| `bits = n`, `bits(n, varying)` | `bit(n)`, `bit varying(n)` |
| `dims = n` | The dimension of an extension type such as `vector(n)` |
| `array_dims = n` | An `n`-dimensional array type (`integer[][]`) |
| `enforce_dims` | `CHECK (array_ndims(col) = n)` |
| `array_len = k` | `CHECK (cardinality(col) = k)` |
| `sql_type = "…"` | The column type, verbatim. Use it for extension types such as `citext`; list the extension in `schema!`. |
| `collate = "…"` | `COLLATE "…"`; a collation declared in `schema!` or a built-in one |
| `convert = Converter` | Store the field through a [converter](types.md#converters) |
| `jsonb(…)`, `json(…)` | JSON options; see [Types](types.md#json-and-jsonb) |
| `storage = "plain" \| "external" \| "extended" \| "main" \| "default"` | `SET STORAGE` |
| `compression = "pglz" \| "lz4" \| "default"` | `COMPRESSION …` |
| `statistics = n` | `SET STATISTICS n` (0 to 10000) |
| `n_distinct = x`, `n_distinct_inherited = x` | Planner estimates (a negative value is a fraction of the rows) |
| `not_null(name = "…", not_valid, no_inherit)` | A named, unvalidated or `NO INHERIT` `NOT NULL` constraint (PostgreSQL 18+) |
| `nullable_in_db` | The column is nullable in the database although the field isn't an `Option`. |
| `backfill = "SQL"` | The value existing rows get when a migration adds the column as `NOT NULL`. |
| `using = "SQL"` | The `USING` expression when a migration changes the column's type. |

`backfill`, `nullable_in_db` and `using` only matter to migrations: `migrate diff` adds a `NOT NULL`
column to a table with rows by adding it nullable, filling it with the backfill expression in
batches, and then setting `NOT NULL`. See [Migrations](migrations.md).

## Constraints

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "accounts")]
#[rooq(unique(columns(tenant, login), name = "accounts_tenant_login_key"))]
#[rooq(check(name = "accounts_limits", sql = "credit_limit >= 0 AND credit_limit <= 100000"))]
pub struct Account {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub tenant: String,
    pub login: String,
    #[rooq(unique(nulls_not_distinct))]
    pub email: Option<String>,
    #[rooq(check = "credit_limit >= 0")]
    pub credit_limit: i32,
    #[rooq(check(sql = "length(phone) >= 6", name = "accounts_phone_len", not_valid))]
    pub phone: Option<String>,
}
```

```sql
CREATE TABLE public.accounts (
    id           bigint GENERATED ALWAYS AS IDENTITY,
    tenant       text NOT NULL,
    login        text NOT NULL,
    email        text,
    credit_limit integer NOT NULL,
    phone        text,
    CONSTRAINT accounts_pkey PRIMARY KEY (id),
    CONSTRAINT accounts_email_key UNIQUE NULLS NOT DISTINCT (email),
    CONSTRAINT accounts_tenant_login_key UNIQUE (tenant, login),
    CONSTRAINT accounts_credit_limit_check CHECK (credit_limit >= 0),
    CONSTRAINT accounts_phone_len CHECK (length(phone) >= 6),
    CONSTRAINT accounts_limits CHECK (credit_limit >= 0 AND credit_limit <= 100000)
);
```

### Unique constraints

`unique` on a field, or `unique(columns(a, b), …)` on the struct. Options: `name`,
`nulls_not_distinct` (two `NULL`s count as equal) or `nulls_distinct`, `include(…)`, `deferrable`,
`initially_deferred`, `with_(…)`, `tablespace`, and on the struct form `without_overlaps`.

### Check constraints

`check = "SQL"`, or `check(sql = "SQL", name = "…", not_valid, not_enforced, no_inherit)`, on a
field or on the struct. `not_valid` adds the constraint without checking existing rows;
`not_enforced` (PostgreSQL 18+) records it without enforcing it.

### Exclusion constraints and temporal keys

`exclude(…)` adds an `EXCLUDE` constraint; `using` defaults to `gist`. `primary_key(…,
without_overlaps)` and `unique(…, without_overlaps)` make temporal keys (PostgreSQL 18+), where the
last column is a range that must not overlap for equal values of the others:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "bookings")]
#[rooq(exclude(name = "bookings_no_overlap", using = "gist", elements("room_id WITH =", "during WITH &&")))]
pub struct Booking {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = Room)]
    pub room_id: i32,
    pub during: PgRange<DateTime<Utc>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "room_rates", primary_key(room_id, valid_at, without_overlaps))]
pub struct RoomRate {
    #[rooq(references = Room)]
    pub room_id: i32,
    pub valid_at: PgRange<NaiveDate>,
    #[rooq(numeric(10, 2))]
    pub price: Decimal,
}
```

```sql
CREATE TABLE public.bookings (
    id      bigint GENERATED ALWAYS AS IDENTITY,
    room_id integer NOT NULL,
    during  tstzrange NOT NULL,
    CONSTRAINT bookings_pkey PRIMARY KEY (id),
    CONSTRAINT bookings_no_overlap EXCLUDE USING gist (room_id WITH =, during WITH &&),
    CONSTRAINT bookings_room_id_fkey FOREIGN KEY (room_id)
        REFERENCES public.rooms (id)
);

CREATE TABLE public.room_rates (
    room_id  integer NOT NULL,
    valid_at daterange NOT NULL,
    price    numeric(10,2) NOT NULL,
    CONSTRAINT room_rates_pkey PRIMARY KEY (room_id, valid_at WITHOUT OVERLAPS),
    CONSTRAINT room_rates_room_id_fkey FOREIGN KEY (room_id)
        REFERENCES public.rooms (id)
);
```

Both need the `btree_gist` extension for the equality part: add `extensions = ["btree_gist"]` to
`schema!`. Exclusion constraint options: `elements(…)`, `using`, `include(…)`, `where_ = "SQL"`,
`name`, `deferrable`, `initially_deferred`.

## Foreign keys

`references = Entity` on a field adds a foreign key to the target's primary key, and a to-one
[path](relationships.md#paths-and-implicit-joins) named after the field without `_id`. The field
type must match the target key's type (or be a [`Ref<T>`](relationships.md#references-reft)).

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "books")]
#[rooq(foreign_key(columns(country, region), references = Region, on_delete = set_null(region)))]
pub struct Book {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub title: String,
    #[rooq(references = Author, on_delete = "cascade", inverse = "books", index)]
    pub author_id: i64,
    #[rooq(references(Author, ref_column = "handle", on_update = "cascade"), path = "editor")]
    pub editor_handle: Option<String>,
    #[rooq(references = Self, on_delete = "set null", deferrable, initially_deferred)]
    pub previous_edition_id: Option<i64>,
    pub country: Option<String>,
    pub region: Option<String>,
}
```

```sql
CREATE TABLE public.books (
    id                  bigint GENERATED ALWAYS AS IDENTITY,
    title               text NOT NULL,
    author_id           bigint NOT NULL,
    editor_handle       text,
    previous_edition_id bigint,
    country             text,
    region              text,
    CONSTRAINT books_pkey PRIMARY KEY (id),
    CONSTRAINT books_author_id_fkey FOREIGN KEY (author_id)
        REFERENCES public.authors (id) ON DELETE CASCADE,
    CONSTRAINT books_editor_handle_fkey FOREIGN KEY (editor_handle)
        REFERENCES public.authors (handle) ON UPDATE CASCADE,
    CONSTRAINT books_previous_edition_id_fkey FOREIGN KEY (previous_edition_id)
        REFERENCES public.books (id) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED,
    CONSTRAINT books_country_region_fkey FOREIGN KEY (country, region)
        REFERENCES public.regions (country, code) ON DELETE SET NULL (region)
);

CREATE INDEX books_author_id_idx ON public.books (author_id);
```

```rust,ignore
// A to-one path per foreign key, named after the column without `_id`.
let rows: Vec<(String, String, Option<String>)> = ctx
    .select((BOOK.title, BOOK.author().name, BOOK.editor().name))
    .from(BOOK)
    .fetch()
    .await?;
// `inverse = "books"` adds the to-many path on the parent.
let prolific: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.books().exists(|b| b.title.like("%Dune%")))
    .fetch()
    .await?;
```

| Option | Meaning |
|---|---|
| `references = E`, `references(E, …)` | The target entity; `Self` for the entity itself. |
| `ref_column = "…"` | A target column other than the primary key (it must be unique). |
| `path = "name"` | The name of the to-one path method. |
| `inverse = "name"` | Adds a to-many path with this name on the target's table. |
| `on_delete`, `on_update` | `"no action"` (default), `"restrict"`, `"cascade"`, `"set null"`, `"set default"`; `on_delete = set_null(col, …)` / `set_default(col, …)` limits the action to some columns (PostgreSQL 15+). |
| `match_ = "full" \| "simple"` | `MATCH FULL` or `MATCH SIMPLE`. |
| `name = "…"` | The constraint name. |
| `deferrable`, `initially_deferred` | A deferrable constraint. |
| `not_valid` | Added without checking existing rows. |
| `not_enforced` | Recorded but not enforced (PostgreSQL 18+). |
| `period` | A temporal foreign key (PostgreSQL 18+). |

A container-level `foreign_key(columns(a, b), references = E, ref_columns(x, y), …)` declares a
composite foreign key with the same options. PostgreSQL doesn't index foreign key columns on its
own; add `index` when you join or delete through them.

`Rel<T>` relationship fields build on these foreign keys; see [Relationships](relationships.md).

## Indexes

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "events")]
#[rooq(index(columns(account_id, created_at), include(kind)))]
#[rooq(index(columns(created_at), where_ = "processed_at IS NULL", name = "events_pending_idx"))]
#[rooq(index(expr = "lower(email)", unique))]
#[rooq(index(columns(created_at), method = "brin"))]
pub struct Event {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub account_id: i64,
    pub kind: String,
    pub email: String,
    #[rooq(index(method = "gin"))]
    pub tags: Vec<String>,
    #[rooq(index(method = "gin", opclass = "jsonb_path_ops"))]
    pub payload: JsonValue,
    pub created_at: DateTime<Utc>,
    pub processed_at: Option<DateTime<Utc>>,
    #[rooq(index)]
    pub correlation_id: Option<Uuid>,
}
```

```sql
CREATE INDEX events_tags_idx ON public.events USING gin (tags);

CREATE INDEX events_payload_idx ON public.events USING gin (payload jsonb_path_ops);

CREATE INDEX events_correlation_id_idx ON public.events (correlation_id);

CREATE INDEX events_account_id_created_at_idx ON public.events (account_id, created_at) INCLUDE (kind);

CREATE INDEX events_pending_idx ON public.events (created_at) WHERE processed_at IS NULL;

CREATE UNIQUE INDEX events_lower_key ON public.events ((lower(email)));

CREATE INDEX events_created_at_idx ON public.events USING brin (created_at);
```

On the struct, an index names its columns with `columns(…)`, an expression with `expr = "SQL"`, or
a path into a typed JSON document with `json_path(field, key, …)` (see
[Types](types.md#indexing-a-path)). On a field, `index` indexes that column. Options:

| Option | Meaning |
|---|---|
| `name = "…"` | The index name. Default: `<table>_<columns>_idx`. |
| `method = "btree" \| "hash" \| "gin" \| "gist" \| "spgist" \| "brin"` | The access method. |
| `unique` | A unique index. |
| `where_ = "SQL"` | A partial index. |
| `include(…)` | Covering columns. |
| `nulls_not_distinct` | For unique indexes: `NULL`s count as equal. |
| `opclass = "…"` | The operator class. |
| `with_(k = v, …)`, `tablespace = "…"` | Storage options. |
| `concurrently` | Accepted; migrations always build indexes on existing tables concurrently. |

`statistics(name = "…", kinds(ndistinct, dependencies, mcv), columns(a, b), exprs("SQL", …))` on
the struct creates extended statistics (`CREATE STATISTICS`); `kinds` defaults to all three.

## Table options

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "measurements", partition_by = "RANGE (taken_on)", primary_key(id, taken_on))]
#[rooq(partition(name = "measurements_2026", values = "FROM ('2026-01-01') TO ('2027-01-01')"))]
#[rooq(partition(name = "measurements_default", default))]
pub struct Measurement {
    pub id: i64,
    pub taken_on: NaiveDate,
    pub value: f64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "sessions", unlogged, with_(fillfactor = 70, autovacuum_enabled = true))]
pub struct Session {
    #[rooq(primary_key)]
    pub token: String,
    pub user_id: i64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "notes")]
#[rooq(rls(force), policy(name = "notes_owner", using = "owner = current_user", with_check = "owner = current_user"))]
#[rooq(statistics(name = "notes_owner_topic_stats", kinds(ndistinct, dependencies), columns(owner, topic)))]
pub struct Note {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub owner: String,
    pub topic: String,
    pub body: String,
}
```

```sql
CREATE TABLE public.measurements (
    id       bigint NOT NULL,
    taken_on date NOT NULL,
    value    double precision NOT NULL,
    CONSTRAINT measurements_pkey PRIMARY KEY (id, taken_on)
) PARTITION BY RANGE (taken_on);

CREATE UNLOGGED TABLE public.sessions (
    token   text NOT NULL,
    user_id bigint NOT NULL,
    CONSTRAINT sessions_pkey PRIMARY KEY (token)
) WITH (autovacuum_enabled = on, fillfactor = 70);

CREATE TABLE public.notes (
    id    bigint GENERATED ALWAYS AS IDENTITY,
    owner text NOT NULL,
    topic text NOT NULL,
    body  text NOT NULL,
    CONSTRAINT notes_pkey PRIMARY KEY (id)
);

CREATE TABLE public.measurements_2026 PARTITION OF public.measurements FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');

CREATE TABLE public.measurements_default PARTITION OF public.measurements DEFAULT;

CREATE STATISTICS public.notes_owner_topic_stats (ndistinct, dependencies) ON owner, topic FROM public.notes;

ALTER TABLE public.notes ENABLE ROW LEVEL SECURITY;

ALTER TABLE public.notes FORCE ROW LEVEL SECURITY;

CREATE POLICY notes_owner ON public.notes AS PERMISSIVE FOR ALL TO PUBLIC USING (owner = current_user) WITH CHECK (owner = current_user);
```

| Attribute | Effect |
|---|---|
| `partition_by = "RANGE (col)"` | A partitioned table (`RANGE`, `LIST` or `HASH`). The primary key must include the partition key. |
| `partition(name = "…", values = "…")`, `partition(name = "…", default)` | A partition created with the table; `FOR VALUES` is added to `values`. |
| `partitions(interval = "1 month", …)` | Partitions Rooq creates ahead of time and expires; see [Operations](operations.md). |
| `unlogged` | `CREATE UNLOGGED TABLE`. |
| `with_(k = v, …)` | Storage parameters; booleans render `on`/`off`. |
| `rls`, `rls(enable)`, `rls(enable, force)`, `rls(force)`, `rls(disabled)` | Row-level security. |
| `policy(name, for_, to, using, with_check, permissive \| restrictive)` | `CREATE POLICY`; `for_` is `all`, `select`, `insert`, `update` or `delete`; `to = "a, b"` or `to("a", "b")`. |
| `statistics(…)` | Extended statistics (see [Indexes](#indexes)). |

Row-level security, roles and grants are covered in [Security](security.md).

### Tables Rooq doesn't create

`external` maps a table that something else owns: Rooq queries it and checks it with schema
verification, but migrations never create, alter or drop it. `foreign_table(server = "…",
options(…))` maps a foreign table (`CREATE FOREIGN TABLE`), with per-column `fdw_options(…)`:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "legacy_users", external)]
pub struct LegacyUser {
    #[rooq(primary_key)]
    pub id: i32,
    pub login: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "remote_orders", foreign_table(server = "warehouse", options(schema_name = "public", table_name = "orders")))]
pub struct RemoteOrder {
    #[rooq(primary_key, fdw_options(column_name = "order_id"))]
    pub id: i64,
    pub total: Option<i64>,
}
```

### Generated code options

`debug` generates a `Debug` implementation that prints `pii` and `encrypted` fields as redacted
(don't also derive `Debug`). `crate = "path"` sets the path the generated code uses for `rooq`, for
crates that re-export it. `implements(…)` implements column traits on the table type, which give
reusable query helpers: `SoftDelete` (needs `deleted_at`), `Timestamps` (needs `created_at` and
`updated_at`), `Versioned` (needs an integer `version`), or a trait of your own (an empty `impl`):

```rust,ignore
#[derive(Entity, Clone)]
#[rooq(table = "patients", debug)]
pub struct Patient {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(pii)]
    pub name: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "articles", implements(SoftDelete, Timestamps))]
pub struct Article {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub title: String,
    pub deleted_at: Option<DateTime<Utc>>,
    #[rooq(default = "now()")]
    pub created_at: DateTime<Utc>,
    #[rooq(timestamp)]
    pub updated_at: DateTime<Utc>,
}
```

```rust,ignore
let recent: Vec<Article> = ctx
    .select_from(ARTICLE)
    .where_(ARTICLE.live() & ARTICLE.created_since(Utc::now() - Duration::from_secs(7 * 86_400)))
    .fetch_into()
    .await?;
```

## Views

`#[derive(View)]` maps a view or a materialized view, defined by raw SQL (`sql = "…"`) or by a
function returning a Rooq query (`query = function`). Views are listed in `views = [...]` of
`schema!`, and migrations create and replace them.

```rust,ignore
/// A view from raw SQL.
#[derive(View, Debug, Clone)]
#[rooq(view = "active_customers", sql = "SELECT id, city FROM public.customers WHERE active")]
pub struct ActiveCustomer {
    pub id: i64,
    #[rooq(len = 40)]
    pub city: String,
}

/// A materialized view from a Rooq query, with a unique index.
#[derive(View, Debug, Clone)]
#[rooq(view = "customer_cities", materialized, query = customer_cities)]
#[rooq(index(columns(id), unique))]
pub struct CustomerCity {
    pub id: i64,
    #[rooq(len = 40)]
    pub city: String,
}

pub fn customer_cities() -> rooq::Select<(rooq::Column<i64>, rooq::Column<String>)> {
    rooq::select((CUSTOMER.id, CUSTOMER.city))
        .from(CUSTOMER)
        .where_(CUSTOMER.city.ne(lit::<String>("nowhere")))
}

rooq::schema! {
    pub struct S;
    pg_version = 18;
    entities   = [Customer];
    views      = [ActiveCustomer, CustomerCity];
}
```

```sql
CREATE VIEW public.active_customers (id, city) AS
SELECT id, city FROM public.customers WHERE active;

COMMENT ON VIEW public.active_customers IS 'A view from raw SQL.';

CREATE MATERIALIZED VIEW public.customer_cities (id, city) AS
SELECT customers.id, customers.city FROM public.customers WHERE customers.city <> 'nowhere';

CREATE UNIQUE INDEX customer_cities_id_key ON public.customer_cities (id);

COMMENT ON MATERIALIZED VIEW public.customer_cities IS 'A materialized view from a Rooq query, with a unique index.';
```

A view is queried like a table. `refresh_materialized` refreshes a materialized view;
`.concurrently()` needs a unique index on it:

```rust,ignore
let active: Vec<ActiveCustomer> = ctx.select_from(ACTIVE_CUSTOMER).fetch_into().await?;
ctx.refresh_materialized(CUSTOMER_CITY).concurrently().await?;
let cities: Vec<String> = ctx.select(CUSTOMER_CITY.city).from(CUSTOMER_CITY).fetch().await?;
```

A query that defines a view can't use bind parameters, so write constants with `lit(…)`. View
fields take the column attributes that describe a type (`len`, `numeric`, …); the struct takes
`view`, `schema`, `sql` or `query`, `materialized`, `index(…)` and `comment`.

## Operational features

Some attributes turn on runtime behavior rather than describing the table. Each is covered in its
own guide; this example shows how they look on entities:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "customers", soft_delete(cascade = [Customer::carts]))]
pub struct Customer {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(encrypted(key = "pii", searchable))]
    pub email: String,
    pub deleted_at: Option<DateTime<Utc>>,
    #[rooq(one_to_many(mapped_by = Cart::customer_id, orphan_removal))]
    pub carts: Rel<Vec<Cart>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "carts", soft_delete)]
pub struct Cart {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = Customer, on_delete = "cascade")]
    pub customer_id: i64,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "titles", history(mode = "system_versioned"), lock_timeout = "2s", warm)]
pub struct Title {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
    #[rooq(skewed)]
    pub status: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders", emit_changes(topic = "shop.order"), read_from = "primary")]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = Customer)]
    pub customer_id: i64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(
    table = "page_views",
    durability = "relaxed",
    profile = "append_only",
    layout = "packed",
    retention(keep = "30 days", by = viewed_at)
)]
pub struct PageView {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub path: String,
    pub viewed_at: DateTime<Utc>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "shipment_jobs", queue(lease = "5 minutes", max_attempts = 5, backoff = "exponential(1s, 1h)"))]
pub struct ShipmentJob {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub order_id: i64,
}

#[derive(Entity, Debug, Clone)]
#[rooq(
    table = "sales",
    partition_by = "range (sold_at)",
    partitions(interval = "1 month", premake = 2, retention = "24 months", on_expire = "drop")
)]
pub struct Sale {
    #[rooq(primary_key)]
    pub id: i64,
    #[rooq(primary_key)]
    pub sold_at: DateTime<Utc>,
}

rooq::schema! {
    pub struct S;
    pg_version = 19;
    extensions = ["btree_gist"];
    outbox     = true;
    entities   = [Customer, Cart, Title, Order, PageView, ShipmentJob, Sale];
}
```

| Attribute | Guide |
|---|---|
| `soft_delete`, `soft_delete(column, cascade = [E::rel, …], mode = "column" \| "archive")` | [Operations](operations.md) |
| `history`, `history(mode = "system_versioned" \| "changes", actor_setting, retention)` | [Operations](operations.md) |
| `queue(lease, max_attempts, backoff, notify)` | [Operations](operations.md) |
| `emit_changes(topic, via = "app" \| "trigger" \| "logical", include_pii(…))` | [Operations](operations.md) |
| `retention(keep, by = field)` | [Operations](operations.md) |
| `partitions(interval, premake, retention, on_expire, default, modulus, require_key_filter, external)` | [Operations](operations.md) |
| `profile = "update_heavy" \| "append_only" \| "queue" \| "general"`, `storage(k = v, …)` | [Operations](operations.md) |
| `layout = "packed" \| "declared"` | [Operations](operations.md) |
| `durability = "relaxed" \| "strict"` | [Runtime](runtime.md) |
| `read_from = "primary" \| "replica"`, `warm`, `lock_timeout = "…"` | [Runtime](runtime.md) |
| `replica_identity`, `publication = "…"` / `[…]` | [Operations](operations.md) |
| `tenant_scoped`, `global`, field `tenant` | [Runtime](runtime.md) |
| `erase = "delete" \| "anonymize"`, `grants(readonly = "none" \| "select")` | [Security](security.md) |
| field `pii`, `pii(erase = …)`, `encrypted(…)`, `searchable`, `erase`, `grant(…)`, `security_label(…)` | [Security](security.md) |
| field `skewed` | [Runtime](runtime.md) |

Interval values such as `"5 minutes"`, `"30s"` or `"7 years"` take the units `s`, `min`, `h`, `day`,
`week`, `month` and `year`, and their long forms.

## The `schema!` macro

`schema!` declares a struct that describes the whole database: what migrations create, what
`schema verify` checks, and the PostgreSQL version Rooq generates SQL for.

```rust,ignore
#[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Hardcover,
    Paperback,
    Ebook,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "titles", schema = "catalog")]
pub struct Title {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(collate = "case_insensitive")]
    pub name: String,
    pub format: Format,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "events", partition_by = "RANGE (at)", primary_key(id, at))]
pub struct Event {
    pub id: i64,
    pub at: NaiveDate,
}

rooq::schema! {
    /// The application's schema.
    pub struct AppSchema;
    pg_version = 18;
    schemas    = ["catalog"];
    extensions = ["pg_trgm"];
    collations = [case_insensitive(provider = "icu", locale = "und-u-ks-level2", deterministic = false)];
    types      = [Format];
    entities   = [Title, Event];
    sequences  = [invoice_number_seq(start = 1000, increment = 1)];
    partitions = [Event in events_2026 for "VALUES FROM ('2026-01-01') TO ('2027-01-01')"];
    raw_sql    = ["CREATE INDEX titles_name_trgm_idx ON catalog.titles USING gin (name gin_trgm_ops)"];
}
```

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE SCHEMA IF NOT EXISTS catalog;

CREATE COLLATION public.case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false);

CREATE TYPE public.format AS ENUM ('hardcover', 'paperback', 'ebook');

CREATE SEQUENCE public.invoice_number_seq START WITH 1000;

CREATE TABLE catalog.titles (
    id     bigint GENERATED ALWAYS AS IDENTITY,
    name   text COLLATE case_insensitive NOT NULL,
    format public.format NOT NULL,
    CONSTRAINT titles_pkey PRIMARY KEY (id)
);

CREATE TABLE public.events (
    id bigint NOT NULL,
    at date NOT NULL,
    CONSTRAINT events_pkey PRIMARY KEY (id, at)
) PARTITION BY RANGE (at);

CREATE TABLE public.events_2026 PARTITION OF public.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');

CREATE INDEX titles_name_trgm_idx ON catalog.titles USING gin (name gin_trgm_ops)
```

| Key | Meaning |
|---|---|
| `pg_version = n` | Required. The PostgreSQL major version, 14 to 19. Attributes that need a newer server than this are compile errors, and `migrate diff` uses this version for its shadow database. |
| `schemas = ["…"]` | Schemas to create, other than `public`. |
| `extensions = ["…"]` | `CREATE EXTENSION IF NOT EXISTS …`. |
| `collations = [name(provider, locale, deterministic, schema)]` | `CREATE COLLATION`. `locale` is required; `provider` is `icu` (default), `libc` or `builtin`. |
| `types = [...]` | Enums, composite types, domains and range types. |
| `entities = [...]` | The entities. |
| `views = [...]` | The views and materialized views. |
| `sequences = [name(start, increment, min, max, cycle, cache, schema)]` | Standalone sequences. |
| `partitions = [Entity in name for "bound"]` | Extra partitions of a partitioned entity. Write the bound as `"VALUES FROM (…) TO (…)"`, `"VALUES IN (…)"` or `"DEFAULT"`; Rooq adds `FOR` before `VALUES`. Unlike `partition(values = …)` on the entity, the `VALUES` keyword is not added for you. |
| `raw_sql = ["…"]` | Statements applied after every generated statement, for anything Rooq doesn't model. One statement per string. |

Keys for the operational features:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "stores", global)]
pub struct Store {
    #[rooq(primary_key)]
    pub id: i64,
    pub name: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders", tenant_scoped)]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(tenant)]
    pub store_id: i64,
    pub total: i64,
}

rooq::schema! {
    pub struct ShopSchema;
    pg_version   = 18;
    tenancy      = shared(column = "store_id", ty = i64, setting = "app.store_id");
    roles        { owner = "shop_owner", runtime = "shop_app", readonly = "shop_ro" }
    publications { analytics = { entities = [Order] } }
    outbox       = true;
    idempotency  = true;
    subject_keys = true;
    entities     = [Store, Order];
}
```

| Key | Meaning |
|---|---|
| `tenancy = shared(column, ty, setting)` | One database, a tenant column on every `tenant_scoped` entity. `ty` is required; `column` defaults to `"tenant_id"` and `setting` to `"app.tenant_id"`. |
| `tenancy = schema_per_tenant(template, prefix)`, `tenancy = database_per_tenant` | A schema or a database per tenant. |
| `roles { owner, runtime, readonly }` | The database roles migrations grant to. |
| `publications { name = { entities = [...], columns(E) = [...], where_(E) = "…" } }` | Logical replication publications. |
| `outbox = true` | The transactional outbox table. |
| `idempotency = true` | The idempotency-key table. |
| `subject_keys = true` | The table of per-subject encryption keys. |

These are described in [Runtime](runtime.md), [Operations](operations.md) and
[Security](security.md).

## Attribute reference

### Container attributes

| Attribute | Section |
|---|---|
| `table`, `schema`, `comment`, `renamed_from`, `const_name`, `table_type` | [Names, schemas and comments](#names-schemas-and-comments) |
| `primary_key(…)`, `no_primary_key` | [Primary keys](#primary-keys), [Composite keys](#composite-keys) |
| `unique(…)`, `check`, `check(…)`, `exclude(…)` | [Constraints](#constraints) |
| `foreign_key(…)` | [Foreign keys](#foreign-keys) |
| `index(…)`, `statistics(…)` | [Indexes](#indexes) |
| `partition_by`, `partition(…)`, `unlogged`, `with_(…)`, `rls`, `policy(…)` | [Table options](#table-options) |
| `external`, `foreign_table(…)` | [Tables Rooq doesn't create](#tables-rooq-doesnt-create) |
| `debug`, `crate`, `implements(…)` | [Generated code options](#generated-code-options) |
| `soft_delete`, `history`, `queue`, `emit_changes`, `retention`, `partitions`, `profile`, `storage`, `layout`, `durability`, `read_from`, `warm`, `lock_timeout`, `replica_identity`, `publication`, `tenant_scoped`, `global`, `erase`, `grants` | [Operational features](#operational-features) |

### Field attributes

| Attribute | Section |
|---|---|
| `column`, `comment`, `renamed_from`, `skip` | [Names, schemas and comments](#names-schemas-and-comments) |
| `primary_key`, `primary_key(…)`, `embedded_id` | [Primary keys](#primary-keys), [Composite keys](#composite-keys) |
| `identity`, `identity(…)`, `default`, `generated` + `stored` / `virtual`, `key_allocation`, `numbered(…)` | [Generated values](#generated-values-identity-defaults-generated-columns) |
| `version`, `timestamp` | [Optimistic locking](#optimistic-locking) |
| `len`, `char_len`, `numeric`, `precision`, `fields`, `bits`, `dims`, `array_dims`, `enforce_dims`, `array_len`, `sql_type`, `collate`, `convert`, `jsonb`, `json`, `storage`, `compression`, `statistics`, `n_distinct`, `n_distinct_inherited`, `not_null(…)`, `nullable_in_db`, `backfill`, `using` | [Column types](#column-types) |
| `unique`, `unique(…)`, `check`, `check(…)` | [Constraints](#constraints) |
| `references`, `references(…)`, `ref_column`, `path`, `inverse`, `on_delete`, `on_update`, `match_`, `deferrable`, `initially_deferred`, `not_valid`, `not_enforced` | [Foreign keys](#foreign-keys) |
| `index`, `index(…)` | [Indexes](#indexes) |
| `fdw_options(…)` | [Tables Rooq doesn't create](#tables-rooq-doesnt-create) |
| `embed`, `embed(prefix = …)` | [Types: embeddables](types.md#embeddables) |
| `many_to_one`, `one_to_many`, `one_to_one`, `many_to_many`, `element_collection` | [Relationships](relationships.md#attribute-reference) |
| `pii`, `encrypted(…)`, `searchable`, `erase`, `grant(…)`, `security_label(…)`, `tenant`, `skewed` | [Operational features](#operational-features) |

The API documentation of
[`derive(Entity)`](https://docs.rs/rooq/latest/rooq/derive.Entity.html) has the same reference in
one place.

## Limitations

- Each entity maps to exactly one table: there is no table inheritance and no single-table
  polymorphism.
- A view defined by a Rooq query can't use bind values (use `lit(…)`).
- Views get record and insert types like tables, although they are read-only.
- Indexes on existing tables are always created concurrently; `concurrently` is accepted but has no
  effect.
