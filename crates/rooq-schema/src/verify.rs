//! Runtime schema verification: compares the entities with a live database.
//!
//! Run it at application startup or in CI to catch drift between the Rust
//! entities and the database they talk to: a missing table or column, a column
//! whose type or nullability would fail to decode, an enum label the Rust enum
//! doesn't know, a missing policy or trigger.
//!
//! Unlike migration diffs this runs without a shadow database, so it compares
//! only what can be normalised reliably: types, tables, columns, type names
//! (after alias normalisation with [`canonical_type`]), nullability, enum
//! labels, views, constraints, indexes, policies and triggers by name.
//!
//! Most applications call it through the facade's
//! [`VerifySchema`](https://docs.rs/rooq/latest/rooq/trait.VerifySchema.html)
//! trait (`ctx.verify_schema::<AppSchema>(mode)`) or the `rooq schema verify`
//! command; [`verify`] is the pure comparison underneath, taking two
//! [`SchemaModel`]s.
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::schema::{SchemaModel, VerifyMode, verify};
//!
//! // An empty database: everything the entities need is missing.
//! let live = SchemaModel::default();
//! let report = verify(&live, &AppSchema::model(), VerifyMode::Compatible);
//! assert!(!report.is_ok());
//! assert!(report.errors.contains(&"table public.books is missing".to_string()));
//! ```

use std::fmt;

use crate::model::SchemaModel;

/// How strictly [`verify`] treats differences between the entities and the database.
///
/// Every difference is classified as an error (it breaks decoding or
/// queries: a missing column, a type mismatch, a nullable column read into a
/// non-`Option` field) or a warning (harmless at runtime: a missing index, an
/// extra nullable column, an undeclared index). The mode decides what ends up
/// in [`VerifyReport::errors`]. The default is [`Compatible`](Self::Compatible).
///
/// Parses from `strict`, `compatible`, `warn` and `off` (case-insensitive), so
/// it can come from configuration or the `--mode` flag of `rooq schema verify`.
///
/// # Examples
///
/// ```
/// use rooq::schema::VerifyMode;
///
/// assert_eq!("strict".parse::<VerifyMode>(), Ok(VerifyMode::Strict));
/// assert_eq!(VerifyMode::default(), VerifyMode::Compatible);
/// assert!("lenient".parse::<VerifyMode>().is_err());
/// ```
///
/// At startup, through the facade:
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let report = ctx.verify_schema::<AppSchema>(VerifyMode::Compatible).await?;
/// for warning in &report.warnings {
///     eprintln!("schema warning: {warning}");
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerifyMode {
    /// Every difference is an error, warnings included; tolerates nothing.
    Strict,
    /// Only differences that break decoding or queries are errors; the rest
    /// are warnings. Tolerates missing or extra indexes, extra nullable
    /// columns, missing constraints and differing sequence options.
    #[default]
    Compatible,
    /// Every difference is reported as a warning and the report is always
    /// [`is_ok`](VerifyReport::is_ok): log drift without refusing to start.
    Warn,
    /// Skips verification: the report is empty and no catalog query runs.
    Off,
}

impl std::str::FromStr for VerifyMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "strict" => Ok(VerifyMode::Strict),
            "compatible" => Ok(VerifyMode::Compatible),
            "warn" => Ok(VerifyMode::Warn),
            "off" => Ok(VerifyMode::Off),
            other => Err(format!(
                "unknown verification mode `{other}` (strict, compatible, warn, off)"
            )),
        }
    }
}

/// The result of comparing the entities with a database.
///
/// Each entry is a human-readable sentence naming the object, e.g.
/// `column public.books.title is missing`. Its [`Display`](fmt::Display)
/// prints one `error: …` or `warning: …` line per entry, or
/// `schema matches the entities` when both lists are empty.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{VerifyMode, verify};
///
/// let model = AppSchema::model();
/// let report = verify(&model, &model, VerifyMode::Strict);
/// assert!(report.is_ok());
/// assert_eq!(report.to_string(), "schema matches the entities\n");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Differences that fail verification under the chosen [`VerifyMode`].
    pub errors: Vec<String>,
    /// Differences reported but tolerated under the chosen [`VerifyMode`].
    pub warnings: Vec<String>,
}

impl VerifyReport {
    /// Returns `true` when the report has no errors (warnings are allowed).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::VerifyReport;
    ///
    /// let report = VerifyReport { errors: vec![], warnings: vec!["index x is missing".into()] };
    /// assert!(report.is_ok());
    /// ```
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

impl fmt::Display for VerifyReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.errors.is_empty() && self.warnings.is_empty() {
            return writeln!(f, "schema matches the entities");
        }
        for e in &self.errors {
            writeln!(f, "error: {e}")?;
        }
        for w in &self.warnings {
            writeln!(f, "warning: {w}")?;
        }
        Ok(())
    }
}

/// Normalises a SQL type name to PostgreSQL's `format_type()` spelling.
///
/// Aliases are resolved (`int8` → `bigint`, `varchar(17)` →
/// `character varying(17)`, `timestamptz` → `timestamp with time zone`), case,
/// quotes and spaces inside modifiers are normalised, the `public.` and
/// `pg_catalog.` prefixes are dropped, and multi-dimensional arrays collapse to
/// one `[]` (the catalog keeps no dimensions). Two spellings of the same type
/// compare equal after normalisation, which is how [`verify`] compares entity
/// types with introspected ones.
///
/// # Examples
///
/// ```
/// use rooq::schema::canonical_type;
///
/// assert_eq!(canonical_type("varchar(17)"), "character varying(17)");
/// assert_eq!(canonical_type("timestamptz"), "timestamp with time zone");
/// assert_eq!(canonical_type("numeric(10, 2)"), "numeric(10,2)");
/// assert_eq!(canonical_type("public.book_status"), "book_status");
/// assert_eq!(canonical_type("INT8"), canonical_type("bigint"));
/// ```
pub fn canonical_type(ty: &str) -> String {
    let mut t = ty.trim().to_ascii_lowercase().replace('"', "");
    let mut suffix = String::new();
    // The catalog keeps no array dimensions: `integer[][]` is `integer[]`.
    while let Some(stripped) = t.strip_suffix("[]") {
        suffix = "[]".to_string();
        t = stripped.trim_end().to_string();
    }
    if let Some(rest) = t.strip_prefix("public.") {
        t = rest.to_string();
    }
    if let Some(rest) = t.strip_prefix("pg_catalog.") {
        t = rest.to_string();
    }
    if let Some(time) = canonical_time(&t) {
        return format!("{time}{suffix}");
    }
    let (base, modifier) = match t.find('(') {
        Some(i) => (t[..i].trim().to_string(), t[i..].replace(' ', "")),
        None => (t.clone(), String::new()),
    };
    let canonical = match base.as_str() {
        "int2" | "smallint" => "smallint".to_string(),
        "int" | "int4" | "integer" => "integer".to_string(),
        "int8" | "bigint" => "bigint".to_string(),
        "float4" | "real" => "real".to_string(),
        "float8" | "double precision" => "double precision".to_string(),
        "bool" | "boolean" => "boolean".to_string(),
        "decimal" | "numeric" => format!("numeric{modifier}"),
        "varchar" | "character varying" => format!("character varying{modifier}"),
        "char" | "bpchar" | "character" => format!(
            "character{}",
            if modifier.is_empty() {
                "(1)".into()
            } else {
                modifier
            }
        ),
        "bit varying" | "varbit" => format!("bit varying{modifier}"),
        _ => format!("{base}{modifier}"),
    };
    format!("{canonical}{suffix}")
}

/// `timestamptz(3)`, `timestamp(3) with time zone`, `time`, `timetz` … →
/// `format_type()` spelling.
fn canonical_time(t: &str) -> Option<String> {
    let (family, rest, mut tz) = if let Some(r) = t.strip_prefix("timestamptz") {
        ("timestamp", r, true)
    } else if let Some(r) = t.strip_prefix("timestamp") {
        ("timestamp", r, false)
    } else if let Some(r) = t.strip_prefix("timetz") {
        ("time", r, true)
    } else {
        ("time", t.strip_prefix("time")?, false)
    };
    let rest = rest.trim();
    let (precision, rest) = match rest.strip_prefix('(') {
        Some(r) => {
            let (digits, after) = r.split_once(')')?;
            (format!("({})", digits.trim()), after.trim())
        }
        None => (String::new(), rest),
    };
    match rest {
        "" => {}
        "with time zone" => tz = true,
        "without time zone" => {}
        _ => return None,
    }
    let zone = if tz {
        "with time zone"
    } else {
        "without time zone"
    };
    Some(format!("{family}{precision} {zone}"))
}

/// Compares `expected` (the entity model) with `live` (an introspected database).
///
/// Checks enums (missing types and labels on either side), collations,
/// standalone sequences, composites, domains, ranges, views and their column
/// types, and for each table: existence, columns (type, nullability,
/// identity), columns only the database has (an error when they are
/// `NOT NULL` without a default, since inserts would fail), constraints,
/// indexes, triggers, row-level security and policies. Objects the database
/// has but the entities don't declare (other tables, other types) are
/// ignored. `mode` then decides which findings count as errors; with
/// [`VerifyMode::Off`] the report is empty.
///
/// The live model normally comes from [`introspect`](crate::introspect()).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{VerifyMode, verify};
///
/// let expected = AppSchema::model();
/// let mut live = expected.clone();
/// live.tables.retain(|t| t.name != "genres");
///
/// let report = verify(&live, &expected, VerifyMode::Compatible);
/// assert_eq!(report.errors, ["table public.genres is missing"]);
/// assert!(verify(&live, &expected, VerifyMode::Warn).is_ok());
/// ```
pub fn verify(live: &SchemaModel, expected: &SchemaModel, mode: VerifyMode) -> VerifyReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    if mode == VerifyMode::Off {
        return VerifyReport::default();
    }

    for e in &expected.enums {
        match live.enum_type(&e.schema, &e.name) {
            None => errors.push(format!("type {}.{} is missing", e.schema, e.name)),
            Some(l) => {
                for label in &e.labels {
                    if !l.labels.contains(label) {
                        errors.push(format!(
                            "enum {}.{} lacks value '{label}'",
                            e.schema, e.name
                        ));
                    }
                }
                for label in &l.labels {
                    if !e.labels.contains(label) {
                        errors.push(format!(
                            "enum {}.{} has value '{label}' that the Rust enum can't decode",
                            e.schema, e.name
                        ));
                    }
                }
            }
        }
    }

    for c in &expected.collations {
        match live
            .collations
            .iter()
            .find(|l| l.schema == c.schema && l.name == c.name)
        {
            None => errors.push(format!("collation {} is missing", c.qualified_name())),
            Some(l) if l.provider != c.provider || l.deterministic != c.deterministic || l.locale != c.locale => {
                errors.push(format!(
                    "collation {}: provider {} locale '{}' deterministic {} in the database, provider {} locale '{}' deterministic {} declared",
                    c.qualified_name(), l.provider, l.locale, l.deterministic, c.provider, c.locale, c.deterministic
                ))
            }
            Some(_) => {}
        }
    }
    for sq in &expected.sequences {
        match live
            .sequences
            .iter()
            .find(|l| l.schema == sq.schema && l.name == sq.name)
        {
            None => errors.push(format!("sequence {} is missing", sq.qualified_name())),
            Some(l) if l != sq => warnings.push(format!(
                "sequence {}: options differ ({:?} in the database, {:?} declared)",
                sq.qualified_name(),
                l,
                sq
            )),
            Some(_) => {}
        }
    }

    for c in &expected.composites {
        match live.composite(&c.schema, &c.name) {
            None => errors.push(format!("type {}.{} is missing", c.schema, c.name)),
            Some(l) => {
                let names =
                    |v: &[(String, String)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
                if names(&l.attributes) != names(&c.attributes) {
                    errors.push(format!(
                        "composite {}.{} has attributes ({}) but the Rust struct expects ({})",
                        c.schema,
                        c.name,
                        names(&l.attributes).join(", "),
                        names(&c.attributes).join(", ")
                    ));
                }
            }
        }
    }
    for d in &expected.domains {
        match live.domain(&d.schema, &d.name) {
            None => errors.push(format!("domain {}.{} is missing", d.schema, d.name)),
            Some(l) if canonical_type(&l.base) != canonical_type(&d.base) => errors.push(format!(
                "domain {}.{}: base {} in the database, {} in Rust",
                d.schema, d.name, l.base, d.base
            )),
            Some(_) => {}
        }
    }
    for r in &expected.ranges {
        if live.range(&r.schema, &r.name).is_none() {
            errors.push(format!("range type {}.{} is missing", r.schema, r.name));
        }
    }
    for v in &expected.views {
        let name = format!("{}.{}", v.schema, v.name);
        match live.view(&v.schema, &v.name) {
            None => errors.push(format!("view {name} is missing")),
            Some(l) => {
                if l.materialized != v.materialized {
                    errors.push(format!("{name}: materialized differs"));
                }
                for (col, ty) in &v.columns {
                    match l.columns.iter().find(|(n, _)| n == col) {
                        None => errors.push(format!("view {name} has no column {col}")),
                        Some((_, lt)) if canonical_type(lt) != canonical_type(ty) => {
                            errors.push(format!(
                                "view {name}.{col}: entity type {}, database type {}",
                                canonical_type(ty),
                                canonical_type(lt)
                            ))
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    for t in &expected.tables {
        let name = format!("{}.{}", t.schema, t.name);
        let Some(lt) = live.table(&t.schema, &t.name) else {
            errors.push(format!("table {name} is missing"));
            continue;
        };
        // Isolation and history depend on these objects.
        for tr in &t.triggers {
            if !lt.triggers.iter().any(|l| l.name == tr.name) {
                errors.push(format!("trigger {} on {name} is missing", tr.name));
            }
        }
        if t.rls_force && lt.rls && !lt.rls_force {
            warnings.push(format!(
                "row-level security isn't forced on {name}: the owner bypasses it"
            ));
        }
        for c in &t.columns {
            let Some(lc) = lt.column(&c.name) else {
                errors.push(format!("column {name}.{} is missing", c.name));
                continue;
            };
            let (want, got) = (canonical_type(&c.ty), canonical_type(&lc.ty));
            if want != got {
                errors.push(format!(
                    "column {name}.{}: entity type {want}, database type {got}",
                    c.name
                ));
            }
            if c.not_null && !lc.not_null {
                errors.push(format!(
                    "column {name}.{} is nullable in the database but not Option<…> in Rust; NULL would fail to decode",
                    c.name
                ));
            } else if !c.not_null && lc.not_null {
                warnings.push(format!(
                    "column {name}.{} is NOT NULL in the database but Option<…> in Rust",
                    c.name
                ));
            }
            if c.identity.is_some() != lc.identity.is_some() {
                warnings.push(format!("column {name}.{}: identity differs", c.name));
            }
        }
        for lc in &lt.columns {
            if t.column(&lc.name).is_none() {
                let msg = format!(
                    "column {name}.{} exists in the database but not in the entity",
                    lc.name
                );
                if lc.not_null
                    && lc.default.is_none()
                    && lc.identity.is_none()
                    && lc.generated.is_none()
                {
                    errors.push(format!(
                        "{msg}; it is NOT NULL without a default, so inserts would fail"
                    ));
                } else {
                    warnings.push(msg);
                }
            }
        }
        for c in &t.constraints {
            if lt.constraint(&c.name).is_none() {
                warnings.push(format!(
                    "{} {} on {name} is missing",
                    c.kind.label(),
                    c.name
                ));
            }
        }
        if t.rls && !lt.rls {
            errors.push(format!("row-level security is not enabled on {name}"));
        }
        for p in &t.policies {
            if lt.policy(&p.name).is_none() {
                errors.push(format!("policy {} on {name} is missing", p.name));
            }
        }
        for i in &t.indexes {
            if lt.index(&i.name).is_none() {
                warnings.push(format!("index {} on {name} is missing", i.name));
            }
        }
        for li in &lt.indexes {
            if t.index(&li.name).is_none() {
                warnings.push(format!(
                    "index {} on {name} is not declared on the entity",
                    li.name
                ));
            }
        }
    }

    match mode {
        VerifyMode::Strict => {
            errors.append(&mut warnings);
        }
        VerifyMode::Warn => {
            warnings.splice(0..0, errors.drain(..));
        }
        _ => {}
    }
    VerifyReport { errors, warnings }
}

/// Compares the table privileges `role` actually holds with the model's grants.
///
/// For every table the model manages (not `external`, not foreign), each of
/// `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES` and
/// `TRIGGER` is checked with `has_table_privilege`. A privilege the model
/// grants but the role lacks is a [`Severity::Error`](rooq_exec::Severity)
/// finding; one the role holds (directly, through `PUBLIC` or a role
/// membership) but the model does not grant is a warning. A schema the role
/// has no `USAGE` on is an error. Tables that don't exist yet are skipped.
/// `rooq doctor` runs this for the `roles { runtime = … }` role of `schema!`.
///
/// # Errors
///
/// Returns an error when the catalog queries fail (connection errors, missing
/// permissions to read the catalog).
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let findings = rooq::schema::check_role_privileges(&ctx, &AppSchema::model(), "app").await?;
/// for finding in &findings {
///     println!("{finding}");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn check_role_privileges(
    ctx: &rooq_exec::DslContext,
    model: &SchemaModel,
    role: &str,
) -> rooq_exec::Result<Vec<rooq_exec::Finding>> {
    use rooq_exec::{Finding, Severity};
    const ALL: [&str; 7] = [
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "TRUNCATE",
        "REFERENCES",
        "TRIGGER",
    ];
    let mut out = Vec::new();
    let tables: Vec<&crate::model::Table> = model
        .tables
        .iter()
        .filter(|t| !t.external && t.foreign.is_none())
        .collect();
    let names: Vec<String> = tables.iter().map(|t| t.qualified_name()).collect();
    let privs: Vec<String> = ALL.iter().map(|s| s.to_string()).collect();
    let rows = ctx
        .query(
            "SELECT t.name, p.priv, has_table_privilege($1, t.name, p.priv)
             FROM unnest($2::text[]) AS t(name), unnest($3::text[]) AS p(priv)
             WHERE to_regclass(t.name) IS NOT NULL",
            &[&role, &names, &privs],
        )
        .await?;
    for row in rows {
        let (name, privilege, held): (String, String, bool) = (row.get(0), row.get(1), row.get(2));
        let Some(t) = tables.iter().find(|t| t.qualified_name() == name) else {
            continue;
        };
        let expected = t
            .grants
            .iter()
            .any(|g| g.role == role && g.privilege == privilege && g.columns.is_empty());
        if expected && !held {
            out.push(Finding {
                check: "role-privileges",
                severity: Severity::Error,
                message: format!("{role} lacks {privilege} on {name}"),
            });
        } else if held && !expected {
            out.push(Finding {
                check: "role-privileges",
                severity: Severity::Warning,
                message: format!("{role} holds {privilege} on {name}, which the schema does not grant"),
            });
        }
    }
    let mut schemas: Vec<String> = tables.iter().map(|t| t.schema.clone()).collect();
    schemas.sort();
    schemas.dedup();
    for row in ctx
        .query(
            "SELECT s FROM unnest($2::text[]) AS s
             WHERE to_regnamespace(s) IS NOT NULL AND NOT has_schema_privilege($1, s, 'USAGE')",
            &[&role, &schemas],
        )
        .await?
    {
        out.push(Finding {
            check: "role-privileges",
            severity: Severity::Error,
            message: format!("{role} lacks USAGE on schema {}", row.get::<_, String>(0)),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::canonical_type;

    #[test]
    fn type_aliases() {
        assert_eq!(canonical_type("varchar(17)"), "character varying(17)");
        assert_eq!(
            canonical_type("character varying(17)"),
            "character varying(17)"
        );
        assert_eq!(canonical_type("timestamptz"), "timestamp with time zone");
        assert_eq!(
            canonical_type("timestamptz(3)"),
            "timestamp(3) with time zone"
        );
        assert_eq!(
            canonical_type("timestamp(3) with time zone"),
            "timestamp(3) with time zone"
        );
        assert_eq!(canonical_type("numeric(10,2)"), "numeric(10,2)");
        assert_eq!(canonical_type("numeric(10, 2)"), "numeric(10,2)");
        assert_eq!(canonical_type("public.book_status"), "book_status");
        assert_eq!(canonical_type("text[]"), "text[]");
        assert_eq!(canonical_type("int8"), "bigint");
        assert_eq!(canonical_type("char(3)"), "character(3)");
    }
}
