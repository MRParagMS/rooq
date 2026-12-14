//! Compile checks for the snippets of `docs/relationships.md`.
//!
//! Every Rust block of the guide appears here, and the SQL the guide shows is
//! checked with `render()`. Run with
//! `cargo test -p rooq-doc-schema --test guide_relationships`.

#![allow(dead_code)]

use std::collections::BTreeMap;

use rooq::prelude::*;

mod model {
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
}

use model::*;

// ---- foreign keys without a `Rel` field ---------------------------------------------------------

mod fk_only {
    use rooq::prelude::*;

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

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Author, Book];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let rows: Vec<(String, Option<String>)> =
            ctx.select((BOOK.title, BOOK.author().name)).from(BOOK).fetch().await?;
        let prolific: Vec<String> = ctx
            .select(AUTHOR.name)
            .from(AUTHOR)
            .where_(AUTHOR.books().exists(|b| b.title.like("%Dune%")))
            .fetch()
            .await?;

        let editor: AuthorRecord = ctx.fetch_by_pk(AUTHOR, 1).await?;
        let book = ctx
            .insert_new(NewBook { title: "Dune".into(), author_id: Some(editor.id), editor: Author::reference(editor.id) })
            .await?;
        let same: AuthorRecord = ctx.fetch_ref(book.editor.clone()).await?;
        let _ = (rows, prolific, same);
        Ok(())
    }

    #[test]
    fn sql() {
        let (sql, _) = rooq::dsl::select((BOOK.title, BOOK.author().name)).from(BOOK).render();
        assert_eq!(
            sql,
            "SELECT books.title, books_author.name FROM public.books \
             LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id"
        );
        let (sql, _) = rooq::dsl::select(AUTHOR.name)
            .from(AUTHOR)
            .where_(AUTHOR.books().exists(|b| b.title.like("%Dune%")))
            .render();
        assert_eq!(
            sql,
            "SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books \
             WHERE authors_books.author_id = authors.id AND authors_books.title LIKE $1)"
        );
    }
}

// ---- loading options ----------------------------------------------------------------------------

mod options {
    use rooq::prelude::*;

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

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Region, Store, Shelf];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        // `location` is loaded without asking for it.
        let stores: Vec<Store> = ctx.select_from(STORE).fetch_into().await?;
        println!("{}", stores[0].location.get()?.name);
        Ok(())
    }
}

// ---- snippets ----------------------------------------------------------------------------------

async fn snippet_load(ctx: DslContext) -> rooq::Result<()> {
    let users: Vec<User> = ctx.select_from(USER).load(User::posts).load(User::roles).fetch_into().await?;
    for u in &users {
        println!("{} wrote {} posts", u.name, u.posts.get()?.len());
    }
    Ok(())
}

async fn snippet_not_loaded(ctx: DslContext) -> rooq::Result<()> {
    let users: Vec<User> = ctx.select_from(USER).fetch_into().await?;
    match users[0].posts.get() {
        Ok(posts) => println!("{} posts", posts.len()),
        Err(rooq::Error::NotLoaded { .. }) => println!("posts were not loaded"),
        Err(e) => return Err(e),
    }
    if let Some(posts) = users[0].posts.loaded() {
        println!("{} posts", posts.len());
    }
    Ok(())
}

async fn snippet_nested(ctx: DslContext) -> rooq::Result<()> {
    let users: Vec<User> = ctx
        .select_from(USER)
        .load(User::posts.then(Post::author).then(Post::tags))
        .fetch_into()
        .await?;
    let first_post = &users[0].posts.get()?[0];
    println!("{} by {}", first_post.title, first_post.author.get()?.name);
    Ok(())
}

async fn snippet_filter(ctx: DslContext) -> rooq::Result<()> {
    let mut users: Vec<User> = ctx.select_from(USER).fetch_into().await?;
    ctx.load(&mut users, User::roles.filter(ROLE.name.eq("dev"))).await?;
    ctx.load(&mut users, User::profile).await?;
    assert!(users[0].roles.is_partial());
    Ok(())
}

async fn snippet_records(ctx: DslContext) -> rooq::Result<()> {
    let mut records: Vec<UserRecord> = ctx.select_from(USER).fetch().await?;
    ctx.load_records(&mut records, User::posts).await?;
    println!("{}", records[0].posts.get()?.len());
    Ok(())
}

async fn snippet_recursive(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

async fn snippet_to_one_set(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

async fn snippet_links(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

async fn snippet_handles(ctx: DslContext) -> rooq::Result<()> {
    let admin = ctx.insert_new(NewRole { name: "admin".into() }).await?;
    let mut ada = ctx.fetch_by_pk(USER, 1).await?;
    ada.set_name("Ada Lovelace");
    ada.roles().add(&admin);
    ada.nicknames().push("countess");
    ada.settings().insert("theme", "dark").remove("lang");
    ada.store().await?; // one transaction: the UPDATE, then the link changes
    Ok(())
}

async fn snippet_insert_graph(ctx: DslContext) -> rooq::Result<()> {
    let admin = ctx.insert_new(NewRole { name: "admin".into() }).await?;
    let bob = ctx
        .insert(NewUser { name: "Bob".into() })
        .link(User::roles, [&admin])
        .with_children(User::posts, vec![NewPost { author_id: 0, title: "Hello".into() }])
        .await?;
    let _ = bob;
    Ok(())
}

async fn snippet_save(ctx: DslContext) -> rooq::Result<()> {
    let mut users: Vec<User> = ctx.select_from(USER).where_(USER.name.eq("Bob")).load(User::posts).fetch_into().await?;
    let bob = &mut users[0];
    bob.posts.get_mut()?.retain(|p| p.title != "Hello");
    ctx.save(bob).relations(User::posts).relations_only().await?;
    Ok(())
}

async fn snippet_refs(ctx: DslContext) -> rooq::Result<()> {
    let wanted = [User::reference(1), User::reference(2), User::reference(424_242)];
    let missing: Vec<Ref<User>> = ctx.check_refs(&wanted).await?;
    let found: Vec<UserRecord> = ctx.fetch_refs(&wanted[..2]).await?;
    let one: UserRecord = ctx.fetch_ref(User::reference(1)).await?;
    let _ = (missing, found, one);
    Ok(())
}

async fn snippet_paths(ctx: DslContext) -> rooq::Result<()> {
    // To-one through a NOT NULL foreign key: every post has an author.
    let rows: Vec<(String, String)> = ctx.select((POST.title, POST.author().name)).from(POST).fetch().await?;

    // To-many in WHERE: EXISTS / NOT EXISTS subqueries.
    let writers: Vec<String> = ctx.select(USER.name).from(USER).where_(USER.posts().is_not_empty()).fetch().await?;
    let untagged: Vec<String> = ctx
        .select(POST.title)
        .from(POST)
        .where_(POST.tags().none(|t| t.label.eq("draft")))
        .fetch()
        .await?;

    // Chained paths.
    let bios: Vec<(String, Option<String>)> =
        ctx.select((POST.title, POST.author().profile().bio)).from(POST).fetch().await?;
    let _ = (rows, writers, untagged, bios);
    Ok(())
}

async fn snippet_from_path(ctx: DslContext) -> rooq::Result<()> {
    let p = USER.posts().rows();
    let pairs: Vec<(String, String)> = ctx.select((USER.name, p.title)).from(USER.posts()).fetch().await?;
    let _ = pairs;
    Ok(())
}

async fn snippet_join_value(ctx: DslContext) -> rooq::Result<()> {
    let posts = USER.posts().join();
    let rows: Vec<(String, Option<String>)> = ctx.select((USER.name, posts.title)).from(USER).fetch().await?;
    let counts: Vec<(String, i64)> = ctx
        .select((USER.name, count_of(USER.posts().id)))
        .from(USER)
        .group_by(USER.name)
        .fetch()
        .await?;
    let _ = (rows, counts);
    Ok(())
}

#[test]
fn join_tables() {
    let model = AppSchema::model();
    let tables: Vec<String> = model.tables.iter().map(|t| t.name.clone()).collect();
    assert_eq!(
        tables,
        [
            "users", "users_roles", "users_nicknames", "users_settings", "roles", "posts", "profiles", "tags",
            "taggings", "categories", "categories_related",
        ]
    );
    let ddl = rooq::schema::ddl::render_schema(&model, false);
    for needle in [
        "CREATE TABLE public.users_roles (
    user_id bigint NOT NULL,
    role_id bigint NOT NULL,
    CONSTRAINT users_roles_pkey PRIMARY KEY (user_id, role_id),
    CONSTRAINT users_roles_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE,
    CONSTRAINT users_roles_role_id_fkey FOREIGN KEY (role_id)
        REFERENCES public.roles (id) ON DELETE CASCADE
);",
        "CREATE INDEX users_roles_role_id_idx ON public.users_roles (role_id);",
        "CREATE TABLE public.users_nicknames (
    user_id   bigint NOT NULL,
    position  integer NOT NULL,
    nicknames text NOT NULL,
    CONSTRAINT users_nicknames_pkey PRIMARY KEY (user_id, position),
    CONSTRAINT users_nicknames_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE
);",
        "CREATE TABLE public.users_settings (
    user_id  bigint NOT NULL,
    key      text NOT NULL,
    settings text NOT NULL,
    CONSTRAINT users_settings_pkey PRIMARY KEY (user_id, key),
    CONSTRAINT users_settings_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES public.users (id) ON DELETE CASCADE
);",
        "CONSTRAINT categories_related_no_self_link CHECK (category_id <> related_id),",
    ] {
        assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
    }
    assert_eq!(USERS_ROLES.source().table, "users_roles");
    let _ = BTreeMap::<String, String>::new();
}

#[test]
fn path_sql() {
    let p = USER.posts().rows();
    let cases: Vec<(String, &str)> = vec![
        (
            rooq::dsl::select((POST.title, POST.author().name)).from(POST).render().0,
            "SELECT posts.title, posts_author.name FROM public.posts \
             JOIN public.users AS posts_author ON posts_author.id = posts.author_id",
        ),
        (
            rooq::dsl::select(USER.name).from(USER).where_(USER.posts().is_not_empty()).render().0,
            "SELECT users.name FROM public.users \
             WHERE EXISTS (SELECT 1 FROM public.posts AS users_posts WHERE users_posts.author_id = users.id)",
        ),
        (
            rooq::dsl::select(USER.name).from(USER).where_(USER.posts().is_empty()).render().0,
            "SELECT users.name FROM public.users \
             WHERE NOT EXISTS (SELECT 1 FROM public.posts AS users_posts WHERE users_posts.author_id = users.id)",
        ),
        (
            rooq::dsl::select(POST.title).from(POST).where_(POST.tags().none(|t| t.label.eq("draft"))).render().0,
            "SELECT posts.title FROM public.posts WHERE NOT EXISTS (SELECT 1 FROM public.taggings AS posts_tags_link \
             JOIN public.tags AS posts_tags ON posts_tags.id = posts_tags_link.tag_id \
             WHERE posts_tags_link.post_id = posts.id AND posts_tags.label = $1)",
        ),
        (
            rooq::dsl::select(USER.name).from(USER).where_(USER.roles().exists(|r| r.name.eq("admin"))).render().0,
            "SELECT users.name FROM public.users WHERE EXISTS (SELECT 1 FROM public.users_roles AS users_roles_link \
             JOIN public.roles AS users_roles ON users_roles.id = users_roles_link.role_id \
             WHERE users_roles_link.user_id = users.id AND users_roles.name = $1)",
        ),
        (
            rooq::dsl::select((POST.title, POST.author().profile().bio)).from(POST).render().0,
            "SELECT posts.title, posts_author_profile.bio FROM public.posts \
             JOIN public.users AS posts_author ON posts_author.id = posts.author_id \
             LEFT JOIN public.profiles AS posts_author_profile ON posts_author_profile.user_id = posts_author.id",
        ),
        (
            rooq::dsl::select((USER.name, p.title)).from(USER.posts()).render().0,
            "SELECT users.name, users_posts.title FROM public.users \
             JOIN public.posts AS users_posts ON users_posts.author_id = users.id",
        ),
        (
            rooq::dsl::select((USER.name, USER.roles().name)).from(USER).render().0,
            "SELECT users.name, users_roles_link_roles.name FROM public.users \
             LEFT JOIN public.users_roles AS users_roles_link ON users_roles_link.user_id = users.id \
             LEFT JOIN public.roles AS users_roles_link_roles ON users_roles_link_roles.id = users_roles_link.role_id",
        ),
        (
            rooq::dsl::select((USER.name, USER.posts().join().title)).from(USER).render().0,
            "SELECT users.name, users_posts.title FROM public.users \
             LEFT JOIN public.posts AS users_posts ON users_posts.author_id = users.id",
        ),
        (
            rooq::dsl::select((USER.name, count_of(USER.posts().id))).from(USER).group_by(USER.name).render().0,
            "SELECT users.name, count(users_posts.id) FROM public.users \
             LEFT JOIN public.posts AS users_posts ON users_posts.author_id = users.id GROUP BY users.name",
        ),
    ];
    for (got, want) in cases {
        assert_eq!(got, want);
    }
}
