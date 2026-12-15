//! `NewX::new(…)`, its setters and `save`: create, update and delete with one
//! verb, against a real server.
//!
//! Skipped unless `ROOQ_TEST_DATABASE_URL` names a server.

use rooq::prelude::*;
use rooq_doc_schema::*;

fn enabled() -> bool {
    let on = std::env::var("ROOQ_TEST_DATABASE_URL").is_ok();
    if !on {
        eprintln!("skipped: set ROOQ_TEST_DATABASE_URL to run the database checks");
    }
    on
}

#[test]
fn new_takes_the_required_columns_and_defaults_the_rest() {
    // No database: the shape alone.
    let book = NewBook::new("978-0-441-17271-9", "Dune");
    assert_eq!(book.isbn, "978-0-441-17271-9");
    assert_eq!(book.title, "Dune");
    assert_eq!(book.author_id, None);
    assert!(matches!(book.price, Defaultable::Default));
    assert!(matches!(book.created_at, Defaultable::Default));

    let book = book
        .price(Decimal::new(1999, 2))
        .status(BookStatus::Published)
        .author_id(Some(7));
    assert!(matches!(book.price, Defaultable::Value(p) if p == Decimal::new(1999, 2)));
    assert!(matches!(book.status, Defaultable::Value(BookStatus::Published)));
    assert_eq!(book.author_id, Some(7));
}

#[test]
fn builder_builds_the_insert_shape() {
    let new: NewBook = Book::builder()
        .isbn("978-0-441-17271-9")
        .title("Dune")
        .author_id(Some(7))
        .build();
    assert_eq!(new.isbn, "978-0-441-17271-9");
    assert_eq!(new.title, "Dune");
    assert_eq!(new.author_id, Some(7));
    assert!(matches!(new.status, Defaultable::Default));

    // Set twice: the last value wins.
    let new = Book::builder().isbn("a").title("first").title("second").build();
    assert_eq!(new.title, "second");

    // Debug shows no values (they may be personal data).
    let shown = format!("{:?}", Author::builder().name("Ursula"));
    assert!(!shown.contains("Ursula"), "{shown}");
}

#[test]
fn save_creates_updates_and_delete_removes() {
    if !enabled() {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = db.ctx.clone();

        // Create: the key and the defaults come back.
        let mut author = NewAuthor::new("Ursula K. Le Guin").save(&ctx).await.unwrap();
        assert!(author.id > 0);
        assert_eq!(author.email, None);

        let mut book = NewBook::new("978-0-441-47812-5", "The Left Hand of Darkness")
            .author_id(Some(author.id))
            .status(BookStatus::Published)
            .save(&ctx)
            .await
            .unwrap();
        assert_eq!(book.status, BookStatus::Published);
        assert_eq!(book.price, Decimal::ZERO);
        assert!(book.tags.is_empty());
        let version = book.version;

        // Update: only what changed, and nothing when nothing did.
        author.set_email(Some("ursula@example.com".into()));
        assert_eq!(author.save().await.unwrap(), 1);
        assert_eq!(author.save().await.unwrap(), 0);
        let reloaded = ctx.fetch_by_pk(AUTHOR, author.id).await.unwrap();
        assert_eq!(reloaded.email.as_deref(), Some("ursula@example.com"));

        book.set_price(Decimal::new(1599, 2));
        assert_eq!(book.save().await.unwrap(), 1);
        assert_eq!(book.version, version + 1, "the version comes back from RETURNING");

        // The builder sets columns by name, in any order; record setters
        // chain into save().
        let mut dune = Book::builder()
            .title("Dune")
            .price(Decimal::new(1999, 2))
            .isbn("978-0-441-17271-9")
            .save(&ctx)
            .await
            .unwrap();
        assert_eq!(dune.isbn, "978-0-441-17271-9");
        assert_eq!(dune.price, Decimal::new(1999, 2));
        assert_eq!(dune.title, "Dune");
        assert_eq!(dune.set_title("Dune (1965)").set_price(Decimal::new(999, 2)).save().await.unwrap(), 1);
        assert_eq!(ctx.fetch_by_pk(BOOK, dune.id).await.unwrap().title, "Dune (1965)");

        // Delete.
        assert_eq!(book.delete().await.unwrap(), 1);
        assert!(ctx.fetch_by_pk_opt(BOOK, book.id).await.unwrap().is_none());

        // A constraint error from save is an ordinary error.
        let e = NewAuthor::new("Someone else")
            .email(Some("ursula@example.com".to_string()))
            .save(&ctx)
            .await
            .err()
            .expect("a unique violation");
        assert_eq!(e.constraint(), Some(Author::EMAIL_KEY));

        db.drop().await.unwrap();
    });
}

/// A NOT NULL to-one relation (`role_id`) and a many-to-many (`roles`), for
/// the builder's relation setters.
mod accounts {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "roles")]
    pub struct Role {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique)]
        pub name: String,
    }

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "users")]
    pub struct User {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub email: String,
        #[rooq(references = Role)]
        pub role_id: i64,
        #[rooq(many_to_one(join_column = role_id))]
        pub role: Rel<Role>,
        #[rooq(many_to_many(join_table(name = "user_roles"), order_by = "name"))]
        pub roles: Rel<Vec<Role>>,
    }

    rooq::schema! {
        pub struct AccountSchema;
        pg_version = 18;
        entities   = [Role, User];
    }
}

#[test]
fn builder_sets_relations_by_reference() {
    use accounts::*;

    // No database: a required FK set through its relation is `Set`, so
    // build() exists.
    let new: NewUser = User::builder().email("ann@example.com").role(Role::reference(7)).build();
    assert_eq!(new.role_id, 7);

    if !enabled() {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let db = rooq::dev::fresh_db::<AccountSchema>().await.unwrap();
        let ctx = db.ctx.clone();
        let admin = Role::builder().name("admin").save(&ctx).await.unwrap();
        let editor = Role::builder().name("editor").save(&ctx).await.unwrap();

        // To-one and many-to-many in one save: insert and links in one
        // transaction.
        let user = User::builder()
            .email("ann@example.com")
            .role(&*admin)
            .roles([Role::reference(editor.id)])
            .roles([Role::reference(admin.id)])
            .save(&ctx)
            .await
            .unwrap();
        assert_eq!(user.role_id, admin.id);
        let loaded = ctx
            .select_from(USER)
            .where_(USER.id.eq(user.id))
            .load(User::roles)
            .fetch_one()
            .await
            .unwrap();
        let names: Vec<&str> = loaded.roles.get().unwrap().iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["admin", "editor"]);

        // No links: a plain insert.
        let bob = User::builder().email("bob@example.com").role(Role::reference(editor.id)).save(&ctx).await.unwrap();
        assert_eq!(bob.role_id, editor.id);

        // A link to a missing row fails, and the insert is rolled back with it.
        let e = User::builder()
            .email("eve@example.com")
            .role(Role::reference(admin.id))
            .roles([Role::reference(999_999)])
            .save(&ctx)
            .await
            .err()
            .expect("a missing role");
        assert!(matches!(e, rooq::Error::ReferenceNotFound { .. }), "{e:?}");
        let n = ctx.select_from(USER).where_(USER.email.eq("eve@example.com")).fetch().await.unwrap().len();
        assert_eq!(n, 0, "the user insert was rolled back");

        db.drop().await.unwrap();
    });
}

#[test]
fn builder_sets_an_optional_relation_and_links() {
    if !enabled() {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = db.ctx.clone();
        let author = Author::builder().name("Frank Herbert").save(&ctx).await.unwrap();
        let genre = Genre::builder().name("Science fiction").save(&ctx).await.unwrap();

        let book = Book::builder()
            .isbn("978-0-441-17271-9")
            .title("Dune")
            .author(Author::reference(author.id))
            .genres([&*genre])
            .save(&ctx)
            .await
            .unwrap();
        assert_eq!(book.author_id, Some(author.id));
        let loaded = ctx
            .select_from(BOOK)
            .where_(BOOK.id.eq(book.id))
            .load(Book::genres)
            .fetch_one()
            .await
            .unwrap();
        assert_eq!(loaded.genres.get().unwrap().len(), 1);
        db.drop().await.unwrap();
    });
}
