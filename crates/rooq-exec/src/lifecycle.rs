//! Soft delete, done completely: cascades along `soft_delete(cascade = …)`
//! relations, the live-children check, and archive mode.

use postgres_types::ToSql;
use tokio_postgres::Row;

use crate::changes::{Write, WriteOp};
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::{qualified, quote_ident};
use crate::meta::EntityMeta;
use crate::rel::{BoxFuture, RelKind, Shape};

fn list(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

fn returning(meta: &EntityMeta) -> String {
    list(&meta.columns.iter().map(|c| c.name).collect::<Vec<_>>())
}

impl DslContext {
    /// Soft-deletes (`deleted`) or restores the rows of `meta` matching `cond`
    /// (over unqualified columns, binding `params`), cascading along
    /// `soft_delete(cascade = …)` and refusing live children elsewhere. Runs in
    /// one transaction; returns the updated rows.
    pub(crate) async fn set_deleted_rows(
        &self,
        meta: &'static EntityMeta,
        deleted: bool,
        cond: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        let simple = meta.soft_delete_cascade.is_empty() && (!deleted || !has_children(meta));
        if simple || self.in_transaction() {
            self.set_deleted_inner(meta, deleted, cond, params).await
        } else {
            self.transaction(async |tx: DslContext| {
                tx.set_deleted_inner(meta, deleted, cond, params).await
            })
            .await
        }
    }

    async fn set_deleted_inner(
        &self,
        meta: &'static EntityMeta,
        deleted: bool,
        cond: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        let sd = meta.soft_delete.ok_or_else(|| {
            Error::Unsupported(format!("{} has no soft_delete(…)", meta.rust_name))
        })?;
        let c = quote_ident(sd);
        let t = meta.qualified_name();
        let state = format!("({cond}) AND {c} IS {}NULL", if deleted { "" } else { "NOT " });
        if deleted {
            self.check_live_children(meta, &state, params).await?;
        }
        // Cascaded rows carry the parent's timestamp, so restore matches on it.
        let ts = format!("(SELECT {c} FROM {t} WHERE {state} LIMIT 1)");
        self.cascade(meta, deleted, state.clone(), &ts, params)
            .await?;
        let mut sets = vec![format!("{c} = {}", if deleted { "now()" } else { "NULL" })];
        if let Some(v) = meta.version_column() {
            sets.push(v.version_bump());
        }
        let dml = format!("UPDATE {t} SET {} WHERE {state}", sets.join(", "));
        let ret = returning(meta);
        let sql = Write {
            meta,
            op: WriteOp::Update,
            ctes: "",
            dml: &dml,
            before: Some((&t, &state)),
            returning: Some(&ret),
        }
        .sql();
        self.writer(meta).await?.query(&sql, params).await
    }

    /// Children first, so each level's condition still sees its parents' state.
    fn cascade<'a>(
        &'a self,
        meta: &'static EntityMeta,
        deleted: bool,
        cond: String,
        ts: &'a str,
        params: &'a [&'a (dyn ToSql + Sync)],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            for name in meta.soft_delete_cascade {
                let rel = meta
                    .relations
                    .iter()
                    .find(|r| r.name == *name)
                    .ok_or_else(|| {
                        Error::Unsupported(format!("soft_delete cascade: no relation {name}"))
                    })?;
                let Shape::ToMany { child, parent, .. } = Shape::resolve(rel)? else {
                    return Err(Error::Unsupported(format!(
                        "soft_delete cascade: {name} must be a one_to_many relation"
                    )));
                };
                let target = (rel.target)();
                let csd = target.soft_delete.ok_or_else(|| {
                    Error::Unsupported(format!(
                        "soft_delete cascade: {} (target of {name}) has no soft_delete(…)",
                        target.rust_name
                    ))
                })?;
                let cc = quote_ident(csd);
                let tt = target.qualified_name();
                let sub = format!(
                    "({}) IN (SELECT {} FROM {} WHERE {cond})",
                    list(&child),
                    list(&parent),
                    meta.qualified_name()
                );
                let child_cond = if deleted {
                    format!("{sub} AND {cc} IS NULL")
                } else {
                    format!("{sub} AND {cc} = {ts}")
                };
                self.cascade(target, deleted, child_cond.clone(), ts, params)
                    .await?;
                let mut sets = vec![format!("{cc} = {}", if deleted { "now()" } else { "NULL" })];
                if let Some(v) = target.version_column() {
                    sets.push(v.version_bump());
                }
                let dml = format!("UPDATE {tt} SET {} WHERE {child_cond}", sets.join(", "));
                let sql = Write {
                    meta: target,
                    op: WriteOp::Update,
                    ctes: "",
                    dml: &dml,
                    before: Some((&tt, &child_cond)),
                    returning: None,
                }
                .sql();
                self.writer(target).await?.execute(&sql, params).await?;
            }
            Ok(())
        })
    }

    /// `Error::LiveChildren` for one_to_many relations outside the cascade list.
    async fn check_live_children(
        &self,
        meta: &'static EntityMeta,
        cond: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<()> {
        for rel in meta.relations {
            if meta.soft_delete_cascade.contains(&rel.name) || !matches!(rel.kind, RelKind::ToMany { .. }) {
                continue;
            }
            let Ok(Shape::ToMany { child, parent, .. }) = Shape::resolve(rel) else {
                continue;
            };
            let target = (rel.target)();
            let live = target
                .soft_delete
                .map(|c| format!(" AND {} IS NULL", quote_ident(c)))
                .unwrap_or_default();
            let sql = format!(
                "SELECT count(*) FROM {} WHERE ({}) IN (SELECT {} FROM {} WHERE {cond}){live}",
                target.qualified_name(),
                list(&child),
                list(&parent),
                meta.qualified_name()
            );
            let n: i64 = self.query(&sql, params).await?[0].get(0);
            if n > 0 {
                return Err(Error::LiveChildren {
                    relation: rel.name.to_string(),
                    count: n,
                });
            }
        }
        Ok(())
    }

    /// Archive mode: moves rows back from `<table>_archive`.
    pub(crate) async fn unarchive_rows(
        &self,
        meta: &'static EntityMeta,
        cond: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        let cols: Vec<&str> = meta
            .columns
            .iter()
            .filter(|c| c.generated.is_none())
            .map(|c| c.name)
            .collect();
        let cols = list(&cols);
        let arch = qualified(meta.schema, &format!("{}_archive", meta.table));
        let dml = format!(
            "INSERT INTO {} ({cols}) OVERRIDING SYSTEM VALUE SELECT {cols} FROM rooq_d",
            meta.qualified_name()
        );
        let ctes = format!("rooq_d AS (DELETE FROM {arch} WHERE {cond} RETURNING *)");
        let ret = returning(meta);
        let sql = Write {
            meta,
            op: WriteOp::Insert,
            ctes: &ctes,
            dml: &dml,
            before: None,
            returning: Some(&ret),
        }
        .sql();
        self.writer(meta).await?.query(&sql, params).await
    }
}

/// Whether soft-deleting a row of `meta` needs the live-children check.
fn has_children(meta: &EntityMeta) -> bool {
    meta.relations
        .iter()
        .any(|r| matches!(r.kind, RelKind::ToMany { .. }))
}
