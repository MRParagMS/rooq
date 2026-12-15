# Writing data

This guide covers changing data with Rooq: inserting rows, working with updatable records and
optimistic locking, set-based updates and deletes, upserts, writing relationships, transactions and
savepoints, and the errors you match on. Reading data is in [Queries](queries.md).

The examples use the bookstore schema: `Author` (`AUTHOR`), `Book` (`BOOK`) and `Genre` (`GENRE`).
`Book` has an identity `id`, a unique `isbn`, a nullable `author_id` that references `Author`,
`price`, `status`, `tags` and `created_at` columns with database defaults, a `version` column
declared with `#[rooq(version)]`, and a many-to-many `genres` relation. Each `async` example runs
inside a function that has a `ctx: DslContext` and returns `rooq::Result<…>`, with
`use rooq::prelude::*;` in scope.

## Contents

- [Inserting](#inserting)
- [Records](#records)
- [Optimistic locking](#optimistic-locking)
- [Updates and deletes](#updates-and-deletes)
- [Upserts](#upserts)
- [Writing relationships](#writing-relationships)
- [Transactions and savepoints](#transactions-and-savepoints)
- [Errors](#errors)

## Inserting

For each entity, `#[derive(Entity)]` generates an insert shape, `NewBook`, with one public field per
column you can write. A column with a database default, an identity, or a version is a
[`Defaultable<T>`](https://docs.rs/rooq/latest/rooq/enum.Defaultable.html): leave it as
`Defaultable::Default` to let PostgreSQL fill it in, or pass a value with `.into()` (or
`Defaultable::Value(v)`). Columns PostgreSQL always computes, such as `identity = "always"` keys and
generated columns, aren't in the shape at all. For `Book`, the generated shape is:

```rust,ignore
pub struct NewBook {
    pub isbn: String,
    pub title: String,
    pub author_id: Option<i64>,
    pub price: Defaultable<Decimal>,
    pub status: Defaultable<BookStatus>,
    pub tags: Defaultable<Vec<String>>,
    pub version: Defaultable<i32>,
    pub created_at: Defaultable<DateTime<Utc>>,
}
```

[`ctx.insert_new(new)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.insert_new)
inserts one row and returns it as a record, with every default, identity and generated value read
back:

```rust,ignore
let book: BookRecord = ctx
    .insert_new(NewBook {
        isbn: "978-0-441-17271-9".into(),
        title: "Dune".into(),
        author_id: Some(7),
        price: Decimal::new(1999, 2).into(),
        status: Defaultable::Default, // the column default: 'draft'
        tags: vec!["sci-fi".to_string()].into(),
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    })
    .await?;
println!("{} has id {}, status {:?}", book.title, book.id, book.status);
```

### The short form: `builder()` and `save`

`Book::builder()` sets columns by name, in any order. The required ones, with no default and not
nullable (`isbn` and `title` for `Book`), must all be set: `save` and `build` don't exist until they
are, so a missing one is a compile error. The other columns start at their database default or
NULL. `save(&ctx)` inserts the row and returns the record, the same as `insert_new`:

```rust,ignore
let mut book = Book::builder()
    .isbn("978-0-441-17271-9")
    .title("Dune")
    .author_id(Some(7))
    .status(BookStatus::Published)
    .save(&ctx)
    .await?; // BookRecord: id, price, version, created_at read back

book.set_price(Decimal::new(1599, 2)).set_title("Dune (1965)").save().await?; // UPDATE: only the changed columns
book.delete().await?; // DELETE
```

Relations are set by reference, without loading the other row. A to-one relation fills its foreign
key (and counts as setting it, when the column is required); a collection relation takes rows to
link, which `save` writes in the same transaction as the insert:

```rust,ignore
let book = Book::builder()
    .isbn("978-0-441-17271-9")
    .title("Dune")
    .author(Author::reference(7))                        // sets author_id
    .genres([Genre::reference(1), Genre::reference(4)])  // book_genres rows, linked on save
    .save(&ctx)
    .await?;
```

A reference to a row that doesn't exist fails with `Error::ReferenceNotFound`, and the insert is
rolled back with it.

`build()` instead of `save(&ctx)` returns the `NewBook`, for `insert_all` or an upsert (rows given to
collection setters are only linked by `save`). A record's
setters return `&mut Self`, so they chain, and `save()` can end the chain.

`NewBook::new(isbn, title)` is the positional form: the required columns as arguments, in field
order, with the same chainable setters for the others. Prefer the builder when two required
columns have the same type, where swapped arguments would still compile. A record's `save()`
is the same as `store()` (see [Records](#records)), so creating, changing and deleting a row each
take one call.

```sql
INSERT INTO public.books (isbn, title, author_id, price, status, tags, version, created_at) VALUES ($1, $2, $3, $4, DEFAULT, $5, DEFAULT, DEFAULT) RETURNING id, isbn, title, author_id, price, status, tags, version, created_at
```

[`ctx.insert_all(rows)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.insert_all)
inserts a `Vec` of rows in as few statements as possible and returns the records in the same order.
Several rows are sent as one array per column, so the statement is the same for any number of rows
and is prepared only once:

```sql
INSERT INTO public.books (isbn, title, author_id, status) SELECT * FROM unnest($1::varchar[], $2::text[], $3::bigint[], $4::public.book_status[]) RETURNING …
```

A column that is `Defaultable::Default` in every row is left out, so the database fills it in. When a
column is `Default` in some rows only, or holds an array type such as `Vec<String>` (which `unnest`
would flatten), the batch is sent as a multi-row `INSERT … VALUES` instead. Either way a batch is
split every 60,000 values:

```rust,ignore
let titles = ["A Wizard of Earthsea", "The Tombs of Atuan", "The Farthest Shore"];
let rows: Vec<NewBook> = titles
    .iter()
    .enumerate()
    .map(|(i, title)| NewBook {
        isbn: format!("978-0-000-0000{i}-0"),
        title: title.to_string(),
        author_id: Some(author_id),
        price: Defaultable::Default,
        status: BookStatus::Published.into(),
        tags: Defaultable::Default,
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    })
    .collect();
let books: Vec<BookRecord> = ctx.insert_all(rows).await?; // one INSERT for all three
```

To insert a row together with links or child rows, see
[Writing relationships](#inserting-with-links-and-children). To insert or update, see
[Upserts](#upserts).

## Records

A record (`BookRecord`) is a row plus change tracking. You get one from `ctx.fetch_by_pk`,
`ctx.select_from(…).fetch()`, `insert_new`, `insert_all` and upserts. A record derefs to the entity
struct, so you read fields directly (`book.title`). Each writable non-key column has a setter,
`set_<field>(value)`, which changes the value in memory and marks the column changed; setters
return `&mut Self`, so they chain.

[`store()`](https://docs.rs/rooq/latest/rooq/struct.RecordState.html#method.store), or its other
name `save()`, writes only the changed columns, reads the row back (`RETURNING`), and clears the change set. It returns the number
of rows written: 1, or 0 when nothing changed (no statement is sent then).

```rust,ignore
let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
println!("{} costs {}", book.title, book.price); // fields read through Deref

book.set_status(BookStatus::Published)
    .set_price(Decimal::new(1499, 2));
assert_eq!(book.changed_columns(), ["price", "status"]);

let written = book.store().await?; // 1; 0 when nothing changed
assert!(book.changed_columns().is_empty());
println!("now at version {}", book.version); // values come back from RETURNING
```

```sql
UPDATE public.books SET price = $1, status = $2, version = version + 1 WHERE id = $3 AND version = $4 RETURNING id, isbn, title, author_id, price, status, tags, version, created_at
```

Other record methods:

| Method | What it does |
|---|---|
| `changed_columns()`, `is_changed("col")` | the columns `store()` would write |
| `refresh()` | reloads the row and drops pending changes |
| `delete()` | deletes the row (checking the version, see below) |
| `row()`, `into_row()` | the entity struct, borrowed or owned |
| `set_author(r)`, `clear_author()` | point a to-one relation at another row (sets `author_id`) |
| `genres()`, `books()` | pending link changes for a collection, written by `store()` |

```rust,ignore
let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
book.set_price(Decimal::ZERO);
book.refresh().await?; // reloads the row, drops the pending change
book.delete().await?; // DELETE … WHERE id = $1 AND version = $2
```

```sql
DELETE FROM public.books WHERE id = $1 AND version = $2
```

On an entity declared with `soft_delete`, `delete()` marks the row deleted instead, and
`hard_delete()` removes it; see [Operations](operations.md#soft-delete).

A record remembers the context it was loaded with. A record fetched inside a transaction keeps the
transaction's connection: store it before the transaction closure returns.

## Optimistic locking

When an entity has a `#[rooq(version)]` column (an integer, or a timestamp with
`version_timestamp`), every write through a record checks it. `store()` and `delete()` add
`AND version = <the version you loaded>` to their `WHERE` clause, and `store()` increments it. If
another transaction changed or deleted the row since you loaded it, no row matches and the call
fails with
[`Error::StaleRecord`](https://docs.rs/rooq/latest/rooq/enum.Error.html#variant.StaleRecord).
Nothing is overwritten silently; you decide what happens next:

```rust,ignore
let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
book.set_title("Dune (Deluxe Edition)");
loop {
    match book.store().await {
        Ok(_) => break,
        Err(rooq::Error::StaleRecord { .. }) => {
            // Someone else stored first: reload, reapply the change, try again.
            book.refresh().await?;
            book.set_title("Dune (Deluxe Edition)");
        }
        Err(e) => return Err(e),
    }
}
```

For an entity without a version column, the same situation (the row was deleted) is
`Error::NoRowsAffected`.

What checks the version:

- `store()` and `delete()` on records, and `ctx.save(&entity)`, check it and (for writes) bump it.
- `ctx.update_by_pk(key, &patch)` and upserts bump it but don't check it: they write regardless of
  what the caller last saw.
- `ctx.update(TABLE)` leaves the version column alone. If records read the same rows, set the
  version yourself or use records.

## Updates and deletes

### Set-based updates

[`ctx.update(TABLE)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.update)
builds an `UPDATE`: `.set(column, value)` once per column, where the value is a Rust value or an
expression of the same type, then `.where_(condition)` and `.execute()`, which returns the number of
rows updated.

```rust,ignore
let cutoff: DateTime<Utc> = "2016-01-01T00:00:00Z".parse().unwrap();
let n: u64 = ctx
    .update(BOOK)
    .set(BOOK.status, BookStatus::OutOfPrint)
    .set(BOOK.title, upper(BOOK.title)) // a value or a same-typed expression
    .where_(BOOK.created_at.lt(cutoff) & BOOK.status.ne(BookStatus::OutOfPrint))
    .execute()
    .await?;
```

```sql
UPDATE public.books SET status = $1, title = upper(books.title) WHERE (books.created_at < $2 AND books.status <> $3)
```

Without `where_`, every row is updated. An `UPDATE` without any `set` is refused with
`Error::Unsupported`.

Relationship paths (`BOOK.author().email`) can't be used in `UPDATE` or `DELETE`; `render()` and
`execute()` return `Error::Unsupported`. Write the condition with a subquery instead:

```rust,ignore
use rooq::dsl::select;

// Paths aren't allowed in UPDATE and DELETE: use a subquery.
let n = ctx
    .update(BOOK)
    .set(BOOK.status, BookStatus::OutOfPrint)
    .where_(BOOK.author_id.in_query(select(AUTHOR.id).from(AUTHOR).where_(AUTHOR.email.is_null())))
    .execute()
    .await?;
```

```sql
UPDATE public.books SET status = $1 WHERE books.author_id IN (SELECT authors.id FROM public.authors WHERE authors.email IS NULL)
```

### Updating one row by key

`#[derive(Entity)]` also generates a patch shape, `BookPatch`: every writable column except the
primary key and the version, as an `Option`. It derives `Default`, so you set only the fields you
want to write. A nullable column is an `Option<Option<T>>`: `Some(None)` writes NULL.

```rust,ignore
pub struct BookPatch {
    pub isbn: Option<String>,
    pub title: Option<String>,
    pub author_id: Option<Option<i64>>,
    pub price: Option<Decimal>,
    pub status: Option<BookStatus>,
    pub tags: Option<Vec<String>>,
    pub created_at: Option<DateTime<Utc>>,
}
```

[`ctx.update_by_pk(key, &patch)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.update_by_pk)
writes the fields set to `Some` without loading the row first, and returns the number of rows
updated: 0 when the row doesn't exist or the patch is empty.

```rust,ignore
// Only the fields set to Some are written.
let n: u64 = ctx
    .update_by_pk(
        42,
        &BookPatch {
            price: Some(Decimal::new(999, 2)),
            author_id: Some(None), // set the column to NULL
            ..Default::default()
        },
    )
    .await?; // 0 when the row doesn't exist
```

```sql
UPDATE public.books SET author_id = $1, price = $2, version = version + 1 WHERE id = $3
```

### Deletes

`ctx.delete_by_pk(TABLE, key)` deletes one row by primary key, and
[`ctx.delete_from(TABLE)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.delete_from)
builds a `DELETE` with a condition. Both return the number of rows deleted.

```rust,ignore
let removed: u64 = ctx.delete_by_pk(BOOK, 42).await?;
let purged: u64 = ctx
    .delete_from(BOOK)
    .where_(BOOK.status.eq(BookStatus::Draft) & BOOK.author_id.is_null())
    .execute()
    .await?;
```

```sql
DELETE FROM public.books WHERE id = $1
DELETE FROM public.books WHERE (books.status = $1 AND books.author_id IS NULL)
```

On a `soft_delete` entity, `delete_by_pk` marks the row deleted, and `ctx.hard_delete(TABLE, key)`
removes it. Foreign keys decide what happens to referencing rows: deleting an author sets
`books.author_id` to NULL here, because the column is declared `on_delete = "set null"`.

## Upserts

[`ctx.upsert(rows)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.upsert) inserts
rows and, for each row that conflicts on a unique key, updates the existing row instead
(`INSERT … ON CONFLICT … DO UPDATE`). `.on(target)` names the key: a column, or a tuple of up to
three columns (a [`ConflictTarget`](https://docs.rs/rooq/latest/rooq/upsert/trait.ConflictTarget.html));
without `.on`, it is the primary key. `execute()` returns the inserted and updated rows as records.

```rust,ignore
// Insert, or update the existing row with the same ISBN.
let saved: Vec<BookRecord> = ctx.upsert(incoming).on(BOOK.isbn).execute().await?;
```

By default every inserted column except the target is overwritten from the new row, and the
version column is incremented:

```sql
ON CONFLICT (isbn) DO UPDATE SET title = EXCLUDED.title, author_id = EXCLUDED.author_id, price = EXCLUDED.price, status = EXCLUDED.status, tags = EXCLUDED.tags, created_at = EXCLUDED.created_at, version = books.version + 1
```

That includes columns you left as `Defaultable::Default`: here `created_at` would be reset to the
new row's default, `now()`. Use `.update_only(columns)` to choose what an update writes, and
`.do_nothing()` to leave existing rows untouched (only the inserted rows are returned then):

```rust,ignore
// Update only some columns on conflict.
let saved = ctx
    .upsert(incoming)
    .on(BOOK.isbn)
    .update_only((BOOK.title, BOOK.price))
    .execute()
    .await?;

// Keep existing rows untouched; only new rows are returned.
let inserted = ctx.upsert(more).on(BOOK.isbn).do_nothing().execute().await?;
```

```sql
ON CONFLICT (isbn) DO UPDATE SET title = EXCLUDED.title, price = EXCLUDED.price, version = books.version + 1
ON CONFLICT (isbn) DO NOTHING
```

The target must match the primary key, a unique constraint or a unique index of the entity;
anything else is `Error::Unsupported` before a statement is sent. On a `soft_delete` entity, whose
unique keys only cover live rows, the conflict target carries that predicate so PostgreSQL picks the
partial unique index. `conflict_clause()` returns the `ON CONFLICT` text without running anything.
See [`Upsert`](https://docs.rs/rooq/latest/rooq/upsert/struct.Upsert.html).

## Writing relationships

Declaring relationships is covered in [Relationships](relationships.md). This section is about
writing them. Rooq writes only the difference: adding a link that exists, or removing one that
doesn't, does nothing.

### Links on a record

Each collection relation has a method on the record that returns its pending changes:
`add(target)`, `remove(target)`, `set(targets)` (replace the whole set) and `clear()`. Nothing is
sent until `store()`, which writes the row's changed columns and the link changes in one
transaction. Targets are anything that converts into a typed reference: `Genre::reference(id)`, a
`&Genre`, or a `&GenreRecord`. The collection doesn't need to be loaded.

```rust,ignore
let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
book.genres()
    .add(Genre::reference(3))
    .remove(Genre::reference(5));
book.set_price(Decimal::new(1299, 2));
book.store().await?; // the row and the link changes, in one transaction

book.genres().set([Genre::reference(1), Genre::reference(2)]); // replace the whole set
book.store().await?;
```

The pending changes of each relation are kept in a
[`PendingLinks`](https://docs.rs/rooq/latest/rooq/struct.PendingLinks.html) inside the record: an
`add` cancels a pending `remove` of the same target and the other way round. If `store()` fails,
the pending changes are kept, so you can retry.

For a many-to-many relation, adding and removing inserts and deletes join-table rows. For a
one-to-many relation (`Author::books`, through `books.author_id`), adding points the child's foreign
key at the parent, and removing clears it:

```rust,ignore
// `Author::books` is a one-to-many through the nullable `books.author_id`:
// removing a book from the collection sets its author_id to NULL.
let mut author = ctx.fetch_by_pk(AUTHOR, 7).await?;
author.books().remove(Book::reference(42));
author.store().await?;
```

When the foreign key is `NOT NULL`, clearing it isn't possible: declare the relation with
`orphan_removal`, and a removed child row is deleted instead. Without `orphan_removal`, such a
relation doesn't compile, with a message asking for one or the other.

### Links without a record

`ctx.link`, `ctx.unlink` and `ctx.set_links` write links by key, and `ctx.link_pairs` inserts many
`(owner, target)` pairs of a join-table relation in one statement:

```rust,ignore
// Without a record: by key.
ctx.link(Book::genres, Book::reference(42), [Genre::reference(3)]).await?;
ctx.unlink(Book::genres, Book::reference(42), [Genre::reference(5)]).await?;
ctx.set_links(Book::genres, Book::reference(42), [Genre::reference(1), Genre::reference(2)])
    .await?;

// Many links at once, in one statement.
ctx.link_pairs(
    Book::genres,
    &[
        (Book::reference(42), Genre::reference(1)),
        (Book::reference(43), Genre::reference(1)),
    ],
)
.await?;
```

A link to a row that doesn't exist fails with `Error::ReferenceNotFound` (see [Errors](#errors)).

### Inserting with links and children

[`ctx.insert(new)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.insert) inserts
a row and, in the same transaction, links existing rows to it (`.link(relation, targets)`) or
inserts child rows that point at it (`.with_children(relation, rows)`; the children's foreign key
is filled in from the new row). Awaiting it returns the entity struct;
`.returning_record()` returns a record instead.

```rust,ignore
// A new book linked to existing genres, in one transaction.
let book: BookRecord = ctx
    .insert(new_dune())
    .link(Book::genres, [Genre::reference(1), Genre::reference(4)])
    .returning_record()
    .await?;

// A new author and their books: the children's author_id is filled in.
let author: Author = ctx
    .insert(NewAuthor { name: "Frank Herbert".into(), email: None })
    .with_children(Author::books, vec![new_dune()])
    .await?;
```

(`new_dune()` returns the `NewBook` of the first example.)

### Saving an entity with its collections

[`ctx.save(&entity)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.save) writes
an entity struct you changed in memory: every writable non-key column, with the version check. With
`.relations(relation)`, it also makes the database match the loaded collection, adding and removing
links as needed. `.relations_only()` skips the columns. Everything runs in one transaction.

```rust,ignore
// Load, change in memory, save the columns and the complete genre set.
let mut book: Book = ctx
    .select_from(BOOK)
    .where_(BOOK.id.eq(42))
    .load(Book::genres)
    .fetch_into()
    .await?
    .remove(0);
book.price = Decimal::new(1599, 2);
book.genres.get_mut()?.retain(|g| g.name != "Horror");
ctx.save(&book).relations(Book::genres).await?;
```

Because the loaded collection is taken as the complete set, saving one that wasn't loaded, or was
loaded with a filter, would delete links: `save` refuses with `Error::PartialRelation` instead.
`save` doesn't update the struct you pass, including its version: reload it before saving it a
second time, or the second save fails with `Error::StaleRecord`. For repeated changes, records are
usually the better tool.

## Transactions and savepoints

[`ctx.transaction(f)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.transaction)
runs an async closure in a transaction. The closure receives a transaction context: run everything
that belongs to the transaction through it. The transaction commits when the closure returns `Ok`,
and rolls back when it returns `Err` (or when the future is dropped). The closure's `Ok` value is
the result of `transaction`.

```rust,ignore
let book_id = ctx
    .transaction(async |tx: DslContext| {
        let author = tx
            .insert_new(NewAuthor { name: "Frank Herbert".into(), email: None })
            .await?;
        let mut book = tx.insert_new(new_dune()).await?;
        book.set_author(&author);
        book.store().await?;
        Ok(book.id)
    })
    .await?; // committed here; rolled back if the closure returned Err
```

Calling `transaction` on a transaction context opens a savepoint. If the inner closure fails, only
its work is rolled back, and the outer transaction decides whether to go on:

```rust,ignore
ctx.transaction(async |tx: DslContext| {
    tx.update(BOOK)
        .set(BOOK.status, BookStatus::Published)
        .where_(BOOK.id.eq(42))
        .execute()
        .await?;
    // A nested call is a savepoint: its failure rolls back only its own work.
    let tagged = tx
        .transaction(async |sp: DslContext| {
            sp.update(BOOK)
                .set(BOOK.tags, vec!["featured".to_string()])
                .where_(BOOK.id.eq(42))
                .execute()
                .await
        })
        .await;
    if let Err(e) = tagged {
        eprintln!("not featured: {e}");
    }
    Ok(())
})
.await
```

Operations that need several statements, such as `store()` with link changes, `save`, and
`insert` with links or children, open their own transaction, or a savepoint when they run on a
transaction context.

`ctx.transaction_retry(policy, f)` runs the whole closure again when the transaction fails with a
serialization failure, a deadlock, or a connection lost before `COMMIT`, with exponential backoff:

```rust,ignore
use rooq::RetryPolicy;

// Runs the whole closure again on serialization failures and deadlocks.
ctx.transaction_retry(RetryPolicy::default(), async |tx: DslContext| {
    let mut book = tx.fetch_for_update(BOOK, 42).await?;
    book.set_price(book.price + Decimal::ONE);
    book.store().await?;
    Ok(())
})
.await
```

Isolation levels, transaction-local settings, `Error::CommitUnknown` and idempotency keys are in
[Runtime](runtime.md#transactions-and-savepoints).

## Errors

Every operation returns [`rooq::Result<T>`](https://docs.rs/rooq/latest/rooq/type.Result.html),
whose error is [`rooq::Error`](https://docs.rs/rooq/latest/rooq/enum.Error.html). The variants you
are most likely to match on:

| Variant | When |
|---|---|
| `NotFound { table }` | `fetch_by_pk`, `fetch_one` or `fetch_ref` found no row |
| `TooManyRows` | `fetch_one` or `fetch_optional` found more than one row |
| `StaleRecord { table }` | a version check failed: the row changed or was deleted since it was loaded |
| `NoRowsAffected { table }` | a record's row no longer exists (entity without a version column) |
| `ReferenceNotFound { entity, constraint, detail }` | an insert, update or link pointed at a row that doesn't exist |
| `PartialRelation { relation, state }` | `save().relations(…)` on a collection that isn't completely loaded |
| `NotLoaded { relation }` | a `Rel` was read before it was loaded |
| `Unsupported(message)` | a statement Rooq refuses before sending it (an upsert target that isn't unique, a path in `UPDATE`, …) |
| `CommitUnknown(message)` | the connection was lost during `COMMIT`: the transaction may or may not have committed |
| `Db(error)` | any other database error, from `tokio_postgres` |

Database errors such as unique violations arrive as `Error::Db` (or `Error::Redacted` when the
message would show personal data; see [Security](security.md)). Instead of matching SQLSTATE codes
by hand, use the helpers: `is_unique_violation(constraint)`, `constraint()`, `sqlstate()`,
`detail()`, `is_retryable()` and `is_connection_lost()`. Each entity has constants with its
constraint names, `Book::ISBN_KEY` (`"books_isbn_key"`), `Book::AUTHOR_ID_FKEY`,
`Author::EMAIL_KEY` and so on, so a typo is a compile error:

```rust,ignore
use rooq::Error;

match ctx.insert_new(new).await {
    Ok(book) => Ok(Some(book)),
    Err(e) if e.is_unique_violation(Book::ISBN_KEY) => Ok(None), // already there
    Err(Error::ReferenceNotFound { entity, .. }) => {
        eprintln!("no such {entity}"); // "Author": author_id points nowhere
        Ok(None)
    }
    Err(e) => Err(e),
}
```

A foreign-key violation on insert or update through `insert_new`, `insert_all`, `store`,
`update_by_pk`, `ctx.update(…)`, `save`, upserts and links becomes `ReferenceNotFound`, naming the
referenced entity and the constraint. A `DELETE` blocked by referencing rows stays a database error
with SQLSTATE `23503` (`e.sqlstate() == Some("23503")`). When the referencing table isn't one of the
entity's own tables, its key values are redacted:
`Key (id)=([redacted]) is still referenced from table "books".`

```rust,ignore
use rooq::Error;

match ctx.fetch_by_pk(BOOK, 42).await {
    Ok(book) => println!("{}", book.title),
    Err(Error::NotFound { table }) => println!("no row in {table}"),
    Err(e) => return Err(e),
}
```

The remaining variants (`Decode`, `Convert`, `Pool`, `NoContext`, `SchemaMismatch`, `Cardinality`,
`KeyConflict`, `LiveChildren`, `MissingPartitionKey`, `AlreadyApplied`) are described in the
[API documentation](https://docs.rs/rooq/latest/rooq/enum.Error.html).
