//! Compile and render checks for `docs/queries.md`.
//!
//! Every Rust snippet of the guide is in a `snippet_*` function below (they
//! must compile), and every SQL text the guide shows is asserted by a
//! `#[test]` that renders the same query without a database. When the guide
//! changes, change this file with it.
//!
//! `database_round_trip` also runs a few of the queries against a real
//! server when `ROOQ_TEST_DATABASE_URL` names one (it is skipped otherwise).

#![allow(clippy::all, dead_code, unused_variables, unused_imports)]

use rooq::dsl::{
    EntityColumns, case_when, coalesce, count_filter, exists, jsonb_agg, jsonb_object, multiset,
    not_exists, select, sql_fn,
};
use rooq::prelude::*;
use rooq_doc_schema::*;
use serde::{Deserialize, Serialize};

/// Entities the guide needs beyond the shared schema: a range column and a
/// `jsonb` column.
mod extra {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "promotions")]
    pub struct Promotion {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub book_id: i64,
        pub during: PgRange<NaiveDate>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "reviews")]
    pub struct Review {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub book_id: i64,
        pub data: JsonValue,
    }

    rooq::schema! {
        pub struct ExtraSchema;
        pg_version = 18;
        entities   = [Promotion, Review];
    }
}

use extra::*;

fn sql<L: rooq::dsl::SelectList>(q: rooq::Select<L>) -> String {
    q.render().0
}

/// A context for rendering only: creating the pool opens no connection.
fn offline_ctx() -> DslContext {
    DslContext::connect("postgres://localhost/rendering_only").unwrap()
}

// ---- Three ways to read --------------------------------------------------------

#[allow(dead_code)]
async fn snippet_1(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_ways_to_read() {
    assert_eq!(
        sql(select(BOOK.title).from(BOOK)),
        r#"SELECT books.title FROM public.books"#
    );
    let ctx = offline_ctx();
    let (s, _) = ctx
        .select_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft))
        .render();
    assert_eq!(
        s,
        r#"SELECT books.id, books.isbn, books.title, books.author_id, books.price, books.status, books.tags, books.version, books.created_at FROM public.books WHERE books.status = $1"#
    );
}

// ---- Select lists ---------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_2(ctx: DslContext) -> rooq::Result<()> {
    let (title, price): (String, Decimal) = ctx
        .select((BOOK.title, BOOK.price))
        .from(BOOK)
        .where_(BOOK.id.eq(42))
        .fetch_one()
        .await?;

    let total: i64 = ctx.select(count()).from(BOOK).fetch_one().await?;
    let names: Vec<String> = ctx.select(lower(AUTHOR.name)).from(AUTHOR).fetch().await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_3(ctx: DslContext) -> rooq::Result<()> {
    let rows: Vec<(String, i64)> = ctx
        .select((AUTHOR.name.as_("author"), count_of(BOOK.id).as_("books")))
        .from(AUTHOR)
        .join(BOOK)
        .on(BOOK.author_id.eq(AUTHOR.id))
        .group_by(AUTHOR.name)
        .fetch()
        .await?;
    Ok(())
}

#[test]
fn render_select_lists() {
    assert_eq!(
        sql(select((BOOK.title, BOOK.price)).from(BOOK).where_(BOOK.id.eq(42))),
        r#"SELECT books.title, books.price FROM public.books WHERE books.id = $1"#
    );
    assert_eq!(
        sql(select((AUTHOR.name.as_("author"), count_of(BOOK.id).as_("books")))
            .from(AUTHOR)
            .join(BOOK)
            .on(BOOK.author_id.eq(AUTHOR.id))
            .group_by(AUTHOR.name)),
        r#"SELECT authors.name AS author, count(books.id) AS books FROM public.authors JOIN public.books ON books.author_id = authors.id GROUP BY authors.name"#
    );
}

#[allow(dead_code)]
async fn snippet_4(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

// ---- Conditions -----------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_5(ctx: DslContext) -> rooq::Result<()> {
    let cheap_or_classic = BOOK.price.between(Decimal::new(500, 2), Decimal::new(1500, 2))
        | BOOK.tags.contains(["classic"]);
    let titles: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .where_(cheap_or_classic & BOOK.author_id.is_not_null() & !BOOK.title.ilike("%draft%"))
        .fetch()
        .await?;
    Ok(())
}

#[test]
fn render_conditions() {
    let cheap_or_classic = BOOK.price.between(Decimal::new(500, 2), Decimal::new(1500, 2))
        | BOOK.tags.contains(["classic"]);
    assert_eq!(
        sql(select(BOOK.title).from(BOOK).where_(
            cheap_or_classic & BOOK.author_id.is_not_null() & !BOOK.title.ilike("%draft%")
        )),
        r#"SELECT books.title FROM public.books WHERE ((((books.price >= $1 AND books.price <= $2) OR books.tags @> $3) AND books.author_id IS NOT NULL) AND NOT (books.title ILIKE $4))"#
    );
}

#[allow(dead_code)]
async fn snippet_6(ctx: DslContext) -> rooq::Result<()> {
    let ids: Vec<i64> = vec![1, 2, 3];
    let picked: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .where_(BOOK.id.in_(ids))
        .fetch()
        .await?;
    Ok(())
}

#[test]
fn render_in() {
    assert_eq!(
        sql(select(BOOK.title).from(BOOK).where_(BOOK.id.in_(vec![1_i64, 2, 3]))),
        r#"SELECT books.title FROM public.books WHERE books.id = ANY($1)"#
    );
    assert_eq!(
        sql(select(BOOK.title).from(BOOK).where_(BOOK.id.not_in(vec![1_i64, 2, 3]))),
        r#"SELECT books.title FROM public.books WHERE NOT (books.id = ANY($1))"#
    );
}

#[allow(dead_code)]
async fn snippet_7(
    ctx: DslContext,
    title: Option<String>,
    max_price: Option<Decimal>,
    status: Option<BookStatus>,
) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_condition_all() {
    let filters = vec![BOOK.title.ilike("%sea%"), BOOK.price.le(Decimal::new(2000, 2))];
    assert_eq!(
        sql(select(BOOK.id).from(BOOK).where_(Condition::all(filters))),
        r#"SELECT books.id FROM public.books WHERE (books.title ILIKE $1 AND books.price <= $2)"#
    );
    assert_eq!(
        sql(select(BOOK.id).from(BOOK).where_(Condition::all(Vec::new()))),
        r#"SELECT books.id FROM public.books WHERE TRUE"#
    );
}

// ---- Text, array, range and JSON operators -------------------------------------

#[allow(dead_code)]
async fn snippet_8(ctx: DslContext) -> rooq::Result<()> {
    let tagged: Vec<String> = ctx
        .select(BOOK.title)
        .from(BOOK)
        .where_(BOOK.tags.contains(["fantasy", "classic"]) | BOOK.tags.overlaps(["award"]))
        .fetch()
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_9(ctx: DslContext) -> rooq::Result<()> {
    let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let on_sale: Vec<i64> = ctx
        .select(PROMOTION.book_id)
        .from(PROMOTION)
        .where_(PROMOTION.during.contains_value(today))
        .fetch()
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_10(ctx: DslContext) -> rooq::Result<()> {
    let rows: Vec<(i64, Option<String>)> = ctx
        .select((REVIEW.id, REVIEW.data.get_text("stars")))
        .from(REVIEW)
        .where_(
            REVIEW.data.contains_json(serde_json::json!({ "verified": true }))
                & REVIEW.data.has_key("text"),
        )
        .fetch()
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_11(ctx: DslContext) -> rooq::Result<()> {
    let filter = JsonFilter::on(REVIEW.data)
        .eq(["verified"], true)
        .cmp(["stars"], rooq::JsonCmp::Ge, 4);
    let ids: Vec<i64> = ctx.select(REVIEW.id).from(REVIEW).where_(filter.into()).fetch().await?;
    Ok(())
}

#[test]
fn render_operators() {
    assert_eq!(
        sql(select(BOOK.title)
            .from(BOOK)
            .where_(BOOK.tags.contains(["fantasy", "classic"]) | BOOK.tags.overlaps(["award"]))),
        r#"SELECT books.title FROM public.books WHERE (books.tags @> $1 OR books.tags && $2)"#
    );
    let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    assert_eq!(
        sql(select(PROMOTION.book_id)
            .from(PROMOTION)
            .where_(PROMOTION.during.contains_value(today))),
        r#"SELECT promotions.book_id FROM public.promotions WHERE promotions.during @> $1::date"#
    );
    assert_eq!(
        sql(select((REVIEW.id, REVIEW.data.get_text("stars"))).from(REVIEW).where_(
            REVIEW.data.contains_json(serde_json::json!({ "verified": true }))
                & REVIEW.data.has_key("text"),
        )),
        r#"SELECT reviews.id, (reviews.data ->> 'stars') FROM public.reviews WHERE (reviews.data @> $1 AND reviews.data ? $2)"#
    );
    let filter = JsonFilter::on(REVIEW.data)
        .eq(["verified"], true)
        .cmp(["stars"], rooq::JsonCmp::Ge, 4);
    let (s, binds) = select(REVIEW.id).from(REVIEW).where_(filter.into()).render();
    assert_eq!(
        s,
        r#"SELECT reviews.id FROM public.reviews WHERE (reviews.data @> $1 AND reviews.data @? $2::text::jsonpath)"#
    );
    assert_eq!(format!("{:?}", binds[1]), r#""$ ? (@.\"stars\" >= 4)""#);
}

// ---- Functions ------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_12(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_functions() {
    let price_band = case_when::<String>(BOOK.price.lt(Decimal::new(1000, 2)), "budget")
        .when(BOOK.price.lt(Decimal::new(3000, 2)), "standard")
        .otherwise("premium");
    assert_eq!(
        sql(select((BOOK.title, price_band, coalesce(BOOK.author().name, "anonymous"))).from(BOOK)),
        r#"SELECT books.title, CASE WHEN books.price < $1 THEN $2 WHEN books.price < $3 THEN $4 ELSE $5 END, COALESCE(books_author.name, $6) FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id"#
    );
    assert_eq!(
        sql(select((count_filter(BOOK.status.eq(BookStatus::Published)), count())).from(BOOK)),
        r#"SELECT count(*) FILTER (WHERE books.status = $1), count(*) FROM public.books"#
    );
}

#[allow(dead_code)]
async fn snippet_13(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_text_functions() {
    assert_eq!(
        sql(select(upper(BOOK.isbn).concat(" ").concat(BOOK.title)).from(BOOK)),
        r#"SELECT concat(concat(upper(books.isbn), ($1)::text), (books.title)::text) FROM public.books"#
    );
    assert_eq!(
        sql(select(BOOK.price.cast_to::<String>()).from(BOOK)),
        r#"SELECT (books.price)::text FROM public.books"#
    );
    assert_eq!(
        sql(select(sql_fn::<String>("initcap", AUTHOR.name)).from(AUTHOR)),
        r#"SELECT initcap(authors.name) FROM public.authors"#
    );
}

#[allow(dead_code)]
async fn snippet_14(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_json_functions() {
    let doc = jsonb_object()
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
        .build();
    assert_eq!(
        sql(select(doc).from(AUTHOR)),
        r#"SELECT jsonb_build_object('name', authors.name, 'books', COALESCE((SELECT jsonb_agg(books.title) FROM public.books WHERE books.author_id = authors.id), '[]')) FROM public.authors"#
    );
}

// ---- Ordering, paging, distinct, grouping --------------------------------------

#[allow(dead_code)]
async fn snippet_15(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_16(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_17(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_ordering_and_grouping() {
    assert_eq!(
        sql(select((BOOK.title, BOOK.price))
            .from(BOOK)
            .order_by(BOOK.price.desc())
            .order_by(BOOK.title)
            .limit(20)
            .offset(40)),
        r#"SELECT books.title, books.price FROM public.books ORDER BY books.price DESC, books.title LIMIT 20 OFFSET 40"#
    );
    assert_eq!(
        sql(select((BOOK.author_id, BOOK.title))
            .distinct_on(BOOK.author_id)
            .from(BOOK)
            .order_by(BOOK.author_id.asc())
            .order_by(BOOK.created_at.desc())),
        r#"SELECT DISTINCT ON (books.author_id) books.author_id, books.title FROM public.books ORDER BY books.author_id, books.created_at DESC"#
    );
    assert_eq!(
        sql(select((AUTHOR.name, count_of(BOOK.id)))
            .from(AUTHOR)
            .join(BOOK)
            .on(BOOK.author_id.eq(AUTHOR.id))
            .group_by(AUTHOR.id)
            .group_by(AUTHOR.name)
            .having(count_of(BOOK.id).ge(3))
            .order_by(count_of(BOOK.id).desc())),
        r#"SELECT authors.name, count(books.id) FROM public.authors JOIN public.books ON books.author_id = authors.id GROUP BY authors.id, authors.name HAVING count(books.id) >= $1 ORDER BY count(books.id) DESC"#
    );
}

// ---- Explicit joins -------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_18(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_19(ctx: DslContext) -> rooq::Result<()> {
    // The same table twice: alias one side.
    let other = BOOK.as_("other");
    let same_title: Vec<(i64, i64)> = ctx
        .select((BOOK.id, other.id))
        .from(BOOK)
        .join(other)
        .on(other.title.eq(BOOK.title) & other.id.gt(BOOK.id))
        .fetch()
        .await?;
    Ok(())
}

#[test]
fn render_explicit_joins() {
    assert_eq!(
        sql(select((BOOK.title, AUTHOR.name.cast_to::<Option<String>>()))
            .from(BOOK)
            .left_join(AUTHOR)
            .on(BOOK.author_id.eq(AUTHOR.id))),
        r#"SELECT books.title, (authors.name)::text FROM public.books LEFT JOIN public.authors ON books.author_id = authors.id"#
    );
    let other = BOOK.as_("other");
    assert_eq!(
        sql(select((BOOK.id, other.id))
            .from(BOOK)
            .join(other)
            .on(other.title.eq(BOOK.title) & other.id.gt(BOOK.id))),
        r#"SELECT books.id, other.id FROM public.books JOIN public.books AS other ON (other.title = books.title AND other.id > books.id)"#
    );
}

// ---- Implicit joins through paths ----------------------------------------------

#[allow(dead_code)]
async fn snippet_20(ctx: DslContext) -> rooq::Result<()> {
    // To-one: `author_id` is nullable, so this is a LEFT JOIN and the name is optional.
    let rows: Vec<(String, Option<String>)> = ctx
        .select((BOOK.title, BOOK.author().name))
        .from(BOOK)
        .where_(BOOK.author().name.ilike("%le guin%"))
        .fetch()
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_21(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_22(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_23(ctx: DslContext) -> rooq::Result<()> {
    // Paths chain: authors with their books' genres.
    let rows: Vec<(String, Option<String>)> = ctx
        .select((AUTHOR.name, AUTHOR.books().genres().name))
        .from(AUTHOR)
        .distinct()
        .fetch()
        .await?;
    Ok(())
}

#[allow(dead_code)]
async fn snippet_24(ctx: DslContext) -> rooq::Result<()> {
    // A path as FROM: the genres of book 42.
    let g = BOOK.genres().rows();
    let genres: Vec<String> = ctx
        .select(g.name)
        .from(BOOK.genres())
        .where_(BOOK.id.eq(42))
        .order_by(g.name)
        .fetch()
        .await?;
    Ok(())
}

#[test]
fn render_paths() {
    assert_eq!(
        sql(select((BOOK.title, BOOK.author().name))
            .from(BOOK)
            .where_(BOOK.author().name.ilike("%le guin%"))),
        r#"SELECT books.title, books_author.name FROM public.books LEFT JOIN public.authors AS books_author ON books_author.id = books.author_id WHERE books_author.name ILIKE $1"#
    );
    assert_eq!(
        sql(select((AUTHOR.name, AUTHOR.books().title)).from(AUTHOR)),
        r#"SELECT authors.name, authors_books.title FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id"#
    );
    assert_eq!(
        sql(select((BOOK.title, BOOK.genres().name)).from(BOOK)),
        r#"SELECT books.title, books_genres_link_genres.name FROM public.books LEFT JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id LEFT JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id"#
    );
    let ten = Decimal::new(1000, 2);
    assert_eq!(
        sql(select(AUTHOR.name)
            .from(AUTHOR)
            .where_(AUTHOR.books().exists(|b| b.price.lt(ten)))),
        r#"SELECT authors.name FROM public.authors WHERE EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id AND authors_books.price < $1)"#
    );
    assert_eq!(
        sql(select(AUTHOR.name).from(AUTHOR).where_(AUTHOR.books().is_empty())),
        r#"SELECT authors.name FROM public.authors WHERE NOT EXISTS (SELECT 1 FROM public.books AS authors_books WHERE authors_books.author_id = authors.id)"#
    );
    assert_eq!(
        sql(select((AUTHOR.name, AUTHOR.books().genres().name)).from(AUTHOR).distinct()),
        r#"SELECT DISTINCT authors.name, authors_books_genres_link_genres.name FROM public.authors LEFT JOIN public.books AS authors_books ON authors_books.author_id = authors.id LEFT JOIN public.book_genres AS authors_books_genres_link ON authors_books_genres_link.book_id = authors_books.id LEFT JOIN public.genres AS authors_books_genres_link_genres ON authors_books_genres_link_genres.id = authors_books_genres_link.genre_id"#
    );
    let g = BOOK.genres().rows();
    assert_eq!(
        sql(select(g.name).from(BOOK.genres()).where_(BOOK.id.eq(42)).order_by(g.name)),
        r#"SELECT books_genres_link_genres.name FROM public.books JOIN public.book_genres AS books_genres_link ON books_genres_link.book_id = books.id JOIN public.genres AS books_genres_link_genres ON books_genres_link_genres.id = books_genres_link.genre_id WHERE books.id = $1 ORDER BY books_genres_link_genres.name"#
    );
}

// ---- Subqueries -----------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_25(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_26(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_subqueries() {
    assert_eq!(
        sql(select(AUTHOR.name).from(AUTHOR).where_(exists(
            select(lit::<i32>(1))
                .from(BOOK)
                .where_(BOOK.author_id.eq(AUTHOR.id) & BOOK.status.eq(BookStatus::Published)),
        ))),
        r#"SELECT authors.name FROM public.authors WHERE EXISTS (SELECT '1' FROM public.books WHERE (books.author_id = authors.id AND books.status = $1))"#
    );
    assert_eq!(
        sql(select(AUTHOR.name).from(AUTHOR).where_(
            AUTHOR.id.in_query(select(BOOK.author_id).from(BOOK).where_(BOOK.tags.contains(["award"])))
        )),
        r#"SELECT authors.name FROM public.authors WHERE authors.id IN (SELECT books.author_id FROM public.books WHERE books.tags @> $1)"#
    );
    assert_eq!(
        sql(select((
            AUTHOR.name,
            select(count()).from(BOOK).where_(BOOK.author_id.eq(AUTHOR.id)).as_field(),
        ))
        .from(AUTHOR)),
        r#"SELECT authors.name, (SELECT count(*) FROM public.books WHERE books.author_id = authors.id) FROM public.authors"#
    );
}

// ---- multiset ----------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_27(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[allow(dead_code)]
async fn snippet_28(ctx: DslContext) -> rooq::Result<()> {
    use rooq::dsl::{multiset, select};

    // The same with a path as the subquery's FROM: correlated for you.
    let b = AUTHOR.books().rows();
    let rows: Vec<(String, Multiset<String>)> = ctx
        .select((AUTHOR.name, multiset(select(b.title).from(b).order_by(b.title))))
        .from(AUTHOR)
        .fetch()
        .await?;
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct BookDto {
    title: String,
    price: Decimal,
}

#[allow(dead_code)]
async fn snippet_29(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_multiset() {
    let b = AUTHOR.books().rows();
    assert_eq!(
        sql(select((AUTHOR.name, multiset(select(b.title).from(b).order_by(b.title)))).from(AUTHOR)),
        r#"SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (SELECT authors_books.title FROM public.books AS authors_books WHERE authors_books.author_id = authors.id ORDER BY authors_books.title) AS rooq_m(j)), '[]'::jsonb) FROM public.authors"#
    );
    let books = multiset(select((b.title, b.price)).from(b));
    assert_eq!(
        sql(select((AUTHOR.name, books.into_json())).from(AUTHOR)),
        r#"SELECT authors.name, COALESCE((SELECT jsonb_agg(rooq_m.j) FROM (SELECT jsonb_build_object('title', authors_books.title, 'price', (authors_books.price)::text) FROM public.books AS authors_books WHERE authors_books.author_id = authors.id) AS rooq_m(j)), '[]'::jsonb) FROM public.authors"#
    );
}

// ---- Fetching -------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct BookRow {
    title: String,
    author: Option<String>,
}

#[allow(dead_code)]
async fn snippet_30(ctx: DslContext) -> rooq::Result<()> {
    let q = ctx
        .select((BOOK.title, BOOK.author().name.as_("author")))
        .from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Published));

    let all: Vec<(String, Option<String>)> = q.fetch().await?;
    let first: Option<(String, Option<String>)> = q.fetch_optional().await?; // Err(TooManyRows) if > 1
    let json: Vec<JsonValue> = q.fetch_json().await?; // [{"title": "…", "author": "…"}, …]
    let rows: Vec<BookRow> = q.fetch_as::<BookRow>().await?; // serde, by field name
    Ok(())
}

// ---- Loading relations ------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_31(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

// ---- Locking --------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_32(ctx: DslContext) -> rooq::Result<()> {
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
}

#[test]
fn render_locking() {
    let ctx = offline_ctx();
    let (s, _) = ctx
        .select_from(BOOK)
        .where_(BOOK.status.eq(BookStatus::Draft))
        .order_by(BOOK.id)
        .limit(10)
        .for_update_skip_locked()
        .render();
    assert!(
        s.ends_with(r#"WHERE books.status = $1 ORDER BY books.id LIMIT 10 FOR UPDATE SKIP LOCKED"#),
        "{s}"
    );
    assert_eq!(
        sql(select(BOOK.id).from(BOOK).where_(BOOK.id.eq(42)).for_no_key_update()),
        r#"SELECT books.id FROM public.books WHERE books.id = $1 FOR NO KEY UPDATE"#
    );
}

// ---- Labels ---------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_33(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

#[test]
fn render_label() {
    assert_eq!(
        sql(select(BOOK.title).from(BOOK).where_(BOOK.author_id.eq(7)).label("books.by_author")),
        r#"/* rooq:op=books.by_author */ SELECT books.title FROM public.books WHERE books.author_id = $1"#
    );
}

// ---- Counting -------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_34(ctx: DslContext) -> rooq::Result<()> {
    let q = ctx.select(BOOK.id).from(BOOK).where_(BOOK.status.eq(BookStatus::Published));

    let exact = ctx.count(&q, Count::Exact).await?; // SELECT count(*) FROM (…) AS q
    let rough = ctx.count(&q, Count::Estimated).await?; // the planner's estimate
    let shown = ctx.count(&q, Count::Auto { exact_below: 10_000 }).await?;
    if shown.is_estimate() {
        println!("about {} books", shown.value());
    } else {
        println!("{} books", shown.value());
    }
    Ok(())
}

// ---- Raw SQL --------------------------------------------------------------------

#[allow(dead_code)]
async fn snippet_35(ctx: DslContext) -> rooq::Result<()> {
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
    Ok(())
}

// ---- Rendering ------------------------------------------------------------------

#[test]
fn render_snippet() {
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
}

// ---- Against a database ---------------------------------------------------------

#[test]
fn database_round_trip() {
    if std::env::var("ROOQ_TEST_DATABASE_URL").is_err() {
        eprintln!("skipped: set ROOQ_TEST_DATABASE_URL to run the database checks");
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let db = rooq::dev::fresh_db::<AppSchema>().await.unwrap();
        let ctx = db.ctx.clone();
        let ann = ctx
            .insert_new(NewAuthor { name: "Ann".into(), email: None })
            .await
            .unwrap();
        ctx.insert_new(NewAuthor { name: "Bob".into(), email: None }).await.unwrap();
        for (isbn, title, price) in [("1", "Alpha", 1250), ("2", "Beta", 4000)] {
            ctx.insert_new(NewBook {
                isbn: isbn.into(),
                title: title.into(),
                author_id: Some(ann.id),
                price: Decimal::new(price, 2).into(),
                status: BookStatus::Published.into(),
                tags: Defaultable::Default,
                version: Defaultable::Default,
                created_at: Defaultable::Default,
            })
            .await
            .unwrap();
        }

        // multiset conversions and fetch_json
        let b = AUTHOR.books().rows();
        let books = multiset(select((b.title, b.price)).from(b).order_by(b.title));
        let as_structs: Vec<(String, Multiset<BookDto>)> = ctx
            .select((AUTHOR.name, books.into_structs::<BookDto>()))
            .from(AUTHOR)
            .order_by(AUTHOR.name)
            .fetch()
            .await
            .unwrap();
        assert_eq!(as_structs[0].1.len(), 2);
        assert_eq!(as_structs[0].1[0].price, Decimal::new(1250, 2));
        assert!(as_structs[1].1.is_empty());
        let as_json: Vec<JsonValue> = ctx
            .select((AUTHOR.name.as_("author"), books.into_json().as_("books")))
            .from(AUTHOR)
            .order_by(AUTHOR.name)
            .fetch_json()
            .await
            .unwrap();
        assert_eq!(
            as_json[0],
            serde_json::json!({"author": "Ann", "books": [
                {"title": "Alpha", "price": "12.50"},
                {"title": "Beta", "price": "40.00"}
            ]})
        );

        // fetch_as, loading, semi-joins, counting
        let rows: Vec<BookRow> = ctx
            .select((BOOK.title, BOOK.author().name.as_("author")))
            .from(BOOK)
            .order_by(BOOK.title)
            .fetch_as()
            .await
            .unwrap();
        assert_eq!(rows[0].author.as_deref(), Some("Ann"));
        let loaded: Vec<BookRecord> =
            ctx.select_from(BOOK).load(Book::author).load(Book::genres).fetch().await.unwrap();
        assert_eq!(loaded[0].author.get().unwrap().as_ref().unwrap().name, "Ann");
        let ten = Decimal::new(1000, 2);
        let only_expensive: Vec<String> = ctx
            .select(AUTHOR.name)
            .from(AUTHOR)
            .where_(AUTHOR.books().is_not_empty() & AUTHOR.books().none(|b| b.price.lt(ten)))
            .fetch()
            .await
            .unwrap();
        assert_eq!(only_expensive, ["Ann"]);
        let q = ctx.select(BOOK.id).from(BOOK);
        assert_eq!(ctx.count(&q, Count::Exact).await.unwrap(), CountResult::Exact(2));
        let price_band = case_when::<String>(BOOK.price.lt(Decimal::new(1000, 2)), "budget")
            .when(BOOK.price.lt(Decimal::new(3000, 2)), "standard")
            .otherwise("premium");
        let bands: Vec<Option<String>> =
            ctx.select(price_band).from(BOOK).order_by(BOOK.title).fetch().await.unwrap();
        assert_eq!(bands, [Some("standard".to_string()), Some("premium".to_string())]);
        let labels: Vec<String> = ctx
            .select(upper(BOOK.isbn).concat(" ").concat(BOOK.title))
            .from(BOOK)
            .order_by(BOOK.title)
            .fetch()
            .await
            .unwrap();
        assert_eq!(labels[0], "1 Alpha");
        let prices: Vec<String> =
            ctx.select(BOOK.price.cast_to::<String>()).from(BOOK).order_by(BOOK.title).fetch().await.unwrap();
        assert_eq!(prices[0], "12.50");
        snippet_32(ctx.clone()).await.unwrap();
        drop(ctx);
        db.drop().await.unwrap();
    });
}

