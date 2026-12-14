# Queries

This guide covers reading data with Rooq: the three ways to read rows, select lists, conditions and
operators, functions, ordering and grouping, joins (explicit and through relationship paths),
subqueries and `multiset`, the ways to fetch results, loading relations, locking, labels, counting,
raw SQL, and rendering a query to SQL. Writing data is in [Writing data](writing-data.md).

The examples use the bookstore schema: `Author` (`AUTHOR`), `Book` (`BOOK`, with a nullable
`author_id`, a `numeric(10, 2)` `price`, a `status` enum, a `tags` text array and a `version`
column) and `Genre` (`GENRE`, many-to-many with books through `book_genres`). Each `async` example
runs inside a function that has a `ctx: DslContext` and returns `rooq::Result<()>`, with
`use rooq::prelude::*;` in scope. The SQL shown is what Rooq renders; PostgreSQL receives the bound
values as parameters (`$1`, `$2`, …), never spliced into the text.

## Contents

- [Three ways to read](#three-ways-to-read)
- [Select lists](#select-lists)
- [Conditions](#conditions)
- [Text, array, range and JSON operators](#text-array-range-and-json-operators)
- [Functions](#functions)
- [Ordering, paging, distinct and grouping](#ordering-paging-distinct-and-grouping)
- [Explicit joins](#explicit-joins)
- [Implicit joins through paths](#implicit-joins-through-paths)
- [Subqueries](#subqueries)
- [Multisets: nested collections in one query](#multisets-nested-collections-in-one-query)
- [Fetching results](#fetching-results)
- [Loading relations](#loading-relations)
- [Locking rows](#locking-rows)
- [Labels](#labels)
- [Counting](#counting)
- [Raw SQL](#raw-sql)
- [Rendering a query to SQL](#rendering-a-query-to-sql)

## Three ways to read

```rust,ignore
// Values: one column, or a tuple of columns and expressions.
let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;

// Records: every column, with change tracking and store().
let drafts: Vec<BookRecord> = ctx
    .select_from(BOOK)
    .where_(BOOK.status.eq(BookStatus::Draft))
    .fetch()
    .await?;

// Plain entity structs, no tracking.
let books: Vec<Book> = ctx.select_from(BOOK).fetch_into().await?;

// One row by primary key.
let book: BookRecord = ctx.fetch_by_pk(BOOK, 42).await?; // Error::NotFound if missing
let maybe: Option<BookRecord> = ctx.fetch_by_pk_opt(BOOK, 42).await?;
```

- [`ctx.select(list)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.select)
  starts a [`Select`](https://docs.rs/rooq/latest/rooq/struct.Select.html). The select list decides
  the row type: `ctx.select(BOOK.title)` returns `String`s, `ctx.select((BOOK.title, BOOK.price))`
  returns `(String, Decimal)` tuples. Call `.from(…)` next, then any other clause.

  ```sql
  SELECT books.title FROM public.books
  ```

- [`ctx.select_from(TABLE)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.select_from)
  selects every column of the entity. Its
  [`SelectFrom`](https://docs.rs/rooq/latest/rooq/struct.SelectFrom.html) supports `where_`,
  `join`/`left_join`, `order_by`, `limit`/`offset`, locking, labels and `load`. `fetch()` returns
  updatable records (`BookRecord`, see [Writing data](writing-data.md#records)); `fetch_into()`
  returns the entity structs.
- [`ctx.fetch_by_pk(TABLE, key)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.fetch_by_pk)
  reads one record by primary key and fails with `Error::NotFound` when there is none;
  `fetch_by_pk_opt` returns an `Option` instead.

A query keeps working after you fetch it: `fetch` takes `&self`, so you can build a query once and
run it several times.

## Select lists

A select list is a column, any typed expression, or a tuple of up to 12 of them:

```rust,ignore
let (title, price): (String, Decimal) = ctx
    .select((BOOK.title, BOOK.price))
    .from(BOOK)
    .where_(BOOK.id.eq(42))
    .fetch_one()
    .await?;

let total: i64 = ctx.select(count()).from(BOOK).fetch_one().await?;
let names: Vec<String> = ctx.select(lower(AUTHOR.name)).from(AUTHOR).fetch().await?;
```

```sql
SELECT books.title, books.price FROM public.books WHERE books.id = $1
```

Each item's Rust type comes from the column declaration: a column declared `Option<T>` decodes to
`Option<T>`, a `NOT NULL` column to `T`. Paths that may produce no row (below) and scalar
subqueries are nullable.

### Aliases

`.as_("name")` names an output column. The alias is rendered with `AS`, and it is the key of the
column in JSON output ([`fetch_json`, `fetch_as`](#fetching-results) and
[multiset conversions](#converting-a-multiset)). An aliased item is still an expression, so it can
also appear in `order_by` or a condition.

```rust,ignore
let rows: Vec<(String, i64)> = ctx
    .select((AUTHOR.name.as_("author"), count_of(BOOK.id).as_("books")))
    .from(AUTHOR)
    .join(BOOK)
    .on(BOOK.author_id.eq(AUTHOR.id))
    .group_by(AUTHOR.name)
    .fetch()
    .await?;
```

```sql
SELECT authors.name AS author, count(books.id) AS books FROM public.authors JOIN public.books ON books.author_id = authors.id GROUP BY authors.name
```

### Whole entities in a custom query

[`EntityColumns`](https://docs.rs/rooq/latest/rooq/dsl/struct.EntityColumns.html) is a select list
of every column of an entity, decoded into the entity struct. Use it when you need entity rows from
a query that `select_from` doesn't cover:

```rust,ignore
use rooq::dsl::EntityColumns;

// Whole `Book` rows from a query that also joins another table.
let books: Vec<Book> = ctx
    .select(EntityColumns::<Book>::new(BOOK.source()))
    .from(BOOK)
    .join(AUTHOR)
    .on(BOOK.author_id.eq(AUTHOR.id))
    .where_(AUTHOR.name.eq("Ursula K. Le Guin"))
    .fetch()
    .await?;
```

## Conditions

Comparison methods come from the
[`ExprOps`](https://docs.rs/rooq/latest/rooq/trait.ExprOps.html) trait and work on every column and
expression:

| Method | SQL |
|---|---|
| `eq`, `ne`, `lt`, `le`, `gt`, `ge` | `=`, `<>`, `<`, `<=`, `>`, `>=` |
| `is_not_distinct_from` | `IS NOT DISTINCT FROM` (equality where NULL equals NULL) |
| `between(low, high)` | `(x >= low AND x <= high)` |
| `in_(values)`, `not_in(values)` | `x = ANY($1)`, `NOT (x = ANY($1))` |
| `is_null`, `is_not_null` | `IS NULL`, `IS NOT NULL` |

The right-hand side is a Rust value (bound as a parameter) or another expression of the same base
type: `BOOK.author_id.eq(AUTHOR.id)` compares two columns, and `BOOK.author_id.eq(7)` works
although `author_id` is an `Option<i64>`. Comparing columns of different types doesn't compile.

Combine conditions with `&` (AND), `|` (OR) and `!` (NOT), or the `and`/`or` methods. Rooq adds the
parentheses:

```rust,ignore
let cheap_or_classic = BOOK.price.between(Decimal::new(500, 2), Decimal::new(1500, 2))
    | BOOK.tags.contains(["classic"]);
let titles: Vec<String> = ctx
    .select(BOOK.title)
    .from(BOOK)
    .where_(cheap_or_classic & BOOK.author_id.is_not_null() & !BOOK.title.ilike("%draft%"))
    .fetch()
    .await?;
```

```sql
SELECT books.title FROM public.books WHERE ((((books.price >= $1 AND books.price <= $2) OR books.tags @> $3) AND books.author_id IS NOT NULL) AND NOT (books.title ILIKE $4))
```

`in_` binds the whole list as one array parameter, so the statement text is the same for any
number of values and PostgreSQL can reuse its prepared plan:

```rust,ignore
let ids: Vec<i64> = vec![1, 2, 3];
let picked: Vec<String> = ctx
    .select(BOOK.title)
    .from(BOOK)
    .where_(BOOK.id.in_(ids))
    .fetch()
    .await?;
```

```sql
SELECT books.title FROM public.books WHERE books.id = ANY($1)
```

Calling `where_` again ANDs the new condition to the previous one.

### Conditions are values

A [`Condition`](https://docs.rs/rooq/latest/rooq/struct.Condition.html) is an ordinary value: store
it in a variable, return it from a function, collect several in a `Vec`. `Condition::all` ANDs a
list (`TRUE` when it is empty) and `Condition::any` ORs one (`FALSE` when empty), which makes
optional filters straightforward:

```rust,ignore
// Conditions are values: collect them, then combine.
let mut filters = Vec::new();
if let Some(t) = title {
    filters.push(BOOK.title.ilike(format!("%{t}%")));
}
if let Some(p) = max_price {
    filters.push(BOOK.price.le(p));
}
if let Some(s) = status {
    filters.push(BOOK.status.eq(s));
}
let books: Vec<Book> = ctx
    .select_from(BOOK)
    .where_(Condition::all(filters)) // TRUE when the list is empty
    .fetch_into()
    .await?;
```

With a title and a price filter, the `WHERE` clause is:

```sql
SELECT books.id FROM public.books WHERE (books.title ILIKE $1 AND books.price <= $2)
```

## Text, array, range and JSON operators

Operator traits apply only to expressions of the matching type, so `like` on an integer column, or
`contains` on a text column, doesn't compile.

**Text** ([`TextOps`](https://docs.rs/rooq/latest/rooq/trait.TextOps.html)): `like(pattern)` and
`ilike(pattern)` on text expressions. The pattern is bound; escape `%` and `_` in user input
yourself when they should match literally. `lower`, `upper` and `concat` are under
[Functions](#functions).

**Arrays** ([`ArrayOps`](https://docs.rs/rooq/latest/rooq/trait.ArrayOps.html)): `contains(values)`
renders `@>` (the array has every value) and `overlaps(values)` renders `&&` (it has at least one):

```rust,ignore
let tagged: Vec<String> = ctx
    .select(BOOK.title)
    .from(BOOK)
    .where_(BOOK.tags.contains(["fantasy", "classic"]) | BOOK.tags.overlaps(["award"]))
    .fetch()
    .await?;
```

```sql
SELECT books.title FROM public.books WHERE (books.tags @> $1 OR books.tags && $2)
```

**Ranges** ([`RangeOps`](https://docs.rs/rooq/latest/rooq/trait.RangeOps.html)), on
[`PgRange<T>`](https://docs.rs/rooq/latest/rooq/struct.PgRange.html) columns:
`contains_value(v)` and `contains_range(r)` (`@>`), `overlaps_range(r)` (`&&`), `adjacent_to(r)`
(`-|-`) and `is_empty_range()` (`isempty(…)`). With a `promotions` table whose
`during: PgRange<NaiveDate>` column is a `daterange`:

```rust,ignore
let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
let on_sale: Vec<i64> = ctx
    .select(PROMOTION.book_id)
    .from(PROMOTION)
    .where_(PROMOTION.during.contains_value(today))
    .fetch()
    .await?;
```

```sql
SELECT promotions.book_id FROM public.promotions WHERE promotions.during @> $1::date
```

**JSON** ([`JsonOps`](https://docs.rs/rooq/latest/rooq/trait.JsonOps.html)), on `jsonb` columns
declared as `JsonValue`: `get(key)` (`->`), `get_text(key)` (`->>`), `path([…])` (`#>`),
`path_text([…])` (`#>>`), `contains_json(doc)` (`@>`), `contained_by(doc)` (`<@`), `has_key(k)`
(`?`), `has_any_key`/`has_all_keys` (`?|`/`?&`), `path_exists(jsonpath)` (`@?`),
`path_match(jsonpath)` (`@@`) and `json_type()` (`jsonb_typeof`). Extractions are always nullable,
since a document may lack the key. With a `reviews` table whose `data` column is `jsonb`:

```rust,ignore
let rows: Vec<(i64, Option<String>)> = ctx
    .select((REVIEW.id, REVIEW.data.get_text("stars")))
    .from(REVIEW)
    .where_(
        REVIEW.data.contains_json(serde_json::json!({ "verified": true }))
            & REVIEW.data.has_key("text"),
    )
    .fetch()
    .await?;
```

```sql
SELECT reviews.id, (reviews.data ->> 'stars') FROM public.reviews WHERE (reviews.data @> $1 AND reviews.data ? $2)
```

A `&'static str` key is written into the SQL as a literal, so it matches an expression index on
the same key; a `String` key is bound, so a key chosen at run time can't inject SQL.

For a filter assembled at run time,
[`JsonFilter`](https://docs.rs/rooq/latest/rooq/struct.JsonFilter.html) merges equalities into one
`@>` document and comparisons into one bound `@?` jsonpath, the two forms a GIN index on the
column can serve:

```rust,ignore
let filter = JsonFilter::on(REVIEW.data)
    .eq(["verified"], true)
    .cmp(["stars"], rooq::JsonCmp::Ge, 4);
let ids: Vec<i64> = ctx.select(REVIEW.id).from(REVIEW).where_(filter.into()).fetch().await?;
```

```sql
SELECT reviews.id FROM public.reviews WHERE (reviews.data @> $1 AND reviews.data @? $2::text::jsonpath)
```

Here `$1` is `{"verified": true}` and `$2` is `$ ? (@."stars" >= 4)`. Typed JSON documents
(`#[derive(JsonFields)]`) have their own typed paths; see [Types](types.md).

## Functions

`count`, `count_of`, `lower`, `upper`, `lit` and `raw_field` are in the prelude. The others are in
[`rooq::dsl`](https://docs.rs/rooq/latest/rooq/dsl/index.html):

| Function | SQL | Result |
|---|---|---|
| `count()` | `count(*)` | `i64` |
| `count_of(e)` | `count(e)` | `i64` |
| `count_filter(cond)` | `count(*) FILTER (WHERE cond)` | `i64` |
| `coalesce(e, fallback)` | `COALESCE(e, fallback)` | the non-null type |
| `lower(e)`, `upper(e)` | `lower(e)`, `upper(e)` | text |
| `e.concat(other)` | `concat(e, (other)::text)` | `String`, never NULL |
| `e.cast_to::<T>()` | `(e)::type` | `T` |
| `case_when(c, a).when(c2, b).otherwise(d)` | `CASE WHEN … THEN … ELSE … END` | `Option<T>` |
| `jsonb_object().key("k", e).build()` | `jsonb_build_object('k', e, …)` | `JsonValue` |
| `jsonb_agg(e)`, `jsonb_agg_distinct(e)` | `jsonb_agg([DISTINCT] e)` | `Option<JsonValue>` |
| `sql_fn::<T>("name", e)` | `name(e)` | `T` |
| `lit::<T>(v)` | an escaped literal | `T` |

`case_when` is nullable because a `CASE` without `ELSE` yields NULL; `.end()` finishes it without
an `ELSE`. `coalesce` removes the `Option` from its first argument:

```rust,ignore
use rooq::dsl::{case_when, coalesce, count_filter};

let price_band = case_when::<String>(BOOK.price.lt(Decimal::new(1000, 2)), "budget")
    .when(BOOK.price.lt(Decimal::new(3000, 2)), "standard")
    .otherwise("premium");
let rows: Vec<(String, Option<String>, String)> = ctx
    .select((
        BOOK.title,
        price_band,
        coalesce(BOOK.author().name, "anonymous"),
    ))
    .from(BOOK)
    .fetch()
    .await?;

let (published, total): (i64, i64) = ctx
    .select((count_filter(BOOK.status.eq(BookStatus::Published)), count()))
    .from(BOOK)
    .fetch_one()
    .await?;
```

```sql
SELECT books.title, CASE WHEN books.price < $1 THEN $2 WHEN books.price < $3 THEN $4 ELSE $5 END, COALESCE(books_author.name, $6) FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id
SELECT count(*) FILTER (WHERE books.status = $1), count(*) FROM public.books
```

(`BOOK.author().name` is a [path](#implicit-joins-through-paths): it adds the `LEFT JOIN`.)

Text functions, casts and named functions:

```rust,ignore
use rooq::dsl::sql_fn;

let labels: Vec<String> = ctx
    .select(upper(BOOK.isbn).concat(" ").concat(BOOK.title))
    .from(BOOK)
    .fetch()
    .await?;
let prices: Vec<String> = ctx.select(BOOK.price.cast_to::<String>()).from(BOOK).fetch().await?;
let initials: Vec<String> = ctx
    .select(sql_fn::<String>("initcap", AUTHOR.name))
    .from(AUTHOR)
    .fetch()
    .await?;
```

```sql
SELECT concat(concat(upper(books.isbn), ($1)::text), (books.title)::text) FROM public.books
SELECT (books.price)::text FROM public.books
SELECT initcap(authors.name) FROM public.authors
```

`sql_fn` writes the function name into the SQL as given: pass a constant, never user input.

`jsonb_object` and `jsonb_agg` build JSON in the database. `jsonb_build_object` takes arguments of
any type, so PostgreSQL can't infer the type of a bound parameter there: pass constants with
`lit` rather than as Rust values.

```rust,ignore
use rooq::dsl::{coalesce, jsonb_agg, jsonb_object, select};

// One JSON document per author, with their books nested.
let docs: Vec<JsonValue> = ctx
    .select(
        jsonb_object()
            .key("name", AUTHOR.name)
            .key(
                "books",
                coalesce(
                    select(jsonb_agg(BOOK.title))
                        .from(BOOK)
                        .where_(BOOK.author_id.eq(AUTHOR.id))
                        .as_field(),
                    lit::<JsonValue>("[]"),
                ),
            )
            .build(),
    )
    .from(AUTHOR)
    .fetch()
    .await?;
```

```sql
SELECT jsonb_build_object('name', authors.name, 'books', COALESCE((SELECT jsonb_agg(books.title) FROM public.books WHERE books.author_id = authors.id), '[]')) FROM public.authors
```

For nested rows decoded into Rust types, [`multiset`](#multisets-nested-collections-in-one-query)
is usually simpler.

## Ordering, paging, distinct and grouping

`order_by` takes a column (ascending) or an `OrderItem` from `.asc()` / `.desc()`, optionally with
`.nulls_first()` / `.nulls_last()`. Call it once per sort key. `limit` and `offset` take `i64`s.

```rust,ignore
let page: Vec<(String, Decimal)> = ctx
    .select((BOOK.title, BOOK.price))
    .from(BOOK)
    .order_by(BOOK.price.desc())
    .order_by(BOOK.title) // a column alone sorts ascending
    .limit(20)
    .offset(40)
    .fetch()
    .await?;

let by_author: Vec<(String, Option<String>)> = ctx
    .select((BOOK.title, BOOK.author().name))
    .from(BOOK)
    .order_by(BOOK.author().name.asc().nulls_last())
    .fetch()
    .await?;
```

```sql
SELECT books.title, books.price FROM public.books ORDER BY books.price DESC, books.title LIMIT 20 OFFSET 40
```

`.distinct()` renders `SELECT DISTINCT`. `.distinct_on(expr)` keeps the first row of each distinct
value, in `ORDER BY` order; PostgreSQL requires the `ORDER BY` to start with the same expressions.
Call it once per expression.

```rust,ignore
let statuses: Vec<BookStatus> = ctx.select(BOOK.status).distinct().from(BOOK).fetch().await?;

// The most recent book of each author.
let latest: Vec<(Option<i64>, String)> = ctx
    .select((BOOK.author_id, BOOK.title))
    .distinct_on(BOOK.author_id)
    .from(BOOK)
    .order_by(BOOK.author_id.asc())
    .order_by(BOOK.created_at.desc())
    .fetch()
    .await?;
```

```sql
SELECT DISTINCT ON (books.author_id) books.author_id, books.title FROM public.books ORDER BY books.author_id, books.created_at DESC
```

`group_by` takes one expression per call; `having` takes a condition:

```rust,ignore
let prolific: Vec<(String, i64)> = ctx
    .select((AUTHOR.name, count_of(BOOK.id)))
    .from(AUTHOR)
    .join(BOOK)
    .on(BOOK.author_id.eq(AUTHOR.id))
    .group_by(AUTHOR.id)
    .group_by(AUTHOR.name)
    .having(count_of(BOOK.id).ge(3))
    .order_by(count_of(BOOK.id).desc())
    .fetch()
    .await?;
```

```sql
SELECT authors.name, count(books.id) FROM public.authors JOIN public.books ON books.author_id = authors.id GROUP BY authors.id, authors.name HAVING count(books.id) >= $1 ORDER BY count(books.id) DESC
```

## Explicit joins

`.join(TABLE).on(condition)` adds an inner join and `.left_join(TABLE).on(condition)` a left join.
On `select_from`, the condition is the second argument: `.join(AUTHOR, BOOK.author_id.eq(AUTHOR.id))`.

```rust,ignore
let rows: Vec<(String, String)> = ctx
    .select((BOOK.title, AUTHOR.name))
    .from(BOOK)
    .join(AUTHOR)
    .on(BOOK.author_id.eq(AUTHOR.id))
    .fetch()
    .await?;

// A LEFT JOIN keeps the declared column types: read the joined side's
// columns as nullable with `cast_to`, or use a path (next section).
let all: Vec<(String, Option<String>)> = ctx
    .select((BOOK.title, AUTHOR.name.cast_to::<Option<String>>()))
    .from(BOOK)
    .left_join(AUTHOR)
    .on(BOOK.author_id.eq(AUTHOR.id))
    .fetch()
    .await?;
```

```sql
SELECT books.title, (authors.name)::text FROM public.books LEFT JOIN public.authors ON books.author_id = authors.id
```

The columns of a left-joined table keep their declared types: `AUTHOR.name` is a `String`, and
decoding the NULL of a book without an author fails with `Error::Decode`. Read such columns as
`Option` (with `cast_to` as above, or `coalesce`), or use a relationship path, whose columns are
typed nullable when the join can miss.

To join a table to itself, give one side an alias with `.as_("…")` (from the
[`Table`](https://docs.rs/rooq/latest/rooq/trait.Table.html) trait). The aliased value has the same
type and columns:

```rust,ignore
// The same table twice: alias one side.
let other = BOOK.as_("other");
let same_title: Vec<(i64, i64)> = ctx
    .select((BOOK.id, other.id))
    .from(BOOK)
    .join(other)
    .on(other.title.eq(BOOK.title) & other.id.gt(BOOK.id))
    .fetch()
    .await?;
```

```sql
SELECT books.id, other.id FROM public.books JOIN public.books AS other ON (other.title = books.title AND other.id > books.id)
```

## Implicit joins through paths

Every relationship declared on an entity is also a path on its table constant. Using a path's
column anywhere in a query (select list, `WHERE`, `ORDER BY`, …) adds the join, once per path,
with a generated alias. How relationships are declared is in [Relationships](relationships.md).

**To-one paths** (`many_to_one`, either side of `one_to_one`) give the columns of the related row.
The join is an inner `JOIN` when the foreign key is `NOT NULL`, and a `LEFT JOIN` when it is
nullable; then the path's columns are typed `Option`:

```rust,ignore
// To-one: `author_id` is nullable, so this is a LEFT JOIN and the name is optional.
let rows: Vec<(String, Option<String>)> = ctx
    .select((BOOK.title, BOOK.author().name))
    .from(BOOK)
    .where_(BOOK.author().name.ilike("%le guin%"))
    .fetch()
    .await?;
```

```sql
SELECT books.title, books_author.name FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id WHERE books_author.name ILIKE $1
```

**To-many paths** (`one_to_many`, `many_to_many`, element collections) are a `LEFT JOIN` with one
result row per child. A parent without children appears once, with NULL child columns, so the
child columns are always `Option`. A many-to-many path joins the join table for you:

```rust,ignore
// To-many: one row per book; an author without books appears once, with NULL.
let rows: Vec<(String, Option<String>)> = ctx
    .select((AUTHOR.name, AUTHOR.books().title))
    .from(AUTHOR)
    .fetch()
    .await?;

// Many-to-many: the join table is joined for you.
let genres: Vec<(String, Option<String>)> = ctx
    .select((BOOK.title, BOOK.genres().name))
    .from(BOOK)
    .fetch()
    .await?;
```

```sql
SELECT authors.name, authors_books.title FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id
SELECT books.title, books_genres_link_genres.name FROM public.books LEFT JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id LEFT JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id
```

### Semi-joins

To filter parents by their children without repeating the parent, use the path's semi-joins:
`exists(|child| cond)`, `none(|child| cond)`, `is_not_empty()` and `is_empty()`. They render
`EXISTS` / `NOT EXISTS` subqueries; the closure receives the child table with its declared,
non-null column types.

```rust,ignore
let ten = Decimal::new(1000, 2);
// Semi-joins: never repeat the author.
let with_cheap_books: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.books().exists(|b| b.price.lt(ten)))
    .fetch()
    .await?;
let only_expensive: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.books().is_not_empty() & AUTHOR.books().none(|b| b.price.lt(ten)))
    .fetch()
    .await?;
let without_books: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.books().is_empty())
    .fetch()
    .await?;
```

```sql
SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.price < $1)
SELECT authors.name FROM public.authors WHERE NOT EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id)
```

### Chained paths

Paths chain: each step joins the next table, and a step after a nullable or to-many step is
nullable too.

```rust,ignore
// Paths chain: authors with their books' genres.
let rows: Vec<(String, Option<String>)> = ctx
    .select((AUTHOR.name, AUTHOR.books().genres().name))
    .from(AUTHOR)
    .distinct()
    .fetch()
    .await?;
```

```sql
SELECT DISTINCT authors.name, authors_books_genres_link_genres.name FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id LEFT JOIN public.book_genres AS authors_books_genres_link ON authors_books_genres_link.book_id = authors_books.id LEFT JOIN public.genres AS authors_books_genres_link_genres ON authors_books_genres_link_genres.id = authors_books_genres_link.genre_id
```

### A path as `FROM`

A to-many path can be the `FROM` of a query. At the top level, the query reads from the path's root
table, inner-joined along the path, so every row is a child row. `path.rows()` returns the path's
table with its declared (non-null) column types for such queries:

```rust,ignore
// A path as FROM: the genres of book 42.
let g = BOOK.genres().rows();
let genres: Vec<String> = ctx
    .select(g.name)
    .from(BOOK.genres())
    .where_(BOOK.id.eq(42))
    .order_by(g.name)
    .fetch()
    .await?;
```

```sql
SELECT books_genres_link_genres.name FROM public.books JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id WHERE books.id = $1 ORDER BY books_genres_link_genres.name
```

In a subquery, a path in `FROM` is correlated with the outer row instead; see
[multisets](#multisets-nested-collections-in-one-query).

Paths can't be used in `UPDATE` and `DELETE` statements; use a subquery there (see
[Writing data](writing-data.md#updates-and-deletes)).

## Subqueries

Detached queries start with [`rooq::dsl::select`](https://docs.rs/rooq/latest/rooq/dsl/fn.select.html)
(not `ctx.select`). A subquery may refer to the outer query's tables: it is then correlated.

`exists(query)` and `not_exists(query)`:

```rust,ignore
use rooq::dsl::{exists, not_exists, select};

// Correlated EXISTS: the subquery refers to the outer AUTHOR row.
let published: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(exists(
        select(lit::<i32>(1))
            .from(BOOK)
            .where_(BOOK.author_id.eq(AUTHOR.id) & BOOK.status.eq(BookStatus::Published)),
    ))
    .fetch()
    .await?;
let idle: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(not_exists(select(lit::<i32>(1)).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id))))
    .fetch()
    .await?;
```

```sql
SELECT authors.name FROM public.authors WHERE EXISTS (SELECT '1' FROM public.books WHERE (books.author_id = authors.id AND books.status = $1))
```

For relationships, the [semi-joins](#semi-joins) above say the same thing more briefly.

`expr.in_query(query)` and `expr.not_in_query(query)` (from
[`SubqueryOps`](https://docs.rs/rooq/latest/rooq/trait.SubqueryOps.html)) take a subquery that
selects one column of the same base type. `query.as_field()` turns a one-column query into a scalar
subquery: an expression, typed `Option` because the subquery may find no row (more than one row is
an error at run time).

```rust,ignore
use rooq::dsl::select;

// IN (subquery): the subquery selects one column of the same type.
let names: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.id.in_query(select(BOOK.author_id).from(BOOK).where_(BOOK.tags.contains(["award"]))))
    .fetch()
    .await?;

// A scalar subquery as a column: NULL when it finds no row.
let counts: Vec<(String, Option<i64>)> = ctx
    .select((
        AUTHOR.name,
        select(count()).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)).as_field(),
    ))
    .from(AUTHOR)
    .fetch()
    .await?;
```

```sql
SELECT authors.name FROM public.authors WHERE authors.id IN (SELECT books.author_id FROM public.books WHERE books.tags @> $1)
SELECT authors.name, (SELECT count(*) FROM public.books WHERE books.author_id = authors.id) FROM public.authors
```

Bind parameters are numbered across the whole statement, subqueries included. Beware of
`NOT IN` with a subquery that can return NULL: the condition is then NULL for every row.
`not_exists` or a path's `none` don't have this problem.

## Multisets: nested collections in one query

[`multiset(query)`](https://docs.rs/rooq/latest/rooq/dsl/fn.multiset.html) puts the rows of a
correlated subquery into each row of the outer query, as a typed
[`Multiset<T>`](https://docs.rs/rooq/latest/rooq/struct.Multiset.html) (it derefs to `Vec<T>`). It
is never NULL: a parent without matching rows gets an empty multiset. The elements are the
subquery's row type: a value, or a tuple.

```rust,ignore
use rooq::dsl::{multiset, select};

// Each author with their books, in one query.
let rows: Vec<(String, Multiset<(String, Decimal)>)> = ctx
    .select((
        AUTHOR.name,
        multiset(
            select((BOOK.title, BOOK.price))
                .from(BOOK)
                .where_(BOOK.author_id.eq(AUTHOR.id))
                .order_by(BOOK.title),
        ),
    ))
    .from(AUTHOR)
    .fetch()
    .await?;
for (author, books) in &rows {
    for (title, price) in books {
        println!("{author}: {title} ({price})");
    }
}
```

With a path as the subquery's `FROM`, the correlation is written for you:

```rust,ignore
use rooq::dsl::{multiset, select};

// The same with a path as the subquery's FROM: correlated for you.
let b = AUTHOR.books().rows();
let rows: Vec<(String, Multiset<String>)> = ctx
    .select((AUTHOR.name, multiset(select(b.title).from(b).order_by(b.title))))
    .from(AUTHOR)
    .fetch()
    .await?;
```

```sql
SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (SELECT authors_books.title FROM public.books AS authors_books WHERE authors_books.author_id = authors.id ORDER BY authors_books.title) AS rooq_m(j)), '[]'::jsonb) FROM public.authors
```

The rows travel as JSON (`jsonb_agg`), so the element type must be `Serialize + DeserializeOwned`:
the built-in types and tuples of them are, and so are `#[derive(PgEnum)]` types that also derive
serde. `numeric` values are sent as text, so `Decimal`s keep their full precision. Multisets nest:
a multiset's subquery can select another multiset. `bytea` columns don't round-trip through JSON;
select them outside the multiset.

### Converting a multiset

To get the elements by name instead of by position, convert the field. The keys are the aliases
(`.as_("…")`) or column names; an expression without an alias is keyed `column1`, `column2`, … by
position, and two items with the same key panic (alias one of them).

- `.into_structs::<T>()`: each row decoded into a serde struct, by field name.
- `.into_maps()`: each row as a [`JsonMap`](https://docs.rs/rooq/latest/rooq/type.JsonMap.html).
- `.into_json()`: all rows as one JSON array of objects, for `fetch_json` and API responses.

```rust,ignore
use rooq::dsl::{multiset, select};

// `#[derive(Serialize, Deserialize)] struct BookDto { title: String, price: Decimal }`
let b = AUTHOR.books().rows();
let books = multiset(select((b.title, b.price)).from(b));

let as_structs: Vec<(String, Multiset<BookDto>)> = ctx
    .select((AUTHOR.name, books.into_structs::<BookDto>()))
    .from(AUTHOR)
    .fetch()
    .await?;
let as_maps: Vec<(String, Multiset<JsonMap>)> = ctx
    .select((AUTHOR.name, books.into_maps()))
    .from(AUTHOR)
    .fetch()
    .await?;
let as_json: Vec<JsonValue> = ctx
    .select((AUTHOR.name.as_("author"), books.into_json().as_("books")))
    .from(AUTHOR)
    .fetch_json()
    .await?;
// [{"author": "…", "books": [{"title": "…", "price": "12.50"}, …]}, …]
```

The keyed form builds one JSON object per row:

```sql
SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (SELECT jsonb_build_object('title', authors_books.title, 'price', (authors_books.price)::text) FROM public.books AS authors_books WHERE authors_books.author_id = authors.id) AS rooq_m(j)), '[]'::jsonb) FROM public.authors
```

## Fetching results

| Method | Returns |
|---|---|
| `fetch()` | every row, decoded into the select list's row type |
| `fetch_one()` | exactly one row; `Error::NotFound` for none, `Error::TooManyRows` for more |
| `fetch_optional()` | zero or one row; `Error::TooManyRows` for more |
| `fetch_json()` | `Vec<JsonValue>`, one object per row |
| `fetch_as::<T>()` | each row decoded into a serde struct `T` |

On `select_from`, `fetch`, `fetch_one` and `fetch_optional` return records, and `fetch_into`
returns the entity structs.

`fetch_json` and `fetch_as` key each column by its alias or column name, with the same rules as
[multiset conversions](#converting-a-multiset); `numeric` values are JSON strings, so they keep
their precision.

```rust,ignore
let q = ctx
    .select((BOOK.title, BOOK.author().name.as_("author")))
    .from(BOOK)
    .where_(BOOK.status.eq(BookStatus::Published));

let all: Vec<(String, Option<String>)> = q.fetch().await?;
let first: Option<(String, Option<String>)> = q.fetch_optional().await?; // Err(TooManyRows) if > 1
let json: Vec<JsonValue> = q.fetch_json().await?; // [{"title": "…", "author": "…"}, …]
let rows: Vec<BookRow> = q.fetch_as::<BookRow>().await?; // serde, by field name
```

Here `BookRow` is `#[derive(Deserialize)] struct BookRow { title: String, author: Option<String> }`.
`fetch_one` and `fetch_optional` read the whole result before checking the count: add `.limit(1)`
when you only want the first of many rows. A decode error names the column and, for `fetch_as`,
never includes the row's values.

## Loading relations

`select_from(…).load(relation)` fills a `Rel` field on every fetched row with one extra query per
relation (not one per row). Read a loaded relation with `.get()`, which fails with
`Error::NotLoaded` when it wasn't loaded:

```rust,ignore
let books: Vec<BookRecord> = ctx
    .select_from(BOOK)
    .where_(BOOK.status.eq(BookStatus::Published))
    .load(Book::author)
    .load(Book::genres)
    .fetch()
    .await?;
for book in &books {
    let author: Option<&str> = book.author.get()?.as_ref().map(|a| a.name.as_str());
    let genres: &Vec<Genre> = book.genres.get()?;
}

// Nested loads, and a filtered load (the Rel is then marked partial).
let authors: Vec<Author> = ctx
    .select_from(AUTHOR)
    .load(Author::books.filter(BOOK.status.eq(BookStatus::Published)).then(Book::genres))
    .fetch_into()
    .await?;
```

`ctx.load(&mut items, relation)` does the same for structs you already have. Loading strategies,
recursive loads and eager relations are covered in [Relationships](relationships.md).

## Locking rows

`for_update()`, `for_no_key_update()`, `for_share()` and `for_update_skip_locked()` add the locking
clause (`select_from` has `for_update` and `for_update_skip_locked`). Row locks last until the end
of the transaction, so take them inside
[`ctx.transaction`](writing-data.md#transactions-and-savepoints). A locking query always goes to
the primary when read replicas are configured.

```rust,ignore
ctx.transaction(async |tx: DslContext| {
    let drafts: Vec<BookRecord> = tx
        .select_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft))
        .order_by(BOOK.id)
        .limit(10)
        .for_update_skip_locked()
        .fetch()
        .await?;
    for mut book in drafts {
        book.set_status(BookStatus::Published);
        book.store().await?;
    }
    Ok(())
})
.await
```

The statement ends with:

```sql
WHERE books.status = $1 ORDER BY books.id LIMIT 10 FOR UPDATE SKIP LOCKED
```

`SKIP LOCKED` lets several workers take different rows without waiting for each other.
`tx.fetch_for_update(BOOK, 42)` locks and reads one record by key. Advisory locks are in
[Operations](operations.md#advisory-and-row-locks).

## Labels

`.label("name")` puts a comment in front of the statement, so it can be found in
`pg_stat_activity`, logs and traces. `ctx.labeled("name")` returns a context that labels every
statement it runs.

```rust,ignore
let titles: Vec<String> = ctx
    .select(BOOK.title)
    .from(BOOK)
    .where_(BOOK.author_id.eq(7))
    .label("books.by_author")
    .fetch()
    .await?;

// Every statement run through this context carries the label.
let checkout = ctx.labeled("checkout");
let book = checkout.fetch_by_pk(BOOK, 42).await?;
```

```sql
/* rooq:op=books.by_author */ SELECT books.title FROM public.books WHERE books.author_id = $1
```

Use stable labels (no ids or user input), so each call site stays one prepared statement;
characters other than letters, digits and `_-.:/=,` are removed. Tracing and call-site tags are in
[Runtime](runtime.md#labels-and-tracing).

## Counting

[`ctx.count(&query, mode)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.count)
counts the rows of a `select` or `select_from` query:

- `Count::Exact` runs `SELECT count(*) FROM (<query>) AS q`.
- `Count::Estimated` uses the planner's estimate, or the table statistics when the query reads a
  whole table; it is fast on any table size, and as accurate as the statistics.
- `Count::Auto { exact_below }` estimates first and counts exactly when the estimate is below the
  threshold.

The result says which kind of number it is:

```rust,ignore
let q = ctx.select(BOOK.id).from(BOOK).where_(BOOK.status.eq(BookStatus::Published));

let exact = ctx.count(&q, Count::Exact).await?; // SELECT count(*) FROM (…) AS q
let rough = ctx.count(&q, Count::Estimated).await?; // the planner's estimate
let shown = ctx.count(&q, Count::Auto { exact_below: 10_000 }).await?;
if shown.is_estimate() {
    println!("about {} books", shown.value());
} else {
    println!("{} books", shown.value());
}
```

When there is no usable estimate (a table that was never analyzed), Rooq counts exactly. See also
[Operations](operations.md#counting).

## Raw SQL

When the DSL lacks something, there are three escape hatches, from smallest to largest:

- `raw_field::<T>("sql")`: an expression of type `T`, written into the statement as given.
- `Condition::raw("sql")`: a condition, written as given.
- `ctx.query(sql, params)`, `ctx.execute(sql, params)` and `ctx.batch_execute(sql)`: whole
  statements. `query` returns `tokio_postgres` rows, `execute` the number of affected rows, and
  `batch_execute` runs one or more statements without parameters.

```rust,ignore
// A raw expression or condition inside a typed query. The text is not escaped:
// never build it from user input.
let rows: Vec<(String, f64)> = ctx
    .select((BOOK.title, raw_field::<f64>("similarity(books.title, 'dune')")))
    .from(BOOK)
    .where_(Condition::raw("books.title % 'dune'"))
    .fetch()
    .await?;

// Whole statements, with bind parameters.
let min_price = Decimal::new(1000, 2);
let rows = ctx
    .query("SELECT title FROM books WHERE price >= $1 ORDER BY title", &[&min_price])
    .await?;
let titles: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
let n: u64 = ctx
    .execute("UPDATE books SET tags = array_append(tags, $1) WHERE id = $2", &[&"sale", &42_i64])
    .await?;
ctx.batch_execute("ANALYZE books").await?;
```

(The `similarity` function and `%` operator come from the `pg_trgm` extension.) Raw statements still
go through the context: they run in its transaction, carry its labels and are seen by its
observers. Pass values as parameters, never by formatting them into the text. More in
[Runtime](runtime.md#plain-sql).

## Rendering a query to SQL

`render()` returns the SQL text and the bound values, without running anything. Queries started
with `rooq::dsl::select` need no context at all, which makes them easy to check in unit tests:

```rust,ignore
use rooq::dsl::select;

let (sql, binds) = select(BOOK.title)
    .from(BOOK)
    .where_(BOOK.price.gt(Decimal::new(1000, 2)))
    .render();
assert_eq!(
    sql,
    "SELECT books.title FROM public.books WHERE books.price > $1"
);
assert_eq!(binds.len(), 1);
```

`ctx.select_from(…)`, `ctx.update(…)` and `ctx.delete_from(…)` have a `render()` too (the latter
two return a `Result`, since some statements are refused before they are sent). A detached query
can't be fetched: running it fails with `Error::NoContext`. Identifiers are quoted only when they
need it, and the table is always schema-qualified.
