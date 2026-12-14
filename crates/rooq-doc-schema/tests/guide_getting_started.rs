//! Compile checks for the snippets of `docs/getting-started.md`.
//!
//! Every Rust block of the guide appears here, so the guide can't drift from
//! the API. Run with `cargo test -p rooq-doc-schema --test guide_getting_started`.

#![allow(dead_code)]

mod app {
    use rooq::prelude::*;

    #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
    #[rooq(name = "book_status", rename_all = "snake_case")]
    pub enum BookStatus {
        Draft,
        Published,
        OutOfPrint,
    }

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "authors")]
    pub struct Author {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub name: String,
        #[rooq(unique)]
        pub email: Option<String>,
    }

    #[derive(Entity, Debug, Clone, PartialEq)]
    #[rooq(table = "books")]
    #[rooq(index(columns(author_id)))]
    pub struct Book {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique, len = 17)]
        pub isbn: String,
        pub title: String,
        #[rooq(references = Author, on_delete = "set null")]
        pub author_id: Option<i64>,
        #[rooq(numeric(10, 2), default = "0")]
        pub price: Decimal,
        #[rooq(default = "'draft'")]
        pub status: BookStatus,
        #[rooq(version)]
        pub version: i32,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        types      = [BookStatus];
        entities   = [Author, Book];
    }
}

use app::*;
use rooq::prelude::*;

/// Stands in for the user's library crate in the guide (`my_app`).
mod my_app {
    pub use super::app::*;
}

// ---- src/bin/rooq.rs ---------------------------------------------------------------------

mod bin_rooq {
    fn main() {
        rooq::cli::run::<super::my_app::AppSchema>();
    }
}

// ---- connecting -----------------------------------------------------------------------------

mod connect {
    use super::my_app::*;
    use rooq::prelude::*;

    #[tokio::main]
    async fn main() -> rooq::Result<()> {
        let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL");
        let ctx = DslContext::connect(&url)?;

        let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;
        println!("{titles:?}");
        Ok(())
    }
}

// ---- first queries --------------------------------------------------------------------------

async fn snippet_queries(ctx: DslContext) -> rooq::Result<()> {
    // One column: a Vec of its Rust type.
    let titles: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .where_(BOOK.price.lt(Decimal::new(20_00, 2)))
        .order_by(BOOK.title.asc())
        .fetch()
        .await?;

    // Several columns: tuples. `BOOK.author()` joins `authors` for you.
    let rows: Vec<(String, Option<String>)> = ctx
        .select((BOOK.title, BOOK.author().name))
        .from(BOOK)
        .fetch()
        .await?;

    // Whole rows: your own struct.
    let drafts: Vec<Book> = ctx
        .select_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft))
        .fetch_into()
        .await?;
    let _ = (titles, rows, drafts);
    Ok(())
}

// ---- insert -----------------------------------------------------------------------------------

async fn snippet_insert(ctx: DslContext) -> rooq::Result<()> {
    let author = ctx
        .insert_new(NewAuthor {
            name: "Frank Herbert".into(),
            email: None,
        })
        .await?;

    let book = ctx
        .insert_new(NewBook {
            isbn: "978-0441013593".into(),
            title: "Dune".into(),
            author_id: Some(author.id),
            price: Decimal::new(9_99, 2).into(),
            status: Defaultable::Default, // the column default, 'draft'
            version: Defaultable::Default,
        })
        .await?;
    println!("inserted book {} (version {})", book.id, book.version);
    Ok(())
}

// ---- update a record ------------------------------------------------------------------------

async fn snippet_update(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 1).await?;
    book.set_status(BookStatus::Published);
    book.set_price(Decimal::new(12_99, 2));
    book.store().await?; // UPDATE books SET status = …, price = … WHERE id = … AND version = …
    Ok(())
}

async fn snippet_stale(ctx: DslContext) -> rooq::Result<()> {
    let mut book = ctx.fetch_by_pk(BOOK, 1).await?;
    book.set_title("Dune (50th anniversary edition)");
    match book.store().await {
        Ok(_) => {}
        Err(rooq::Error::StaleRecord { .. }) => {
            // Someone else stored the row first: reload and retry, or report a conflict.
            book.refresh().await?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

// ---- delete and transactions ----------------------------------------------------------------

async fn snippet_delete(ctx: DslContext) -> rooq::Result<()> {
    ctx.delete_by_pk(BOOK, 1).await?;

    ctx.transaction(async |tx| {
        let author = tx
            .insert_new(NewAuthor { name: "Ursula K. Le Guin".into(), email: None })
            .await?;
        tx.insert_new(NewBook {
            isbn: "978-0441478125".into(),
            title: "The Left Hand of Darkness".into(),
            author_id: Some(author.id),
            price: Defaultable::Default,
            status: Defaultable::Default,
            version: Defaultable::Default,
        })
        .await?;
        Ok(())
    })
    .await?;
    Ok(())
}

// ---- checks of the SQL the guide shows -----------------------------------------------------

#[test]
fn ddl_of_the_first_schema() {
    let ddl = rooq::schema::ddl::render_schema(&<AppSchema as SchemaDef>::model(), true);
    let expected = "\
CREATE TYPE public.book_status AS ENUM ('draft', 'published', 'out_of_print');

CREATE TABLE public.authors (
    id    bigint GENERATED ALWAYS AS IDENTITY,
    name  text NOT NULL,
    email text,
    CONSTRAINT authors_pkey PRIMARY KEY (id),
    CONSTRAINT authors_email_key UNIQUE (email)
);

CREATE TABLE public.books (
    id        bigint GENERATED ALWAYS AS IDENTITY,
    isbn      varchar(17) NOT NULL,
    title     text NOT NULL,
    author_id bigint,
    price     numeric(10,2) NOT NULL DEFAULT 0,
    status    public.book_status NOT NULL DEFAULT 'draft',
    version   integer NOT NULL DEFAULT 0,
    CONSTRAINT books_pkey PRIMARY KEY (id),
    CONSTRAINT books_isbn_key UNIQUE (isbn),
    CONSTRAINT books_author_id_fkey FOREIGN KEY (author_id)
        REFERENCES public.authors (id) ON DELETE SET NULL
);

CREATE INDEX books_author_id_idx ON public.books (author_id);";
    assert_eq!(ddl.trim(), expected, "\n{ddl}");
}

#[test]
fn query_sql() {
    let (sql, _) = rooq::dsl::select(BOOK.title)
        .from(BOOK)
        .where_(BOOK.price.lt(Decimal::new(20_00, 2)))
        .order_by(BOOK.title.asc())
        .render();
    assert_eq!(sql, "SELECT books.title FROM public.books WHERE books.price < $1 ORDER BY books.title");
    let (sql, _) = rooq::dsl::select((BOOK.title, BOOK.author().name)).from(BOOK).render();
    assert_eq!(
        sql,
        "SELECT books.title, books_author.name FROM public.books \
         LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id"
    );
}
