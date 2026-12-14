//! Compile checks for the snippets of `docs/types.md`.
//!
//! Every Rust block of the guide appears here, and the SQL and DDL the guide
//! shows are checked. Run with `cargo test -p rooq-doc-schema --test guide_types`.

#![allow(dead_code)]

use rooq::prelude::*;

fn ddl<S: SchemaDef>() -> String {
    rooq::schema::ddl::render_schema(&S::model(), true)
}

// ---- the built-in mapping ------------------------------------------------------------------

mod builtin {
    use std::net::IpAddr;

    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "everything")]
    pub struct Everything {
        #[rooq(primary_key)]
        pub id: i64,
        pub flag: bool,
        pub small: i16,
        pub int: i32,
        pub real: f32,
        pub double: f64,
        pub text: String,
        pub bytes: Vec<u8>,
        pub amount: Decimal,
        pub uuid: Uuid,
        pub day: NaiveDate,
        pub time: NaiveTime,
        pub local: NaiveDateTime,
        pub at: DateTime<Utc>,
        pub doc: JsonValue,
        pub tags: Vec<String>,
        pub nickname: Option<String>,
        pub during: PgRange<DateTime<Utc>>,
        pub retention: PgInterval,
        pub balance: PgMoney,
        pub location: PgPoint,
        pub flags: PgBits,
        pub ip: IpAddr,
        pub owner_oid: u32,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Everything];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        for needle in [
            "flag      boolean NOT NULL",
            "small     smallint NOT NULL",
            "int       integer NOT NULL",
            "real      real NOT NULL",
            "double    double precision NOT NULL",
            "text      text NOT NULL",
            "bytes     bytea NOT NULL",
            "amount    numeric NOT NULL",
            "uuid      uuid NOT NULL",
            "day       date NOT NULL",
            "time      time NOT NULL",
            "local     timestamp NOT NULL",
            "at        timestamptz NOT NULL",
            "doc       jsonb NOT NULL",
            "tags      text[] NOT NULL",
            "nickname  text,",
            "during    tstzrange NOT NULL",
            "retention interval NOT NULL",
            "balance   money NOT NULL",
            "location  point NOT NULL",
            "flags     varbit NOT NULL",
            "ip        inet NOT NULL",
            "owner_oid oid NOT NULL",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}

// ---- nullability -------------------------------------------------------------------------------

mod nullability {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "people")]
    pub struct Person {
        #[rooq(primary_key)]
        pub id: i64,
        pub email: Option<String>, // email text
        pub name: String,          // name text NOT NULL
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Person];
    }

    pub fn conditions() {
        let _ = PERSON.email.eq("a@example.com");
        let _ = PERSON.name.eq("Ada");
        let _ = PERSON.email.is_null() | PERSON.email.is_not_null();
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        assert!(ddl.contains("email text,\n    name  text NOT NULL,"), "{ddl}");
    }
}

// ---- enums ---------------------------------------------------------------------------------

mod enums {
    use rooq::prelude::*;

    #[derive(PgEnum, Debug, Clone, Copy, PartialEq, Eq)]
    #[rooq(name = "order_state", rename_all = "SCREAMING_SNAKE_CASE")]
    pub enum OrderState {
        New,
        Paid,
        #[rooq(rename = "SHIPPED_OUT", renamed_from = "SENT")]
        Shipped,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(default = "'NEW'")]
        pub state: OrderState,
        pub history: Vec<OrderState>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        types      = [OrderState];
        entities   = [Order];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let open: Vec<i64> = ctx
            .select(ORDER.id)
            .from(ORDER)
            .where_(ORDER.state.ne(OrderState::Shipped))
            .fetch()
            .await?;
        let _ = open;
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        assert!(ddl.contains("CREATE TYPE public.order_state AS ENUM ('NEW', 'PAID', 'SHIPPED_OUT');"), "{ddl}");
        assert!(ddl.contains("history public.order_state[] NOT NULL"), "{ddl}");
    }
}

// ---- composites, domains, ranges ----------------------------------------------------------

mod custom {
    use rooq::prelude::*;

    #[derive(PgComposite, Debug, Clone, PartialEq)]
    #[rooq(name = "address")]
    pub struct Address {
        pub street: String,
        pub city: String,
        #[rooq(rename = "postal_code", sql_type = "varchar(10)")]
        pub zip: Option<String>,
    }

    #[derive(PgDomain, Debug, Clone, PartialEq, Eq, Hash)]
    #[rooq(name = "email", check = "VALUE ~ '^[^@[:space:]]+@[^@[:space:]]+$'", check = "length(VALUE) <= 320")]
    pub struct Email(pub String);

    #[derive(PgDomain, Debug, Clone, Copy, PartialEq)]
    #[rooq(name = "percentage", base = "numeric(5,2)", not_null, default = "0", check = "VALUE BETWEEN 0 AND 100")]
    pub struct Percentage(pub Decimal);

    #[derive(PgRange, Debug, Clone, PartialEq)]
    #[rooq(name = "floatrange", subtype = "float8", multirange = "floatmultirange")]
    pub struct FloatRange(pub PgRange<f64>);

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "customers")]
    pub struct Customer {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub email: Email,
        pub billing: Option<Address>,
        pub discount: Percentage,
        pub score_band: Option<FloatRange>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        types      = [Address, Email, Percentage, FloatRange];
        entities   = [Customer];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let c = ctx
            .insert_new(NewCustomer {
                email: Email("ada@example.com".into()),
                billing: Some(Address { street: "1 Main St".into(), city: "Springfield".into(), zip: None }),
                discount: Percentage(Decimal::new(15, 0)),
                score_band: Some(FloatRange(PgRange::closed_open(0.5, 1.5))),
            })
            .await?;
        let _ = c;
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        assert!(ddl.contains("CREATE TYPE public.address AS (street text, city text, postal_code varchar(10));"), "{ddl}");
        assert!(
            ddl.contains("CREATE TYPE public.floatrange AS RANGE (SUBTYPE = float8, MULTIRANGE_TYPE_NAME = public.floatmultirange);"),
            "{ddl}"
        );
        assert!(ddl.contains(
            "CREATE DOMAIN public.email AS text CONSTRAINT email_check CHECK (VALUE ~ '^[^@[:space:]]+@[^@[:space:]]+$') \
             CONSTRAINT email_check1 CHECK (length(VALUE) <= 320);"
        ), "{ddl}");
        assert!(ddl.contains(
            "CREATE DOMAIN public.percentage AS numeric(5,2) DEFAULT 0 NOT NULL CONSTRAINT percentage_check CHECK (VALUE BETWEEN 0 AND 100);"
        ), "{ddl}");
    }
}

// ---- ranges and the other value types -------------------------------------------------------

mod values {
    use std::ops::Bound;

    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "bookings")]
    pub struct Booking {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        pub room: i32,
        pub during: PgRange<DateTime<Utc>>,
        pub stay: PgRange<NaiveDate>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Booking];
    }

    pub async fn snippet(ctx: DslContext, at: DateTime<Utc>) -> rooq::Result<()> {
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, 7, d).unwrap();
        ctx.insert_new(NewBooking {
            room: 1,
            during: PgRange::new(Bound::Included(at), Bound::Unbounded),
            stay: PgRange::closed_open(day(1), day(8)), // [2026-07-01, 2026-07-08)
        })
        .await?;

        let busy: Vec<i64> = ctx
            .select(BOOKING.id)
            .from(BOOKING)
            .where_(BOOKING.during.contains_value(at) | BOOKING.stay.overlaps_range(PgRange::closed(day(5), day(6))))
            .fetch()
            .await?;
        let _ = busy;
        Ok(())
    }

    #[test]
    fn value_types() {
        let i = PgInterval::new(1, 2, 3_000_000); // 1 month, 2 days, 3 seconds
        assert_eq!((i.months, i.days, i.microseconds), (1, 2, 3_000_000));
        assert_eq!(PgInterval::days(7), PgInterval::new(0, 7, 0));
        assert_eq!(PgInterval::seconds(90), PgInterval::new(0, 0, 90_000_000));

        let bits = PgBits::parse("10110").unwrap();
        assert_eq!((bits.len, bits.get(0), bits.get(1)), (5, Some(true), Some(false)));
        assert_eq!(bits.to_string(), "10110");

        let price = PgMoney(12_34); // $12.34 with lc_monetary = en_US
        let here = PgPoint { x: 1.5, y: -2.0 };
        let _ = (price, here);

        let r = PgRange::closed_open(1, 10);
        assert_eq!((r.lower, r.upper, r.empty), (std::ops::Bound::Included(1), std::ops::Bound::Excluded(10), false));
        assert!(PgRange::<i32>::empty().empty);
    }

    #[test]
    fn range_sql() {
        let at = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
        let (sql, _) = rooq::dsl::select(BOOKING.id)
            .from(BOOKING)
            .where_(BOOKING.during.contains_value(at))
            .render();
        assert_eq!(sql, "SELECT bookings.id FROM public.bookings WHERE bookings.during @> $1::timestamptz");
    }
}

// ---- arrays ----------------------------------------------------------------------------------

mod arrays {
    use rooq::prelude::*;

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "posts")]
    pub struct Post {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(default = "'{}'")]
        pub tags: Vec<String>,
        pub scores: Option<Vec<i32>>,
        #[rooq(array_dims = 2)]
        pub grid: Option<PgArray<i32>>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Post];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let rust: Vec<i64> = ctx
            .select(POST.id)
            .from(POST)
            .where_(POST.tags.contains(["rust"]))
            .fetch()
            .await?;
        let either: Vec<i64> = ctx
            .select(POST.id)
            .from(POST)
            .where_(POST.tags.overlaps(["rust", "sql"]))
            .fetch()
            .await?;
        let grid = PgArray::from_rows(vec![vec![1, 2], vec![3, 4]]);
        assert_eq!(grid.dims, [2, 2]);
        let _ = (rust, either);
        Ok(())
    }

    #[test]
    fn sql() {
        let (sql, _) = rooq::dsl::select(POST.id).from(POST).where_(POST.tags.contains(["rust"])).render();
        assert_eq!(sql, "SELECT posts.id FROM public.posts WHERE posts.tags @> $1");
        let (sql, _) = rooq::dsl::select(POST.id).from(POST).where_(POST.tags.overlaps(["rust", "sql"])).render();
        assert_eq!(sql, "SELECT posts.id FROM public.posts WHERE posts.tags && $1");
        let ddl = super::ddl::<S>();
        assert!(ddl.contains("grid   integer[][],"), "{ddl}");
    }
}

// ---- embeddables -------------------------------------------------------------------------------

mod embed {
    use rooq::prelude::*;

    /// An amount with its currency.
    #[derive(Embeddable, Debug, Clone, PartialEq)]
    pub struct Money {
        #[rooq(numeric(12, 2))]
        pub amount: Decimal,
        #[rooq(char_len = 3)]
        pub currency: String,
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "orders")]
    pub struct Order {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(embed)]
        pub total: Money,
        #[rooq(embed(prefix = "ship_"))]
        pub shipping: Money,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Order];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let eur = |cents| Money { amount: Decimal::new(cents, 2), currency: "EUR".into() };
        let mut order = ctx.insert_new(NewOrder { total: eur(42_00), shipping: eur(4_90) }).await?;

        let big: Vec<i64> = ctx
            .select(ORDER.id)
            .from(ORDER)
            .where_(ORDER.total.amount.gt(Decimal::new(100_00, 2)) & ORDER.total.currency.eq("EUR"))
            .fetch()
            .await?;

        order.set_shipping(eur(0));
        order.store().await?;
        let _ = big;
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        for needle in [
            "total_amount   numeric(12,2) NOT NULL",
            "total_currency char(3) NOT NULL",
            "ship_amount    numeric(12,2) NOT NULL",
            "ship_currency  char(3) NOT NULL",
        ] {
            assert!(ddl.contains(needle), "missing `{needle}` in\n{ddl}");
        }
    }
}

// ---- JSON ----------------------------------------------------------------------------------------

mod json {
    use rooq::prelude::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
    #[serde(rename_all = "camelCase")]
    pub struct Dimensions {
        pub width_mm: i32,
        pub height_mm: i32,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
    #[serde(rename_all = "camelCase")]
    pub struct Specs {
        pub weight_g: i32,
        pub dimensions: Dimensions,
        pub color: Option<String>,
        #[serde(default)]
        pub certifications: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonFields)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Event {
        OrderPlaced { order_id: i64 },
        OrderShipped { order_id: i64, carrier: String },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Prefs {
        pub theme: String,
    }

    /// Documents written before `weightG` existed stored `{"weight": …}`.
    pub fn upgrade_specs(old: JsonValue) -> Result<Specs, String> {
        let weight = old.get("weight").and_then(JsonValue::as_i64).ok_or("no weight")?;
        Ok(Specs {
            weight_g: weight as i32,
            dimensions: Dimensions { width_mm: 0, height_mm: 0 },
            color: None,
            certifications: Vec::new(),
        })
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "products")]
    #[rooq(index(json_path(specs, dimensions, width_mm)))]
    pub struct Product {
        #[rooq(primary_key, identity = "always")]
        pub id: i64,
        #[rooq(jsonb(shape_check = "types", update = "paths", upgrade = upgrade_specs))]
        pub specs: Specs,
        #[rooq(jsonb(shape_check = "keys"))]
        pub last_event: Option<Event>,
        pub prefs: Json<Prefs>,
        #[rooq(jsonb(object), default = "'{}'")]
        pub attributes: JsonValue,
        #[rooq(json(object))]
        pub raw_order: Option<JsonText<JsonValue>>,
        pub imported: Option<JsonLenient<Specs>>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Product];
    }

    pub async fn snippet(ctx: DslContext) -> rooq::Result<()> {
        let s = PRODUCT.specs.fields();
        let heavy_red: Vec<Product> = ctx
            .select_from(PRODUCT)
            .where_(s.weight_g().gt(400) & s.color().eq("red") & s.certifications().contains_elem("CE".into()))
            .order_by(s.dimensions().width_mm().desc())
            .fetch_into()
            .await?;

        let e = PRODUCT.last_event.fields();
        let placed: Vec<i64> = ctx.select(PRODUCT.id).from(PRODUCT).where_(e.is_order_placed()).fetch().await?;

        let branded: Vec<i64> = ctx
            .select(PRODUCT.id)
            .from(PRODUCT)
            .where_(PRODUCT.attributes.has_key("brand") & PRODUCT.attributes.get_text("brand").eq("acme"))
            .fetch()
            .await?;
        let _ = (heavy_red, placed, branded);
        Ok(())
    }

    pub async fn snippet_update(ctx: DslContext) -> rooq::Result<()> {
        let mut p = ctx.fetch_by_pk(PRODUCT, 1).await?;
        p.update_specs(|s| {
            s.dimensions.width_mm = 120;
            s.color = None;
        });
        p.store().await?; // writes only the two changed paths
        Ok(())
    }

    pub async fn snippet_lenient(ctx: DslContext) -> rooq::Result<()> {
        let p = ctx.fetch_by_pk(PRODUCT, 1).await?;
        match &p.imported {
            Some(JsonLenient::Parsed(specs)) => println!("{} g", specs.weight_g),
            Some(JsonLenient::Invalid { raw, error }) => eprintln!("bad document {raw}: {error}"),
            None => {}
        }
        Ok(())
    }

    pub async fn snippet_backfill(ctx: DslContext) -> rooq::Result<()> {
        let rewritten = ctx.json_backfill(PRODUCT.specs, upgrade_specs).batch_size(500).run().await?;
        println!("{rewritten} documents upgraded");
        Ok(())
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        let s = PRODUCT.specs.fields();
        let (sql, _) = rooq::dsl::select(PRODUCT.id)
            .from(PRODUCT)
            .where_(s.weight_g().gt(400) & s.dimensions().width_mm().lt(200))
            .render();
        assert_eq!(
            sql,
            "SELECT products.id FROM public.products WHERE ((products.specs ->> 'weightG')::int4 > $1 \
             AND (products.specs -> 'dimensions' ->> 'widthMm')::int4 < $2)"
        );
        assert!(ddl.contains(
            "CREATE INDEX products_specs_dimensions_width_mm_idx ON public.products (((specs -> 'dimensions' ->> 'widthMm')::int4));"
        ), "{ddl}");
        assert!(ddl.contains(
            "CONSTRAINT products_last_event_shape CHECK (jsonb_typeof(last_event) = 'object' AND last_event ->> 'type' IN ('order_placed', 'order_shipped'))"
        ), "{ddl}");
        assert!(ddl.contains("CONSTRAINT products_raw_order_type CHECK (raw_order IS JSON OBJECT)"), "{ddl}");
    }
}

// ---- converters --------------------------------------------------------------------------------

mod converters {
    use rooq::prelude::*;

    /// Stores a `u64` counter in a `bigint` column.
    pub struct U64AsBigint;

    impl Converter for U64AsBigint {
        type Rust = u64;
        type Db = i64;
        fn to_db(v: &u64) -> Result<i64, BoxError> {
            Ok(i64::try_from(*v)?)
        }
        fn from_db(v: i64) -> Result<u64, BoxError> {
            Ok(u64::try_from(v)?)
        }
    }

    #[derive(Entity, Debug, Clone)]
    #[rooq(table = "counters")]
    pub struct Counter {
        #[rooq(primary_key)]
        pub name: String,
        #[rooq(convert = U64AsBigint)]
        pub hits: u64,
        #[rooq(convert = U64AsBigint)]
        pub peak: Option<u64>,
    }

    rooq::schema! {
        pub struct S;
        pg_version = 18;
        entities   = [Counter];
    }

    #[test]
    fn ddl() {
        let ddl = super::ddl::<S>();
        println!("{ddl}");
        assert!(ddl.contains("hits bigint NOT NULL"), "{ddl}");
        assert!(ddl.contains("peak bigint,"), "{ddl}");
    }
}
