//! The schema behind the examples in Rooq's API documentation and guides.
//! Not published: documentation examples import it with a hidden
//! `use rooq_doc_schema::*;` line.
//!
//! ```text
//! authors 1 ──< books >──< book_genres >── genres
//! ```

use rooq::prelude::*;
use serde::{Deserialize, Serialize};

/// A PostgreSQL enum: `CREATE TYPE book_status AS ENUM ('draft', 'published', 'out_of_print')`.
#[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[rooq(name = "book_status", rename_all = "snake_case")]
pub enum BookStatus {
    Draft,
    Published,
    OutOfPrint,
}

/// `authors`: one author has many books.
#[derive(Entity, Debug, Clone, PartialEq)]
#[rooq(table = "authors")]
pub struct Author {
    #[rooq(primary_key, identity = "always")]
    pub id: i64,
    pub name: String,
    #[rooq(unique)]
    pub email: Option<String>,
    #[rooq(one_to_many(mapped_by = Book::author_id, order_by = "title"))]
    pub books: Rel<Vec<Book>>,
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
    #[rooq(numeric(10, 2), default = "0")]
    pub price: Decimal,
    #[rooq(default = "'draft'")]
    pub status: BookStatus,
    #[rooq(default = "'{}'")]
    pub tags: Vec<String>,
    #[rooq(version)]
    pub version: i32,
    #[rooq(default = "now()")]
    pub created_at: DateTime<Utc>,
    #[rooq(many_to_one(join_column = author_id))]
    pub author: Rel<Option<Author>>,
    #[rooq(many_to_many(join_table(name = "book_genres"), order_by = "name"))]
    pub genres: Rel<Vec<Genre>>,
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

rooq::schema! {
    pub struct AppSchema;
    pg_version = 18;
    types      = [BookStatus];
    entities   = [Author, Book, Genre];
}
