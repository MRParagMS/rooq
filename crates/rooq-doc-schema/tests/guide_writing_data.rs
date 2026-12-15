//! Compile and render checks for `docs/writing-data.md`.
//!
//! Every Rust snippet of the guide is in a `snippet_*` function below (they
//! must compile), and every SQL text the guide shows is asserted by a
//! `#[test]` that needs no database: statements with a `render()` are
//! rendered; the others (inserts, `store()`, `update_by_pk`, …) are run
//! against a context whose server doesn't exist, and a `QueryObserver`
//! records the SQL they tried to send. When the guide changes, change this
//! file with it.
//!
//! `database_round_trip` also runs the snippets' behavior against a real
//! server when `ROOQ_TEST_DATABASE_URL` names one (it is skipped otherwise).

#![allow(clippy::all, dead_code, unused_variables, unused_imports, unused_mut)]

use std::sync::{Arc, Mutex};

use rooq::prelude::*;
use rooq_doc_schema::*;

/// Records the SQL of every statement a context runs (or tries to).
#[derive(Default)]
struct Capture(Mutex<Vec<String>>);

impl rooq::QueryObserver for Capture {
    fn on_query(&self, event: &rooq::QueryEvent<'_>) {
        self.0.lock().unwrap().push(event.sql.to_string());
    }
}

impl Capture {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// A context on a server that doesn't exist: every statement fails to
/// connect, after the observer has seen its SQL.
fn capturing_ctx() -> (DslContext, Arc<Capture>) {
    let capture = Arc::new(Capture::default());
    let ctx = DslContext::connect("postgres://postgres@127.0.0.1:1/none")
        .unwrap()
        .with_observer(capture.clone());
    (ctx, capture)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn sample_book() -> Book {
    Book {
        id: 42,
        isbn: "978-0-441-17271-9".into(),
        title: "Dune".into(),
        author_id: Some(7),
        price: Decimal::new(1999, 2),
        status: BookStatus::Draft,
        tags: vec![],
        version: 3,
        created_at: DateTime::<Utc>::UNIX_EPOCH,
        author: Rel::default(),
        genres: Rel::default(),
    }
}

fn new_dune() -> NewBook {
    NewBook {
        isbn: "978-0-441-17271-9".into(),
        title: "Dune".into(),
        author_id: Some(7),
        price: Decimal::new(1999, 2).into(),
        status: Defaultable::Default,
        tags: vec!["sci-fi".to_string()].into(),
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    }
}

// ---- Inserting ------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_1(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn sql_insert_new() {
    let (ctx, capture) = capturing_ctx();
    let r = runtime().block_on(ctx.insert_new(new_dune()));
    assert!(r.is_err());
    assert_eq!(
        capture.take(),
        [r#"INSERT INTO public.books (isbn, title, author_id, price, status, tags, version, created_at) VALUES ($1, $2, $3, $4, DEFAULT, $5, DEFAULT, DEFAULT) RETURNING id, isbn, title, author_id, price, status, tags, version, created_at"#]
    );
}

/// The generated insert and patch shapes, field by field: the exhaustive
/// patterns fail to compile if a field is added or removed.
fn generated_shapes(new: NewBook, patch: BookPatch) {
    let NewBook { isbn, title, author_id, price, status, tags, version, created_at } = new;
    let _: (String, String, Option<i64>) = (isbn, title, author_id);
    let _: (Defaultable<Decimal>, Defaultable<BookStatus>, Defaultable<Vec<String>>) =
        (price, status, tags);
    let _: (Defaultable<i32>, Defaultable<DateTime<Utc>>) = (version, created_at);

    let BookPatch { isbn, title, author_id, price, status, tags, created_at } = patch;
    let _: (Option<String>, Option<String>, Option<Option<i64>>) = (isbn, title, author_id);
    let _: (Option<Decimal>, Option<BookStatus>, Option<Vec<String>>, Option<DateTime<Utc>>) =
        (price, status, tags, created_at);
}

#[allow(dead_code)]
async fn snippet_2(ctx: DslContext, author_id: i64) -> rooq::Result<()> {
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
    Ok(())
}

// ---- Records ----------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_3(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    println!("{} costs {}", book.title, book.price); // fields read through Deref

    book.set_status(BookStatus::Published)
        .set_price(Decimal::new(1499, 2));
    assert_eq!(book.changed_columns(), ["price", "status"]);

    let written = book.store().await?; // 1; 0 when nothing changed
    assert!(book.changed_columns().is_empty());
    println!("now at version {}", book.version); // values come back from RETURNING
    Ok(())
}

#[test]
fn sql_store() {
    let (ctx, capture) = capturing_ctx();
    let mut book = BookRecord::from(rooq::RecordState::new(sample_book(), ctx.clone()));
    book.set_status(BookStatus::Published).set_price(Decimal::new(1499, 2));
    assert_eq!(book.changed_columns(), ["price", "status"]);
    let rt = runtime();
    assert!(rt.block_on(book.store()).is_err());
    assert_eq!(
        capture.take(),
        [r#"UPDATE public.books SET price = $1, status = $2, version = version + 1 WHERE id = $3 AND version = $4 RETURNING id, isbn, title, author_id, price, status, tags, version, created_at"#]
    );
    assert!(rt.block_on(book.delete()).is_err());
    assert_eq!(capture.take(), [r#"DELETE FROM public.books WHERE id = $1 AND version = $2"#]);
}

#[allow(dead_code)]
async fn snippet_4(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_5(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    book.set_price(Decimal::ZERO);
    book.refresh().await?; // reloads the row, drops the pending change
    book.delete().await?; // DELETE … WHERE id = $1 AND version = $2
    Ok(())
}

// ---- Updates and deletes -------------------------------------------------------

#[allow(dead_code)]
async fn snippet_6(ctx: DslContext) -> rooq::Result<()> {
    let cutoff: DateTime<Utc> = "2016-01-01T00:00:00Z".parse().unwrap();
    let n: u64 = ctx
        .update(BOOK)
        .set(BOOK.status, BookStatus::OutOfPrint)
        .set(BOOK.title, upper(BOOK.title)) // a value or a same-typed expression
        .where_(BOOK.created_at.lt(cutoff) & BOOK.status.ne(BookStatus::OutOfPrint))
        .execute()
        .await?;
    Ok(())
}

#[test]
fn render_update() {
    let (ctx, _) = capturing_ctx();
    let cutoff: DateTime<Utc> = "2016-01-01T00:00:00Z".parse().unwrap();
    let (sql, binds) = ctx
        .update(BOOK)
        .set(BOOK.status, BookStatus::OutOfPrint)
        .set(BOOK.title, upper(BOOK.title))
        .where_(BOOK.created_at.lt(cutoff) & BOOK.status.ne(BookStatus::OutOfPrint))
        .render()
        .unwrap();
    assert_eq!(
        sql,
        r#"UPDATE public.books SET status = $1, title = upper(books.title) WHERE (books.created_at < $2 AND books.status <> $3)"#
    );
    assert_eq!(binds.len(), 3);
}

#[allow(dead_code)]
async fn snippet_7(ctx: DslContext) -> rooq::Result<()> {
    use rooq::dsl::select;

    // Paths aren't allowed in UPDATE and DELETE: use a subquery.
    let n = ctx
        .update(BOOK)
        .set(BOOK.status, BookStatus::OutOfPrint)
        .where_(BOOK.author_id.in_query(select(AUTHOR.id).from(AUTHOR).where_(AUTHOR.email.is_null())))
        .execute()
        .await?;
    Ok(())
}

#[test]
fn render_update_subquery_and_path_error() {
    use rooq::dsl::select;
    let (ctx, _) = capturing_ctx();
    let (sql, _) = ctx
        .update(BOOK)
        .set(BOOK.status, BookStatus::OutOfPrint)
        .where_(BOOK.author_id.in_query(select(AUTHOR.id).from(AUTHOR).where_(AUTHOR.email.is_null())))
        .render()
        .unwrap();
    assert_eq!(
        sql,
        r#"UPDATE public.books SET status = $1 WHERE books.author_id IN (SELECT authors.id FROM public.authors WHERE authors.email IS NULL)"#
    );
    let err = ctx
        .update(BOOK)
        .set(BOOK.status, BookStatus::OutOfPrint)
        .where_(BOOK.author().email.is_null())
        .render()
        .unwrap_err();
    assert!(matches!(err, rooq::Error::Unsupported(_)), "{err:?}");
}

#[allow(dead_code)]
async fn snippet_8(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn sql_update_by_pk() {
    let (ctx, capture) = capturing_ctx();
    let patch = BookPatch {
        price: Some(Decimal::new(999, 2)),
        author_id: Some(None),
        ..Default::default()
    };
    assert!(runtime().block_on(ctx.update_by_pk(42, &patch)).is_err());
    assert_eq!(
        capture.take(),
        [r#"UPDATE public.books SET author_id = $1, price = $2, version = version + 1 WHERE id = $3"#]
    );
}

#[allow(dead_code)]
async fn snippet_9(ctx: DslContext) -> rooq::Result<()> {
    let removed: u64 = ctx.delete_by_pk(BOOK, 42).await?;
    let purged: u64 = ctx
        .delete_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft) & BOOK.author_id.is_null())
        .execute()
        .await?;
    Ok(())
}

#[test]
fn render_delete() {
    let (ctx, capture) = capturing_ctx();
    let (sql, _) = ctx
        .delete_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft) & BOOK.author_id.is_null())
        .render()
        .unwrap();
    assert_eq!(
        sql,
        r#"DELETE FROM public.books WHERE (books.status = $1 AND books.author_id IS NULL)"#
    );
    assert!(runtime().block_on(ctx.delete_by_pk(BOOK, 42)).is_err());
    assert_eq!(capture.take(), [r#"DELETE FROM public.books WHERE id = $1"#]);
}

// ---- Upsert ---------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_10(ctx: DslContext, incoming: Vec<NewBook>) -> rooq::Result<()> {
    // Insert, or update the existing row with the same ISBN.
    let saved: Vec<BookRecord> = ctx.upsert(incoming).on(BOOK.isbn).execute().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_11(ctx: DslContext, incoming: Vec<NewBook>, more: Vec<NewBook>) -> rooq::Result<()> {
    // Update only some columns on conflict.
    let saved = ctx
        .upsert(incoming)
        .on(BOOK.isbn)
        .update_only((BOOK.title, BOOK.price))
        .execute()
        .await?;

    // Keep existing rows untouched; only new rows are returned.
    let inserted = ctx.upsert(more).on(BOOK.isbn).do_nothing().execute().await?;
    Ok(())
}

#[test]
fn render_upsert_clauses() {
    let (ctx, _) = capturing_ctx();
    assert_eq!(
        ctx.upsert(vec![new_dune()]).on(BOOK.isbn).conflict_clause().unwrap(),
        "ON CONFLICT (isbn) DO UPDATE SET title = EXCLUDED.title, author_id = EXCLUDED.author_id, price = EXCLUDED.price, status = EXCLUDED.status, tags = EXCLUDED.tags, created_at = EXCLUDED.created_at, version = books.version + 1"
    );
    assert_eq!(
        ctx.upsert(vec![new_dune()])
            .on(BOOK.isbn)
            .update_only((BOOK.title, BOOK.price))
            .conflict_clause()
            .unwrap(),
        "ON CONFLICT (isbn) DO UPDATE SET title = EXCLUDED.title, price = EXCLUDED.price, version = books.version + 1"
    );
    assert_eq!(
        ctx.upsert(vec![new_dune()]).on(BOOK.isbn).do_nothing().conflict_clause().unwrap(),
        "ON CONFLICT (isbn) DO NOTHING"
    );
    // Not a unique key: refused before anything is sent.
    let err = ctx.upsert(vec![new_dune()]).on(BOOK.title).conflict_clause().unwrap_err();
    assert!(matches!(err, rooq::Error::Unsupported(_)), "{err:?}");
}

// ---- Relations ------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_12(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 42).await?;
    book.genres()
        .add(Genre::reference(3))
        .remove(Genre::reference(5));
    book.set_price(Decimal::new(1299, 2));
    book.store().await?; // the row and the link changes, in one transaction

    book.genres().set([Genre::reference(1), Genre::reference(2)]); // replace the whole set
    book.store().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_13(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_14(ctx: DslContext) -> rooq::Result<()> {
    // `Author::books` is a one-to-many through the nullable `books.author_id`:
    // removing a book from the collection sets its author_id to NULL.
    let mut author = ctx.fetch_by_pk(AUTHOR, 7).await?;
    author.books().remove(Book::reference(42));
    author.store().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_15(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_16(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

// ---- Transactions ---------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_17(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_18(ctx: DslContext) -> rooq::Result<()> {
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
}

#[allow(dead_code)]
async fn snippet_19(ctx: DslContext) -> rooq::Result<()> {
    use rooq::RetryPolicy;

    // Runs the whole closure again on serialization failures and deadlocks.
    ctx.transaction_retry(RetryPolicy::default(), async |tx: DslContext| {
        let mut book = tx.fetch_for_update(BOOK, 42).await?;
        book.set_price(book.price + Decimal::ONE);
        book.store().await?;
        Ok(())
    })
    .await
}

// ---- Errors ---------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_20(ctx: DslContext, new: NewBook) -> rooq::Result<Option<BookRecord>> {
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
}

#[allow(dead_code)]
async fn snippet_21(ctx: DslContext) -> rooq::Result<()> {
    use rooq::Error;

    match ctx.fetch_by_pk(BOOK, 42).await {
        Ok(book) => println!("{}", book.title),
        Err(Error::NotFound { table }) => println!("no row in {table}"),
        Err(e) => return Err(e),
    }
    Ok(())
}

#[test]
fn constraint_names() {
    assert_eq!(Book::ISBN_KEY, "books_isbn_key");
    assert_eq!(Book::AUTHOR_ID_FKEY, "books_author_id_fkey");
    assert_eq!(Author::EMAIL_KEY, "authors_email_key");
}

// ---- Against a database ---------------------------------------------------------

#[test]
fn database_round_trip() {
    if std::env::var("ROOQ_TEST_DATABASE_URL").is_err() {
        eprintln!("skipped: set ROOQ_TEST_DATABASE_URL to run the database checks");
        return;
    }
    runtime().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = db.ctx.clone();
        let author = ctx
            .insert_new(NewAuthor { name: "Frank Herbert".into(), email: None })
            .await
            .unwrap();
        for name in ["Fantasy", "Classic", "Horror", "Science fiction"] {
            ctx.insert_new(NewGenre { name: name.into() }).await.unwrap();
        }

        // Defaults come back filled in.
        let mut dune = new_dune();
        dune.author_id = Some(author.id);
        let mut book = ctx.insert_new(dune).await.unwrap();
        assert_eq!((book.status, book.version), (BookStatus::Draft, 0));

        // Unique violation and missing reference.
        let mut dup = new_dune();
        dup.author_id = Some(author.id);
        let err = ctx.insert_new(dup).await.err().unwrap();
        assert!(err.is_unique_violation(Book::ISBN_KEY), "{err:?}");
        let mut orphan = new_dune();
        orphan.isbn = "978-0-000-00000-1".into();
        orphan.author_id = Some(999);
        match ctx.insert_new(orphan).await {
            Err(rooq::Error::ReferenceNotFound { entity, constraint, .. }) => {
                assert_eq!((entity.as_str(), constraint.as_str()), ("Author", Book::AUTHOR_ID_FKEY));
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("inserted"),
        }

        // store() and optimistic locking.
        let id = book.id;
        book.set_status(BookStatus::Published).set_price(Decimal::new(1499, 2));
        assert_eq!(book.store().await.unwrap(), 1);
        assert_eq!(book.version, 1);
        assert_eq!(book.store().await.unwrap(), 0);
        let mut stale = ctx.fetch_by_pk(BOOK, id).await.unwrap();
        book.set_title("Dune (Deluxe Edition)");
        book.store().await.unwrap();
        stale.set_price(Decimal::ZERO);
        assert!(matches!(stale.store().await, Err(rooq::Error::StaleRecord { .. })));
        stale.refresh().await.unwrap();
        assert_eq!(stale.title, "Dune (Deluxe Edition)");

        // update_by_pk bumps the version, DSL updates don't.
        let n = ctx
            .update_by_pk(id, &BookPatch { price: Some(Decimal::new(999, 2)), ..Default::default() })
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(ctx.fetch_by_pk(BOOK, id).await.unwrap().version, 3);
        ctx.update(BOOK).set(BOOK.title, upper(BOOK.title)).where_(BOOK.id.eq(id)).execute().await.unwrap();
        let reread = ctx.fetch_by_pk(BOOK, id).await.unwrap();
        assert_eq!((reread.title.as_str(), reread.version), ("DUNE (DELUXE EDITION)", 3));

        // Upsert: update on conflict, do nothing.
        let mut again = new_dune();
        again.title = "Dune".into();
        let saved = ctx.upsert(vec![again]).on(BOOK.isbn).update_only((BOOK.title, BOOK.price)).execute().await.unwrap();
        assert_eq!((saved[0].id, saved[0].title.as_str(), saved[0].version), (id, "Dune", 4));
        let none = ctx.upsert(vec![new_dune()]).on(BOOK.isbn).do_nothing().execute().await.unwrap();
        assert!(none.is_empty());

        // Links on a record, by key, and save().relations(…).
        let mut book = ctx.fetch_by_pk(BOOK, id).await.unwrap();
        book.genres().add(Genre::reference(1)).add(Genre::reference(3));
        book.store().await.unwrap();
        ctx.link(Book::genres, Book::reference(id), [Genre::reference(2)]).await.unwrap();
        let mut loaded: Book = ctx
            .select_from(BOOK)
            .where_(BOOK.id.eq(id))
            .load(Book::genres)
            .fetch_into()
            .await
            .unwrap()
            .remove(0);
        assert_eq!(loaded.genres.get().unwrap().len(), 3);
        loaded.genres.get_mut().unwrap().retain(|g| g.name != "Horror");
        ctx.save(&loaded).relations(Book::genres).await.unwrap();
        let names: Vec<String> =
            ctx.select(BOOK.genres().name).from(BOOK).where_(BOOK.id.eq(id)).fetch().await.unwrap()
                .into_iter().flatten().collect();
        assert_eq!(names.len(), 2);
        assert!(!names.contains(&"Horror".to_string()));
        // save() doesn't update the struct's version: a second save is stale.
        assert!(matches!(ctx.save(&loaded).await, Err(rooq::Error::StaleRecord { .. })));

        // One-to-many remove sets the FK to NULL.
        let mut a = ctx.fetch_by_pk(AUTHOR, author.id).await.unwrap();
        a.books().remove(Book::reference(id));
        a.store().await.unwrap();
        assert_eq!(ctx.fetch_by_pk(BOOK, id).await.unwrap().author_id, None);

        // insert with links and children.
        let mut second = new_dune();
        second.isbn = "978-0-000-00000-2".into();
        second.author_id = None;
        let linked = ctx
            .insert(second)
            .link(Book::genres, [Genre::reference(1), Genre::reference(4)])
            .returning_record()
            .await
            .unwrap();
        let mut child = new_dune();
        child.isbn = "978-0-000-00000-3".into();
        let herbert2 = ctx
            .insert(NewAuthor { name: "Brian Herbert".into(), email: None })
            .with_children(Author::books, vec![child])
            .await
            .unwrap();
        let kids: Vec<Option<i64>> = ctx
            .select(BOOK.author_id)
            .from(BOOK)
            .where_(BOOK.isbn.eq("978-0-000-00000-3"))
            .fetch()
            .await
            .unwrap();
        assert_eq!(kids, [Some(herbert2.id)]);

        // Transactions: rollback on Err, savepoints.
        let r: rooq::Result<()> = ctx
            .transaction(async |tx: DslContext| {
                tx.update(BOOK).set(BOOK.title, "Gone").where_(BOOK.id.eq(id)).execute().await?;
                Err(rooq::Error::Unsupported("abort".into()))
            })
            .await;
        assert!(r.is_err());
        assert_eq!(ctx.fetch_by_pk(BOOK, id).await.unwrap().title, "Dune");
        snippet_18(ctx.clone()).await.unwrap();
        let before = ctx.fetch_by_pk(BOOK, id).await.unwrap().price;
        ctx.transaction_retry(rooq::RetryPolicy::default(), async |tx: DslContext| {
            let mut book = tx.fetch_for_update(BOOK, id).await?;
            book.set_price(book.price + Decimal::ONE);
            book.store().await?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(ctx.fetch_by_pk(BOOK, id).await.unwrap().price, before + Decimal::ONE);

        // Records: delete with the version, NotFound afterwards.
        let mut gone = ctx.fetch_by_pk(BOOK, id).await.unwrap();
        assert_eq!(gone.delete().await.unwrap(), 1);
        assert!(matches!(ctx.fetch_by_pk(BOOK, id).await, Err(rooq::Error::NotFound { .. })));
        drop(ctx);
        db.drop().await.unwrap();
    });
}

// ---- The short form: new, setters and save ----------------------------------------

#[allow(dead_code)]
async fn snippet_new_and_save(ctx: DslContext) -> rooq::Result<()> {
    let mut book = Book::builder()
        .isbn("978-0-441-17271-9")
        .title("Dune")
        .author_id(Some(7))
        .status(BookStatus::Published)
        .save(&ctx)
        .await?;

    book.set_price(Decimal::new(1599, 2)).set_title("Dune (1965)").save().await?;
    book.delete().await?;
    Ok(())
}
