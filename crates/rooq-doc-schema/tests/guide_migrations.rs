//! Compile checks for the Rust snippets in `docs/migrations.md`.
//!
//! The `workflow` test also replays the guide's `migrate diff` walkthrough
//! when `ROOQ_TEST_DATABASE_URL` names a server where databases may be
//! created; set `ROOQ_GUIDE_SHOW=1` to print the generated files.

#![allow(dead_code, unused_imports)]

use rooq::prelude::*;
use rooq_doc_schema::*;

// --- The migration binary -------------------------------------------------

// src/bin/rooq.rs
fn bin_main() {
    rooq::cli::run::<rooq_doc_schema::AppSchema>();
}

// --- Renames and backfills --------------------------------------------------

mod renames {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "writers", renamed_from = "authors")]
    pub struct Writer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(renamed_from = "name")]
        pub full_name: String,
    }

    #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
    #[rooq(name = "book_status", rename_all = "snake_case")]
    pub enum BookStatus {
        Draft,
        Published,
        #[rooq(renamed_from = "out_of_print")]
        Retired,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        types      = [BookStatus];
        entities   = [Writer];
    }
}

mod backfill {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "books")]
    pub struct Book {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
        #[rooq(backfill = "'en'")]
        pub language: String,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        entities   = [Book];
    }
}

// --- Runtime verification ---------------------------------------------------

async fn snippet_verify(ctx: DslContext) -> rooq::Result<()> {
    let report = ctx.verify_schema::<AppSchema>(VerifyMode::Compatible).await?;
    for warning in &report.warnings {
        eprintln!("schema warning: {warning}");
    }
    if !report.is_ok() {
        panic!("the database doesn't match the entities:\n{report}");
    }
    Ok(())
}

async fn snippet_verify_or_fail(ctx: DslContext) -> rooq::Result<()> {
    ctx.verify_schema_or_fail::<AppSchema>(VerifyMode::Strict).await?;
    Ok(())
}

// --- Test helpers -----------------------------------------------------------

async fn snippet_fresh_db() -> rooq::Result<()> {
    let db = rooq::dev::fresh_db::<AppSchema>().await?;
    let titles: Vec<String> = db.ctx.select(BOOK.title).from(BOOK).fetch().await?;
    assert!(titles.is_empty());
    db.drop().await?;
    Ok(())
}

fn snippet_run_with_args() {
    let code = rooq::cli::run_with_args::<AppSchema, _, _>([
        "rooq",
        "--migrations-dir",
        "migrations",
        "migrate",
        "check",
    ]);
    assert_eq!(code, 0, "entities and migrations disagree");
}

fn snippet_lint() {
    let sql = std::fs::read_to_string("migrations/20260101000000_add_index.up.sql").unwrap();
    for f in rooq::migrate::lint::lint_sql_with_model(&sql, &AppSchema::model()) {
        println!("line {}: {} ({})", f.line, f.message, f.lint);
    }
}

#[test]
fn lint_examples() {
    let f = rooq::migrate::lint::lint_sql("CREATE INDEX books_title_idx ON books (title);");
    assert_eq!(f[0].lint, "missing-concurrently");
    let ok = "-- rooq:allow(missing-concurrently) reason: books has 200 rows\n\
              CREATE INDEX books_title_idx ON books (title);";
    assert!(rooq::migrate::lint::lint_sql(ok).is_empty());
}

#[test]
fn schema_print_works_offline() {
    let ddl = rooq::schema::ddl::render_schema(&AppSchema::model(), false);
    assert!(ddl.contains("CREATE TABLE public.books ("));
    assert!(ddl.contains("CREATE TYPE public.book_status AS ENUM"));
    if std::env::var_os("ROOQ_GUIDE_SHOW").is_some() {
        println!("{ddl}");
    }
    // Renamed entities still build a model.
    let _ = renames::AppSchema::model();
    let _ = backfill::AppSchema::model();
}

// --- The guide's walkthrough, against a real server --------------------------

/// Version 2 of the example schema: a publisher per book, an archived status,
/// a unique author name and a wider price.
mod v2 {
    use rooq::prelude::*;

    #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
    #[rooq(name = "book_status", rename_all = "snake_case")]
    pub enum BookStatus {
        Draft,
        Published,
        Archived,
        OutOfPrint,
    }

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "publishers")]
    pub struct Publisher {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub name: String,
    }

    /// `authors`: one author has many books.
    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "authors")]
    pub struct Author {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique)]
        pub name: String,
    }

    /// `books`: belongs to an author (nullable FK), has genres through `book_genres`.
    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "books")]
    #[rooq(index(columns(author_id)))]
    #[rooq(check(name = "books_price_non_negative", sql = "price >= 0"))]
    pub struct Book {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique, len = 17)]
        pub isbn: String,
        pub title: String,
        #[rooq(references = Author, on_delete = "set null")]
        pub author_id: Option<i64>,
        #[rooq(numeric(12, 2), default = "0")]
        pub price: Decimal,
        #[rooq(default = "'draft'")]
        pub status: BookStatus,
        #[rooq(default = "'{}'")]
        pub tags: Vec<String>,
        #[rooq(version)]
        pub version: i32,
        #[rooq(default = "now()")]
        pub created_at: DateTime<Utc>,
        #[rooq(references = Publisher, index)]
        pub publisher_id: i64,
    }

    /// `genres`: many-to-many with books.
    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "genres")]
    pub struct Genre {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique)]
        pub name: String,
    }

    // The doc schema's junction table, declared explicitly.
    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "book_genres", primary_key(book_id, genre_id))]
    pub struct BookGenre {
        #[rooq(references = Book, on_delete = "cascade")]
        pub book_id: i64,
        #[rooq(references = Genre, on_delete = "cascade", index)]
        pub genre_id: i64,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        types      = [BookStatus];
        entities   = [Publisher, Author, Book, Genre, BookGenre];
    }
}

#[test]
fn workflow() {
    let Ok(admin) = std::env::var("ROOQ_TEST_DATABASE_URL") else {
        eprintln!("ROOQ_TEST_DATABASE_URL not set; skipping");
        return;
    };
    let dir = std::env::temp_dir().join(format!("rooq_guide_migrations_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let run = |v2: bool, args: &[&str]| {
        let mut all = vec![
            "rooq".to_string(),
            "--migrations-dir".into(),
            dir.display().to_string(),
            "--shadow-database-url".into(),
            admin.clone(),
        ];
        all.extend(args.iter().map(|s| s.to_string()));
        if v2 {
            rooq::cli::run_with_args::<v2::AppSchema, _, _>(all)
        } else {
            rooq::cli::run_with_args::<AppSchema, _, _>(all)
        }
    };
    assert_eq!(run(false, &["migrate", "diff", "--name", "init"]), 0);
    assert_eq!(run(false, &["migrate", "check"]), 0);
    assert_eq!(run(true, &["migrate", "check"]), 1);
    assert_eq!(run(true, &["migrate", "diff", "--name", "book_publisher"]), 0);
    assert_eq!(run(true, &["migrate", "lint", "--all"]), 1);
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    if std::env::var_os("ROOQ_GUIDE_SHOW").is_some() {
        for p in &names {
            println!("==== {}\n{}", p.file_name().unwrap().to_string_lossy(), std::fs::read_to_string(p).unwrap());
        }
    }
    assert_eq!(names.len(), 6, "{names:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

// --- The SQL shown for renames and backfills ---------------------------------

mod backfill_v1 {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "books")]
    pub struct Book {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        entities   = [Book];
    }
}

#[test]
fn rename_and_backfill_sql() {
    use rooq::schema::{DiffOptions, Plan, RenameHints, diff, rename_steps};

    let hints = RenameHints::from_model(&renames::AppSchema::model());
    let steps = rename_steps(&AppSchema::model(), &hints);
    let sql: Vec<&str> = steps.iter().map(|s| s.sql.as_str()).collect();
    if std::env::var_os("ROOQ_GUIDE_SHOW").is_some() {
        println!("{}", sql.join("\n"));
    }
    assert_eq!(
        sql,
        [
            "ALTER TYPE public.book_status RENAME VALUE 'out_of_print' TO 'retired';",
            "ALTER TABLE public.authors RENAME TO writers;",
            "ALTER TABLE public.writers RENAME COLUMN name TO full_name;",
        ]
    );

    let old = backfill_v1::AppSchema::model();
    let new = backfill::AppSchema::model();
    let plan = diff(&old, &new, Some(&new), &DiffOptions { pg_version: 18, allow_destructive: false });
    let text = Plan::render_steps(&plan.main);
    if std::env::var_os("ROOQ_GUIDE_SHOW").is_some() {
        println!("{text}");
    }
    assert!(text.contains("ALTER TABLE public.books ADD COLUMN language text;"), "{text}");
    assert!(text.contains("UPDATE public.books SET language = 'en' WHERE language IS NULL;"), "{text}");
    assert!(text.contains("ALTER TABLE public.books ADD CONSTRAINT books_language_not_null NOT NULL language NOT VALID;"), "{text}");
    assert!(text.contains("ALTER TABLE public.books VALIDATE CONSTRAINT books_language_not_null;"), "{text}");
}
