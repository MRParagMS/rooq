# Relationships

Rooq knows how your tables relate from two kinds of declarations: foreign keys on columns, and
relationship fields of type `Rel<T>`. From them it derives join paths you can use in any query
(`POST.author().name`, `USER.posts().exists(…)`), and it loads related rows into `Rel<T>` fields
when you ask, in one statement per relationship. This guide covers every relationship kind, loading,
references, paths and writing relationships.

- [Overview](#overview)
- [The example model](#the-example-model)
- [Foreign keys and paths without `Rel` fields](#foreign-keys-and-paths-without-rel-fields)
- [Many-to-one](#many-to-one)
- [One-to-many](#one-to-many)
- [One-to-one](#one-to-one)
- [Many-to-many](#many-to-many)
- [Element collections](#element-collections)
- [Self-referencing relationships](#self-referencing-relationships)
- [Loading related rows](#loading-related-rows)
- [References: `Ref<T>`](#references-reft)
- [Paths and implicit joins](#paths-and-implicit-joins)
- [Writing relationships](#writing-relationships)
- [Attribute reference](#attribute-reference)
- [Limitations](#limitations)

## Overview

| Kind | Field type | Stored as |
|---|---|---|
| `many_to_one` | `Rel<E>` or `Rel<Option<E>>` | A foreign key column on this table |
| `one_to_many` | `Rel<Vec<E>>` | The foreign key column on the child table (`mapped_by`), or a join table |
| `one_to_one` | `Rel<E>` / `Rel<Option<E>>` (owning side), `Rel<Option<E>>` (inverse side) | A unique foreign key column |
| `many_to_many` | `Rel<Vec<E>>` or `Rel<BTreeMap<K, E>>` | A join table, managed by Rooq or declared as an entity |
| `element_collection` | `Rel<Vec<V>>` or `Rel<BTreeMap<K, V>>` | A side table of values |

Three rules hold for all of them:

- **Nothing loads behind your back.** Reading a `Rel<T>` that wasn't loaded returns
  `Error::NotLoaded`; there are no lazy loads on field access and no N+1 queries.
- **A `Rel<T>` field isn't a column.** The columns are the foreign keys (or the join table); the
  `Rel<T>` field holds loaded rows.
- **The declaration is checked at compile time.** The field type must match the cardinality, a
  to-one field must be an `Option` exactly when its foreign key is nullable, and a join column must
  be a foreign key to the target.

## The example model

The examples in this guide use these entities:

```rust,ignore
use std::collections::BTreeMap;

use rooq::prelude::*;

#[derive(Entity, Debug, Clone)]
#[rooq(table = "users")]
pub struct User {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
    /// Owning side of a many-to-many: Rooq creates `users_roles`.
    #[rooq(many_to_many(order_by = "name"))]
    pub roles: Rel<Vec<Role>>,
    /// Inverse side of `Post::author`.
    #[rooq(one_to_many(mapped_by = Post::author_id, order_by = "title", orphan_removal))]
    pub posts: Rel<Vec<Post>>,
    /// Inverse side of `Profile::user`.
    #[rooq(one_to_one(mapped_by = Profile::user_id))]
    pub profile: Rel<Option<Profile>>,
    /// Values in a side table `users_nicknames`, kept in order.
    #[rooq(element_collection(ordered(column = "position")))]
    pub nicknames: Rel<Vec<String>>,
    /// Key/value pairs in a side table `users_settings`.
    #[rooq(element_collection(map_key(column = "key")))]
    pub settings: Rel<BTreeMap<String, String>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "roles")]
pub struct Role {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(unique)]
    pub name: String,
    /// The other side of `User::roles`, through the same join table.
    #[rooq(many_to_many(mapped_by = User::roles))]
    pub users: Rel<Vec<User>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "posts")]
pub struct Post {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = User, on_delete = "cascade")]
    pub author_id: i64,
    pub title: String,
    #[rooq(many_to_one(join_column = author_id))]
    pub author: Rel<User>,
    #[rooq(many_to_many(through(Tagging, from = post_id, to = tag_id), order_by = "label"))]
    pub tags: Rel<Vec<Tag>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "profiles")]
pub struct Profile {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = User, unique)]
    pub user_id: i64,
    pub bio: String,
    #[rooq(one_to_one(join_column = user_id))]
    pub user: Rel<User>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "tags")]
pub struct Tag {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub label: String,
}

/// A join table you write yourself, with a column of its own.
#[derive(Entity, Debug, Clone)]
#[rooq(table = "taggings", primary_key(post_id, tag_id))]
pub struct Tagging {
    #[rooq(references = Post, on_delete = "cascade")]
    pub post_id: i64,
    #[rooq(references = Tag, on_delete = "cascade")]
    pub tag_id: i64,
    #[rooq(default = "now()")]
    pub tagged_at: DateTime<Utc>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "categories")]
pub struct Category {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = Self, on_delete = "cascade")]
    pub parent_id: Option<i64>,
    pub name: String,
    #[rooq(one_to_many(mapped_by = Category::parent_id, order_by = "name"))]
    pub children: Rel<Vec<Category>>,
    #[rooq(many_to_one(join_column = parent_id))]
    pub parent: Rel<Option<Category>>,
    #[rooq(many_to_many(join_table(join_column = "category_id", inverse_join_column = "related_id"), no_self_link))]
    pub related: Rel<Vec<Category>>,
}

rooq::schema! {
    pub struct AppSchema;
    pg_version = 18;
    entities   = [User, Role, Post, Profile, Tag, Tagging, Category];
}
```

## Foreign keys and paths without `Rel` fields

You don't need a `Rel<T>` field to join. A column with `references = E` is a foreign key, and it
also gives the table a to-one path, named after the column without its `_id` suffix (or `path =
"…"`). `inverse = "…"` adds the to-many path on the referenced table:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "authors")]
pub struct Author {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "books")]
pub struct Book {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub title: String,
    #[rooq(references = Author, inverse = "books")]
    pub author_id: Option<i64>,
    #[rooq(references = Author)]
    pub editor: Ref<Author>,
}
```

```rust,ignore
let rows: Vec<(String, Option<String>)> =
    ctx.select((BOOK.title, BOOK.author().name)).from(BOOK).fetch().await?;
let prolific: Vec<String> = ctx
    .select(AUTHOR.name)
    .from(AUTHOR)
    .where_(AUTHOR.books().exists(|b| b.title.like("%Dune%")))
    .fetch()
    .await?;
```

```sql
SELECT books.title, books_author.name FROM public.books
LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id

SELECT authors.name FROM public.authors
WHERE EXISTS (SELECT 1 FROM public.books AS authors_books
              WHERE authors_books.author_id = authors.id AND authors_books.title LIKE $1)
```

Add a `Rel<T>` field when you want to load the related rows into your structs. The foreign key
options (`on_delete`, `ref_column`, composite keys, …) are in
[Entities](entities.md#foreign-keys).

## Many-to-one

`many_to_one(join_column = …)` names the foreign key column on this table. The field is `Rel<E>`
when the column is `NOT NULL` and `Rel<Option<E>>` when it is nullable:

```rust,ignore
#[rooq(references = User, on_delete = "cascade")]
pub author_id: i64,
#[rooq(many_to_one(join_column = author_id))]
pub author: Rel<User>,
```

`join_column` defaults to `<field>_id`, so `many_to_one` alone would work here. A foreign key over
several columns uses `join_columns(a, b)`; the columns must form a foreign key to the target,
declared with an entity-level `foreign_key(…)`:

```rust,ignore
#[derive(Entity, Debug, Clone)]
#[rooq(table = "regions", primary_key(country, code))]
pub struct Region {
    #[rooq(len = 2)]
    pub country: String,
    pub code: String,
    pub name: String,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "stores")]
#[rooq(foreign_key(columns(country, region), references = Region))]
pub struct Store {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(len = 2)]
    pub country: String,
    pub region: String,
    #[rooq(many_to_one(join_columns(country, region), fetch = "always"))]
    pub location: Rel<Region>,
    #[rooq(one_to_many(mapped_by = Shelf::store_id, order_by = "position", strategy = "subquery"))]
    pub shelves: Rel<Vec<Shelf>>,
}

#[derive(Entity, Debug, Clone)]
#[rooq(table = "shelves")]
pub struct Shelf {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    #[rooq(references = Store)]
    pub store_id: Option<i64>,
    pub position: i32,
}
```

`fetch = "always"` loads the relationship every time the owner is fetched, without `.load(…)`:

```rust,ignore
// `location` is loaded without asking for it.
let stores: Vec<Store> = ctx.select_from(STORE).fetch_into().await?;
println!("{}", stores[0].location.get()?.name);
```

## One-to-many

The inverse of a many-to-one. `mapped_by = Child::fk_column` names the foreign key on the child
table:

```rust,ignore
#[rooq(one_to_many(mapped_by = Post::author_id, order_by = "title", orphan_removal))]
pub posts: Rel<Vec<Post>>,
```

- `order_by = "…"` orders the loaded children (SQL, over the child's columns).
- `orphan_removal` deletes a child that is removed from the collection. Without it, Rooq sets the
  child's foreign key to `NULL` instead, so the foreign key column must then be an `Option`.
- `order_column = "…"` keeps the list order in a column of the child: link writes number the
  children in the order of the collection.

Instead of `mapped_by`, a one-to-many can be stored in a join table with `join_table(…)` (same
options as for [many-to-many](#many-to-many)); it then takes `order_by`, `fetch` and `strategy`.

## One-to-one

A one-to-one is a many-to-one whose foreign key is unique. The owning side has the foreign key;
the inverse side, which may have no row on the other end, is a `Rel<Option<E>>` with `mapped_by`:

```rust,ignore
// On Profile: the owning side.
#[rooq(references = User, unique)]
pub user_id: i64,
#[rooq(one_to_one(join_column = user_id))]
pub user: Rel<User>,

// On User: the inverse side.
#[rooq(one_to_one(mapped_by = Profile::user_id))]
pub profile: Rel<Option<Profile>>,
```

The join column must be `unique` (or the whole primary key); otherwise the derive reports an error.

## Many-to-many

### A join table managed by Rooq

`many_to_many` alone creates and maintains a join table. It is part of the schema like any table,
so `migrate diff` creates it:

```rust,ignore
#[rooq(many_to_many(order_by = "name"))]
pub roles: Rel<Vec<Role>>,
```

```sql
CREATE TABLE public.users_roles (
    user_id bigint NOT NULL,
    role_id bigint NOT NULL,
    CONSTRAINT users_roles_pkey PRIMARY KEY (user_id, role_id),
    CONSTRAINT users_roles_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE,
    CONSTRAINT users_roles_role_id_fkey FOREIGN KEY (role_id)
        REFERENCES public.roles (id) ON DELETE CASCADE
);

CREATE INDEX users_roles_role_id_idx ON public.users_roles (role_id);
```

The table is named `<owner table>_<field>`, with one column per key column of each side, named
after each entity and its key column (`user_id`, `role_id`), and an index on the inverse column. Customize
it with `join_table(name = "…", schema = "…", join_column = "…", inverse_join_column = "…")`, or
`join_columns(field = "column", …)` and `inverse_join_columns(…)` for composite keys. A table
constant is generated for it too (`USERS_ROLES`), so you can query it directly.

The other side declares `mapped_by = Owner::field` and shares the same table:

```rust,ignore
#[rooq(many_to_many(mapped_by = User::roles))]
pub users: Rel<Vec<User>>,
```

More options of a managed join table:

| Option | Effect |
|---|---|
| `ordered(column = "position")` | Keeps the list order in a column of the join table. |
| `column(name = "…", ty = Type, default = "…")` | An extra column on the join table, of Rust type `Type`, filled by its default (required, since links are inserted without it). |
| `shared(col, …)` | Columns both sides have (such as a tenant id) stored once in the join table. |
| `no_reverse_index` | Skips the index Rooq adds on the inverse join column. |
| `no_self_link` | A `CHECK` that a row isn't linked to itself (self-referencing relationships). |
| `on_delete`, `inverse_on_delete` | The `ON DELETE` actions of the two foreign keys (default `cascade`). |
| `deferrable` | Makes the join table's foreign keys deferrable. |
| `map_key = Target::field` | Loads into `Rel<BTreeMap<K, Target>>`, keyed by a field of the target. |

### A join table you declare

When the join table carries data of its own, declare it as an entity and point `through` at it,
naming its foreign keys to the owner (`from`) and to the target (`to`):

```rust,ignore
#[rooq(many_to_many(through(Tagging, from = post_id, to = tag_id), order_by = "label"))]
pub tags: Rel<Vec<Tag>>,
```

`through = Tagging` alone works when the junction entity has exactly one foreign key to each side.
Rooq loads and links through `taggings`; read or write `Tagging` rows directly to use their extra
columns.

## Element collections

An element collection stores plain values (not entities) in a side table owned by the entity:

```rust,ignore
#[rooq(element_collection(ordered(column = "position")))]
pub nicknames: Rel<Vec<String>>,
#[rooq(element_collection(map_key(column = "key")))]
pub settings: Rel<BTreeMap<String, String>>,
```

```sql
CREATE TABLE public.users_nicknames (
    user_id   bigint NOT NULL,
    position  integer NOT NULL,
    nicknames text NOT NULL,
    CONSTRAINT users_nicknames_pkey PRIMARY KEY (user_id, position),
    CONSTRAINT users_nicknames_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE
);

CREATE TABLE public.users_settings (
    user_id  bigint NOT NULL,
    key      text NOT NULL,
    settings text NOT NULL,
    CONSTRAINT users_settings_pkey PRIMARY KEY (user_id, key),
    CONSTRAINT users_settings_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE
);
```

The value column is named after the field unless you set `column`. Rows are deleted with their
owner. Options: `table`, `schema`, `join_column` (the owner key column), `column` (the value column), `len`
(a `varchar` length for the value), `ordered(column = "…")` for a list whose order is kept, and
`map_key(column = "…", len = n)` for a `BTreeMap`.

## Self-referencing relationships

An entity can relate to itself. Use `references = Self` for the foreign key:

```rust,ignore
#[rooq(references = Self, on_delete = "cascade")]
pub parent_id: Option<i64>,
#[rooq(one_to_many(mapped_by = Category::parent_id, order_by = "name"))]
pub children: Rel<Vec<Category>>,
#[rooq(many_to_one(join_column = parent_id))]
pub parent: Rel<Option<Category>>,
#[rooq(many_to_many(join_table(join_column = "category_id", inverse_join_column = "related_id"), no_self_link))]
pub related: Rel<Vec<Category>>,
```

A self-referencing many-to-many needs `join_column` and `inverse_join_column`, since the default
names would collide. To load a whole tree, see [recursive loading](#recursive-loading).

## Loading related rows

### `load` on a query

`.load(Entity::field)` on a `select_from` query fills the field for every row. Each `load` is one
extra statement for all the rows, however many there are:

```rust,ignore
let users: Vec<User> = ctx.select_from(USER).load(User::posts).load(User::roles).fetch_into().await?;
for u in &users {
    println!("{} wrote {} posts", u.name, u.posts.get()?.len());
}
```

Rooq sends the keys of all parents as one array parameter and reads them back with
`unnest(…) WITH ORDINALITY`, so the related rows come back grouped by parent and in the declared
order.

### Reading a `Rel<T>`

[`Rel<T>`](https://docs.rs/rooq/latest/rooq/struct.Rel.html) has these methods:

| Method | Returns |
|---|---|
| `get()` | `Result<&T>`: `Err(Error::NotLoaded)` when the field wasn't loaded |
| `get_mut()` | `Result<&mut T>`, for changing a loaded collection before `save` |
| `loaded()` | `Option<&T>` |
| `is_loaded()`, `is_partial()` | Whether it was loaded, and whether with a filter |
| `set(value)`, `reset()`, `take()`, `into_inner()` | Replace, unload or move out the value |

```rust,ignore
let users: Vec<User> = ctx.select_from(USER).fetch_into().await?;
match users[0].posts.get() {
    Ok(posts) => println!("{} posts", posts.len()),
    Err(rooq::Error::NotLoaded { .. }) => println!("posts were not loaded"),
    Err(e) => return Err(e),
}
if let Some(posts) = users[0].posts.loaded() {
    println!("{} posts", posts.len());
}
```

### Nested loads

`.then(…)` loads a relationship of the loaded rows, again one statement per level:

```rust,ignore
let users: Vec<User> = ctx
    .select_from(USER)
    .load(User::posts.then(Post::author).then(Post::tags))
    .fetch_into()
    .await?;
let first_post = &users[0].posts.get()?[0];
println!("{} by {}", first_post.title, first_post.author.get()?.name);
```

### Loading into rows you already have

[`ctx.load(&mut items, …)`](https://docs.rs/rooq/latest/rooq/struct.DslContext.html#method.load)
loads into a slice of entities, and `ctx.load_records` into records.
`.filter(condition)` loads only the related rows that match; such a field is *partial*, and
`save` refuses to write it:

```rust,ignore
let mut users: Vec<User> = ctx.select_from(USER).fetch_into().await?;
ctx.load(&mut users, User::roles.filter(ROLE.name.eq("dev"))).await?;
ctx.load(&mut users, User::profile).await?;
assert!(users[0].roles.is_partial());
```

```rust,ignore
let mut records: Vec<UserRecord> = ctx.select_from(USER).fetch().await?;
ctx.load_records(&mut records, User::posts).await?;
println!("{}", records[0].posts.get()?.len());
```

### Recursive loading

For a self-referencing `Rel<Vec<E>>`, `.recursive()` loads level after level until no children are
left, or until `max_depth` levels (100 by default). Children below the limit stay not loaded:

```rust,ignore
let roots: Vec<Category> = ctx
    .select_from(CATEGORY)
    .where_(CATEGORY.parent_id.is_null())
    .load(Category::children.recursive().max_depth(5))
    .fetch_into()
    .await?;
fn print(c: &Category, depth: usize) {
    println!("{:indent$}{}", "", c.name, indent = depth * 2);
    for child in c.children.loaded().into_iter().flatten() {
        print(child, depth + 1);
    }
}
for root in &roots {
    print(root, 0);
}
```

### Strategies

`strategy = "…"` on the relationship attribute chooses the SQL shape of the load. All strategies
run one statement per relationship and return the same rows; they give the PostgreSQL planner
different options.

| Strategy | SQL shape |
|---|---|
| `auto` (default) | Rooq's choice, currently `batch` |
| `batch` | `unnest($keys)` joined to the target table: one flat result |
| `subquery` | `unnest($keys) CROSS JOIN LATERAL (SELECT … FROM target WHERE …)` |
| `join_aggregate` | A join, then `array_agg(target ORDER BY …)` per parent |

Compare them on your data with `EXPLAIN ANALYZE` when a load is slow; `auto` is a good default.
Element collections have no `strategy` option.

## References: `Ref<T>`

A [`Ref<T>`](https://docs.rs/rooq/latest/rooq/struct.Ref.html) is the primary key of a `T` row,
typed by the entity. `T::reference(key)` builds one,
records and entities convert into one (`&record`), and `key()` / `into_key()` read the key back.

Anywhere Rooq takes a target (`link`, `set_<relation>`, …) it accepts `impl Into<Ref<T>>`, so you
can pass a fetched record or just a key.

A `Ref<T>` can also be the type of a foreign key column, instead of the bare key type. The column
type is the key's type, and Rooq checks at compile time that `references = T` names the same
entity:

```rust,ignore
#[rooq(references = Author)]
pub editor: Ref<Author>,
```

```rust,ignore
let editor: AuthorRecord = ctx.fetch_by_pk(AUTHOR, 1).await?;
let book = ctx
    .insert_new(NewBook { title: "Dune".into(), author_id: Some(editor.id), editor: Author::reference(editor.id) })
    .await?;
let same: AuthorRecord = ctx.fetch_ref(book.editor.clone()).await?;
```

To check or fetch many references at once:

```rust,ignore
let wanted = [User::reference(1), User::reference(2), User::reference(424_242)];
let missing: Vec<Ref<User>> = ctx.check_refs(&wanted).await?;
let found: Vec<UserRecord> = ctx.fetch_refs(&wanted[..2]).await?;
let one: UserRecord = ctx.fetch_ref(User::reference(1)).await?;
```

`check_refs` returns the references with no row, `fetch_refs` returns the rows in the order of the
references, and `fetch_ref` returns `Error::NotFound` when the row doesn't exist.

## Paths and implicit joins

Every relationship and every foreign key gives the table constant a path method named after the
field. A path is usable wherever a table is: select its columns, filter on it, group by it.

### To-one paths

A to-one path joins the related table once per query, however often you use it:

```rust,ignore
// To-one through a NOT NULL foreign key: every post has an author.
let rows: Vec<(String, String)> = ctx.select((POST.title, POST.author().name)).from(POST).fetch().await?;
```

```sql
SELECT posts.title, posts_author.name FROM public.posts
JOIN public.users AS posts_author ON posts_author.id = posts.author_id
```

A to-one path through a `NOT NULL` foreign key is an inner `JOIN` and returns non-null columns.
Through a nullable foreign key, or on the inverse side of a one-to-one, it is a `LEFT JOIN` and the
columns are `Option`s.

### To-many paths in conditions

On a to-many path, `exists`, `none`, `is_not_empty` and `is_empty` build `EXISTS` and `NOT EXISTS`
subqueries, so the parent rows are never duplicated:

```rust,ignore
let writers: Vec<String> = ctx.select(USER.name).from(USER).where_(USER.posts().is_not_empty()).fetch().await?;
let untagged: Vec<String> = ctx
    .select(POST.title)
    .from(POST)
    .where_(POST.tags().none(|t| t.label.eq("draft")))
    .fetch()
    .await?;
```

```sql
SELECT users.name FROM public.users
WHERE EXISTS (SELECT 1 FROM public.posts AS users_posts WHERE users_posts.author_id = users.id)

SELECT posts.title FROM public.posts
WHERE NOT EXISTS (SELECT 1 FROM public.taggings AS posts_tags_link
                  JOIN public.tags AS posts_tags ON posts_tags.id = posts_tags_link.tag_id
                  WHERE posts_tags_link.post_id = posts.id AND posts_tags.label = $1)
```

The closure receives the related table, aliased for the subquery. Through a join table, the
subquery joins it too.

### Chained paths

Paths chain through any number of relationships:

```rust,ignore
let bios: Vec<(String, Option<String>)> =
    ctx.select((POST.title, POST.author().profile().bio)).from(POST).fetch().await?;
```

```sql
SELECT posts.title, posts_author_profile.bio FROM public.posts
JOIN public.users AS posts_author ON posts_author.id = posts.author_id
LEFT JOIN public.profiles AS posts_author_profile ON posts_author_profile.user_id = posts_author.id
```

### To-many paths in the select list

Selecting a column through a to-many path joins the children with a `LEFT JOIN`: one row per child,
and one row with `NULL`s for a parent without children. `join()` returns the joined table as a
value, and paths work in aggregates too:

```rust,ignore
let posts = USER.posts().join();
let rows: Vec<(String, Option<String>)> = ctx.select((USER.name, posts.title)).from(USER).fetch().await?;
let counts: Vec<(String, i64)> = ctx
    .select((USER.name, count_of(USER.posts().id)))
    .from(USER)
    .group_by(USER.name)
    .fetch()
    .await?;
```

```sql
SELECT users.name, users_posts.title FROM public.users
LEFT JOIN public.posts AS users_posts ON users_posts.author_id = users.id

SELECT users.name, count(users_posts.id) FROM public.users
LEFT JOIN public.posts AS users_posts ON users_posts.author_id = users.id
GROUP BY users.name
```

### Selecting from a path

`.from(USER.posts())` reads the children of every user with inner joins: only users with posts
appear, and the columns of `USER.posts().rows()` are non-null:

```rust,ignore
let p = USER.posts().rows();
let pairs: Vec<(String, String)> = ctx.select((USER.name, p.title)).from(USER.posts()).fetch().await?;
```

```sql
SELECT users.name, users_posts.title FROM public.users
JOIN public.posts AS users_posts ON users_posts.author_id = users.id
```

The [Queries](queries.md) guide covers explicit joins, subqueries and `multiset`, which nests the
children of each row as a collection in one query.

## Writing relationships

### To-one: set the foreign key

A to-one relationship is written through its foreign key. `NewX` has a builder method per
relationship, and records have `set_<relationship>` (and `clear_<relationship>` when it is
optional):

```rust,ignore
let ada = ctx.insert_new(NewUser { name: "Ada".into() }).await?;
let bob = ctx.insert_new(NewUser { name: "Bob".into() }).await?;

// Builder on the insert struct: sets `author_id` from the record.
let mut post = ctx.insert_new(NewPost { author_id: 0, title: "Notes".into() }.author(&ada)).await?;

// Setter on the record: changes `author_id`, written by `store()`.
post.set_author(&bob);
post.store().await?;

// A reference built from a key alone.
post.set_author(User::reference(ada.id));
post.store().await?;
```

### Links: many-to-many and join-table collections

`ctx.link`, `ctx.unlink` and `ctx.set_links` change join table rows directly:

```rust,ignore
let ada = ctx.insert_new(NewUser { name: "Ada".into() }).await?;
let dev = ctx.insert_new(NewRole { name: "dev".into() }).await?;
let admin = ctx.insert_new(NewRole { name: "admin".into() }).await?;

ctx.link(User::roles, &ada, [&dev, &admin]).await?; // existing pairs are skipped
ctx.unlink(User::roles, &ada, [&admin]).await?;
ctx.set_links(User::roles, &ada, [&dev]).await?; // exactly these, nothing else

match ctx.link(User::roles, &ada, [Role::reference(9_999)]).await {
    Err(rooq::Error::ReferenceNotFound { .. }) => println!("no such role"),
    other => other?,
}
```

### Changes on a record

A record has a handle per to-many relationship that queues changes until `store()`, which writes the
row and the queued changes in one transaction. Many-to-many and one-to-many handles have `add`,
`remove`, `set` and `clear`; list element collections have `push`, `remove`, `set` and `clear`; map
collections have `insert`, `remove`, `set` and `clear`:

```rust,ignore
let admin = ctx.insert_new(NewRole { name: "admin".into() }).await?;
let mut ada = ctx.fetch_by_pk(USER, 1).await?;
ada.set_name("Ada Lovelace");
ada.roles().add(&admin);
ada.nicknames().push("countess");
ada.settings().insert("theme", "dark").remove("lang");
ada.store().await?; // one transaction: the UPDATE, then the link changes
```

### Inserting a row with its links and children

`ctx.insert(new)` is an insert with extras: `.link(…)` adds join table rows and `.with_children(…)`
inserts child rows with their foreign key filled in, all in one transaction:

```rust,ignore
let admin = ctx.insert_new(NewRole { name: "admin".into() }).await?;
let bob = ctx
    .insert(NewUser { name: "Bob".into() })
    .link(User::roles, [&admin])
    .with_children(User::posts, vec![NewPost { author_id: 0, title: "Hello".into() }])
    .await?;
```

The child's foreign key (`author_id: 0` above) is overwritten with the new parent's key.

### Saving loaded collections

`ctx.save(&entity).relations(…)` writes a loaded collection as the complete set: rows added to the
`Vec` are linked, rows removed are unlinked (or deleted, with `orphan_removal`). `.relations_only()`
skips the `UPDATE` of the entity's own columns:

```rust,ignore
let mut users: Vec<User> = ctx.select_from(USER).where_(USER.name.eq("Bob")).load(User::posts).fetch_into().await?;
let bob = &mut users[0];
bob.posts.get_mut()?.retain(|p| p.title != "Hello");
ctx.save(bob).relations(User::posts).relations_only().await?;
```

`save` returns `Error::PartialRelation` for a relationship that isn't loaded or was loaded with a
filter, so it never deletes rows it didn't see. [Writing data](writing-data.md) covers `save` and
the other writes in detail.

## Attribute reference

### `many_to_one(…)` and `one_to_one(…)`

| Option | Meaning |
|---|---|
| `join_column = field` | The foreign key column on this table. Default: `<field>_id`. |
| `join_columns(a, b)` | A composite foreign key. |
| `mapped_by = Other::field` | `one_to_one` only: the inverse side, mapped by the other entity's foreign key. |
| `fetch = "always" \| "explicit"` | Load on every fetch, or only when asked (default). |
| `strategy = "auto" \| "batch" \| "subquery" \| "join_aggregate"` | The load SQL. |
| `optional` | Accepted, with no effect: whether the relationship is optional follows the field type. |

### `one_to_many(…)`

| Option | Meaning |
|---|---|
| `mapped_by = Child::field` | The child's foreign key. Exactly one of `mapped_by` and `join_table` is required. |
| `join_table(…)` | Store the relationship in a join table. |
| `order_by = "…"` | The order of the loaded children. |
| `order_column = "…"` | Keep the list order in a column. |
| `orphan_removal` | Delete children removed from the collection. |
| `fetch`, `strategy` | As above. |

### `many_to_many(…)`

| Option | Meaning |
|---|---|
| `join_table(name, schema, join_column, inverse_join_column, join_columns(…), inverse_join_columns(…), shared(…))` | The managed join table. |
| `mapped_by = Owner::field` | The inverse side of another `many_to_many`. |
| `through = Junction`, `through(Junction, from = field, to = field)` | A join table declared as an entity. |
| `order_by = "…"`, `ordered(column = "…")` | The order of the loaded rows, or a position column. |
| `column(name = "…", ty = Type, default = "…")` | An extra column on the managed join table. |
| `no_reverse_index`, `no_self_link`, `on_delete`, `inverse_on_delete`, `deferrable` | Join table details. |
| `map_key = Target::field` | Load into a `BTreeMap` keyed by a target field. |
| `fetch`, `strategy` | As above. |

### `element_collection(…)`

| Option | Meaning |
|---|---|
| `table`, `schema` | The side table. Default: `<owner table>_<field>`. |
| `join_column` | The owner key column. |
| `column` | The value column. |
| `len = n` | `varchar(n)` for the value. |
| `ordered(column = "…")` | Keep the list order. |
| `map_key` or `map_key(column = "…", len = n)` | A map (`Rel<BTreeMap<K, V>>`), and its key column. |
| `fetch` | As above. |

### Foreign key options on a column

`references = E` or `references(E, ref_column = "…")`, plus `ref_column`, `path`, `inverse`,
`on_delete`, `on_update`, `match_`, `deferrable`, `initially_deferred`, `not_enforced` and
`not_valid`. See [Entities](entities.md#foreign-keys).

## Limitations

- There is no polymorphic association and no table inheritance mapping.
- Loading is always explicit (or `fetch = "always"`): there are no lazy loads on field access.
- `save` writes complete loaded collections only; a filtered (partial) load can't be saved.
