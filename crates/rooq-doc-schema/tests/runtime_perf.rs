//! The runtime's round-trip and caching behavior against a real server:
//! pipelined settings, `unnest` batch inserts, the pool's checkout timeout and
//! the statement cache limit.
//!
//! Skipped unless `ROOQ_TEST_DATABASE_URL` names a server.

use std::time::{Duration, Instant};

use rooq::prelude::*;
use rooq::{ConnectOptions, Metrics};
use rooq_doc_schema::*;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().unwrap()
}

fn enabled() -> bool {
    let on = std::env::var("ROOQ_TEST_DATABASE_URL").is_ok();
    if !on {
        eprintln!("skipped: set ROOQ_TEST_DATABASE_URL to run the database checks");
    }
    on
}

fn book(isbn: String, status: Defaultable<BookStatus>, tags: Defaultable<Vec<String>>) -> NewBook {
    NewBook {
        title: format!("Book {isbn}"),
        isbn,
        author_id: None,
        price: Decimal::new(1999, 2).into(),
        status,
        tags,
        version: Defaultable::Default,
        created_at: Defaultable::Default,
    }
}

/// A context on its own one-connection pool, so every statement shares one
/// server session.
fn single(ctx: &DslContext, options: ConnectOptions) -> DslContext {
    DslContext::connect_with(ctx.database_url().unwrap(), options.max_size(1)).unwrap()
}

#[test]
fn settings_apply_to_their_statement_only() {
    if !enabled() {
        return;
    }
    runtime().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = single(&db.ctx, ConnectOptions::new());
        let actor = ctx.with_setting("app.actor", "alice").with_setting("app.tenant_id", "t1");

        // Both settings reach the statement.
        let rows = actor
            .query("SELECT current_setting('app.actor', true), current_setting('app.tenant_id', true)", &[])
            .await
            .unwrap();
        assert_eq!(rows[0].get::<_, Option<String>>(0).as_deref(), Some("alice"));
        assert_eq!(rows[0].get::<_, Option<String>>(1).as_deref(), Some("t1"));

        // They were transaction-local: the same session doesn't keep them.
        let rows = ctx.query("SELECT current_setting('app.actor', true)", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, Option<String>>(0).unwrap_or_default(), "");

        // A write with settings commits.
        let n = actor
            .execute("INSERT INTO genres (name) VALUES ($1)", &[&"Pipelined"])
            .await
            .unwrap();
        assert_eq!(n, 1);
        let rows = ctx.query("SELECT count(*) FROM genres WHERE name = 'Pipelined'", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 1);

        // A failing statement reports its own error, and the session is left
        // idle (not in an aborted transaction).
        let e = actor.query("SELECT * FROM no_such_table", &[]).await.unwrap_err();
        assert_eq!(e.sqlstate(), Some("42P01"));
        let e = actor
            .execute("INSERT INTO genres (name) VALUES ($1)", &[&"Pipelined"])
            .await
            .unwrap_err();
        assert_eq!(e.sqlstate(), Some("23505"));
        let rows = ctx.query("SELECT 1", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i32>(0), 1);
        let rows = ctx.query("SELECT count(*) FROM genres WHERE name = 'Pipelined'", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i64>(0), 1, "the failed insert was rolled back");

        // A refused setting reports the setting's error, not the statement's
        // "current transaction is aborted".
        let bad = ctx.with_setting("not a valid name", "x");
        let e = bad.query("SELECT 1", &[]).await.unwrap_err();
        assert_ne!(e.sqlstate(), Some("25P02"), "{e:?}");
        assert!(e.sqlstate().is_some(), "{e:?}");
        let rows = ctx.query("SELECT 1", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i32>(0), 1);

        // Transactions start with their settings, pipelined with BEGIN.
        let seen: String = actor
            .transaction(async |tx: DslContext| {
                let rows = tx.query("SELECT current_setting('app.actor')", &[]).await?;
                Ok(rows[0].get(0))
            })
            .await
            .unwrap();
        assert_eq!(seen, "alice");
        let e = bad
            .transaction(async |tx: DslContext| {
                tx.query("SELECT 1", &[]).await?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert_ne!(e.sqlstate(), Some("25P02"), "{e:?}");
        let rows = ctx.query("SELECT 1", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, i32>(0), 1);

        db.drop().await.unwrap();
    });
}

#[test]
fn batch_inserts_use_one_statement_for_every_size() {
    if !enabled() {
        return;
    }
    runtime().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let metrics = Metrics::new();
        let ctx = single(&db.ctx, ConnectOptions::new()).with_observer(metrics.clone());

        // Sizes 2..=30: one prepared statement in all.
        let mut isbn = 0;
        for size in 2..=30 {
            let rows: Vec<NewBook> = (0..size)
                .map(|_| {
                    isbn += 1;
                    book(format!("isbn-{isbn:05}"), Defaultable::Default, Defaultable::Default)
                })
                .collect();
            let expected: Vec<String> = rows.iter().map(|b| b.isbn.clone()).collect();
            let books = ctx.insert_all(rows).await.unwrap();
            // Returned in input order, with server defaults filled in.
            let got: Vec<String> = books.iter().map(|b| b.isbn.clone()).collect();
            assert_eq!(got, expected);
            assert!(books.iter().all(|b| b.status == BookStatus::Draft && b.version == books[0].version), "{:?}", books.iter().map(|b| (b.status, b.version)).collect::<Vec<_>>());
        }
        let (_, misses) = metrics.statement_cache();
        assert_eq!(misses, 1, "one statement for every batch size");

        // Values in every row, including an enum and a NULL foreign key.
        let rows = vec![
            book("isbn-a".into(), BookStatus::Published.into(), Defaultable::Default),
            book("isbn-b".into(), BookStatus::OutOfPrint.into(), Defaultable::Default),
        ];
        let books = ctx.insert_all(rows).await.unwrap();
        assert_eq!(books[0].status, BookStatus::Published);
        assert_eq!(books[1].status, BookStatus::OutOfPrint);
        assert_eq!(books[1].author_id, None);
        assert_eq!(books[0].price, Decimal::new(1999, 2));

        // DEFAULT in some rows only, and an array column: VALUES still works.
        let rows = vec![
            book("isbn-c".into(), BookStatus::Published.into(), Defaultable::Default),
            book("isbn-d".into(), Defaultable::Default, vec!["x".to_string()].into()),
        ];
        let books = ctx.insert_all(rows).await.unwrap();
        assert_eq!(books[0].status, BookStatus::Published);
        assert_eq!(books[1].status, BookStatus::Draft);
        assert_eq!(books[1].tags, vec!["x".to_string()]);

        // Length limits are enforced as on a single insert, not truncated
        // by the array cast (isbn is varchar(17)).
        let long = vec![
            book("isbn-f".into(), Defaultable::Default, Defaultable::Default),
            book("978-0-441-17271-9-EXTRA".into(), Defaultable::Default, Defaultable::Default),
        ];
        let e = ctx.insert_all(long).await.err().expect("a value too long");
        assert_eq!(e.sqlstate(), Some("22001"), "{e:?}");

        // Constraint errors still come back from a batch.
        let dup = vec![
            book("isbn-e".into(), Defaultable::Default, Defaultable::Default),
            book("isbn-e".into(), Defaultable::Default, Defaultable::Default),
        ];
        let e = ctx.insert_all(dup).await.err().expect("a unique violation");
        assert_eq!(e.sqlstate(), Some("23505"));

        db.drop().await.unwrap();
    });
}

#[test]
fn checkouts_time_out_instead_of_hanging() {
    if !enabled() {
        return;
    }
    runtime().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = single(&db.ctx, ConnectOptions::new().wait_timeout(Some(Duration::from_millis(200))));
        let held = ctx.pool().unwrap().get().await.unwrap();
        let start = Instant::now();
        let e = ctx.query("SELECT 1", &[]).await.unwrap_err();
        assert!(matches!(e, rooq::Error::Pool(_)), "{e:?}");
        assert!(e.is_retryable());
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(held);
        ctx.query("SELECT 1", &[]).await.unwrap();
        db.drop().await.unwrap();
    });
}

#[test]
fn statement_cache_stays_within_its_limit() {
    if !enabled() {
        return;
    }
    runtime().block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = single(&db.ctx, ConnectOptions::new().statement_cache(5));
        for i in 0..40 {
            let rows = ctx.query(&format!("SELECT {i}::int"), &[]).await.unwrap();
            assert_eq!(rows[0].get::<_, i32>(0), i);
        }
        let conn = ctx.pool().unwrap().get().await.unwrap();
        assert!(conn.statement_cache.size() <= 5, "{}", conn.statement_cache.size());
        db.drop().await.unwrap();
    });
}

/// A statement's future lives inside every caller's future, so its size adds
/// up along a call chain: at ~12 KB each, a deep test overflowed its 2 MB
/// thread stack in debug builds (0.0.1-dev.5). Rare paths that hold several
/// futures at once (the pipelined settings transaction) are boxed instead.
#[test]
fn statement_futures_stay_small() {
    const LIMIT: usize = 6 * 1024;
    let ctx = DslContext::connect("postgres://nobody@127.0.0.1:1/none").unwrap();
    let with_settings = ctx.with_setting("app.tenant_id", "t1");
    let sizes = [
        ("query", std::mem::size_of_val(&ctx.query("SELECT 1", &[]))),
        ("execute", std::mem::size_of_val(&ctx.execute("SELECT 1", &[]))),
        ("query with settings", std::mem::size_of_val(&with_settings.query("SELECT 1", &[]))),
        ("fetch_by_pk", std::mem::size_of_val(&ctx.fetch_by_pk(BOOK, 1))),
        ("insert_all", std::mem::size_of_val(&ctx.insert_all(Vec::<NewGenre>::new()))),
        (
            "transaction",
            std::mem::size_of_val(&ctx.transaction(async |tx: DslContext| {
                tx.query("SELECT 1", &[]).await?;
                Ok(())
            })),
        ),
    ];
    for (name, size) in sizes {
        assert!(size <= LIMIT, "the {name} future is {size} bytes (limit {LIMIT})");
    }
}
