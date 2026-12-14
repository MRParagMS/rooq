//! Schema-per-tenant migrations: the same files applied to every tenant schema.
//!
//! With `tenancy = schema_per_tenant(template = "tenant_template", prefix =
//! "tenant_")` in `schema!`, tenant-scoped entities are declared in the
//! template schema, and migration files are written against it. For a tenant
//! schema, the runner keeps the statements that name the template schema,
//! renames that qualifier to the tenant's schema, and records the file in
//! `<tenant>.rooq_schema_migrations`, a history table per schema. The CLI
//! drives this with `tenants provision <tenant>` and
//! `migrate apply --all-tenants`.
//!
//! # Examples
//!
//! ```
//! use rooq::migrate::tenants::tenant_sql;
//!
//! let sql = "CREATE SCHEMA tenant_template;\n\
//!            CREATE TABLE tenant_template.notes (id bigint PRIMARY KEY);\n\
//!            CREATE TABLE public.plans (id bigint PRIMARY KEY);";
//! assert_eq!(
//!     tenant_sql(sql, "tenant_template", "tenant_42"),
//!     "CREATE TABLE tenant_42.notes (id bigint PRIMARY KEY);"
//! );
//! ```

use std::time::Instant;

use tokio_postgres::Client;

use crate::error::{MigrateError, Result};
use crate::files::{Migration, is_no_transaction};
use crate::split::split_statements;

/// The statements of `sql` that touch `template`, rewritten for `schema`.
///
/// Statements that don't name the template schema (shared tables in `public`,
/// say) are dropped, and so are `CREATE SCHEMA` / `DROP SCHEMA`. The
/// statements are joined with blank lines; a [`NO_TRANSACTION`] marker is
/// kept.
///
/// [`NO_TRANSACTION`]: crate::files::NO_TRANSACTION
///
/// # Examples
///
/// ```
/// use rooq::migrate::tenants::tenant_sql;
///
/// let up = "ALTER TABLE tenant_template.notes ADD COLUMN pinned boolean NOT NULL DEFAULT false;";
/// assert_eq!(
///     tenant_sql(up, "tenant_template", "tenant_7"),
///     "ALTER TABLE tenant_7.notes ADD COLUMN pinned boolean NOT NULL DEFAULT false;"
/// );
/// ```
pub fn tenant_sql(sql: &str, template: &str, schema: &str) -> String {
    let map = vec![(template.to_string(), schema.to_string())];
    let mut out = Vec::new();
    if is_no_transaction(sql) {
        out.push("-- rooq:no-transaction".to_string());
    }
    for stmt in split_statements(sql) {
        let mapped = rooq_exec::runtime::map_schemas(&stmt.sql, &map);
        let upper = stmt.sql.trim_start().to_ascii_uppercase();
        if mapped == stmt.sql || upper.starts_with("CREATE SCHEMA") || upper.starts_with("DROP SCHEMA") {
            continue;
        }
        let mut s = mapped.trim().to_string();
        if !s.ends_with(';') {
            s.push(';');
        }
        out.push(s);
    }
    out.join("\n\n")
}

/// The tenant schemas: every schema named `<prefix>…` except the template, sorted.
///
/// `prefix` is matched literally (`_` and `%` are escaped).
///
/// # Errors
///
/// [`MigrateError::Db`] when the catalog query fails.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// use rooq::migrate::tenants;
///
/// for schema in tenants::tenant_schemas(client, "tenant_template", "tenant_").await? {
///     println!("{schema}");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn tenant_schemas(client: &Client, template: &str, prefix: &str) -> Result<Vec<String>> {
    let pattern = format!(
        "{}%",
        prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
    );
    Ok(client
        .query(
            "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE $1 AND nspname <> $2 ORDER BY 1",
            &[&pattern, &template],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

fn check_ident(schema: &str) -> Result<()> {
    if schema.is_empty()
        || !schema
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(MigrateError::Invalid(format!(
            "tenant schema {schema:?}: use lower-case letters, digits and `_`"
        )));
    }
    Ok(())
}

/// Brings one tenant schema up to date, creating it if needed.
///
/// Applies the [`tenant_sql`] of every migration not yet recorded in
/// `<schema>.rooq_schema_migrations`, one transaction per file (statement by
/// statement for `-- rooq:no-transaction` files). Holds an advisory lock per
/// schema, so different schemas migrate in parallel and the same one never
/// twice at a time. Returns the labels (`<version>_<name>`) of the files
/// applied.
///
/// # Errors
///
/// [`MigrateError::Invalid`] when `schema` isn't made of lower-case letters,
/// digits and `_`, or when a migration already applied to this schema was
/// modified; [`MigrateError::Statement`] when a statement fails (that file is
/// rolled back); [`MigrateError::Db`] for other database errors.
///
/// # Examples
///
/// ```no_run
/// # async fn example(client: &tokio_postgres::Client) -> rooq::migrate::Result<()> {
/// use rooq::migrate::{load_dir, tenants};
///
/// let files = load_dir(std::path::Path::new("migrations"))?;
/// let applied = tenants::apply_tenant(client, &files, "tenant_template", "tenant_42").await?;
/// println!("tenant_42: {} migration(s) applied", applied.len());
/// # Ok(())
/// # }
/// ```
pub async fn apply_tenant(
    client: &Client,
    files: &[Migration],
    template: &str,
    schema: &str,
) -> Result<Vec<String>> {
    check_ident(schema)?;
    let history = format!("{schema}.rooq_schema_migrations");
    client
        .batch_execute(&format!(
            "CREATE SCHEMA IF NOT EXISTS {schema};
             CREATE TABLE IF NOT EXISTS {history} (
                 version      text PRIMARY KEY,
                 name         text NOT NULL,
                 checksum     text NOT NULL,
                 applied_at   timestamptz NOT NULL DEFAULT now(),
                 execution_ms bigint NOT NULL
             )"
        ))
        .await?;
    let key = format!("rooq:tenant:{schema}");
    client
        .execute("SELECT pg_advisory_lock(hashtextextended($1, 0))", &[&key])
        .await?;
    let result = async {
        let done: Vec<(String, String)> = client
            .query(&format!("SELECT version, checksum FROM {history}"), &[])
            .await?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let mut out = Vec::new();
        for m in files {
            match done.iter().find(|(v, _)| *v == m.version) {
                Some((_, sum)) if *sum != m.checksum => {
                    return Err(MigrateError::Invalid(format!(
                        "migration {} was modified after it was applied to {schema}",
                        m.label()
                    )));
                }
                Some(_) => continue,
                None => {}
            }
            let started = Instant::now();
            let sql = tenant_sql(&m.up_sql, template, schema);
            let context = format!("migration {} on {schema}", m.label());
            let record = format!(
                "INSERT INTO {history} (version, name, checksum, execution_ms) VALUES ($1, $2, $3, $4)"
            );
            if is_no_transaction(&sql) {
                crate::shadow::execute_script(client, &sql, &context).await?;
                let ms = started.elapsed().as_millis() as i64;
                client
                    .execute(&record, &[&m.version, &m.name, &m.checksum, &ms])
                    .await?;
            } else {
                client.batch_execute("BEGIN").await?;
                let r = async {
                    crate::shadow::execute_script(client, &sql, &context).await?;
                    let ms = started.elapsed().as_millis() as i64;
                    client
                        .execute(&record, &[&m.version, &m.name, &m.checksum, &ms])
                        .await?;
                    Ok::<_, MigrateError>(())
                }
                .await;
                match r {
                    Ok(()) => client.batch_execute("COMMIT").await?,
                    Err(e) => {
                        let _ = client.batch_execute("ROLLBACK").await;
                        return Err(e);
                    }
                }
            }
            out.push(m.label());
        }
        Ok(out)
    }
    .await;
    let _ = client
        .execute("SELECT pg_advisory_unlock(hashtextextended($1, 0))", &[&key])
        .await;
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn keeps_template_statements() {
        let sql = "CREATE SCHEMA tenant_template;\nCREATE TABLE public.plans (id int);\n\
                   CREATE TABLE tenant_template.notes (id int, plan_id int REFERENCES public.plans);\n\
                   CREATE INDEX notes_plan_idx ON tenant_template.notes (plan_id);";
        assert_eq!(
            super::tenant_sql(sql, "tenant_template", "tenant_7"),
            "CREATE TABLE tenant_7.notes (id int, plan_id int REFERENCES public.plans);\n\n\
             CREATE INDEX notes_plan_idx ON tenant_7.notes (plan_id);"
        );
    }
}
