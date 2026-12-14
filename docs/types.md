# Types

Every entity field has a Rust type, and Rooq derives the PostgreSQL column type from it. This guide
lists the built-in mapping, shows how attributes refine it (`varchar(n)`, `numeric(p,s)`, …), and
covers the types you define yourself: enums, composite types, domains, range types, embeddables,
typed JSON documents and converters for any other Rust type.

- [The type mapping](#the-type-mapping)
- [Nullability](#nullability)
- [Refining a column type](#refining-a-column-type)
- [Arrays](#arrays)
- [Enums](#enums)
- [Composite types](#composite-types)
- [Domains](#domains)
- [Ranges](#ranges)
- [Other value types](#other-value-types)
- [Embeddables](#embeddables)
- [JSON and JSONB](#json-and-jsonb)
- [Converters](#converters)
- [Limitations](#limitations)

## The type mapping

| Rust type | PostgreSQL type |
|---|---|
| `bool` | `boolean` |
| `i16` | `smallint` |
| `i32` | `integer` |
| `i64` | `bigint` |
| `f32` | `real` |
| `f64` | `double precision` |
| `String` | `text` |
| `Vec<u8>` | `bytea` |
| `Decimal` (`rust_decimal`) | `numeric` |
| `Uuid` | `uuid` |
| `NaiveDate` | `date` |
| `NaiveTime` | `time` |
| `NaiveDateTime` | `timestamp` |
| `DateTime<Utc>` | `timestamptz` |
| `JsonValue` (`serde_json::Value`) | `jsonb` |
| `Json<T>`, or a `#[derive(JsonFields)]` type | `jsonb` |
| `JsonText<T>` | `json` |
| `JsonLenient<T>` | `jsonb` |
| `Vec<T>` | `T[]` |
| `PgArray<T>` | `T[]`, any number of dimensions |
| `PgRange<i32>`, `PgRange<i64>`, `PgRange<Decimal>` | `int4range`, `int8range`, `numrange` |
| `PgRange<NaiveDate>`, `PgRange<NaiveDateTime>`, `PgRange<DateTime<Utc>>` | `daterange`, `tsrange`, `tstzrange` |
| `PgInterval` | `interval` |
| `PgMoney` | `money` |
| `PgPoint` | `point` |
| `PgBits` | `varbit` |
| `std::net::IpAddr` | `inet` |
| `u32` | `oid` |
| `Option<T>` | the type of `T`, nullable |
| `Ref<E>` | the type of `E`'s primary key (see [Relationships](relationships.md#references-reft)) |
| a `#[derive(PgEnum)]` enum | the enum type |
| a `#[derive(PgComposite)]` struct | the composite type |
| a `#[derive(PgDomain)]` newtype | the domain |
| a `#[derive(PgRange)]` newtype | the range type |

`Decimal`, `Uuid` and the `chrono` types are re-exported by `rooq::prelude`. Other unsigned integers
(`u8`, `u16`, `u64`, `usize`) have no PostgreSQL counterpart: a field of one of those types is a
compile error unless it has a [converter](#converters).

This entity uses most of the table:

```rust,ignore
use std::net::IpAddr;

use rooq::prelude::*;

#[derive(Entity, Debug, Clone)]
#[rooq(table = "everything")]
pub struct Everything {
    #[rooq(primary_key)]
    pub id: i64,
    pub flag: bool,
    pub small: i16,
    pub int: i32,
    pub real: f32,
    pub double: f64,
    pub text: String,
    pub bytes: Vec<u8>,
    pub amount: Decimal,
    pub uuid: Uuid,
    pub day: NaiveDate,
    pub time: NaiveTime,
    pub local: NaiveDateTime,
    pub at: DateTime<Utc>,
    pub doc: JsonValue,
    pub tags: Vec<String>,
    pub nickname: Option<String>,
    pub during: PgRange<DateTime<Utc>>,
    pub retention: PgInterval,
    pub balance: PgMoney,
    pub location: PgPoint,
    pub flags: PgBits,
    pub ip: IpAddr,
    pub owner_oid: u32,
}
```

```sql
CREATE TABLE public.everything (
    id        bigint NOT NULL,
    flag      boolean NOT NULL,
    small     smallint NOT NULL,
    int       integer NOT NULL,
    real      real NOT NULL,
    double    double precision NOT NULL,
    text      text NOT NULL,
    bytes     bytea NOT NULL,
    amount    numeric NOT NULL,
    uuid      uuid NOT NULL,
    day       date NOT NULL,
    time      time NOT NULL,
    local     timestamp NOT NULL,
    at        timestamptz NOT NULL,
    doc       jsonb NOT NULL,
    tags      text[] NOT NULL,
    nickname  text,
    during    tstzrange NOT NULL,
    retention interval NOT NULL,
    balance   money NOT NULL,
    location  point NOT NULL,
    flags     varbit NOT NULL,
    ip        inet NOT NULL,
    owner_oid oid NOT NULL,
    CONSTRAINT everything_pkey PRIMARY KEY (id)
);
```

To store a type Rooq doesn't know, write a [converter](#converters), or give the column an explicit
type with `sql_type = "…"` (see [Entities](entities.md#column-types)).

## Nullability

A field of type `Option<T>` is a nullable column; every other field is `NOT NULL`. The same rule
applies to query results: a column read through a `LEFT JOIN` (such as a
[relationship path](relationships.md#paths-and-implicit-joins)) is an `Option` even when the column
itself is `NOT NULL`. In a `Person` entity:

```rust,ignore
pub email: Option<String>, // email text
pub name: String,          // name text NOT NULL
```

Comparisons work the same way on both: `PERSON.email.eq("a@example.com")` takes a `&str` whether
the column is nullable or not. Use `is_null()` and `is_not_null()` to test for `NULL`.

When the database must allow `NULL` while the Rust type doesn't (for example, during a migration
that adds a column to a large table), see `nullable_in_db` and `backfill` in
[Entities](entities.md#column-types).

## Refining a column type

Field attributes narrow the default type:

| Attribute | Rust type | Column type |
|---|---|---|
| `len = 40` | `String` | `varchar(40)` |
| `char_len = 3` | `String` | `char(3)` |
| `numeric(10, 2)` or `numeric(10)` | `Decimal` | `numeric(10,2)`, `numeric(10)` |
| `precision = 3` | `DateTime<Utc>`, `NaiveDateTime`, `NaiveTime`, `PgInterval` | `timestamptz(3)`, … |
| `fields = "day to second"` | `PgInterval` | `interval day to second` |
| `bits = 8`, `bits(8, varying)` | `PgBits` | `bit(8)`, `bit varying(8)` |
| `array_dims = 2` | `PgArray<T>` | `T[][]` |
| `collate = "C"` | `String` and other text types | `text COLLATE "C"` |
| `sql_type = "citext"` | any | the given type, written as is |

The [Entities](entities.md#column-types) guide shows each one with the DDL it produces.

## Arrays

`Vec<T>` is a one-dimensional array of any element type Rooq maps, including enums and composite
types. `PgArray<T>` holds an array with any number of dimensions:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "posts")]
pub struct Post {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(default = "'{}'")]
    pub tags: Vec<String>,
    pub scores: Option<Vec<i32>>,
    #[rooq(array_dims = 2)]
    pub grid: Option<PgArray<i32>>,
}
```

`contains` (`@>`) and `overlaps` (`&&`) come from the
[`ArrayOps`](https://docs.rs/rooq/latest/rooq/trait.ArrayOps.html) trait:

```rust,ignore
let rust: Vec<i64> = ctx
    .select(POST.id)
    .from(POST)
    .where_(POST.tags.contains(["rust"]))
    .fetch()
    .await?;
let either: Vec<i64> = ctx
    .select(POST.id)
    .from(POST)
    .where_(POST.tags.overlaps(["rust", "sql"]))
    .fetch()
    .await?;
let grid = PgArray::from_rows(vec![vec![1, 2], vec![3, 4]]);
assert_eq!(grid.dims, [2, 2]);
```

```sql
SELECT posts.id FROM public.posts WHERE posts.tags @> $1
SELECT posts.id FROM public.posts WHERE posts.tags && $1
```

PostgreSQL doesn't enforce array lengths or dimensions by itself. `array_len = 3` adds a `CHECK`
on the length, and `enforce_dims` a `CHECK` on the number of dimensions (see
[Entities](entities.md#column-types)).

## Enums

`#[derive(PgEnum)]` maps a Rust enum with unit variants to a PostgreSQL enum type. List it in
`types = [...]` of `schema!` so migrations create it.

```rust,ignore
#[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[rooq(name = "order_state", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderState {
    New,
    Paid,
    #[rooq(rename = "SHIPPED_OUT", renamed_from = "SENT")]
    Shipped,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders")]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(default = "'NEW'")]
    pub state: OrderState,
    pub history: Vec<OrderState>,
}

rooq::schema! {
    pub struct S;
    pg_version = 18;
    types      = [OrderState];
    entities   = [Order];
}
```

```sql
CREATE TYPE public.order_state AS ENUM ('NEW', 'PAID', 'SHIPPED_OUT');
```

Enum values compare like any other value:

```rust,ignore
let open: Vec<i64> = ctx
    .select(ORDER.id)
    .from(ORDER)
    .where_(ORDER.state.ne(OrderState::Shipped))
    .fetch()
    .await?;
```

| Attribute | Where | Meaning |
|---|---|---|
| `name = "…"` | enum | The type name. Default: the enum name in snake case. |
| `schema = "…"` | enum | The schema of the type. Default: `public`. |
| `rename_all = "…"` | enum | How variant names become labels: `snake_case` (default), `lowercase`, `UPPERCASE`, `SCREAMING_SNAKE_CASE`, `kebab-case`, `camelCase`, `PascalCase` or `none`. |
| `renamed_from = "…"` | enum | The previous type name; migrations rename the type instead of recreating it. |
| `rename = "…"` | variant | The label of one variant. |
| `renamed_from = "…"` | variant | The previous label; migrations use `ALTER TYPE … RENAME VALUE`. |

Adding a variant generates `ALTER TYPE … ADD VALUE`. Removing one can't be done in place; the
[Migrations](migrations.md) guide describes how Rooq handles it.

## Composite types

`#[derive(PgComposite)]` maps a struct to a composite type (`CREATE TYPE … AS (…)`), stored in one
column:

```rust,ignore
#[derive(PgComposite, Debug, Clone, PartialEq)]
#[rooq(name = "address")]
pub struct Address {
    pub street: String,
    pub city: String,
    #[rooq(rename = "postal_code", sql_type = "varchar(10)")]
    pub zip: Option<String>,
}
```

```sql
CREATE TYPE public.address AS (street text, city text, postal_code varchar(10));
```

Struct attributes: `name` and `schema`. Field attributes: `rename` (the attribute name in the type)
and `sql_type`. PostgreSQL can't declare a composite attribute `NOT NULL`, so a `NULL` in a field
that isn't an `Option` is a decode error when the row is read.

To store a group of fields as separate columns of the table instead, use an
[embeddable](#embeddables).

## Domains

`#[derive(PgDomain)]` maps a one-field newtype to a domain: a base type with constraints that
PostgreSQL checks on every write.

```rust,ignore
#[derive(PgDomain, Debug, Clone, PartialEq, Eq, Hash)]
#[rooq(name = "email", check = "VALUE ~ '^[^@[:space:]]+@[^@[:space:]]+$'", check = "length(VALUE) <= 320")]
pub struct Email(pub String);

#[derive(PgDomain, Debug, Clone, Copy, PartialEq)]
#[rooq(name = "percentage", base = "numeric(5,2)", not_null, default = "0", check = "VALUE BETWEEN 0 AND 100")]
pub struct Percentage(pub Decimal);
```

```sql
CREATE DOMAIN public.email AS text CONSTRAINT email_check CHECK (VALUE ~ '^[^@[:space:]]+@[^@[:space:]]+$') CONSTRAINT email_check1 CHECK (length(VALUE) <= 320);

CREATE DOMAIN public.percentage AS numeric(5,2) DEFAULT 0 NOT NULL CONSTRAINT percentage_check CHECK (VALUE BETWEEN 0 AND 100);
```

| Attribute | Meaning |
|---|---|
| `name`, `schema` | The domain name (default: the type name in snake case) and schema. |
| `base = "…"` | The base type. Default: the type of the inner field (`text` for `String`). |
| `not_null` | `NOT NULL` on the domain. |
| `default = "…"` | A default (raw SQL). |
| `collate = "…"` | A collation. |
| `check = "…"` | A `CHECK` on `VALUE`; repeat it for several. They are named `<name>_check`, `<name>_check1`, … |

## Ranges

`PgRange<T>` holds a range value for the six built-in range types (see
[the type mapping](#the-type-mapping)). Build one with `PgRange::closed_open(a, b)` (`[a,b)`),
`PgRange::closed(a, b)` (`[a,b]`), `PgRange::from(a)` (`[a,)`), `PgRange::empty()`, or
`PgRange::new(lower, upper)` with any two `std::ops::Bound`s.

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "bookings")]
pub struct Booking {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub room: i32,
    pub during: PgRange<DateTime<Utc>>,
    pub stay: PgRange<NaiveDate>,
}
```

```rust,ignore
let day = |d: u32| NaiveDate::from_ymd_opt(2026, 7, d).unwrap();
ctx.insert_new(NewBooking {
    room: 1,
    during: PgRange::new(Bound::Included(at), Bound::Unbounded),
    stay: PgRange::closed_open(day(1), day(8)), // [2026-07-01, 2026-07-08)
})
.await?;

let busy: Vec<i64> = ctx
    .select(BOOKING.id)
    .from(BOOKING)
    .where_(BOOKING.during.contains_value(at) | BOOKING.stay.overlaps_range(PgRange::closed(day(5), day(6))))
    .fetch()
    .await?;
```

The first condition renders as `bookings.during @> $1::timestamptz`. The
[`RangeOps`](https://docs.rs/rooq/latest/rooq/trait.RangeOps.html) trait adds
`contains_value` (`@>` with an element), `contains_range` (`@>` with a range), `overlaps_range`
(`&&`), `adjacent_to` (`-|-`) and `is_empty_range` (`isempty(…)`).

For a range type PostgreSQL doesn't have, `#[derive(PgRange)]` on a newtype creates one:

```rust,ignore
#[derive(PgRange, Debug, Clone, PartialEq)]
#[rooq(name = "floatrange", subtype = "float8", multirange = "floatmultirange")]
pub struct FloatRange(pub PgRange<f64>);
```

```sql
CREATE TYPE public.floatrange AS RANGE (SUBTYPE = float8, MULTIRANGE_TYPE_NAME = public.floatmultirange);
```

Attributes: `name`, `schema`, `subtype` (required) and `multirange` (the name of the multirange
type PostgreSQL creates alongside).

Composite types, domains and custom ranges are listed in `types = [...]` of `schema!` and used like
any other field type:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "customers")]
pub struct Customer {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub email: Email,
    pub billing: Option<Address>,
    pub discount: Percentage,
    pub score_band: Option<FloatRange>,
}

rooq::schema! {
    pub struct S;
    pg_version = 18;
    types      = [Address, Email, Percentage, FloatRange];
    entities   = [Customer];
}
```

```rust,ignore
let c = ctx
    .insert_new(NewCustomer {
        email: Email("ada@example.com".into()),
        billing: Some(Address { street: "1 Main St".into(), city: "Springfield".into(), zip: None }),
        discount: Percentage(Decimal::new(15, 0)),
        score_band: Some(FloatRange(PgRange::closed_open(0.5, 1.5))),
    })
    .await?;
```

## Other value types

```rust,ignore
let i = PgInterval::new(1, 2, 3_000_000); // 1 month, 2 days, 3 seconds
assert_eq!((i.months, i.days, i.microseconds), (1, 2, 3_000_000));
assert_eq!(PgInterval::days(7), PgInterval::new(0, 7, 0));
assert_eq!(PgInterval::seconds(90), PgInterval::new(0, 0, 90_000_000));

let bits = PgBits::parse("10110").unwrap();
assert_eq!((bits.len, bits.get(0), bits.get(1)), (5, Some(true), Some(false)));
assert_eq!(bits.to_string(), "10110");

let price = PgMoney(12_34); // $12.34 with lc_monetary = en_US
let here = PgPoint { x: 1.5, y: -2.0 };
```

| Type | Holds |
|---|---|
| `PgInterval` | `months`, `days` and `microseconds`, kept apart as PostgreSQL does (a month isn't a fixed number of days). |
| `PgBits` | A bit string of any length: `parse`, `push`, `get`, `len`, and `Display` as `0`/`1` characters. |
| `PgMoney` | The raw `i64` amount in the smallest currency unit. Its meaning depends on the server's `lc_monetary`; prefer `numeric` for new schemas. |
| `PgPoint` | `x` and `y` as `f64`. |
| `IpAddr` | An `inet` address. |
| `u32` | An `oid`. |

## Embeddables

An embeddable is a struct whose fields become several columns of the entity that embeds it. Use one
for a value that always travels together, such as an amount and its currency:

```rust,ignore
/// An amount with its currency.
#[derive(Embeddable, Debug, Clone, PartialEq)]
pub struct Money {
    #[rooq(numeric(12, 2))]
    pub amount: Decimal,
    #[rooq(char_len = 3)]
    pub currency: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "orders")]
pub struct Order {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(embed)]
    pub total: Money,
    #[rooq(embed(prefix = "ship_"))]
    pub shipping: Money,
}
```

```sql
CREATE TABLE public.orders (
    id             bigint GENERATED ALWAYS AS IDENTITY,
    total_amount   numeric(12,2) NOT NULL,
    total_currency char(3) NOT NULL,
    ship_amount    numeric(12,2) NOT NULL,
    ship_currency  char(3) NOT NULL,
    CONSTRAINT orders_pkey PRIMARY KEY (id)
);
```

Each column is named with a prefix and the embedded field name. The prefix is `<field>_` by
default; `embed(prefix = "…")` sets it. In queries, the embedded columns are reached through the
field, and the record has one setter for the whole value:

```rust,ignore
let eur = |cents| Money { amount: Decimal::new(cents, 2), currency: "EUR".into() };
let mut order = ctx.insert_new(NewOrder { total: eur(42_00), shipping: eur(4_90) }).await?;

let big: Vec<i64> = ctx
    .select(ORDER.id)
    .from(ORDER)
    .where_(ORDER.total.amount.gt(Decimal::new(100_00, 2)) & ORDER.total.currency.eq("EUR"))
    .fetch()
    .await?;

order.set_shipping(eur(0));
order.store().await?;
```

Fields of an embeddable take the column attributes (`len`, `numeric`, `check`, `column`, `comment`,
…), but not keys, identity, defaults, generated columns, versions or relationships. An embeddable
can't embed another one.

`#[derive(EntityKey)]` is the same idea for a composite primary key: `#[rooq(embedded_id)]` embeds
it without a prefix and makes its columns the key. See
[Entities](entities.md#composite-keys).

## JSON and JSONB

Rooq offers four levels of typing for a JSON column:

| Field type | Column | Use when |
|---|---|---|
| `JsonValue` | `jsonb` | The document has no fixed shape. |
| `Json<T>` | `jsonb` | `T` is any `serde` type and you don't query inside the document. |
| `T` with `#[derive(JsonFields)]` | `jsonb` | You want typed paths into the document, shape checks and path-level updates. |
| `JsonText<T>` | `json` | You need the `json` type (key order and duplicates kept as written). |

`JsonLenient<T>` decodes like `Json<T>` but doesn't fail the query when a stored document doesn't
match `T`.

```rust,ignore
use rooq::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
#[serde(rename_all = "camelCase")]
pub struct Dimensions {
    pub width_mm: i32,
    pub height_mm: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
#[serde(rename_all = "camelCase")]
pub struct Specs {
    pub weight_g: i32,
    pub dimensions: Dimensions,
    pub color: Option<String>,
    #[serde(default)]
    pub certifications: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    OrderPlaced { order_id: i64 },
    OrderShipped { order_id: i64, carrier: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prefs {
    pub theme: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "products")]
#[rooq(index(json_path(specs, dimensions, width_mm)))]
pub struct Product {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(jsonb(shape_check = "types", update = "paths", upgrade = upgrade_specs))]
    pub specs: Specs,
    #[rooq(jsonb(shape_check = "keys"))]
    pub last_event: Option<Event>,
    pub prefs: Json<Prefs>,
    #[rooq(jsonb(object), default = "'{}'")]
    pub attributes: JsonValue,
    #[rooq(json(object))]
    pub raw_order: Option<JsonText<JsonValue>>,
    pub imported: Option<JsonLenient<Specs>>,
}
```

`serde` is a dependency of your crate here: `cargo add serde --features derive`.

The shape checks, the JSON type checks and the path index become part of the table:

```sql
CREATE TABLE public.products (
    id         bigint GENERATED ALWAYS AS IDENTITY,
    specs      jsonb NOT NULL,
    last_event jsonb,
    prefs      jsonb NOT NULL,
    attributes jsonb NOT NULL DEFAULT '{}',
    raw_order  json,
    imported   jsonb,
    CONSTRAINT products_pkey PRIMARY KEY (id),
    CONSTRAINT products_specs_shape CHECK (jsonb_typeof(specs) = 'object' AND specs ?& ARRAY['weightG', 'dimensions'] AND …),
    CONSTRAINT products_last_event_shape CHECK (jsonb_typeof(last_event) = 'object' AND last_event ->> 'type' IN ('order_placed', 'order_shipped')),
    CONSTRAINT products_attributes_type CHECK (jsonb_typeof(attributes) = 'object'),
    CONSTRAINT products_raw_order_type CHECK (raw_order IS JSON OBJECT)
);

CREATE INDEX products_specs_dimensions_width_mm_idx ON public.products (((specs -> 'dimensions' ->> 'widthMm')::int4));
```

`shape_check = "types"` on `specs` checks every required key and its JSON type, following nested
objects; the full constraint is long, so it is shortened above.

### Typed paths

For a `JsonFields` type, `.fields()` on the column returns typed accessors that follow the `serde`
names. Each accessor is an expression of the field's Rust type, so comparisons are checked at
compile time, and the value is cast to the matching PostgreSQL type:

```rust,ignore
let s = PRODUCT.specs.fields();
let heavy_red: Vec<Product> = ctx
    .select_from(PRODUCT)
    .where_(s.weight_g().gt(400) & s.color().eq("red") & s.certifications().contains_elem("CE".into()))
    .order_by(s.dimensions().width_mm().desc())
    .fetch_into()
    .await?;

let e = PRODUCT.last_event.fields();
let placed: Vec<i64> = ctx.select(PRODUCT.id).from(PRODUCT).where_(e.is_order_placed()).fetch().await?;
```

```sql
SELECT products.id FROM public.products
WHERE ((products.specs ->> 'weightG')::int4 > $1 AND (products.specs -> 'dimensions' ->> 'widthMm')::int4 < $2)
```

That is the SQL of `s.weight_g().gt(400) & s.dimensions().width_mm().lt(200)`. For an internally
tagged enum (`#[serde(tag = "…")]`), the accessors include one `is_<variant>()`
test per variant and `tag()`.

On untyped columns (`JsonValue`, `Json<T>`), the
[`JsonOps`](https://docs.rs/rooq/latest/rooq/trait.JsonOps.html) trait gives the
PostgreSQL operators: `get` (`->`), `get_text` (`->>`), `path` (`#>`), `path_text` (`#>>`),
`contains_json` (`@>`), `contained_by` (`<@`), `has_key` (`?`), `has_any_key` (`?|`),
`has_all_keys` (`?&`), `path_exists` (`@?`), `path_match` (`@@`) and `json_type`
(`jsonb_typeof`):

```rust,ignore
let branded: Vec<i64> = ctx
    .select(PRODUCT.id)
    .from(PRODUCT)
    .where_(PRODUCT.attributes.has_key("brand") & PRODUCT.attributes.get_text("brand").eq("acme"))
    .fetch()
    .await?;
```

[`JsonFilter`](https://docs.rs/rooq/latest/rooq/struct.JsonFilter.html) builds a filter on
several paths of one untyped document at once.

### Options of `jsonb(…)` and `json(…)`

| Option | Meaning |
|---|---|
| `object`, `array` | A `CHECK` that the top-level value is an object or an array. |
| `shape_check = "none" \| "keys" \| "types"` | A `CHECK` generated from the Rust type: the required keys are present (`keys`), and also have the right JSON types (`types`). |
| `depth = n` | How deep `shape_check` follows nested objects (default 2). |
| `update = "document" \| "paths"` | What `store()` writes after `update_<field>`: the whole document, or a `jsonb_set` per changed path (`jsonb` only). |
| `upgrade = function` | A `fn(JsonValue) -> Result<T, E>` that decodes documents written in an older shape. |
| `json_schema` | A `CHECK` against the type's JSON Schema, using the `pg_jsonschema` extension. |

With `update = "paths"`, a record's `update_<field>` method edits the decoded value in place, and
`store()` writes only the paths that changed:

```rust,ignore
let mut p = ctx.fetch_by_pk(PRODUCT, 1).await?;
p.update_specs(|s| {
    s.dimensions.width_mm = 120;
    s.color = None;
});
p.store().await?; // writes only the two changed paths
```

### Old documents

`JsonLenient<T>` keeps a document that doesn't decode instead of failing the whole query:

```rust,ignore
let p = ctx.fetch_by_pk(PRODUCT, 1).await?;
match &p.imported {
    Some(JsonLenient::Parsed(specs)) => println!("{} g", specs.weight_g),
    Some(JsonLenient::Invalid { raw, error }) => eprintln!("bad document {raw}: {error}"),
    None => {}
}
```

When the shape of a document changes, an `upgrade` function reads the old shape, and
`json_backfill` rewrites the stored documents in batches so the old shape eventually disappears:

```rust,ignore
/// Documents written before `weightG` existed stored `{"weight": …}`.
pub fn upgrade_specs(old: JsonValue) -> Result<Specs, String> {
    let weight = old.get("weight").and_then(JsonValue::as_i64).ok_or("no weight")?;
    Ok(Specs {
        weight_g: weight as i32,
        dimensions: Dimensions { width_mm: 0, height_mm: 0 },
        color: None,
        certifications: Vec::new(),
    })
}
```

```rust,ignore
let rewritten = ctx.json_backfill(PRODUCT.specs, upgrade_specs).batch_size(500).run().await?;
println!("{rewritten} documents upgraded");
```

### Indexing a path

`index(json_path(column, key, …))` indexes one path of a document (an expression index on
`column -> 'key' …`), using the `serde` names. See [Entities](entities.md#indexes) for the other
index options.

## Converters

A converter stores a Rust type through a type Rooq already maps. Implement
[`Converter`](https://docs.rs/rooq/latest/rooq/trait.Converter.html) and name it with
`convert = …`:

```rust,ignore
/// Stores a `u64` counter in a `bigint` column.
pub struct U64AsBigint;

impl Converter for U64AsBigint {
    type Rust = u64;
    type Db = i64;
    fn to_db(v: &u64) -> Result<i64, BoxError> {
        Ok(i64::try_from(*v)?)
    }
    fn from_db(v: i64) -> Result<u64, BoxError> {
        Ok(u64::try_from(v)?)
    }
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "counters")]
pub struct Counter {
    #[rooq(primary_key)]
    pub name: String,
    #[rooq(convert = U64AsBigint)]
    pub hits: u64,
    #[rooq(convert = U64AsBigint)]
    pub peak: Option<u64>,
}
```

The column gets the type of `Db` (`bigint` here). The same converter works for `Option<u64>`: Rooq
wraps it for nullable fields. An error from `to_db` fails the statement before it is sent, and an
error from `from_db` fails the row's decoding.

## Limitations

- `RangeOps` works on the built-in range types only, not on `#[derive(PgRange)]` types.
- Embeddables must be defined in the crate that uses them, and can't be nested.
- `PgEnum` supports unit variants only.
- A `NULL` attribute in a composite value is a decode error unless the field is an `Option`.
