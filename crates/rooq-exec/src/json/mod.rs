//! JSON / JSONB: the types and operators of `rooq-dsl` and `rooq-core`, plus
//! [`DslContext::json_backfill`](crate::DslContext::json_backfill), which
//! rewrites stored documents that no longer decode.
//!
//! ```
//! # use rooq::prelude::*;
//! use rooq::dsl::select;
//!
//! #[derive(Entity, Debug, Clone)]
//! #[rooq(table = "events")]
//! pub struct Event {
//!     #[rooq(primary_key, identity = "always")]
//!     pub id: i64,
//!     pub payload: JsonValue,
//! }
//! # rooq::schema! { pub struct S; pg_version = 18; entities = [Event]; }
//!
//! let (sql, _) = select(EVENT.id).from(EVENT).where_(EVENT.payload.has_key("isbn")).render();
//! assert_eq!(sql, "SELECT events.id FROM public.events WHERE events.payload ? $1");
//! ```

pub use rooq_core::json::*;

mod backfill;

pub use backfill::*;
