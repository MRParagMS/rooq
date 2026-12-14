//! `ctx.json_backfill`: rewrites stored JSON documents that no longer
//! decode into their Rust type.

#[allow(unused_imports)]
use super::*;
use std::fmt::Display;

use postgres_types::Json;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::dsl::Column;
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::types::PgType;


/// A pending backfill of a typed JSON column, from
/// [`DslContext::json_backfill`]: rewrites every stored document that no
/// longer decodes, in `ctid` batches. Run it before a migration that
/// tightens a shape check.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonFields)]
/// pub struct Dimensions {
///     pub width_mm: i32,
///     pub height_mm: i32,
/// }
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "parcels")]
/// pub struct Parcel {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(jsonb(shape_check = "keys"))]
///     pub size: Dimensions,
/// }
/// # rooq::schema! { pub struct S; pg_version = 18; entities = [Parcel]; }
///
/// /// Version 1 stored `{"w": …, "h": …}`.
/// fn upgrade(old: JsonValue) -> Result<Dimensions, String> {
///     let n = |k: &str| old.get(k).and_then(JsonValue::as_i64).ok_or(format!("no {k}"));
///     Ok(Dimensions { width_mm: n("w")? as i32, height_mm: n("h")? as i32 })
/// }
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let rewritten = ctx.json_backfill(PARCEL.size, upgrade).batch_size(500).run().await?;
/// println!("{rewritten} documents upgraded");
/// # Ok(())
/// # }
/// ```
pub struct JsonBackfill<B> {
    ctx: DslContext,
    schema: &'static str,
    table: &'static str,
    column: &'static str,
    batch: i64,
    upgrade: Box<dyn Fn(Value) -> std::result::Result<B, String> + Send + Sync>,
}

impl<B: Serialize + DeserializeOwned> JsonBackfill<B> {
    /// Rows read per query (default 1000, at least 1). Each rewritten
    /// document is its own `UPDATE`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonFields)]
    /// pub struct Dimensions {
    ///     pub width_mm: i32,
    ///     pub height_mm: i32,
    /// }
    ///
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "parcels")]
    /// pub struct Parcel {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(jsonb(shape_check = "keys"))]
    ///     pub size: Dimensions,
    /// }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Parcel]; }
    ///
    /// /// Version 1 stored `{"w": …, "h": …}`.
    /// fn upgrade(old: JsonValue) -> Result<Dimensions, String> {
    ///     let n = |k: &str| old.get(k).and_then(JsonValue::as_i64).ok_or(format!("no {k}"));
    ///     Ok(Dimensions { width_mm: n("w")? as i32, height_mm: n("h")? as i32 })
    /// }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// ctx.json_backfill(PARCEL.size, upgrade).batch_size(100).run().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn batch_size(mut self, n: usize) -> Self {
        self.batch = n.max(1) as i64;
        self
    }

    /// Rewrites the documents that fail to decode; returns how many were
    /// rewritten.
    ///
    /// Documents that decode, and NULLs, are left alone. Rows are visited in
    /// `ctid` order; each batch and each rewrite is a separate statement, so
    /// the work isn't one long transaction (unless the context is one).
    ///
    /// # Errors
    ///
    /// `Error::Unsupported` with the upgrade function's message when it
    /// fails on a document (documents rewritten before that stay rewritten);
    /// database errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonFields)]
    /// pub struct Dimensions {
    ///     pub width_mm: i32,
    ///     pub height_mm: i32,
    /// }
    ///
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "parcels")]
    /// pub struct Parcel {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(jsonb(shape_check = "keys"))]
    ///     pub size: Dimensions,
    /// }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Parcel]; }
    ///
    /// /// Version 1 stored `{"w": …, "h": …}`.
    /// fn upgrade(old: JsonValue) -> Result<Dimensions, String> {
    ///     let n = |k: &str| old.get(k).and_then(JsonValue::as_i64).ok_or(format!("no {k}"));
    ///     Ok(Dimensions { width_mm: n("w")? as i32, height_mm: n("h")? as i32 })
    /// }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let n = ctx.json_backfill(PARCEL.size, upgrade).run().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn run(self) -> Result<u64> {
        let tq = crate::ident::qualified(self.schema, self.table);
        let col = quote_ident(self.column);
        let select = format!(
            "SELECT ctid::text, {col} FROM {tq} WHERE ctid > $1::text::tid ORDER BY ctid LIMIT $2"
        );
        let update = format!("UPDATE {tq} SET {col} = $2 WHERE ctid = $1::text::tid");
        let mut last = "(0,0)".to_string();
        let mut rewritten = 0u64;
        loop {
            let rows = self.ctx.query(&select, &[&last, &self.batch]).await?;
            let Some(end) = rows.last() else {
                break;
            };
            last = end.get::<_, String>(0);
            for row in &rows {
                let Some(Json(doc)) = row.get::<_, Option<Json<Value>>>(1) else {
                    continue;
                };
                if serde_json::from_value::<B>(doc.clone()).is_ok() {
                    continue;
                }
                let new = (self.upgrade)(doc).map_err(Error::Unsupported)?;
                let value = serde_json::to_value(&new)
                    .map_err(|e| Error::Unsupported(e.to_string()))?;
                let ctid: String = row.get(0);
                rewritten += self.ctx.execute(&update, &[&ctid, &Json(value)]).await?;
            }
            if (rows.len() as i64) < self.batch {
                break;
            }
        }
        Ok(rewritten)
    }
}

impl DslContext {
    /// Rewrites documents of a typed JSON column that no longer decode, with
    /// `upgrade`.
    ///
    /// Returns a [`JsonBackfill`]; call [`run`](JsonBackfill::run) on it.
    /// `upgrade` receives the stored document and returns the new value,
    /// which is written back as JSON.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonFields)]
    /// pub struct Dimensions {
    ///     pub width_mm: i32,
    ///     pub height_mm: i32,
    /// }
    ///
    /// #[derive(Entity, Debug, Clone)]
    /// #[rooq(table = "parcels")]
    /// pub struct Parcel {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(jsonb(shape_check = "keys"))]
    ///     pub size: Dimensions,
    /// }
    /// # rooq::schema! { pub struct S; pg_version = 18; entities = [Parcel]; }
    ///
    /// /// Version 1 stored `{"w": …, "h": …}`.
    /// fn upgrade(old: JsonValue) -> Result<Dimensions, String> {
    ///     let n = |k: &str| old.get(k).and_then(JsonValue::as_i64).ok_or(format!("no {k}"));
    ///     Ok(Dimensions { width_mm: n("w")? as i32, height_mm: n("h")? as i32 })
    /// }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rewritten = ctx.json_backfill(PARCEL.size, upgrade).run().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn json_backfill<C, B, E>(
        &self,
        column: Column<C>,
        upgrade: fn(Value) -> std::result::Result<B, E>,
    ) -> JsonBackfill<B>
    where
        C: PgType<Base = B>,
        B: JsonFields + 'static,
        E: Display + 'static,
    {
        let src = column.source();
        JsonBackfill {
            ctx: self.clone(),
            schema: src.schema,
            table: src.table,
            column: column.name(),
            batch: 1000,
            upgrade: Box::new(move |v| upgrade(v).map_err(|e| e.to_string())),
        }
    }
}
