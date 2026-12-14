//! Entity write hooks: change events written by Rooq's own write path
//! (`emit_changes(via = "app")`) and per-entity `lock_timeout` floors.
//!
//! App-mode events go into `rooq_outbox` in the same statement as the write,
//! through data-modifying CTEs, so they commit or roll back with it:
//!
//! ```sql
//! WITH rooq_b AS (SELECT * FROM t WHERE <cond>),          -- UPDATE only: the before image
//!      rooq_w AS (UPDATE t SET … WHERE <cond> RETURNING *),
//!      rooq_o AS (INSERT INTO public.rooq_outbox (topic, key, payload)
//!                 SELECT 'topic', rooq_w.id::text,
//!                        jsonb_build_object('op', 'update', 'before', …, 'after', …)
//!                 FROM rooq_w JOIN rooq_b ON …)
//! SELECT <returning> FROM rooq_w
//! ```
//!
//! All CTEs of one statement see the same snapshot, so `rooq_b` holds the rows
//! as they were before the update.

use crate::error::Result;
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::meta::EntityMeta;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteOp {
    Insert,
    Update,
    Delete,
}

/// One write statement on an entity table, before rendering.
pub(crate) struct Write<'a> {
    pub meta: &'static EntityMeta,
    pub op: WriteOp,
    /// Leading CTEs, without `WITH` (`__n AS (…)`), or empty.
    pub ctes: &'a str,
    /// The statement without `RETURNING`.
    pub dml: &'a str,
    /// For an `UPDATE`: the `FROM` item and condition selecting the rows it changes.
    pub before: Option<(&'a str, &'a str)>,
    /// The caller's `RETURNING` list.
    pub returning: Option<&'a str>,
}

/// `to_jsonb(r) - '{a,b}'::text[]`.
fn row_json(r: &str, excluded: &[&str]) -> String {
    if excluded.is_empty() {
        format!("to_jsonb({r})")
    } else {
        format!(
            "(to_jsonb({r}) - '{{{}}}'::text[])",
            excluded
                .iter()
                .map(|c| c.replace('\'', "''"))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

/// The event key: the primary key as text (a JSON array for composite keys).
pub(crate) fn key_text(meta: &EntityMeta, r: &str) -> String {
    let pk = meta.primary_key();
    let cols: Vec<String> = pk
        .iter()
        .map(|c| format!("{r}.{}", quote_ident(c)))
        .collect();
    if cols.len() == 1 {
        format!("{}::text", cols[0])
    } else {
        format!("jsonb_build_array({})::text", cols.join(", "))
    }
}

impl Write<'_> {
    /// Whether this write adds app-mode change events.
    pub fn emits(&self) -> bool {
        self.meta.emit_changes.is_some_and(|e| !e.via_trigger)
            && (self.op != WriteOp::Update || self.before.is_some())
    }

    pub fn sql(&self) -> String {
        let meta = self.meta;
        // Archive mode: deleted rows move to `<table>_archive`.
        let archive = (meta.archive && self.op == WriteOp::Delete).then(|| {
            format!(
                "rooq_a AS (INSERT INTO {} SELECT * FROM rooq_w)",
                crate::ident::qualified(meta.schema, &format!("{}_archive", meta.table))
            )
        });
        let emit = meta.emit_changes.filter(|_| self.emits());
        if emit.is_none() && archive.is_none() {
            let mut s = String::new();
            if !self.ctes.is_empty() {
                s.push_str("WITH ");
                s.push_str(self.ctes);
                s.push(' ');
            }
            s.push_str(self.dml);
            if let Some(r) = self.returning {
                s.push_str(" RETURNING ");
                s.push_str(r);
            }
            return s;
        }
        let mut ctes: Vec<String> = Vec::new();
        if !self.ctes.is_empty() {
            ctes.push(self.ctes.to_string());
        }
        let Some(ec) = emit else {
            ctes.push(format!("rooq_w AS ({} RETURNING *)", self.dml));
            ctes.extend(archive);
            return format!(
                "WITH {} SELECT {} FROM rooq_w",
                ctes.join(", "),
                self.returning.unwrap_or("1")
            );
        };
        let ex = ec.excluded(meta);
        let w = row_json("rooq_w", &ex);
        let (op, before, after, from) = match self.op {
            WriteOp::Insert => ("insert", "NULL".to_string(), w, "rooq_w".to_string()),
            WriteOp::Delete => ("delete", w, "NULL".to_string(), "rooq_w".to_string()),
            WriteOp::Update => {
                let (src, cond) = self.before.expect("checked by emits()");
                ctes.push(format!("rooq_b AS (SELECT * FROM {src} WHERE {cond})"));
                let join = meta
                    .primary_key()
                    .iter()
                    .map(|c| {
                        let q = quote_ident(c);
                        format!("rooq_b.{q} = rooq_w.{q}")
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                (
                    "update",
                    row_json("rooq_b", &ex),
                    w,
                    format!("rooq_w JOIN rooq_b ON {join}"),
                )
            }
        };
        ctes.push(format!("rooq_w AS ({} RETURNING *)", self.dml));
        ctes.extend(archive);
        let topic = ec.topic.replace('\'', "''");
        let key = key_text(meta, "rooq_w");
        if ec.via_logical {
            // A plain CTE runs only when referenced: the final query's
            // one-time filter evaluates it.
            ctes.push(format!(
                "rooq_o AS (SELECT pg_logical_emit_message(true, 'rooq.outbox', \
                 jsonb_build_object('topic', '{topic}', 'key', {key}, 'payload', \
                 jsonb_build_object('op', '{op}', 'before', {before}, 'after', {after}))::text) FROM {from})"
            ));
            return format!(
                "WITH {} SELECT {} FROM rooq_w WHERE (SELECT count(*) FROM rooq_o) >= 0",
                ctes.join(", "),
                self.returning.unwrap_or("1")
            );
        }
        ctes.push(format!(
            "rooq_o AS (INSERT INTO public.rooq_outbox (topic, key, payload) \
             SELECT '{topic}', {key}, jsonb_build_object('op', '{op}', 'before', {before}, 'after', {after}) FROM {from})"
        ));
        format!(
            "WITH {} SELECT {} FROM rooq_w",
            ctes.join(", "),
            self.returning.unwrap_or("1")
        )
    }
}

/// `lock_timeout` in milliseconds, for comparing floors (`500ms`, `1s`, `2min`).
fn millis(v: &str) -> Option<u64> {
    let v = v.trim().trim_matches('\'');
    let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let n: u64 = digits.trim().parse().ok()?;
    Some(match v[digits.len()..].trim() {
        "" | "ms" => n,
        "s" => n * 1000,
        "min" => n * 60_000,
        "h" => n * 3_600_000,
        _ => return None,
    })
}

impl DslContext {
    /// The context a write to `meta` runs on: with the entity's
    /// `lock_timeout` floor applied. Outside a transaction the setting
    /// is transaction-local to the statement; inside one it holds from this
    /// statement on. A lower timeout already in effect is kept.
    pub(crate) async fn writer(&self, meta: &'static EntityMeta) -> Result<DslContext> {
        self.note_write();
        let ctx = self.durable_for(meta).await?;
        let Some(lt) = meta.lock_timeout else {
            return Ok(ctx);
        };
        ctx.lock_floor(lt).await
    }

    /// A transaction that writes only `durability = "relaxed"` entities
    /// commits with `synchronous_commit = off`; the first write to any other
    /// entity restores the server's setting. An explicit
    /// [`with_durability`](Self::with_durability) always wins.
    async fn durable_for(&self, meta: &'static EntityMeta) -> Result<DslContext> {
        use std::sync::atomic::Ordering;
        if self.settings().iter().any(|(n, _)| n == "synchronous_commit") {
            return Ok(self.clone());
        }
        let Some(state) = self.tx_durability() else {
            return Ok(if meta.relaxed_durability {
                self.with_setting("synchronous_commit", "off")
            } else {
                self.clone()
            });
        };
        let new = if meta.relaxed_durability { 1 } else { 2 };
        match (state.fetch_max(new, Ordering::Relaxed), new) {
            (0, 1) => {
                self.execute("SELECT set_config('synchronous_commit', 'off', true)", &[])
                    .await?;
            }
            (1, 2) => {
                self.execute(
                    "SELECT set_config('synchronous_commit', reset_val, true) FROM pg_settings WHERE name = 'synchronous_commit'",
                    &[],
                )
                .await?;
            }
            _ => {}
        }
        Ok(self.clone())
    }

    async fn lock_floor(&self, lt: &'static str) -> Result<DslContext> {
        let current = self
            .settings()
            .iter()
            .find(|(n, _)| n == "lock_timeout")
            .and_then(|(_, v)| millis(v));
        if current.zip(millis(lt)).is_some_and(|(c, l)| c > 0 && c <= l) {
            return Ok(self.clone());
        }
        if self.in_transaction() {
            self.execute("SELECT set_config('lock_timeout', $1, true)", &[&lt])
                .await?;
            Ok(self.clone())
        } else {
            Ok(self.with_setting("lock_timeout", lt))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(millis("500ms"), Some(500));
        assert_eq!(millis("1s"), Some(1000));
        assert_eq!(millis("2min"), Some(120_000));
        assert_eq!(millis("0"), Some(0));
    }
}
