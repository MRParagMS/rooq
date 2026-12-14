//! Personal data at runtime: key rotation, the right to erasure, and PII
//! kept out of error messages.
//!
//! Fields marked `#[rooq(pii)]` or `#[rooq(encrypted(…))]` are personal data.
//! [`DslContext::erase_subject`] deletes or anonymizes a person's rows along
//! the schema's relationships; [`DslContext::rotate_keys`] re-encrypts a
//! column under the key provider's current key. Database errors whose detail
//! would quote a personal value (`Key (email)=(…) already exists`) come back
//! as `Error::Redacted`, with the value replaced.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! #[derive(Entity, Clone)]
//! #[rooq(table = "users", debug)]
//! pub struct User {
//!     #[rooq(primary_key, identity = "always")]
//!     pub id: i64,
//!     #[rooq(pii, unique)]
//!     pub email: String,
//!     #[rooq(pii(erase = "redact"))]
//!     pub phone: Option<String>,
//! }
//! # rooq::schema! { pub struct Accounts; pg_version = 18; entities = [User]; }
//!
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let report = ctx.erase_subject(USER, 7).await?;
//! # Ok(())
//! # }
//! # fn main() {}
//! ```

use std::future::Future;
use std::pin::Pin;

use crate::dsl::{Bind, Table};
use crate::entity::{Entity, KeyValue, Registered};
use crate::error::{Error, Result};
use crate::exec::DslContext;
use crate::ident::quote_ident;
use crate::meta::{ColumnMeta, ConstraintKind, EntityMeta};

/// What [`DslContext::erase_subject`] did.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Clone)]
/// # #[rooq(table = "users")]
/// # pub struct User {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     #[rooq(pii)]
/// #     pub email: String,
/// # }
/// # rooq::schema! { pub struct Accounts; pg_version = 18; entities = [User]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.erase_subject(USER, 7).await?;
/// for t in &report.tables {
///     println!("{}: {} deleted, {} anonymized", t.table, t.deleted, t.anonymized);
/// }
/// println!("{} keys forgotten", report.shredded_keys);
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Debug, Clone, Default)]
pub struct ErasureReport {
    /// The tables touched, dependents before the subject's own table.
    pub tables: Vec<ErasedTable>,
    /// Per-subject keys forgotten (crypto-shredding).
    pub shredded_keys: usize,
}

/// One table touched by an erasure, in an [`ErasureReport`].
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # #[derive(Entity, Clone)]
/// # #[rooq(table = "users", erase = "anonymize")]
/// # pub struct User {
/// #     #[rooq(primary_key, identity = "always")]
/// #     pub id: i64,
/// #     #[rooq(pii)]
/// #     pub email: String,
/// # }
/// # rooq::schema! { pub struct Accounts; pg_version = 18; entities = [User]; }
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.erase_subject(USER, 7).await?;
/// for t in report.tables.iter().filter(|t| !t.kept.is_empty()) {
///     eprintln!("{}: could not clear {:?}", t.table, t.kept);
/// }
/// # Ok(())
/// # }
/// # fn main() {}
/// ```
#[derive(Debug, Clone)]
pub struct ErasedTable {
    /// The table, as `schema.table`.
    pub table: String,
    /// Rows deleted.
    pub deleted: u64,
    /// Rows anonymized.
    pub anonymized: u64,
    /// The columns cleared by `anonymize`.
    pub fields: Vec<String>,
    /// Personal-data columns that couldn't be cleared (NOT NULL without a
    /// text type); the rows keep their values.
    pub kept: Vec<String>,
}

fn same(a: &EntityMeta, b: &EntityMeta) -> bool {
    a.schema == b.schema && a.table == b.table
}

fn text_like(c: &ColumnMeta) -> bool {
    let t = (c.sql_type)().to_string().to_ascii_lowercase();
    !t.ends_with("[]")
        && (t == "text" || t.starts_with("varchar") || t.starts_with("character") || t == "citext")
}

fn personal(c: &ColumnMeta) -> bool {
    c.pii || c.encrypted
}

/// `SET col = …` for one personal-data column, or `None` if it can't be cleared.
fn clear_expr(c: &ColumnMeta) -> Option<String> {
    let q = quote_ident(c.name);
    let mode = c.erase.unwrap_or(if c.nullable { "null" } else { "redact" });
    match mode {
        "null" if c.nullable => Some("NULL".into()),
        "hash" if text_like(c) => Some(format!("encode(sha256(convert_to({q}, 'UTF8')), 'hex')")),
        _ if text_like(c) => Some("'[redacted]'".into()),
        _ if c.nullable => Some("NULL".into()),
        _ => None,
    }
}

type BoxFut<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Rows of `meta` matching `cond` (on `binds`): their dependents first, then
/// the rows themselves are deleted or anonymized.
#[allow(clippy::too_many_arguments)]
fn erase_rows<'a>(
    tx: &'a DslContext,
    meta: &'static EntityMeta,
    all: &'a [&'static EntityMeta],
    cond: String,
    binds: &'a [Bind],
    mode: &'static str,
    report: &'a mut ErasureReport,
    depth: usize,
) -> BoxFut<'a> {
    Box::pin(async move {
        if depth > 16 {
            return Err(Error::Unsupported(
                "erase_subject: relationship chain deeper than 16 (a cycle of erase = \"delete\"?)".into(),
            ));
        }
        let t = meta.qualified_name();
        if mode == "delete" {
            for m in all {
                for c in m.constraints {
                    let ConstraintKind::ForeignKey { columns, target, ref_columns, .. } = &c.kind else {
                        continue;
                    };
                    if !same(target(), meta) {
                        continue;
                    }
                    let child_mode = m
                        .column(columns[0])
                        .and_then(|c| c.erase_relation)
                        .unwrap_or("keep");
                    if child_mode == "keep" {
                        continue;
                    }
                    let refs: Vec<&str> = if ref_columns.is_empty() {
                        meta.primary_key().to_vec()
                    } else {
                        ref_columns.to_vec()
                    };
                    let list = |cs: &[&str]| cs.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
                    let child_cond = format!(
                        "({}) IN (SELECT {} FROM {t} WHERE {cond})",
                        list(columns),
                        list(&refs)
                    );
                    erase_rows(tx, m, all, child_cond, binds, child_mode, report, depth + 1).await?;
                }
            }
        }
        let mut entry = ErasedTable {
            table: t.clone(),
            deleted: 0,
            anonymized: 0,
            fields: Vec::new(),
            kept: Vec::new(),
        };
        let params = crate::exec::refs(binds);
        if mode == "delete" {
            entry.deleted = tx.execute(&format!("DELETE FROM {t} WHERE {cond}"), &params).await?;
        } else {
            let mut sets = Vec::new();
            for c in meta.columns.iter().filter(|c| personal(c)) {
                match clear_expr(c) {
                    Some(e) => {
                        sets.push(format!("{} = {e}", quote_ident(c.name)));
                        entry.fields.push(c.name.to_string());
                        if let Some(b) = c.blind_index {
                            if meta.column(b).is_some_and(|bc| bc.nullable) {
                                sets.push(format!("{} = NULL", quote_ident(b)));
                            }
                        }
                    }
                    None => entry.kept.push(c.name.to_string()),
                }
            }
            if !sets.is_empty() {
                entry.anonymized = tx
                    .execute(&format!("UPDATE {t} SET {} WHERE {cond}", sets.join(", ")), &params)
                    .await?;
            }
        }
        report.tables.push(entry);
        Ok(())
    })
}

impl DslContext {
    /// The right to erasure: removes or anonymizes one person's data,
    /// following the relationships of the subject's schema, in one
    /// transaction.
    ///
    /// - Rows pointing at the subject are deleted, anonymized or kept as
    ///   their FK field says: `#[rooq(references = User, erase = "delete" | "anonymize" | "keep")]`
    ///   (default `keep`; a deleted row's own dependents are visited the same way).
    /// - The subject row is deleted, or anonymized with `#[rooq(erase = "anonymize")]`
    ///   on the entity.
    /// - Anonymizing clears `pii` and `encrypted` columns as `pii(erase = "null" | "redact" | "hash")` says.
    /// - Per-subject keys (`encrypted(key = per_subject(User::id))`) are
    ///   forgotten by the key provider, which makes every copy unreadable,
    ///   including history rows, replicas and backups.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when no row has the key; [`Error::Unsupported`]
    /// when `erase = "delete"` relationships chain deeper than 16 levels, or
    /// when per-subject keys can't be forgotten (no key provider, or the
    /// provider fails). Any error rolls the whole erasure back.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Clone)]
    /// #[rooq(table = "users", debug)]
    /// pub struct User {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(pii, unique)]
    ///     pub email: String,
    /// }
    ///
    /// #[derive(Entity, Clone)]
    /// #[rooq(table = "reviews", debug)]
    /// pub struct Review {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(references = User, erase = "anonymize", on_delete = "set null")]
    ///     pub user_id: Option<i64>,
    ///     #[rooq(pii(erase = "hash"))]
    ///     pub author_name: String,
    ///     pub body: String,
    /// }
    /// # rooq::schema! { pub struct Shop; pg_version = 18; entities = [User, Review]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// // Reviews keep their text, with the author's name hashed; the user row is deleted.
    /// let report = ctx.erase_subject(USER, 7).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn erase_subject<T: Table>(
        &self,
        _table: T,
        key: impl Into<<T::Entity as Entity>::Key>,
    ) -> Result<ErasureReport>
    where
        T::Entity: Registered,
    {
        let all = <T::Entity as Registered>::schema_entities();
        let binds = key.into().key_binds();
        self.erase_subject_meta(<T::Entity as Entity>::META, &all, binds).await
    }

    /// [`erase_subject`](Self::erase_subject) by metadata: `all` is every
    /// entity of the schema, and `key` the subject's primary key values.
    ///
    /// # Errors
    ///
    /// As [`erase_subject`](Self::erase_subject); also
    /// [`Error::Unsupported`] when `key` doesn't match the primary key.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Clone)]
    /// # #[rooq(table = "users")]
    /// # pub struct User {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(pii)]
    /// #     pub email: String,
    /// # }
    /// # rooq::schema! { pub struct Accounts; pg_version = 18; entities = [User]; }
    /// use rooq::{KeyValue, Registered};
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let all = <User as Registered>::schema_entities();
    /// let key = 7_i64.key_binds();
    /// let report = ctx.erase_subject_meta(<User as Entity>::META, &all, key).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn erase_subject_meta(
        &self,
        meta: &'static EntityMeta,
        all: &[&'static EntityMeta],
        key: Vec<Bind>,
    ) -> Result<ErasureReport> {
        let pk = meta.primary_key();
        if pk.is_empty() || pk.len() != key.len() {
            return Err(Error::Unsupported(format!(
                "erase_subject needs the primary key of {}",
                meta.rust_name
            )));
        }
        let cond = pk
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} = ${}", quote_ident(c), i + 1))
            .collect::<Vec<_>>()
            .join(" AND ");
        let all = all.to_vec();
        self.transaction(async move |tx| {
            let id_text = pk
                .iter()
                .map(|c| format!("{}::text", quote_ident(c)))
                .collect::<Vec<_>>()
                .join(" || ',' || ");
            let rows = tx
                .query(
                    &format!("SELECT {id_text} FROM {} WHERE {cond}", meta.qualified_name()),
                    &crate::exec::refs(&key),
                )
                .await?;
            let Some(row) = rows.first() else {
                return Err(Error::NotFound { table: meta.qualified_name() });
            };
            let subject: String = row.get(0);
            let mut report = ErasureReport::default();
            let mode = meta.erase.unwrap_or("delete");
            erase_rows(&tx, meta, &all, cond.clone(), &key, mode, &mut report, 0).await?;
            // Crypto-shredding: forget the subject's keys.
            let mut names: Vec<&str> = Vec::new();
            for m in &all {
                for c in m.columns {
                    if let (Some(f), Some(k)) = (c.per_subject, c.encryption_key) {
                        if same(f(), meta) && !names.contains(&k) {
                            names.push(k);
                        }
                    }
                }
            }
            if !names.is_empty() {
                let p = crate::crypto::key_provider().map_err(|e| Error::Unsupported(e.to_string()))?;
                for k in names {
                    p.forget_subject(k, &subject)
                        .map_err(|e| Error::Unsupported(format!("forgetting key {k} of {subject}: {e}")))?;
                    report.shredded_keys += 1;
                }
            }
            Ok(report)
        })
        .await
    }

    /// Re-encrypts `column` of `T` with the key provider's current key
    /// (`rooq rotate-keys`), in primary-key batches of `batch` rows; one
    /// transaction per batch. Values already under the current key, and
    /// per-subject values, are left alone. Returns the number of values
    /// re-encrypted.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] when `column` isn't an encrypted column, the
    /// entity has no primary key, or no key provider is installed;
    /// [`Error::Convert`] when a value fails to decrypt or encrypt.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// #[derive(Entity, Clone)]
    /// #[rooq(table = "customers", debug)]
    /// pub struct Customer {
    ///     #[rooq(primary_key, identity = "always")]
    ///     pub id: i64,
    ///     #[rooq(encrypted(key = "pii"))]
    ///     pub national_id: Option<String>,
    /// }
    /// # rooq::schema! { pub struct Crm; pg_version = 18; entities = [Customer]; }
    ///
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rotated = ctx.rotate_keys(CUSTOMER, "national_id", 500).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn rotate_keys<T: Table>(&self, _table: T, column: &str, batch: i64) -> Result<u64> {
        self.rotate_keys_meta(<T::Entity as Entity>::META, column, batch).await
    }

    /// [`rotate_keys`](Self::rotate_keys) by metadata, as `rooq rotate-keys`
    /// calls it.
    ///
    /// # Errors
    ///
    /// As [`rotate_keys`](Self::rotate_keys).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use rooq::prelude::*;
    /// # #[derive(Entity, Clone)]
    /// # #[rooq(table = "customers")]
    /// # pub struct Customer {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(encrypted(key = "pii"))]
    /// #     pub national_id: Option<String>,
    /// # }
    /// # rooq::schema! { pub struct Crm; pg_version = 18; entities = [Customer]; }
    /// # async fn example(ctx: DslContext) -> rooq::Result<()> {
    /// let rotated = ctx.rotate_keys_meta(<Customer as Entity>::META, "national_id", 500).await?;
    /// # Ok(())
    /// # }
    /// # fn main() {}
    /// ```
    pub async fn rotate_keys_meta(&self, meta: &'static EntityMeta, column: &str, batch: i64) -> Result<u64> {
        let c = meta
            .column(column)
            .filter(|c| c.encrypted)
            .ok_or_else(|| Error::Unsupported(format!("{}.{column} is not an encrypted column", meta.rust_name)))?;
        let name = c.encryption_key.expect("encrypted columns have a key");
        let pk = meta.primary_key();
        if pk.is_empty() {
            return Err(Error::Unsupported(format!("{} needs a primary key", meta.rust_name)));
        }
        let provider = crate::crypto::key_provider().map_err(|e| Error::Unsupported(e.to_string()))?;
        let (current, _) = provider.current(name).map_err(|e| Error::Unsupported(e.to_string()))?;
        let t = meta.qualified_name();
        let keys = pk.iter().map(|k| quote_ident(k)).collect::<Vec<_>>().join(", ");
        let col = quote_ident(column);
        // Keyset pagination on the key as text tuples keeps this generic.
        let key_text = pk
            .iter()
            .map(|k| format!("{}::text", quote_ident(k)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut last: Option<Vec<String>> = None;
        let mut total = 0u64;
        loop {
            let (filter, params): (String, Vec<Bind>) = match &last {
                None => (String::new(), Vec::new()),
                Some(l) => {
                    let ph = (1..=l.len()).map(|i| format!("${i}")).collect::<Vec<_>>().join(", ");
                    let casts = pk
                        .iter()
                        .enumerate()
                        .map(|(i, k)| format!("${}::text::{}", i + 1, (meta.column(k).expect("pk").sql_type)()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = ph;
                    (
                        format!("WHERE ({keys}) > ({casts})"),
                        l.iter().map(|v| std::sync::Arc::new(v.clone()) as Bind).collect(),
                    )
                }
            };
            let sql = format!(
                "SELECT ARRAY[{key_text}], {col} FROM {t} {filter} ORDER BY {keys} LIMIT {batch}"
            );
            let rows = self.query(&sql, &crate::exec::refs(&params)).await?;
            if rows.is_empty() {
                return Ok(total);
            }
            let mut updates: Vec<(Vec<String>, Vec<u8>)> = Vec::new();
            for r in &rows {
                let k: Vec<String> = r.get(0);
                let v: Option<Vec<u8>> = r.get(1);
                if let Some(v) = v {
                    if crate::crypto::key_id_of(&v).is_some_and(|id| id != current) {
                        let plain = crate::crypto::decrypt_bytes(name, &v)
                            .map_err(|e| Error::Convert { column: column.into(), message: e.to_string() })?;
                        let fresh = crate::crypto::encrypt_bytes(name, None, &plain)
                            .map_err(|e| Error::Convert { column: column.into(), message: e.to_string() })?;
                        updates.push((k.clone(), fresh));
                    }
                }
                last = Some(k);
            }
            if !updates.is_empty() {
                let n = updates.len() as u64;
                let casts = pk
                    .iter()
                    .enumerate()
                    .map(|(i, k)| {
                        format!(
                            "{} = ${}::text::{}",
                            quote_ident(k),
                            i + 2,
                            (meta.column(k).expect("pk").sql_type)()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let sql = format!("UPDATE {t} SET {col} = $1 WHERE {casts}");
                self.transaction(async |tx| {
                    for (k, v) in &updates {
                        let mut p: Vec<&(dyn postgres_types::ToSql + Sync)> = vec![v];
                        for x in k {
                            p.push(x);
                        }
                        tx.execute(&sql, &p).await?;
                    }
                    Ok(())
                })
                .await?;
                total += n;
            }
            if (rows.len() as i64) < batch {
                return Ok(total);
            }
        }
    }
}

/// Removes personal data from a database error's DETAIL.
///
/// PostgreSQL copies row values into the DETAIL of constraint errors:
/// `Key (email)=(ada@example.com) already exists`, `Failing row contains (…)`,
/// `Partition key of the failing row contains (…)`. `metas` are the entities
/// the statement wrote to; their join and element-collection tables and the
/// entities their foreign keys point at are taken into account too.
///
/// - A `Key (…)=(…)` detail is redacted when its key expression mentions a
///   personal (`pii` or `encrypted`) column, or a foreign-key column that
///   references one, anywhere: `lower(email::text)` counts.
/// - Any other detail, and a key detail that can't be parsed, is redacted
///   when the table involved has personal columns (fail closed).
/// - Details about tables without personal columns are kept as they are.
pub(crate) fn scrub_pii(err: Error, metas: &[&'static EntityMeta]) -> Error {
    let Error::Db(e) = &err else { return err };
    let Some(db) = e.as_db_error() else { return err };
    let Some(detail) = db.detail() else { return err };
    let Some(detail) = scrub_detail(detail, db.table(), metas) else { return err };
    Error::Redacted {
        code: db.code().code().to_string(),
        constraint: db.constraint().map(str::to_string),
        message: db.message().to_string(),
        detail,
    }
}

/// The redacted form of `detail`, or `None` when it carries no personal data.
fn scrub_detail(detail: &str, table: Option<&str>, metas: &[&'static EntityMeta]) -> Option<String> {
    let candidates = scrub_candidates(metas);
    // The entities the detail is about: the table PostgreSQL names, if it is
    // one of ours; otherwise any of them.
    let named: Vec<&'static EntityMeta> = candidates
        .iter()
        .copied()
        .filter(|m| Some(m.table) == table)
        .collect();
    let scope = if named.is_empty() { &candidates } else { &named };
    // A table PostgreSQL names that isn't one of ours (a cascade target, a
    // partition, a referencing table) has unknown columns: fail closed.
    let unknown_table = table.is_some() && named.is_empty();
    let table_personal = unknown_table || scope.iter().any(|m| m.columns.iter().any(personal));

    if let Some(rest) = detail.strip_prefix("Key (") {
        let Some((cols, values)) = split_key(rest) else {
            return table_personal.then(|| "[redacted]".to_string());
        };
        // The key columns may belong to another table than the one named
        // (`… is still referenced from table …`), so check every candidate.
        let personal_key = unknown_table
            || key_identifiers(cols)
                .iter()
                .any(|id| candidates.iter().any(|m| personal_name(m, id)));
        return personal_key.then(|| redact_key(cols, values));
    }
    if detail.starts_with("Failing row contains (") {
        return table_personal.then(|| "Failing row contains ([redacted]).".to_string());
    }
    table_personal.then(|| "[redacted]".to_string())
}

/// `metas`, their join and element-collection tables, and the entities their
/// foreign keys reference, each once.
fn scrub_candidates(metas: &[&'static EntityMeta]) -> Vec<&'static EntityMeta> {
    fn add(out: &mut Vec<&'static EntityMeta>, m: &'static EntityMeta) {
        if !out.iter().any(|o| std::ptr::eq(*o, m)) {
            out.push(m);
        }
    }
    let mut out = Vec::new();
    for m in metas {
        add(&mut out, m);
        for j in m.join_tables {
            add(&mut out, j());
        }
    }
    for m in out.clone() {
        for c in m.constraints {
            if let ConstraintKind::ForeignKey { target, .. } = &c.kind {
                add(&mut out, target());
            }
        }
    }
    out
}

/// Whether column `name` of `m` holds personal data: it is `pii` or
/// `encrypted`, or a foreign key to such a column.
fn personal_name(m: &EntityMeta, name: &str) -> bool {
    if m.column(name).is_some_and(personal) {
        return true;
    }
    m.constraints.iter().any(|c| match &c.kind {
        ConstraintKind::ForeignKey { columns, target, ref_columns, .. } => {
            columns.iter().position(|col| *col == name).is_some_and(|i| {
                let t = target();
                let refs = if ref_columns.is_empty() { t.primary_key() } else { ref_columns };
                refs.get(i).and_then(|r| t.column(r)).is_some_and(personal)
            })
        }
        _ => false,
    })
}

/// Splits the text after `Key (` into the key expression and the text after
/// `)=(`, matching parentheses outside quotes.
fn split_key(rest: &str) -> Option<(&str, &str)> {
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    for (i, ch) in rest.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return rest[i + 1..].strip_prefix("=(").map(|values| (&rest[..i], values));
                }
            }
            _ => {}
        }
    }
    None
}

/// Every identifier in a key expression: quoted names whole, unquoted words
/// split on anything that can't be part of a name.
fn key_identifiers(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = expr;
    while let Some(start) = rest.find('"') {
        out.extend(words(&rest[..start]));
        let after = &rest[start + 1..];
        // `""` inside a quoted name is one `"`.
        let mut name = String::new();
        let mut chars = after.char_indices().peekable();
        let mut end = after.len();
        while let Some((i, ch)) = chars.next() {
            if ch == '"' {
                if chars.peek().is_some_and(|(_, c)| *c == '"') {
                    name.push('"');
                    chars.next();
                    continue;
                }
                end = i + 1;
                break;
            }
            name.push(ch);
        }
        out.push(name);
        rest = &after[end.min(after.len())..];
    }
    out.extend(words(rest));
    out
}

fn words(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
}

/// `Key (cols)=([redacted])` plus the explanation PostgreSQL gave, without
/// any values.
///
/// The explanation is kept only when it has exactly one of PostgreSQL's
/// forms (` already exists.`, ` is not present in table "t".`,
/// ` is still referenced from table "t".`); a value can contain those words,
/// so the last occurrence is taken and the rest must match the form in full.
/// Anything else is dropped.
fn redact_key(cols: &str, values: &str) -> String {
    let conflict = format!(") conflicts with existing key ({cols})=(");
    if values.contains(&conflict) {
        return format!("Key ({cols})=([redacted]) conflicts with existing key ({cols})=([redacted]).");
    }
    let tail = [") already exists.", ") is not present in table \"", ") is still referenced from table \""]
        .iter()
        .filter_map(|m| values.rfind(m).map(|i| (i, *m)))
        .max_by_key(|(i, _)| *i)
        .map(|(i, m)| (&values[i + 1..], &m[1..]))
        .filter(|(tail, marker)| match marker.strip_suffix('"') {
            None => tail == marker,
            Some(prefix) => tail
                .strip_prefix(prefix)
                .and_then(|t| t.strip_prefix('"'))
                .and_then(|t| t.strip_suffix("\"."))
                .is_some_and(|name| !name.is_empty() && !name.contains('"')),
        })
        .map(|(tail, _)| tail);
    match tail {
        Some(tail) => format!("Key ({cols})=([redacted]){tail}"),
        None => format!("Key ({cols})=([redacted])"),
    }
}

#[doc(hidden)]
pub fn _assert_key_value<K: KeyValue>() {}

/// Removes personal data from the error (see [`scrub_pii`]), then maps an FK
/// violation (SQLSTATE 23503) on one of `metas`' constraints (or their join
/// tables') to [`crate::error::Error::ReferenceNotFound`], naming the entity
/// the missing row belongs to.
pub(crate) fn reference_error(err: crate::error::Error, metas: &[&'static crate::meta::EntityMeta]) -> crate::error::Error {
    let err = scrub_pii(err, metas);
    // Only inserts/updates pointing at a missing row; a delete blocked by a
    // referencing row ("is still referenced") stays a database error.
    if err.sqlstate() != Some("23503")
        || !err.detail().is_some_and(|d| d.contains("is not present"))
    {
        return err;
    }
    let Some(name) = err.constraint().map(str::to_string) else {
        return err;
    };
    let mut all: Vec<&'static crate::meta::EntityMeta> = metas.to_vec();
    for m in metas {
        all.extend(m.join_tables.iter().map(|f| f()));
    }
    for m in all {
        for c in m.constraints {
            if let (Some(n), crate::meta::ConstraintKind::ForeignKey { target, .. }) =
                (c.name, &c.kind)
            {
                if n == name {
                    let detail = err.detail().unwrap_or("").to_string();
                    return crate::error::Error::ReferenceNotFound {
                        entity: target().rust_name.to_string(),
                        constraint: name,
                        detail,
                    };
                }
            }
        }
    }
    err
}

#[cfg(test)]
mod scrub_tests {
    use super::*;
    use crate::meta::{ColumnMeta, ConstraintKind, ConstraintMeta, EntityMeta};

    const fn fk(columns: &'static [&'static str], target: fn() -> &'static EntityMeta, ref_columns: &'static [&'static str]) -> ConstraintMeta {
        ConstraintMeta {
            name: Some("fk"),
            kind: ConstraintKind::ForeignKey {
                columns,
                target,
                ref_columns,
                on_delete: None,
                on_update: None,
                match_full: false,
                on_delete_columns: &[],
                period: false,
            },
            deferrable: false,
            initially_deferred: false,
            not_valid: false,
            not_enforced: false,
            no_inherit: false,
            with_: None,
            tablespace: None,
        }
    }

    static USERS_COLUMNS: [ColumnMeta; 4] = [
        ColumnMeta { name: "id", field: "id", ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "email", field: "email", pii: true, ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "Full Name", field: "full_name", encrypted: true, ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "nickname", field: "nickname", ..ColumnMeta::DEFAULT },
    ];
    static USERS: EntityMeta = EntityMeta { rust_name: "User", table: "users", columns: &USERS_COLUMNS, ..EntityMeta::DEFAULT };
    fn users() -> &'static EntityMeta {
        &USERS
    }

    static INVITES_COLUMNS: [ColumnMeta; 2] = [
        ColumnMeta { name: "id", field: "id", ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "invitee_email", field: "invitee_email", ..ColumnMeta::DEFAULT },
    ];
    static INVITES_CONSTRAINTS: [ConstraintMeta; 1] = [fk(&["invitee_email"], users, &["email"])];
    static INVITES: EntityMeta = EntityMeta {
        rust_name: "Invite",
        table: "invites",
        columns: &INVITES_COLUMNS,
        constraints: &INVITES_CONSTRAINTS,
        ..EntityMeta::DEFAULT
    };

    static TAGS_COLUMNS: [ColumnMeta; 2] = [
        ColumnMeta { name: "id", field: "id", ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "label", field: "label", ..ColumnMeta::DEFAULT },
    ];
    static TAGS: EntityMeta = EntityMeta { rust_name: "Tag", table: "tags", columns: &TAGS_COLUMNS, ..EntityMeta::DEFAULT };

    static ALIASES_COLUMNS: [ColumnMeta; 2] = [
        ColumnMeta { name: "user_id", field: "user_id", ..ColumnMeta::DEFAULT },
        ColumnMeta { name: "alias", field: "alias", pii: true, ..ColumnMeta::DEFAULT },
    ];
    static ALIASES: EntityMeta = EntityMeta { rust_name: "UserAlias", table: "user_aliases", columns: &ALIASES_COLUMNS, ..EntityMeta::DEFAULT };
    fn aliases() -> &'static EntityMeta {
        &ALIASES
    }
    static OWNER: EntityMeta = EntityMeta { rust_name: "Owner", table: "owners", join_tables: &[aliases], ..EntityMeta::DEFAULT };

    fn scrub(detail: &str, table: &str, metas: &[&'static EntityMeta]) -> Option<String> {
        scrub_detail(detail, Some(table), metas)
    }

    #[test]
    fn plain_key_on_personal_column() {
        assert_eq!(
            scrub("Key (email)=(ada@example.com) already exists.", "users", &[&USERS]).as_deref(),
            Some("Key (email)=([redacted]) already exists.")
        );
    }

    #[test]
    fn expression_index_on_personal_column() {
        assert_eq!(
            scrub("Key (lower(email::text))=(ada@example.com) already exists.", "users", &[&USERS]).as_deref(),
            Some("Key (lower(email::text))=([redacted]) already exists.")
        );
    }

    #[test]
    fn quoted_mixed_case_column() {
        assert_eq!(
            scrub(r#"Key ("Full Name")=(Ada Lovelace) already exists."#, "users", &[&USERS]).as_deref(),
            Some(r#"Key ("Full Name")=([redacted]) already exists."#)
        );
    }

    #[test]
    fn composite_key_with_one_personal_column() {
        assert_eq!(
            scrub("Key (nickname, email)=(ada, ada@example.com) already exists.", "users", &[&USERS]).as_deref(),
            Some("Key (nickname, email)=([redacted]) already exists.")
        );
    }

    #[test]
    fn value_that_looks_like_the_separator() {
        assert_eq!(
            scrub("Key (email)=(a)=(b@example.com) already exists.", "users", &[&USERS]).as_deref(),
            Some("Key (email)=([redacted]) already exists.")
        );
    }

    #[test]
    fn non_personal_key_is_kept() {
        assert_eq!(scrub("Key (nickname)=(ada) already exists.", "users", &[&USERS]), None);
        assert_eq!(scrub("Key (label)=(rust) already exists.", "tags", &[&TAGS]), None);
    }

    #[test]
    fn foreign_key_to_personal_column() {
        assert_eq!(
            scrub(
                r#"Key (invitee_email)=(ada@example.com) is not present in table "users"."#,
                "invites",
                &[&INVITES]
            )
            .as_deref(),
            Some(r#"Key (invitee_email)=([redacted]) is not present in table "users"."#)
        );
    }

    #[test]
    fn join_table_of_the_entity() {
        assert_eq!(
            scrub("Key (alias)=(ada) already exists.", "user_aliases", &[&OWNER]).as_deref(),
            Some("Key (alias)=([redacted]) already exists.")
        );
    }

    #[test]
    fn failing_row_on_personal_table() {
        assert_eq!(
            scrub("Failing row contains (1, ada@example.com, null, ada).", "users", &[&USERS]).as_deref(),
            Some("Failing row contains ([redacted]).")
        );
        assert_eq!(scrub("Failing row contains (1, rust).", "tags", &[&TAGS]), None);
    }

    #[test]
    fn unparseable_or_unknown_details_fail_closed() {
        assert_eq!(scrub("Key (email=(oops", "users", &[&USERS]).as_deref(), Some("[redacted]"));
        assert_eq!(
            scrub("Partition key of the failing row contains (email) = (ada@example.com).", "users", &[&USERS]).as_deref(),
            Some("[redacted]")
        );
        assert_eq!(scrub("Partition key of the failing row contains (label) = (rust).", "tags", &[&TAGS]), None);
    }

    #[test]
    fn exclusion_conflict_redacts_both_values() {
        assert_eq!(
            scrub(
                "Key (email)=(ada@example.com) conflicts with existing key (email)=(ada@example.com).",
                "users",
                &[&USERS]
            )
            .as_deref(),
            Some("Key (email)=([redacted]) conflicts with existing key (email)=([redacted]).")
        );
    }

    #[test]
    fn marker_text_inside_a_value_is_not_kept() {
        let out = scrub(
            r#"Key (invitee_email)=(x) already exists. ada@example.com) is not present in table "users"."#,
            "invites",
            &[&INVITES],
        )
        .unwrap();
        assert_eq!(out, r#"Key (invitee_email)=([redacted]) is not present in table "users"."#);
        let out = scrub(
            r#"Key (email)=(ada) is not present in table "x". ada@example.com) already exists."#,
            "users",
            &[&USERS],
        )
        .unwrap();
        assert_eq!(out, "Key (email)=([redacted]) already exists.");
        // A tail that doesn't have PostgreSQL's exact form is dropped.
        let out = scrub("Key (email)=(ada) already exists. secret", "users", &[&USERS]).unwrap();
        assert_eq!(out, "Key (email)=([redacted])");
        assert!(!out.contains("secret"));
    }

    #[test]
    fn table_outside_the_entities_fails_closed() {
        // A cascade target or partition: its columns are unknown.
        assert_eq!(
            scrub("Key (nickname)=(ada) already exists.", "user_profiles", &[&USERS]).as_deref(),
            Some("Key (nickname)=([redacted]) already exists.")
        );
        assert_eq!(
            scrub("Failing row contains (1, rust).", "tags_p0", &[&TAGS]).as_deref(),
            Some("Failing row contains ([redacted]).")
        );
    }

    #[test]
    fn unknown_table_checks_every_candidate() {
        // A delete blocked by a referencing row names the referencing table.
        assert_eq!(
            scrub(r#"Key (email)=(ada@example.com) is still referenced from table "invites"."#, "invites", &[&USERS]).as_deref(),
            Some(r#"Key (email)=([redacted]) is still referenced from table "invites"."#)
        );
    }
}
