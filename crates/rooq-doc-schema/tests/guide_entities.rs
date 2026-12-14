//! Compile checks for the snippets of `docs/entities.md`.
//!
//! Every Rust block of the guide appears here (entity definitions at module
//! level, one module per example), and the DDL the guide shows is checked
//! against `render_schema`. Run with
//! `cargo test -p rooq-doc-schema --test guide_entities`.

#![allow(dead_code)]

use rooq::prelude::*;

fn ddl<S: SchemaDef>() -> String {
    rooq::schema::ddl::render_schema(&S::model(), true)
}

/// The statement of `ddl` that starts with `start`, up to its `;`.
fn stmt(ddl: &str, start: &str) -> String {
    let i = ddl.find(start).unwrap_or_else(|| panic!("no `{start}` in\n{ddl}"));
    let rest = &ddl[i..];
    let end = rest.find(";\n").map(|e| e + 1).unwrap_or(rest.len());
    rest[..end].to_string()
}

// ---- a first entity ----------------------------------------------------------------------------

mod first {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "authors")]
    pub struct Author {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub name: String,
        #[rooq(unique)]
        pub email: Option<String>,
    }

    rooq::schema! {
        pub struct AppSchema;
        pg_version = 18;
        entities   = [Author];
    }
}

// ---- generated items (the shared doc schema) -------------------------------------------------

mod generated {
    use rooq::prelude::*;
    use rooq_doc_schema::*;

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        // BOOK: the table constant (type BookTable), with one typed column per field.
        let titles: Vec<String> = ctx.select(BOOK.title).from(BOOK).fetch().await?;

        // NewBook: the insert shape. Defaulted columns are `Defaultable`.
        let mut book: BookRecord = ctx
            .insert_new(NewBook {
                isbn: "978-0441013593".into(),
                title: "Dune".into(),
                author_id: None,
                price: Decimal::new(9_99, 2).into(),
                status: Defaultable::Default,
                tags: Defaultable::Default,
                version: Defaultable::Default,
                created_at: Defaultable::Default,
            })
            .await?;

        // BookRecord: the row plus change tracking.
        book.set_title("Dune (1965)");
        book.store().await?;

        // BookPatch: a partial update by key, without fetching.
        let patch = BookPatch { status: Some(BookStatus::Published), ..Default::default() };
        ctx.update_by_pk(book.id, &patch).await?;

        // Constraint names, for matching errors.
        let dup = ctx
            .insert_new(NewBook {
                isbn: "978-0441013593".into(),
                title: "Dune again".into(),
                author_id: None,
                price: Defaultable::Default,
                status: Defaultable::Default,
                tags: Defaultable::Default,
                version: Defaultable::Default,
                created_at: Defaultable::Default,
            })
            .await;
        if let Err(e) = dup {
            if e.constraint() == Some(Book::ISBN_KEY) {
                println!("that ISBN exists already");
            }
        }
        let _ = titles;
        Ok(())
    }

    #[test]
    fn constants() {
        assert_eq!(Book::PKEY, "books_pkey");
        assert_eq!(Book::ISBN_KEY, "books_isbn_key");
        assert_eq!(Book::AUTHOR_ID_FKEY, "books_author_id_fkey");
        assert_eq!(Book::META.qualified_name(), "public.books");
    }
}

// ---- naming, comments, renames -----------------------------------------------------------------

mod naming {
    use rooq::prelude::*;

    /// A customer of the shop.
    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "customers", schema = "sales", renamed_from = "clients")]
    pub struct Customer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        /// The name printed on invoices.
        #[rooq(column = "display_name", renamed_from = "name")]
        pub name: String,
        #[rooq(char_len = 2, comment = "ISO 3166-1 alpha-2 code")]
        pub country: String,
        #[rooq(skip)]
        pub score: Option<f64>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "order_lines", const_name = "LINES", table_type = "LinesTable")]
    pub struct OrderLine {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub sku: String,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        schemas    = ["sales"];
        entities   = [Customer, OrderLine];
    }

    pub fn uses() {
        let _: LinesTable = LINES;
        let _ = CUSTOMER.name; // the Rust name; the column is `display_name`
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        let (sql, _) = rooq::dsl::select(CUSTOMER.name).from(CUSTOMER).render();
        assert_eq!(sql, "SELECT customers.display_name FROM sales.customers");
        assert!(ddl.contains("COMMENT ON TABLE sales.customers IS 'A customer of the shop.';"), "{ddl}");
        assert!(ddl.contains("COMMENT ON COLUMN sales.customers.display_name IS 'The name printed on invoices.';"), "{ddl}");
        assert!(ddl.contains("COMMENT ON COLUMN sales.customers.country IS 'ISO 3166-1 alpha-2 code';"), "{ddl}");
        assert!(!ddl.contains("score"), "{ddl}");
    }
}

// ---- primary keys --------------------------------------------------------------------------------

mod keys {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "regions")]
    pub struct Region {
        #[rooq(primary_key)]
        pub country: String,
        #[rooq(primary_key)]
        pub code: String,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "order_lines", primary_key(order_id, line_no, name = "order_lines_pk"))]
    pub struct OrderLine {
        pub order_id: i64,
        pub line_no: i32,
        pub sku: String,
    }

    #[derive(EntityKey, Debug, Clone, PartialEq)]
    pub struct EnrollmentId {
        pub student_id: i64,
        pub course_id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "enrollments")]
    pub struct Enrollment {
        #[rooq(embedded_id)]
        pub id: EnrollmentId,
        pub grade: Option<String>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "page_hits", no_primary_key)]
    pub struct PageHit {
        pub path: String,
        pub at: DateTime<Utc>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "documents")]
    pub struct Document {
        #[rooq(primary_key(name = "documents_pk", include(title), with_(fillfactor = 90)))]
        pub id: Uuid,
        pub title: String,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Region, OrderLine, Enrollment, PageHit, Document];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let bavaria = ctx
            .fetch_by_pk(REGION, RegionKey { country: "DE".into(), code: "BY".into() })
            .await?;
        let line = ctx.fetch_by_pk(ORDER_LINE, OrderLineKey { order_id: 7, line_no: 1 }).await?;
        let enrollment = ctx
            .fetch_by_pk(ENROLLMENT, EnrollmentId { student_id: 1, course_id: 42 })
            .await?;
        let _ = (bavaria, line, enrollment);
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        assert!(ddl.contains("CONSTRAINT regions_pkey PRIMARY KEY (country, code)"), "{ddl}");
        assert!(ddl.contains("CONSTRAINT order_lines_pk PRIMARY KEY (order_id, line_no)"), "{ddl}");
        assert!(ddl.contains("CONSTRAINT enrollments_pkey PRIMARY KEY (student_id, course_id)"), "{ddl}");
        assert!(
            ddl.contains("CONSTRAINT documents_pk PRIMARY KEY (id) INCLUDE (title) WITH (fillfactor = 90)"),
            "{ddl}"
        );
    }
}

// ---- generated values --------------------------------------------------------------------------

mod values {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "invoices")]
    pub struct Invoice {
        #[rooq(primary_key, identity(by_default, start = 1000, increment = 1, cache = 20))]
        pub id: i64,
        #[rooq(default = "now()")]
        pub issued_at: DateTime<Utc>,
        #[rooq(numeric(12, 2))]
        pub net: Decimal,
        #[rooq(numeric(12, 2))]
        pub tax: Decimal,
        #[rooq(numeric(12, 2), generated = "net + tax", stored)]
        pub gross: Decimal,
        #[rooq(generated = "upper(currency)", virtual)]
        pub currency_code: String,
        #[rooq(char_len = 3)]
        pub currency: String,
        #[rooq(version)]
        pub version: i32,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "tickets")]
    pub struct Ticket {
        #[rooq(primary_key, key_allocation = "client_generated")]
        pub id: Uuid,
        pub subject: String,
        #[rooq(timestamp)]
        pub updated_at: DateTime<Utc>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "order_lines", primary_key(order_id, line_no))]
    pub struct OrderLine {
        #[rooq(references = Order, on_delete = "cascade")]
        pub order_id: i64,
        #[rooq(numbered(within = order_id))]
        pub line_no: i32,
        pub sku: String,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Invoice, Ticket, Order, OrderLine];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let inv = ctx
            .insert_new(NewInvoice {
                id: Defaultable::Default,
                issued_at: Defaultable::Default,
                net: Decimal::new(100_00, 2),
                tax: Decimal::new(19_00, 2),
                currency: "eur".into(),
                version: Defaultable::Default,
            })
            .await?;
        assert_eq!(inv.gross, Decimal::new(119_00, 2)); // filled in by PostgreSQL

        let order = ctx.insert_new(NewOrder {}).await?;
        let lines = ctx
            .insert_all(vec![
                NewOrderLine { order_id: order.id, line_no: Defaultable::Default, sku: "A".into() },
                NewOrderLine { order_id: order.id, line_no: Defaultable::Default, sku: "B".into() },
            ])
            .await?;
        assert_eq!(lines.iter().map(|l| l.line_no).collect::<Vec<_>>(), [1, 2]);

        let ticket = ctx
            .insert_new(NewTicket {
                id: Defaultable::Default, // a UUIDv7 generated by Rooq
                subject: "Printer on fire".into(),
                updated_at: Defaultable::Default,
            })
            .await?;
        let _ = ticket;
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        let t = super::stmt(&ddl, "CREATE TABLE public.invoices");
        assert_eq!(
            t,
            "CREATE TABLE public.invoices (
    id            bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 1000 INCREMENT BY 1 CACHE 20),
    issued_at     timestamptz NOT NULL DEFAULT now(),
    net           numeric(12,2) NOT NULL,
    tax           numeric(12,2) NOT NULL,
    gross         numeric(12,2) GENERATED ALWAYS AS (net + tax) STORED NOT NULL,
    currency_code text GENERATED ALWAYS AS (upper(currency)) VIRTUAL NOT NULL,
    currency      char(3) NOT NULL,
    version       integer NOT NULL DEFAULT 0,
    CONSTRAINT invoices_pkey PRIMARY KEY (id)
);"
        );
    }
}

// ---- column types and refinements ------------------------------------------------------------

mod columns {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "products")]
    pub struct Product {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(len = 40, collate = "C")]
        pub sku: String,
        #[rooq(char_len = 3)]
        pub currency: String,
        #[rooq(numeric(10, 2))]
        pub price: Decimal,
        #[rooq(precision = 3)]
        pub listed_at: DateTime<Utc>,
        #[rooq(fields = "day to second", precision = 0)]
        pub warranty: Option<PgInterval>,
        #[rooq(bits(8, varying))]
        pub flags: Option<PgBits>,
        #[rooq(sql_type = "citext")]
        pub label: Option<String>,
        #[rooq(array_len = 3)]
        pub rgb: Option<Vec<i16>>,
        #[rooq(array_dims = 2, enforce_dims)]
        pub matrix: Option<PgArray<i32>>,
        #[rooq(storage = "external", compression = "lz4", statistics = 500)]
        pub description: Option<String>,
        #[rooq(not_null(name = "products_region_nn"))]
        pub region: String,
        #[rooq(backfill = "'eu'")]
        pub market: String,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        extensions = ["citext"];
        entities   = [Product];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        let t = super::stmt(&ddl, "CREATE TABLE public.products");
        for needle in [
            "sku         varchar(40) COLLATE \"C\" NOT NULL",
            "currency    char(3) NOT NULL",
            "price       numeric(10,2) NOT NULL",
            "listed_at   timestamptz(3) NOT NULL",
            "warranty    interval day to second(0)",
            "flags       bit varying(8)",
            "label       citext",
            "rgb         smallint[]",
            "matrix      integer[][]",
            "description text COMPRESSION lz4",
            "CONSTRAINT products_region_nn NOT NULL",
            "CONSTRAINT products_rgb_len CHECK (cardinality(rgb) = 3)",
            "CONSTRAINT products_matrix_dims CHECK (array_ndims(matrix) = 2)",
        ] {
            assert!(t.contains(needle), "missing `{needle}` in\n{t}");
        }
    }
}

// ---- constraints -------------------------------------------------------------------------------

mod constraints {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "rooms")]
    pub struct Room {
        #[rooq(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "accounts")]
    #[rooq(unique(columns(tenant, login), name = "accounts_tenant_login_key"))]
    #[rooq(check(name = "accounts_limits", sql = "credit_limit >= 0 AND credit_limit <= 100000"))]
    pub struct Account {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub tenant: String,
        pub login: String,
        #[rooq(unique(nulls_not_distinct))]
        pub email: Option<String>,
        #[rooq(check = "credit_limit >= 0")]
        pub credit_limit: i32,
        #[rooq(check(sql = "length(phone) >= 6", name = "accounts_phone_len", not_valid))]
        pub phone: Option<String>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "bookings")]
    #[rooq(exclude(name = "bookings_no_overlap", using = "gist", elements("room_id WITH =", "during WITH &&")))]
    pub struct Booking {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = Room)]
        pub room_id: i32,
        pub during: PgRange<DateTime<Utc>>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "room_rates", primary_key(room_id, valid_at, without_overlaps))]
    pub struct RoomRate {
        #[rooq(references = Room)]
        pub room_id: i32,
        pub valid_at: PgRange<NaiveDate>,
        #[rooq(numeric(10, 2))]
        pub price: Decimal,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        extensions = ["btree_gist"];
        entities   = [Room, Account, Booking, RoomRate];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        let t = super::stmt(&ddl, "CREATE TABLE public.accounts");
        for needle in [
            "CONSTRAINT accounts_email_key UNIQUE NULLS NOT DISTINCT (email)",
            "CONSTRAINT accounts_credit_limit_check CHECK (credit_limit >= 0)",
            "CONSTRAINT accounts_tenant_login_key UNIQUE (tenant, login)",
            "CONSTRAINT accounts_limits CHECK (credit_limit >= 0 AND credit_limit <= 100000)",
        ] {
            assert!(t.contains(needle), "missing `{needle}` in\n{t}");
        }
        assert!(ddl.contains("EXCLUDE USING gist (room_id WITH =, during WITH &&)"), "{ddl}");
        assert!(ddl.contains("PRIMARY KEY (room_id, valid_at WITHOUT OVERLAPS)"), "{ddl}");
    }
}

// ---- foreign keys --------------------------------------------------------------------------------

mod fks {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "authors")]
    pub struct Author {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(unique)]
        pub handle: String,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "regions")]
    pub struct Region {
        #[rooq(primary_key)]
        pub country: String,
        #[rooq(primary_key)]
        pub code: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "books")]
    #[rooq(foreign_key(columns(country, region), references = Region, on_delete = set_null(region)))]
    pub struct Book {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
        #[rooq(references = Author, on_delete = "cascade", inverse = "books", index)]
        pub author_id: i64,
        #[rooq(references(Author, ref_column = "handle", on_update = "cascade"), path = "editor")]
        pub editor_handle: Option<String>,
        #[rooq(references = Self, on_delete = "set null", deferrable, initially_deferred)]
        pub previous_edition_id: Option<i64>,
        pub country: Option<String>,
        pub region: Option<String>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Author, Region, Book];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        // A to-one path per foreign key, named after the column without `_id`.
        let rows: Vec<(String, String, Option<String>)> = ctx
            .select((BOOK.title, BOOK.author().name, BOOK.editor().name))
            .from(BOOK)
            .fetch()
            .await?;
        // `inverse = "books"` adds the to-many path on the parent.
        let prolific: Vec<String> = ctx
            .select(AUTHOR.name)
            .from(AUTHOR)
            .where_(AUTHOR.books().exists(|b| b.title.like("%Dune%")))
            .fetch()
            .await?;
        let _ = (rows, prolific);
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        let t = super::stmt(&ddl, "CREATE TABLE public.books");
        for needle in [
            "CONSTRAINT books_author_id_fkey FOREIGN KEY (author_id)\n        REFERENCES public.authors (id) ON DELETE CASCADE,",
            "CONSTRAINT books_editor_handle_fkey FOREIGN KEY (editor_handle)\n        REFERENCES public.authors (handle) ON UPDATE CASCADE,",
            "CONSTRAINT books_previous_edition_id_fkey FOREIGN KEY (previous_edition_id)\n        REFERENCES public.books (id) ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED,",
            "CONSTRAINT books_country_region_fkey FOREIGN KEY (country, region)\n        REFERENCES public.regions (country, code) ON DELETE SET NULL (region)",
        ] {
            assert!(t.contains(needle), "missing `{needle}` in\n{t}");
        }
        assert!(ddl.contains("CREATE INDEX books_author_id_idx ON public.books (author_id);"), "{ddl}");
        let (sql, _) = rooq::dsl::select((BOOK.title, BOOK.editor().name)).from(BOOK).render();
        assert_eq!(
            sql,
            "SELECT books.title, books_editor.name FROM public.books \
             LEFT JOIN public.authors AS books_editor ON books_editor.handle = books.editor_handle"
        );
    }
}

// ---- indexes -----------------------------------------------------------------------------------

mod indexes {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "events")]
    #[rooq(index(columns(account_id, created_at), include(kind)))]
    #[rooq(index(columns(created_at), where_ = "processed_at IS NULL", name = "events_pending_idx"))]
    #[rooq(index(expr = "lower(email)", unique))]
    #[rooq(index(columns(created_at), method = "brin"))]
    pub struct Event {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub account_id: i64,
        pub kind: String,
        pub email: String,
        #[rooq(index(method = "gin"))]
        pub tags: Vec<String>,
        #[rooq(index(method = "gin", opclass = "jsonb_path_ops"))]
        pub payload: JsonValue,
        pub created_at: DateTime<Utc>,
        pub processed_at: Option<DateTime<Utc>>,
        #[rooq(index)]
        pub correlation_id: Option<Uuid>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Event];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        for needle in [
            "CREATE INDEX events_account_id_created_at_idx ON public.events (account_id, created_at) INCLUDE (kind);",
            "CREATE INDEX events_pending_idx ON public.events (created_at) WHERE processed_at IS NULL;",
            "CREATE INDEX events_tags_idx ON public.events USING gin (tags);",
            "CREATE INDEX events_payload_idx ON public.events USING gin (payload jsonb_path_ops);",
            "CREATE INDEX events_correlation_id_idx ON public.events (correlation_id);",
            "CREATE UNIQUE INDEX events_lower_key ON public.events ((lower(email)));",
            "CREATE INDEX events_created_at_idx ON public.events USING brin (created_at);",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}

// ---- table options -----------------------------------------------------------------------------

mod tables {
    use std::time::Duration;

    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "measurements", partition_by = "RANGE (taken_on)", primary_key(id, taken_on))]
    #[rooq(partition(name = "measurements_2026", values = "FROM ('2026-01-01') TO ('2027-01-01')"))]
    #[rooq(partition(name = "measurements_default", default))]
    pub struct Measurement {
        pub id: i64,
        pub taken_on: NaiveDate,
        pub value: f64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "sessions", unlogged, with_(fillfactor = 70, autovacuum_enabled = true))]
    pub struct Session {
        #[rooq(primary_key)]
        pub token: String,
        pub user_id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "notes")]
    #[rooq(rls(force), policy(name = "notes_owner", using = "owner = current_user", with_check = "owner = current_user"))]
    #[rooq(statistics(name = "notes_owner_topic_stats", kinds(ndistinct, dependencies), columns(owner, topic)))]
    pub struct Note {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub owner: String,
        pub topic: String,
        pub body: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "legacy_users", external)]
    pub struct LegacyUser {
        #[rooq(primary_key)]
        pub id: i32,
        pub login: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "remote_orders", foreign_table(server = "warehouse", options(schema_name = "public", table_name = "orders")))]
    pub struct RemoteOrder {
        #[rooq(primary_key, fdw_options(column_name = "order_id"))]
        pub id: i64,
        pub total: Option<i64>,
    }

    #[derive(Entity, Clone)]
    #[rooq(table = "patients", debug)]
    pub struct Patient {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(pii)]
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "articles", implements(SoftDelete, Timestamps))]
    pub struct Article {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub title: String,
        pub deleted_at: Option<DateTime<Utc>>,
        #[rooq(default = "now()")]
        pub created_at: DateTime<Utc>,
        #[rooq(timestamp)]
        pub updated_at: DateTime<Utc>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Measurement, Session, Note, LegacyUser, RemoteOrder, Patient, Article];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let recent: Vec<Article> = ctx
            .select_from(ARTICLE)
            .where_(ARTICLE.live() & ARTICLE.created_since(Utc::now() - Duration::from_secs(7 * 86_400)))
            .fetch_into()
            .await?;
        let _ = recent;
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        for needle in [
            ") PARTITION BY RANGE (taken_on);",
            "CREATE TABLE public.measurements_2026 PARTITION OF public.measurements FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');",
            "CREATE TABLE public.measurements_default PARTITION OF public.measurements DEFAULT;",
            "CREATE UNLOGGED TABLE public.sessions (",
            ") WITH (autovacuum_enabled = on, fillfactor = 70);",
            "CREATE STATISTICS public.notes_owner_topic_stats (ndistinct, dependencies) ON owner, topic FROM public.notes;",
            "ALTER TABLE public.notes ENABLE ROW LEVEL SECURITY;",
            "ALTER TABLE public.notes FORCE ROW LEVEL SECURITY;",
            "CREATE POLICY notes_owner ON public.notes AS PERMISSIVE FOR ALL TO PUBLIC USING (owner = current_user) WITH CHECK (owner = current_user);",
            "CREATE FOREIGN TABLE public.remote_orders (\n    id    bigint OPTIONS (column_name 'order_id') NOT NULL,",
            ") SERVER warehouse OPTIONS (schema_name 'public', table_name 'orders');",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
        let mine = rooq::schema::ddl::render_schema(&S::model(), false);
        assert!(!mine.contains("legacy_users"), "{mine}");
        let p = Patient { id: 1, name: "Ada".into() };
        assert_eq!(format!("{p:?}"), r#"Patient { id: 1, name: "[redacted]", .. }"#);
    }
}

// ---- views -------------------------------------------------------------------------------------

mod views {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "customers")]
    pub struct Customer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(len = 40)]
        pub city: String,
        pub active: bool,
    }

    /// A view from raw SQL.
    #[derive(View, Debug, Clone)]
    #[rooq(view = "active_customers", sql = "SELECT id, city FROM public.customers WHERE active")]
    pub struct ActiveCustomer {
        pub id: i64,
        #[rooq(len = 40)]
        pub city: String,
    }

    /// A materialized view from a Rooq query, with a unique index.
    #[derive(View, Debug, Clone)]
    #[rooq(view = "customer_cities", materialized, query = customer_cities)]
    #[rooq(index(columns(id), unique))]
    pub struct CustomerCity {
        pub id: i64,
        #[rooq(len = 40)]
        pub city: String,
    }

    pub fn customer_cities() -> rooq::Select<(rooq::Column<i64>, rooq::Column<String>)> {
        rooq::select((CUSTOMER.id, CUSTOMER.city))
            .from(CUSTOMER)
            .where_(CUSTOMER.city.ne(lit::<String>("nowhere")))
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Customer];
        views      = [ActiveCustomer, CustomerCity];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let active: Vec<ActiveCustomer> = ctx.select_from(ACTIVE_CUSTOMER).fetch_into().await?;
        ctx.refresh_materialized(CUSTOMER_CITY).concurrently().await?;
        let cities: Vec<String> = ctx.select(CUSTOMER_CITY.city).from(CUSTOMER_CITY).fetch().await?;
        let _ = (active, cities);
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        for needle in [
            "CREATE VIEW public.active_customers (id, city) AS\nSELECT id, city FROM public.customers WHERE active;",
            "CREATE MATERIALIZED VIEW public.customer_cities (id, city) AS\n\
             SELECT customers.id, customers.city FROM public.customers WHERE customers.city <> 'nowhere';",
            "CREATE UNIQUE INDEX customer_cities_id_key ON public.customer_cities (id);",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}

// ---- operational features (as in a production schema) -------------------------------------

mod ops {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "customers", soft_delete(cascade = [Customer::carts]))]
    pub struct Customer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(encrypted(key = "pii", searchable))]
        pub email: String,
        pub deleted_at: Option<DateTime<Utc>>,
        #[rooq(one_to_many(mapped_by = Cart::customer_id, orphan_removal))]
        pub carts: Rel<Vec<Cart>>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "carts", soft_delete)]
    pub struct Cart {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = Customer, on_delete = "cascade")]
        pub customer_id: i64,
        pub deleted_at: Option<DateTime<Utc>>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "titles", history(mode = "system_versioned"), lock_timeout = "2s", warm)]
    pub struct Title {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub name: String,
        #[rooq(skewed)]
        pub status: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders", emit_changes(topic = "shop.order"), read_from = "primary")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(references = Customer)]
        pub customer_id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(
        table = "page_views",
        durability = "relaxed",
        profile = "append_only",
        layout = "packed",
        retention(keep = "30 days", by = viewed_at)
    )]
    pub struct PageView {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub path: String,
        pub viewed_at: DateTime<Utc>,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "shipment_jobs", queue(lease = "5 minutes", max_attempts = 5, backoff = "exponential(1s, 1h)"))]
    pub struct ShipmentJob {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub order_id: i64,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(
        table = "sales",
        partition_by = "range (sold_at)",
        partitions(interval = "1 month", premake = 2, retention = "24 months", on_expire = "drop")
    )]
    pub struct Sale {
        #[rooq(primary_key)]
        pub id: i64,
        #[rooq(primary_key)]
        pub sold_at: DateTime<Utc>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 19;
        extensions = ["btree_gist"];
        outbox     = true;
        entities   = [Customer, Cart, Title, Order, PageView, ShipmentJob, Sale];
    }

    #[test]
    fn builds() {
        let ddl = super::ddl::<S>();
        assert!(ddl.contains("CREATE TABLE public.titles_history"), "{ddl}");
    }
}

// ---- schema! ---------------------------------------------------------------------------------

mod registry {
    use rooq::prelude::*;

    #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Format {
        Hardcover,
        Paperback,
        Ebook,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "titles", schema = "catalog")]
    pub struct Title {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(collate = "case_insensitive")]
        pub name: String,
        pub format: Format,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "events", partition_by = "RANGE (at)", primary_key(id, at))]
    pub struct Event {
        pub id: i64,
        pub at: NaiveDate,
    }

    rooq::schema! {
        /// The application's schema.
        pub struct AppSchema;
        pg_version = 18;
        schemas    = ["catalog"];
        extensions = ["pg_trgm"];
        collations = [case_insensitive(provider = "icu", locale = "und-u-ks-level2", deterministic = false)];
        types      = [Format];
        entities   = [Title, Event];
        sequences  = [invoice_number_seq(start = 1000, increment = 1)];
        partitions = [Event in events_2026 for "VALUES FROM ('2026-01-01') TO ('2027-01-01')"];
        raw_sql    = ["CREATE INDEX titles_name_trgm_idx ON catalog.titles USING gin (name gin_trgm_ops)"];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<AppSchema>();
        for needle in [
            "CREATE EXTENSION IF NOT EXISTS pg_trgm;",
            "CREATE SCHEMA IF NOT EXISTS catalog;",
            "CREATE COLLATION public.case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false);",
            "CREATE TYPE public.format AS ENUM ('hardcover', 'paperback', 'ebook');",
            "CREATE SEQUENCE public.invoice_number_seq START WITH 1000;",
            "    name   text COLLATE case_insensitive NOT NULL,",
            "CREATE TABLE public.events_2026 PARTITION OF public.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');",
            "CREATE INDEX titles_name_trgm_idx ON catalog.titles USING gin (name gin_trgm_ops)",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}

mod registry_ops {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "stores", global)]
    pub struct Store {
        #[rooq(primary_key)]
        pub id: i64,
        pub name: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders", tenant_scoped)]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(tenant)]
        pub store_id: i64,
        pub total: i64,
    }

    rooq::schema! {
        pub struct ShopSchema;
        pg_version   = 18;
        tenancy      = shared(column = "store_id", ty = i64, setting = "app.store_id");
        roles        { owner = "shop_owner", runtime = "shop_app", readonly = "shop_ro" }
        publications { analytics = { entities = [Order] } }
        outbox       = true;
        idempotency  = true;
        subject_keys = true;
        entities     = [Store, Order];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<ShopSchema>();
        for needle in [
            "store_id bigint NOT NULL DEFAULT NULLIF(current_setting('app.store_id', true), '')::bigint,",
            "CREATE TABLE public.rooq_outbox (",
            "CREATE TABLE public.rooq_idempotency (",
            "CREATE TABLE public.rooq_subject_keys (",
            "CREATE PUBLICATION analytics FOR TABLE public.orders;",
            "GRANT SELECT ON public.orders TO shop_ro;",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}
