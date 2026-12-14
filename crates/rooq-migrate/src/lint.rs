//! Safety lints over migration files, for generated and hand-edited files alike.
//!
//! The lints look for statements that are correct but dangerous on a large,
//! busy table: an `ALTER TABLE` that rewrites the table or holds an
//! `ACCESS EXCLUSIVE` lock while it scans, an index built without
//! `CONCURRENTLY`, a foreign key validated in one step, a statement that drops
//! data. Statements on tables the same file creates are not flagged. [`LINTS`]
//! lists every lint id; `migrate lint` runs them over pending migrations.
//!
//! A lint is silenced for the whole file with a comment line
//! `-- rooq:allow(<lint>) reason: …`.
//!
//! # Examples
//!
//! ```
//! use rooq::migrate::lint::lint_sql;
//!
//! let findings = lint_sql("CREATE INDEX books_title_idx ON books (title);");
//! assert_eq!(findings[0].lint, "missing-concurrently");
//!
//! let reviewed = "-- rooq:allow(missing-concurrently) reason: books is small\n\
//!                 CREATE INDEX books_title_idx ON books (title);";
//! assert!(lint_sql(reviewed).is_empty());
//! ```

use crate::files::is_no_transaction;
use crate::split::{split_statements, strip_comments};

/// One lint finding: which lint, where, and why it matters.
///
/// # Examples
///
/// ```
/// let sql = "SELECT 1;\nDROP TABLE genres;";
/// let f = &rooq::migrate::lint::lint_sql(sql)[0];
/// assert_eq!((f.lint, f.line), ("destructive", 2));
/// println!("line {}: {} ({})", f.line, f.message, f.lint);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The lint id, one of [`LINTS`].
    pub lint: &'static str,
    /// The 1-based line of the file where the statement starts.
    pub line: usize,
    /// What is risky and the safer alternative.
    pub message: String,
}

/// Every lint id this module can report.
///
/// | Lint | Flags |
/// |---|---|
/// | `table-rewrite` | a column type change or an added stored generated or identity column on an existing table |
/// | `access-exclusive-lock` | a `CHECK` or a unique / primary key constraint added in one step, scanning under `ACCESS EXCLUSIVE` |
/// | `missing-concurrently` | `CREATE INDEX` on an existing table without `CONCURRENTLY` |
/// | `concurrently-in-transaction` | `CREATE` / `DROP INDEX CONCURRENTLY` in a file not marked `-- rooq:no-transaction` |
/// | `fk-without-not-valid` | a foreign key added without `NOT VALID` |
/// | `not-null-without-validation` | `SET NOT NULL` without a validated `CHECK (… IS NOT NULL)` first |
/// | `not-null-without-default` | a `NOT NULL` column without a default added to an existing table |
/// | `destructive` | `DROP TABLE` / `SCHEMA` / `TYPE`, `TRUNCATE`, `DROP COLUMN` |
/// | `volatile-default` | an added column whose default is volatile, which rewrites the table |
/// | `index-without-tenant` | an index on a tenant-scoped table that doesn't lead with the tenant column ([`lint_sql_with_model`] only) |
///
/// # Examples
///
/// ```
/// assert!(rooq::migrate::lint::LINTS.contains(&"destructive"));
/// ```
pub const LINTS: &[&str] = &[
    "table-rewrite",
    "access-exclusive-lock",
    "missing-concurrently",
    "concurrently-in-transaction",
    "fk-without-not-valid",
    "not-null-without-validation",
    "not-null-without-default",
    "destructive",
    "volatile-default",
    "index-without-tenant",
];

/// Lints one migration file like [`lint_sql`], plus the lints that need the schema model.
///
/// `index-without-tenant` flags an index on a tenant-scoped table (one with
/// Rooq's `tenant_isolation` row-level security policy) whose first column
/// isn't the tenant column: such an index can't serve per-tenant queries and
/// mixes the tenants' rows. `migrate lint` calls this with the entities' model.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
/// use rooq_doc_schema::AppSchema;
///
/// let model = AppSchema::model();
/// let findings = rooq::migrate::lint::lint_sql_with_model(
///     "ALTER TABLE books ADD COLUMN subtitle text NOT NULL;", &model);
/// assert_eq!(findings[0].lint, "not-null-without-default");
/// ```
pub fn lint_sql_with_model(sql: &str, model: &rooq_schema::SchemaModel) -> Vec<Finding> {
    let mut out = lint_sql(sql);
    let allow = allowed(sql);
    if allow.iter().any(|a| a == "index-without-tenant") {
        return out;
    }
    for stmt in split_statements(sql) {
        let n = norm(&stmt.sql);
        if !(n.starts_with("CREATE INDEX") || n.starts_with("CREATE UNIQUE INDEX")) {
            continue;
        }
        let Some(table) = table_after(&n, " ON ") else {
            continue;
        };
        let (schema, name) = table.split_once('.').unwrap_or(("PUBLIC", table));
        let unq = |s: &str| s.trim_matches('"').to_ascii_lowercase();
        let Some(t) = model.tables.iter().find(|t| {
            t.schema.to_ascii_lowercase() == unq(schema) && t.name.to_ascii_lowercase() == unq(name)
        }) else {
            continue;
        };
        let Some(tc) = rooq_schema::tenant_column(t) else {
            continue;
        };
        let after_on = n.split_once(" ON ").map(|x| x.1).unwrap_or("");
        let first = after_on
            .split_once('(')
            .map(|x| x.1)
            .and_then(|cols| cols.split([',', ')', ' ']).find(|w| !w.is_empty()))
            .map(unq)
            .unwrap_or_default();
        if first != tc.to_ascii_lowercase() {
            out.push(Finding {
                lint: "index-without-tenant",
                line: stmt.line,
                message: format!(
                    "{}.{} is tenant-scoped: an index that doesn't lead with {tc} can't be used per tenant and mixes tenants",
                    t.schema, t.name
                ),
            });
        }
    }
    out
}

fn allowed(sql: &str) -> Vec<String> {
    sql.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("-- rooq:allow(")?;
            Some(rest.split(')').next()?.trim().to_string())
        })
        .collect()
}

fn norm(s: &str) -> String {
    strip_comments(s)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// The table name after `ALTER TABLE` / `ON`, without `ONLY` / `IF EXISTS`.
fn table_after<'a>(stmt: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = stmt.split_once(keyword)?.1;
    let mut words = rest.split_whitespace();
    let mut w = words.next()?;
    while matches!(w, "ONLY" | "IF" | "EXISTS" | "CONCURRENTLY") {
        w = words.next()?;
    }
    Some(w.trim_end_matches(';').split('(').next().unwrap_or(w))
}

const VOLATILE: &[&str] = &[
    "CLOCK_TIMESTAMP",
    "RANDOM(",
    "GEN_RANDOM_UUID",
    "UUIDV4",
    "UUIDV7",
    "NEXTVAL(",
    "TIMEOFDAY",
    "UUID_GENERATE_V",
];

/// Lints one migration file.
///
/// The file is split into statements; each is matched against the lints in
/// [`LINTS`] except `index-without-tenant`, which needs the model
/// ([`lint_sql_with_model`]). Lints named in a `-- rooq:allow(<lint>)` line
/// are skipped. Findings come in statement order.
///
/// # Examples
///
/// ```
/// use rooq::migrate::lint::lint_sql;
///
/// let findings = lint_sql("ALTER TABLE books ADD COLUMN subtitle text NOT NULL;");
/// assert_eq!(findings.len(), 1);
/// assert_eq!(findings[0].lint, "not-null-without-default");
///
/// // The table is created in the same file: it has no rows yet.
/// let new_table = "CREATE TABLE reviews (id bigint);\n\
///                  ALTER TABLE reviews ADD COLUMN body text NOT NULL;";
/// assert!(lint_sql(new_table).is_empty());
/// ```
pub fn lint_sql(sql: &str) -> Vec<Finding> {
    let allow = allowed(sql);
    let no_tx = is_no_transaction(sql);
    let stmts = split_statements(sql);
    let created: Vec<String> = stmts
        .iter()
        .filter_map(|s| {
            let n = norm(&s.sql);
            if n.starts_with("CREATE TABLE") || n.starts_with("CREATE UNLOGGED TABLE") {
                table_after(&n, " TABLE ")
                    .map(|t| t.trim_start_matches("IF NOT EXISTS ").to_string())
            } else {
                None
            }
        })
        .collect();
    let is_new = |t: Option<&str>| t.is_some_and(|t| created.iter().any(|c| c == t));
    let has_validated_check = |col: &str| {
        stmts
            .iter()
            .any(|s| norm(&s.sql).contains(&format!("CHECK ({col} IS NOT NULL) NOT VALID")))
    };

    let mut out = Vec::new();
    for s in &stmts {
        let n = norm(&s.sql);
        let mut push = |lint: &'static str, message: String| {
            if !allow.iter().any(|a| a == lint) {
                out.push(Finding {
                    lint,
                    line: s.line,
                    message,
                });
            }
        };
        let alter_table = table_after(&n, "ALTER TABLE ");
        let existing = n.starts_with("ALTER TABLE") && !is_new(alter_table);

        if n.starts_with("CREATE INDEX") || n.starts_with("CREATE UNIQUE INDEX") {
            let concurrent = n.contains(" INDEX CONCURRENTLY ");
            let table = table_after(&n, " ON ");
            if concurrent && !no_tx {
                push("concurrently-in-transaction", "CREATE INDEX CONCURRENTLY can't run in a transaction; mark the file `-- rooq:no-transaction`".into());
            }
            if !concurrent && !is_new(table) {
                push(
                    "missing-concurrently",
                    format!(
                        "CREATE INDEX on existing table {} blocks writes while it builds; use CONCURRENTLY in a `-- rooq:no-transaction` file",
                        table.unwrap_or("?")
                    ),
                );
            }
        }
        if n.starts_with("DROP INDEX CONCURRENTLY") && !no_tx {
            push(
                "concurrently-in-transaction",
                "DROP INDEX CONCURRENTLY can't run in a transaction".into(),
            );
        }
        if n.starts_with("DROP TABLE")
            || n.starts_with("DROP SCHEMA")
            || n.starts_with("DROP TYPE")
            || n.starts_with("TRUNCATE")
        {
            push("destructive", "drops data or objects irreversibly".into());
        }
        if existing {
            let table = alter_table.unwrap_or("?");
            if n.contains(" DROP COLUMN ") {
                push(
                    "destructive",
                    format!("drops a column of {table} and its data"),
                );
            }
            if n.contains(" FOREIGN KEY ")
                && n.contains(" ADD CONSTRAINT ")
                && !n.contains(" NOT VALID")
            {
                push(
                    "fk-without-not-valid",
                    format!(
                        "adding a foreign key to {table} validates every row under a SHARE ROW EXCLUSIVE lock; add it NOT VALID, then VALIDATE CONSTRAINT"
                    ),
                );
            }
            if n.contains(" ADD CONSTRAINT ") && n.contains(" CHECK ") && !n.contains(" NOT VALID")
            {
                push(
                    "access-exclusive-lock",
                    format!(
                        "adding a CHECK to {table} scans the table under ACCESS EXCLUSIVE; add it NOT VALID, then VALIDATE CONSTRAINT"
                    ),
                );
            }
            if (n.contains(" ADD CONSTRAINT ") || n.contains(" ADD PRIMARY KEY"))
                && (n.contains(" UNIQUE") || n.contains(" PRIMARY KEY"))
                && !n.contains(" USING INDEX ")
            {
                push(
                    "access-exclusive-lock",
                    format!(
                        "building a unique index for {table} under ACCESS EXCLUSIVE; create it CONCURRENTLY and attach it with USING INDEX"
                    ),
                );
            }
            if let Some(after) = n.split_once(" SET NOT NULL").map(|x| x.0) {
                let col = after
                    .rsplit(" ALTER COLUMN ")
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !has_validated_check(&col) {
                    push(
                        "not-null-without-validation",
                        format!(
                            "SET NOT NULL on {table}.{} scans the table under ACCESS EXCLUSIVE; validate a CHECK (… IS NOT NULL) NOT VALID first (PG18+: ADD CONSTRAINT … NOT NULL … NOT VALID)",
                            col.to_ascii_lowercase()
                        ),
                    );
                }
            }
            if n.contains(" ALTER COLUMN ")
                && (n.contains(" TYPE ") || n.contains(" SET DATA TYPE "))
            {
                push(
                    "table-rewrite",
                    format!(
                        "changing a column type usually rewrites {table} under ACCESS EXCLUSIVE (binary-coercible changes such as widening varchar don't)"
                    ),
                );
            }
            if let Some(col_def) = n.split_once(" ADD COLUMN ").map(|x| x.1) {
                if col_def.contains(" NOT NULL")
                    && !col_def.contains(" DEFAULT ")
                    && !col_def.contains(" GENERATED ")
                {
                    push(
                        "not-null-without-default",
                        format!(
                            "{table} may have rows: a NOT NULL column without a default fails; add it nullable, backfill, then validate NOT NULL"
                        ),
                    );
                }
                if col_def.contains(" DEFAULT ") && VOLATILE.iter().any(|v| col_def.contains(v)) {
                    push(
                        "volatile-default",
                        format!("a volatile default rewrites {table}"),
                    );
                }
                if col_def.contains(" STORED") || col_def.contains(" AS IDENTITY") {
                    push(
                        "table-rewrite",
                        format!("adding a stored generated or identity column rewrites {table}"),
                    );
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(sql: &str) -> Vec<&'static str> {
        lint_sql(sql).into_iter().map(|f| f.lint).collect()
    }

    #[test]
    fn flags_unsafe_statements() {
        assert_eq!(
            ids("CREATE INDEX i ON public.books (a);"),
            vec!["missing-concurrently"]
        );
        assert_eq!(
            ids("CREATE INDEX CONCURRENTLY i ON public.books (a);"),
            vec!["concurrently-in-transaction"]
        );
        assert!(
            ids("-- rooq:no-transaction\nCREATE INDEX CONCURRENTLY i ON public.books (a);")
                .is_empty()
        );
        assert_eq!(
            ids(
                "ALTER TABLE public.books ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES public.x (id);"
            ),
            vec!["fk-without-not-valid"]
        );
        assert!(ids("ALTER TABLE public.books ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES public.x (id) NOT VALID;").is_empty());
        assert_eq!(
            ids("ALTER TABLE public.books ADD COLUMN p bigint NOT NULL;"),
            vec!["not-null-without-default"]
        );
        assert_eq!(
            ids("ALTER TABLE public.books DROP COLUMN p;"),
            vec!["destructive"]
        );
        assert_eq!(
            ids("ALTER TABLE public.books ALTER COLUMN p SET NOT NULL;"),
            vec!["not-null-without-validation"]
        );
    }

    #[test]
    fn new_tables_are_exempt() {
        let sql = "CREATE TABLE public.books (id bigint);\nCREATE INDEX i ON public.books (id);\nALTER TABLE public.books ADD COLUMN p bigint NOT NULL;";
        assert!(ids(sql).is_empty(), "{:?}", ids(sql));
    }

    #[test]
    fn allow_comment_silences() {
        assert!(ids("-- rooq:allow(missing-concurrently) reason: tiny table\nCREATE INDEX i ON public.books (a);").is_empty());
    }

    #[test]
    fn validated_not_null_recipe_is_clean() {
        let sql = "ALTER TABLE public.books ADD CONSTRAINT c CHECK (p IS NOT NULL) NOT VALID;\nALTER TABLE public.books VALIDATE CONSTRAINT c;\nALTER TABLE public.books ALTER COLUMN p SET NOT NULL;";
        assert!(ids(sql).is_empty(), "{:?}", ids(sql));
    }
}
