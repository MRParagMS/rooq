//! Renders a [`SchemaModel`], or parts of one, as PostgreSQL DDL.
//!
//! [`render_schema`] produces the complete DDL for a model: what the CLI's
//! `schema print` command shows and what Rooq runs on a shadow database to
//! normalize the entities' schema. The other functions render one statement
//! each; the [diff engine](crate::diff()) assembles migrations from them.
//!
//! The output is deterministic and meant to be read and reviewed:
//!
//! - clauses follow the order of PostgreSQL's grammar;
//! - constraint and index names are always explicit;
//! - identifiers are quoted only when they need it;
//! - every statement ends with `;`;
//! - SQL fragments stored in the model (types, defaults, expressions) are
//!   emitted as they are.
//!
//! Objects read from a catalog carry PostgreSQL's own definition
//! (`pg_get_constraintdef()`, `pg_get_indexdef()`, …), which takes
//! precedence over the structured fields when rendering.
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::schema::ddl;
//!
//! let model = AppSchema::model();
//! let books = model.table("public", "books").unwrap();
//! let index = books.index("books_author_id_idx").unwrap();
//!
//! assert_eq!(
//!     ddl::create_index(books, index, true),
//!     "CREATE INDEX CONCURRENTLY books_author_id_idx ON public.books (author_id);"
//! );
//! ```

use std::collections::HashSet;

use rooq_exec::ident::{qualified, quote_ident, quote_literal};

use crate::model::{
    Column, CompositeType, Constraint, ConstraintKind, DomainType, EnumType, Function, Grant,
    Index, Policy, Publication, RangeType, SchemaModel, Statistics, Table, Trigger, View,
};

fn idents(cols: &[String]) -> String {
    cols.iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders `CREATE TYPE … AS ENUM (…);` for an enum type.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let status = model.enum_type("public", "book_status").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::create_enum(status),
///     "CREATE TYPE public.book_status AS ENUM ('draft', 'published', 'out_of_print');"
/// );
/// ```
pub fn create_enum(e: &EnumType) -> String {
    let labels = e
        .labels
        .iter()
        .map(|l| quote_literal(l))
        .collect::<Vec<_>>()
        .join(", ");
    format!("CREATE TYPE {} AS ENUM ({labels});", e.qualified_name())
}

/// Renders `CREATE TYPE … AS (attr type, …);` for a composite type.
///
/// # Examples
///
/// ```
/// use rooq::schema::model::CompositeType;
///
/// let money = CompositeType {
///     schema: "public".into(),
///     name: "money_amount".into(),
///     attributes: vec![("amount".into(), "numeric(12,2)".into()), ("currency".into(), "char(3)".into())],
/// };
/// assert_eq!(
///     rooq::schema::ddl::create_composite(&money),
///     "CREATE TYPE public.money_amount AS (amount numeric(12,2), currency char(3));"
/// );
/// ```
pub fn create_composite(t: &CompositeType) -> String {
    let attrs = t
        .attributes
        .iter()
        .map(|(n, ty)| format!("{} {ty}", quote_ident(n)))
        .collect::<Vec<_>>()
        .join(", ");
    format!("CREATE TYPE {} AS ({attrs});", t.qualified_name())
}

/// Renders `CREATE DOMAIN … AS base [COLLATE …] [DEFAULT …] [NOT NULL] [CONSTRAINT … CHECK (…)];`.
///
/// A check expression may be given with or without the `CHECK` keyword.
///
/// # Examples
///
/// ```
/// use rooq::schema::model::DomainType;
///
/// let email = DomainType {
///     schema: "public".into(),
///     name: "email".into(),
///     base: "text".into(),
///     not_null: true,
///     default: None,
///     collation: None,
///     checks: vec![("email_check".into(), "VALUE LIKE '%@%'".into())],
/// };
/// assert_eq!(
///     rooq::schema::ddl::create_domain(&email),
///     "CREATE DOMAIN public.email AS text NOT NULL CONSTRAINT email_check CHECK (VALUE LIKE '%@%');"
/// );
/// ```
pub fn create_domain(d: &DomainType) -> String {
    let mut s = format!("CREATE DOMAIN {} AS {}", d.qualified_name(), d.base);
    if let Some(c) = &d.collation {
        s.push_str(&format!(" COLLATE {}", render_collation(c)));
    }
    if let Some(def) = &d.default {
        s.push_str(&format!(" DEFAULT {def}"));
    }
    if d.not_null {
        s.push_str(" NOT NULL");
    }
    for (name, expr) in &d.checks {
        s.push_str(&format!(
            " CONSTRAINT {} {}",
            quote_ident(name),
            check_clause(expr)
        ));
    }
    s.push(';');
    s
}

/// `CHECK (…)`, accepting an expression with or without the `CHECK` keyword.
fn check_clause(expr: &str) -> String {
    if expr.trim_start().to_ascii_uppercase().starts_with("CHECK") {
        expr.to_string()
    } else {
        format!("CHECK ({expr})")
    }
}

/// Renders `CREATE TYPE … AS RANGE (SUBTYPE = … [, MULTIRANGE_TYPE_NAME = …]);`.
///
/// An unqualified multirange name is placed in the range type's schema.
pub fn create_range(r: &RangeType) -> String {
    let mut s = format!(
        "CREATE TYPE {} AS RANGE (SUBTYPE = {}",
        r.qualified_name(),
        r.subtype
    );
    if let Some(m) = &r.multirange {
        s.push_str(&format!(
            ", MULTIRANGE_TYPE_NAME = {}",
            if m.contains('.') {
                m.clone()
            } else {
                qualified(&r.schema, m)
            }
        ));
    }
    s.push_str(");");
    s
}

/// Renders `CREATE [MATERIALIZED] VIEW name (columns) AS query;`.
///
/// The column list is included when the view declares columns.
pub fn create_view(v: &View) -> String {
    let kind = if v.materialized {
        "MATERIALIZED VIEW"
    } else {
        "VIEW"
    };
    let cols = if v.columns.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            v.columns
                .iter()
                .map(|(c, _)| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "CREATE {kind} {}{cols} AS\n{};",
        v.qualified_name(),
        v.sql.trim().trim_end_matches(';')
    )
}

/// Renders `DROP [MATERIALIZED] VIEW name;`.
pub fn drop_view(v: &View) -> String {
    let kind = if v.materialized {
        "MATERIALIZED VIEW"
    } else {
        "VIEW"
    };
    format!("DROP {kind} {};", v.qualified_name())
}

/// Renders the model's composite, domain and range types in dependency order.
///
/// Returns `(qualified name, CREATE statement)` pairs. A type whose
/// definition mentions another type's name comes after it. Enum types are not
/// included: they have no dependencies, and callers create them first with
/// [`create_enum`].
pub fn type_statements(model: &SchemaModel) -> Vec<(String, String)> {
    enum T<'a> {
        C(&'a CompositeType),
        D(&'a DomainType),
        R(&'a RangeType),
    }
    let mut items: Vec<(String, String, T)> = Vec::new();
    for c in &model.composites {
        let text = c
            .attributes
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        items.push((c.qualified_name(), text, T::C(c)));
    }
    for d in &model.domains {
        items.push((d.qualified_name(), d.base.clone(), T::D(d)));
    }
    for r in &model.ranges {
        items.push((r.qualified_name(), r.subtype.clone(), T::R(r)));
    }
    let mut out = Vec::new();
    let mut done: Vec<String> = Vec::new();
    while !items.is_empty() {
        let pos = items
            .iter()
            .position(|(_, text, _)| {
                items
                    .iter()
                    .all(|(other, _, _)| !mentions_type(text, other) || done.contains(other))
            })
            .unwrap_or(0);
        let (name, _, t) = items.remove(pos);
        let sql = match t {
            T::C(c) => create_composite(c),
            T::D(d) => create_domain(d),
            T::R(r) => create_range(r),
        };
        out.push((name.clone(), sql));
        done.push(name);
    }
    out
}

fn mentions_type(text: &str, qualified_name: &str) -> bool {
    let bare = qualified_name
        .strip_prefix("public.")
        .unwrap_or(qualified_name);
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .any(|w| w.trim_end_matches("[]") == qualified_name || w.trim_end_matches("[]") == bare)
}

/// Renders the part of a column definition after its name: type, collation, identity, default, `NOT NULL`, ….
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let ddl = |name| rooq::schema::ddl::column_body(books.column(name).unwrap());
///
/// assert_eq!(ddl("id"), "bigint GENERATED ALWAYS AS IDENTITY");
/// assert_eq!(ddl("price"), "numeric(10,2) NOT NULL DEFAULT 0");
/// assert_eq!(ddl("author_id"), "bigint");
/// ```
pub fn column_body(c: &Column) -> String {
    let mut s = c.ty.clone();
    if !c.fdw_options.is_empty() {
        s.push_str(&format!(" OPTIONS ({})", fdw_options(&c.fdw_options)));
    }
    if let Some(comp) = &c.compression {
        s.push_str(&format!(" COMPRESSION {comp}"));
    }
    if let Some(coll) = &c.collation {
        s.push_str(" COLLATE ");
        s.push_str(&render_collation(coll));
    }
    if let Some(id) = &c.identity {
        s.push_str(if id.always {
            " GENERATED ALWAYS AS IDENTITY"
        } else {
            " GENERATED BY DEFAULT AS IDENTITY"
        });
        let mut opts = Vec::new();
        if let Some(v) = id.start {
            opts.push(format!("START WITH {v}"));
        }
        if let Some(v) = id.increment {
            opts.push(format!("INCREMENT BY {v}"));
        }
        if let Some(v) = id.min_value {
            opts.push(format!("MINVALUE {v}"));
        }
        if let Some(v) = id.max_value {
            opts.push(format!("MAXVALUE {v}"));
        }
        if let Some(v) = id.cache {
            opts.push(format!("CACHE {v}"));
        }
        if id.cycle {
            opts.push("CYCLE".to_string());
        }
        if let Some(n) = &id.sequence_name {
            opts.insert(0, format!("SEQUENCE NAME {}", quote_ident(n)));
        }
        if !opts.is_empty() {
            s.push_str(&format!(" ({})", opts.join(" ")));
        }
        // Identity implies NOT NULL; it is not repeated.
        return s;
    }
    if let Some(g) = &c.generated {
        s.push_str(&format!(
            " GENERATED ALWAYS AS ({}) {}",
            g.expr,
            if g.stored { "STORED" } else { "VIRTUAL" }
        ));
    }
    if c.not_null {
        match &c.not_null_name {
            Some(n) => s.push_str(&format!(" CONSTRAINT {} NOT NULL", quote_ident(n))),
            None => s.push_str(" NOT NULL"),
        }
        if c.not_null_no_inherit {
            s.push_str(" NO INHERIT");
        }
    }
    if let Some(d) = &c.default {
        s.push_str(" DEFAULT ");
        s.push_str(d);
    }
    s
}

fn render_collation(name: &str) -> String {
    if name.contains('.') || name.starts_with('"') {
        name.to_string()
    } else {
        quote_ident(name)
    }
}

/// ` WITH (…) USING INDEX TABLESPACE …` of a PRIMARY KEY / UNIQUE.
fn index_params(c: &Constraint) -> String {
    let mut s = String::new();
    if let Some(w) = &c.with_ {
        s.push_str(&format!(" WITH ({w})"));
    }
    if let Some(ts) = &c.tablespace {
        s.push_str(&format!(" USING INDEX TABLESPACE {}", quote_ident(ts)));
    }
    s
}

/// Renders a constraint without its name, such as `PRIMARY KEY (id)` or `FOREIGN KEY …`.
///
/// With `fk_break`, a foreign key's `REFERENCES` clause goes on its own
/// indented line, as inside `CREATE TABLE`. A constraint read from a catalog
/// renders as its `pg_get_constraintdef()` text.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let fk = books.constraint("books_author_id_fkey").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::constraint_body(fk, false),
///     "FOREIGN KEY (author_id) REFERENCES public.authors (id) ON DELETE SET NULL"
/// );
/// ```
pub fn constraint_body(c: &Constraint, fk_break: bool) -> String {
    if let Some(def) = &c.definition {
        // Catalog definitions (`pg_get_constraintdef`) are authoritative.
        return def.clone();
    }
    let key_cols = |columns: &[String], last_kw: &str, on: bool| -> String {
        let mut v: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
        if on {
            if let Some(l) = v.last_mut() {
                *l = if last_kw == "PERIOD" {
                    format!("PERIOD {l}")
                } else {
                    format!("{l} {last_kw}")
                };
            }
        }
        v.join(", ")
    };
    let include = |inc: &[String]| {
        if inc.is_empty() {
            String::new()
        } else {
            format!(" INCLUDE ({})", idents(inc))
        }
    };
    let mut s = match &c.kind {
        ConstraintKind::PrimaryKey {
            columns,
            include: inc,
            without_overlaps,
        } => {
            format!(
                "PRIMARY KEY ({}){}{}",
                key_cols(columns, "WITHOUT OVERLAPS", *without_overlaps),
                include(inc),
                index_params(c)
            )
        }
        ConstraintKind::Unique {
            columns,
            nulls_not_distinct,
            include: inc,
            without_overlaps,
        } => format!(
            "UNIQUE {}({}){}{}",
            if *nulls_not_distinct {
                "NULLS NOT DISTINCT "
            } else {
                ""
            },
            key_cols(columns, "WITHOUT OVERLAPS", *without_overlaps),
            include(inc),
            index_params(c)
        ),
        ConstraintKind::Check { expr } => {
            let mut s = check_clause(expr);
            if c.no_inherit {
                s.push_str(" NO INHERIT");
            }
            s
        }
        ConstraintKind::ForeignKey {
            columns,
            ref_schema,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
            match_full,
            on_delete_columns,
            period,
        } => {
            let mut s = format!("FOREIGN KEY ({})", key_cols(columns, "PERIOD", *period));
            s.push_str(if fk_break { "\n        " } else { " " });
            s.push_str(&format!(
                "REFERENCES {} ({})",
                qualified(ref_schema, ref_table),
                key_cols(ref_columns, "PERIOD", *period)
            ));
            if *match_full {
                s.push_str(" MATCH FULL");
            }
            if let Some(a) = on_delete {
                s.push_str(&format!(" ON DELETE {a}"));
                if !on_delete_columns.is_empty() {
                    s.push_str(&format!(" ({})", idents(on_delete_columns)));
                }
            }
            if let Some(a) = on_update {
                s.push_str(&format!(" ON UPDATE {a}"));
            }
            s
        }
        ConstraintKind::Exclusion { body } => format!("EXCLUDE {body}"),
    };
    if c.deferrable {
        s.push_str(" DEFERRABLE");
        if c.initially_deferred {
            s.push_str(" INITIALLY DEFERRED");
        }
    }
    if c.not_enforced {
        s.push_str(" NOT ENFORCED");
    }
    s
}

/// Renders `CONSTRAINT name <body>`; see [`constraint_body`] for `fk_break`.
pub fn constraint_clause(c: &Constraint, fk_break: bool) -> String {
    format!(
        "CONSTRAINT {} {}",
        quote_ident(&c.name),
        constraint_body(c, fk_break)
    )
}

/// Renders foreign-data-wrapper options as `name 'value', …`, the inside of `OPTIONS (…)`.
pub fn fdw_options(opts: &[(String, String)]) -> String {
    opts.iter()
        .map(|(k, v)| format!("{} {}", quote_ident(k), quote_literal(v)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `CREATE FOREIGN TABLE …`: columns only, no constraints.
fn create_foreign_table(t: &Table, f: &crate::model::ForeignTable) -> String {
    let width = t
        .columns
        .iter()
        .map(|c| quote_ident(&c.name).len())
        .max()
        .unwrap_or(0);
    let lines: Vec<String> = t
        .columns
        .iter()
        .map(|c| format!("    {:width$} {}", c.quoted(), column_body(c)))
        .collect();
    let mut s = format!(
        "CREATE FOREIGN TABLE {} (\n{}\n) SERVER {}",
        t.qualified_name(),
        lines.join(",\n"),
        quote_ident(&f.server)
    );
    if !f.options.is_empty() {
        s.push_str(&format!(" OPTIONS ({})", fdw_options(&f.options)));
    }
    s.push(';');
    s
}

/// Renders `CREATE TABLE …;` with aligned column definitions followed by the constraints.
///
/// Constraints come in the order primary key, unique, check, exclusion,
/// foreign key; foreign keys are included only when `with_fks` is set (see
/// [`create_tables`] for dependency ordering). Partitioning, `UNLOGGED`,
/// `WITH (…)` and foreign tables (`CREATE FOREIGN TABLE`) are handled here
/// too. Indexes, comments, grants and policies are separate statements (see
/// [`create_index`] and [`table_extras`]).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let genres = model.table("public", "genres").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::create_table(genres, true),
///     "CREATE TABLE public.genres (
///     id   bigint GENERATED ALWAYS AS IDENTITY,
///     name text NOT NULL,
///     CONSTRAINT genres_pkey PRIMARY KEY (id),
///     CONSTRAINT genres_name_key UNIQUE (name)
/// );"
/// );
/// ```
pub fn create_table(t: &Table, with_fks: bool) -> String {
    if let Some(f) = &t.foreign {
        return create_foreign_table(t, f);
    }
    let width = t
        .columns
        .iter()
        .map(|c| quote_ident(&c.name).len())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<String> = t
        .columns
        .iter()
        .map(|c| format!("    {:width$} {}", c.quoted(), column_body(c)))
        .collect();
    for c in &t.constraints {
        if !with_fks && matches!(c.kind, ConstraintKind::ForeignKey { .. }) {
            continue;
        }
        lines.push(format!("    {}", constraint_clause(c, true)));
    }
    let mut s = format!(
        "CREATE {}TABLE {} (\n{}\n)",
        if t.unlogged { "UNLOGGED " } else { "" },
        t.qualified_name(),
        lines.join(",\n")
    );
    if let Some(p) = &t.partition_by {
        s.push_str(&format!(" PARTITION BY {p}"));
    }
    if !t.storage_params.is_empty() {
        s.push_str(&format!(" WITH ({})", params(&t.storage_params)));
    }
    s.push(';');
    s
}

fn params(p: &[(String, String)]) -> String {
    p.iter()
        .map(|(k, v)| format!("{k} = {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders the column settings that `CREATE TABLE` can't express.
///
/// These are `ALTER TABLE … ALTER COLUMN …` statements for `SET STORAGE`,
/// `SET STATISTICS` and attribute options, plus `SECURITY LABEL`
/// statements. Empty for a plain column.
pub fn column_properties(t: &Table, c: &Column) -> Vec<String> {
    let mut out = Vec::new();
    let alter = |rest: String| {
        format!(
            "ALTER TABLE {} ALTER COLUMN {} {rest};",
            t.qualified_name(),
            c.quoted()
        )
    };
    if let Some(st) = &c.storage {
        out.push(alter(format!("SET STORAGE {st}")));
    }
    if let Some(n) = c.statistics {
        out.push(alter(format!("SET STATISTICS {n}")));
    }
    if !c.options.is_empty() {
        out.push(alter(format!("SET ({})", params(&c.options))));
    }
    for (provider, label) in &c.security_labels {
        out.push(security_label(t, c, provider, Some(label)));
    }
    out
}

/// Renders `SECURITY LABEL FOR provider ON COLUMN t.c IS 'label';`, or `IS NULL` to remove the label.
pub fn security_label(t: &Table, c: &Column, provider: &str, label: Option<&str>) -> String {
    format!(
        "SECURITY LABEL FOR {} ON COLUMN {}.{} IS {};",
        quote_ident(provider),
        t.qualified_name(),
        c.quoted(),
        label.map(quote_literal).unwrap_or_else(|| "NULL".into())
    )
}

/// Renders `CREATE STATISTICS name [(kinds)] ON columns, (exprs) FROM table;`.
pub fn create_statistics(t: &Table, st: &Statistics) -> String {
    if let Some(def) = &st.definition {
        return format!("{def};");
    }
    let kinds = if st.kinds.is_empty() {
        String::new()
    } else {
        format!(" ({})", st.kinds.join(", "))
    };
    let mut targets: Vec<String> = st.columns.iter().map(|c| quote_ident(c)).collect();
    targets.extend(st.exprs.iter().map(|e| format!("({e})")));
    format!(
        "CREATE STATISTICS {}{kinds} ON {} FROM {};",
        qualified(&t.schema, &st.name),
        targets.join(", "),
        t.qualified_name()
    )
}

/// Renders `CREATE POLICY name ON table AS {PERMISSIVE|RESTRICTIVE} FOR command TO roles [USING (…)] [WITH CHECK (…)];`.
///
/// # Examples
///
/// ```
/// use rooq::schema::Table;
/// use rooq::schema::model::Policy;
///
/// let docs = Table::new("public", "documents");
/// let own = Policy {
///     name: "owner_only".into(),
///     command: "ALL".into(),
///     roles: vec!["app".into()],
///     using: Some("owner_id = current_setting('app.user_id')::bigint".into()),
///     with_check: None,
///     permissive: true,
/// };
/// assert_eq!(
///     rooq::schema::ddl::create_policy(&docs, &own),
///     "CREATE POLICY owner_only ON public.documents AS PERMISSIVE FOR ALL TO app \
///      USING (owner_id = current_setting('app.user_id')::bigint);"
/// );
/// ```
pub fn create_policy(t: &Table, p: &Policy) -> String {
    let mut s = format!(
        "CREATE POLICY {} ON {} AS {} FOR {} TO {}",
        quote_ident(&p.name),
        t.qualified_name(),
        if p.permissive {
            "PERMISSIVE"
        } else {
            "RESTRICTIVE"
        },
        p.command,
        p.roles
            .iter()
            .map(|r| if r == "public" {
                "PUBLIC".to_string()
            } else {
                quote_ident(r)
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(u) = &p.using {
        s.push_str(&format!(" USING ({u})"));
    }
    if let Some(w) = &p.with_check {
        s.push_str(&format!(" WITH CHECK ({w})"));
    }
    s.push(';');
    s
}

/// Renders `DROP POLICY name ON table;`.
pub fn drop_policy(t: &Table, p: &Policy) -> String {
    format!(
        "DROP POLICY {} ON {};",
        quote_ident(&p.name),
        t.qualified_name()
    )
}

/// Renders the two row-level security switches of a table.
///
/// Returns `[ENABLE|DISABLE ROW LEVEL SECURITY, FORCE|NO FORCE ROW LEVEL SECURITY]`
/// as `ALTER TABLE` statements. The two flags are independent in
/// PostgreSQL, so callers pick the ones they need.
///
/// # Examples
///
/// ```
/// use rooq::schema::Table;
///
/// let t = Table::new("public", "documents");
/// assert_eq!(
///     rooq::schema::ddl::rls_statements(&t, true, false),
///     [
///         "ALTER TABLE public.documents ENABLE ROW LEVEL SECURITY;",
///         "ALTER TABLE public.documents NO FORCE ROW LEVEL SECURITY;",
///     ]
/// );
/// ```
pub fn rls_statements(t: &Table, enable: bool, force: bool) -> Vec<String> {
    vec![
        format!(
            "ALTER TABLE {} {} ROW LEVEL SECURITY;",
            t.qualified_name(),
            if enable { "ENABLE" } else { "DISABLE" }
        ),
        format!(
            "ALTER TABLE {} {}FORCE ROW LEVEL SECURITY;",
            t.qualified_name(),
            if force { "" } else { "NO " }
        ),
    ]
}

/// Renders `GRANT privilege [(columns)] ON table TO role;`, or the `REVOKE … FROM` form with `revoke`.
///
/// # Examples
///
/// ```
/// use rooq::schema::Table;
/// use rooq::schema::model::Grant;
///
/// let books = Table::new("public", "books");
/// let select = Grant { privilege: "SELECT".into(), role: "reporting".into(), columns: vec![] };
/// assert_eq!(rooq::schema::ddl::grant(&books, &select, false), "GRANT SELECT ON public.books TO reporting;");
/// assert_eq!(rooq::schema::ddl::grant(&books, &select, true), "REVOKE SELECT ON public.books FROM reporting;");
/// ```
pub fn grant(t: &Table, g: &Grant, revoke: bool) -> String {
    let cols = if g.columns.is_empty() {
        String::new()
    } else {
        format!(" ({})", idents(&g.columns))
    };
    let role = if g.role == "public" {
        "PUBLIC".to_string()
    } else {
        quote_ident(&g.role)
    };
    if revoke {
        format!(
            "REVOKE {}{cols} ON {} FROM {role};",
            g.privilege,
            t.qualified_name()
        )
    } else {
        format!(
            "GRANT {}{cols} ON {} TO {role};",
            g.privilege,
            t.qualified_name()
        )
    }
}

/// Renders `CREATE TABLE name PARTITION OF parent bound;`.
///
/// `bound` is `FOR VALUES …` or `DEFAULT` (any case); the partition is
/// created in the parent's schema.
///
/// # Examples
///
/// ```
/// use rooq::schema::Table;
///
/// let events = Table::new("public", "events");
/// assert_eq!(
///     rooq::schema::ddl::create_partition(&events, "events_2026", "FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')"),
///     "CREATE TABLE public.events_2026 PARTITION OF public.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');"
/// );
/// ```
pub fn create_partition(t: &Table, name: &str, bound: &str) -> String {
    let bound = if bound.trim().eq_ignore_ascii_case("default") {
        "DEFAULT".to_string()
    } else {
        bound.trim().to_string()
    };
    format!(
        "CREATE TABLE {} PARTITION OF {} {bound};",
        qualified(&t.schema, name),
        t.qualified_name()
    )
}

/// Renders everything about a new table that follows its `CREATE TABLE` and indexes.
///
/// In order: partitions, [column properties](column_properties), extended
/// statistics, row-level security switches, policies, grants and the
/// replica identity. Comments are not included.
pub fn table_extras(t: &Table) -> Vec<String> {
    let mut out = Vec::new();
    for p in &t.partitions {
        out.push(create_partition(t, &p.name, &p.bound));
    }
    for c in &t.columns {
        out.extend(column_properties(t, c));
    }
    for st in &t.statistics {
        out.push(create_statistics(t, st));
    }
    if t.rls {
        out.push(rls_statements(t, true, t.rls_force).remove(0));
    }
    // FORCE is a separate flag: PostgreSQL keeps it even with RLS disabled.
    if t.rls_force {
        out.push(rls_statements(t, t.rls, true).remove(1));
    }
    for p in &t.policies {
        out.push(create_policy(t, p));
    }
    for g in &t.grants {
        out.push(grant(t, g, false));
    }
    if t.replica_identity.is_some() {
        out.push(replica_identity(t));
    }
    out
}

/// Renders `REVOKE` statements for default privileges a new table must not keep.
///
/// A new table receives the default privileges of its schema
/// ([`Privilege::Default`](crate::model::Privilege::Default) with
/// `objects = "TABLES"`). This revokes those the model does not grant the
/// table, such as access to history or hidden tables.
pub fn revoke_defaults(model: &SchemaModel, t: &Table) -> Vec<String> {
    let mut out = Vec::new();
    for p in &model.privileges {
        if let crate::model::Privilege::Default {
            schema,
            objects,
            privilege,
            role,
            ..
        } = p
        {
            if schema == &t.schema
                && objects == "TABLES"
                && !t
                    .grants
                    .iter()
                    .any(|g| &g.privilege == privilege && &g.role == role && g.columns.is_empty())
            {
                out.push(grant(
                    t,
                    &Grant {
                        privilege: privilege.clone(),
                        role: role.clone(),
                        columns: Vec::new(),
                    },
                    true,
                ));
            }
        }
    }
    out
}

/// Renders `ALTER TABLE … REPLICA IDENTITY …;` from [`Table::replica_identity`] (`DEFAULT` when unset).
pub fn replica_identity(t: &Table) -> String {
    let ri = match t.replica_identity.as_deref() {
        None => "DEFAULT".to_string(),
        Some(r) => match r.strip_prefix("USING INDEX ") {
            Some(ix) => format!("USING INDEX {}", quote_ident(ix.trim())),
            None => r.to_string(),
        },
    };
    format!("ALTER TABLE {} REPLICA IDENTITY {ri};", t.qualified_name())
}

/// Renders a function's stored `CREATE OR REPLACE FUNCTION` definition, ending with one `;`.
pub fn create_function(f: &Function) -> String {
    let d = f.definition.trim().trim_end_matches(';');
    format!("{d};")
}

/// Renders `DROP FUNCTION schema.name(args);`.
pub fn drop_function(f: &Function) -> String {
    format!("DROP FUNCTION {};", f.signature())
}

/// Renders a trigger's stored `CREATE TRIGGER` definition, ending with one `;`.
pub fn create_trigger(tr: &Trigger) -> String {
    format!("{};", tr.definition.trim().trim_end_matches(';'))
}

/// Renders `DROP TRIGGER name ON table;`.
pub fn drop_trigger(t: &Table, tr: &Trigger) -> String {
    format!(
        "DROP TRIGGER {} ON {};",
        quote_ident(&tr.name),
        t.qualified_name()
    )
}

fn publication_tables(p: &Publication) -> String {
    p.tables
        .iter()
        .map(|t| {
            let mut s = qualified(&t.schema, &t.table);
            if !t.columns.is_empty() {
                s.push_str(&format!(" ({})", idents(&t.columns)));
            }
            if let Some(w) = &t.where_ {
                s.push_str(&format!(" WHERE ({w})"));
            }
            s
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders `CREATE PUBLICATION name [FOR TABLE t (columns) WHERE (filter), …];`.
///
/// # Examples
///
/// ```
/// use rooq::schema::{Publication, PublicationTable};
///
/// let p = Publication {
///     name: "catalog".into(),
///     tables: vec![PublicationTable {
///         schema: "public".into(),
///         table: "books".into(),
///         columns: vec!["id".into(), "title".into()],
///         where_: Some("status = 'published'".into()),
///     }],
/// };
/// assert_eq!(
///     rooq::schema::ddl::create_publication(&p),
///     "CREATE PUBLICATION catalog FOR TABLE public.books (id, title) WHERE (status = 'published');"
/// );
/// ```
pub fn create_publication(p: &Publication) -> String {
    if p.tables.is_empty() {
        format!("CREATE PUBLICATION {};", quote_ident(&p.name))
    } else {
        format!(
            "CREATE PUBLICATION {} FOR TABLE {};",
            quote_ident(&p.name),
            publication_tables(p)
        )
    }
}

/// Renders the statements that bring an existing publication to `p`'s table list.
///
/// That is one `ALTER PUBLICATION … SET TABLE …;`, or a drop and create when
/// `p` has no tables (`SET TABLE` needs at least one).
pub fn alter_publication(p: &Publication) -> Vec<String> {
    if p.tables.is_empty() {
        vec![drop_publication(p), create_publication(p)]
    } else {
        vec![format!(
            "ALTER PUBLICATION {} SET TABLE {};",
            quote_ident(&p.name),
            publication_tables(p)
        )]
    }
}

/// Renders `DROP PUBLICATION name;`.
pub fn drop_publication(p: &Publication) -> String {
    format!("DROP PUBLICATION {};", quote_ident(&p.name))
}

/// Renders `ALTER TABLE … ADD CONSTRAINT …;`, with `NOT VALID` when `not_valid` is set.
///
/// `NOT VALID` skips checking existing rows, so the statement takes only a
/// brief lock; a later `VALIDATE CONSTRAINT` checks them.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let fk = books.constraint("books_author_id_fkey").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::add_constraint(books, fk, true),
///     "ALTER TABLE public.books ADD CONSTRAINT books_author_id_fkey FOREIGN KEY (author_id) \
///      REFERENCES public.authors (id) ON DELETE SET NULL NOT VALID;"
/// );
/// ```
pub fn add_constraint(t: &Table, c: &Constraint, not_valid: bool) -> String {
    let mut s = format!(
        "ALTER TABLE {} ADD {}",
        t.qualified_name(),
        constraint_clause(c, false)
    );
    if not_valid {
        s.push_str(" NOT VALID");
    }
    s.push(';');
    s
}

/// Renders `CREATE [UNIQUE] INDEX [CONCURRENTLY] name ON table [USING method] (…) …;`.
///
/// `CONCURRENTLY` builds the index without blocking writes; it can't run
/// inside a transaction, which is why migrations put such statements in a
/// separate file. An index read from a catalog renders as its
/// `pg_get_indexdef()` text.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let index = books.index("books_author_id_idx").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::create_index(books, index, false),
///     "CREATE INDEX books_author_id_idx ON public.books (author_id);"
/// );
/// ```
pub fn create_index(t: &Table, i: &Index, concurrently: bool) -> String {
    if let Some(def) = &i.definition {
        let mut s = def.clone();
        if concurrently {
            s = s.replacen(" INDEX ", " INDEX CONCURRENTLY ", 1);
        }
        return format!("{s};");
    }
    let mut s = String::from("CREATE ");
    if i.unique {
        s.push_str("UNIQUE ");
    }
    s.push_str("INDEX ");
    if concurrently {
        s.push_str("CONCURRENTLY ");
    }
    s.push_str(&quote_ident(&i.name));
    s.push_str(" ON ");
    s.push_str(&t.qualified_name());
    if let Some(m) = &i.method {
        s.push_str(&format!(" USING {m}"));
    }
    let opclass = i
        .opclass
        .as_ref()
        .map(|o| format!(" {o}"))
        .unwrap_or_default();
    match &i.expr {
        Some(e) => s.push_str(&format!(" (({e}){opclass})")),
        None => s.push_str(&format!(
            " ({})",
            i.columns
                .iter()
                .map(|c| format!("{}{opclass}", quote_ident(c)))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
    if !i.include.is_empty() {
        s.push_str(&format!(" INCLUDE ({})", idents(&i.include)));
    }
    if i.nulls_not_distinct {
        s.push_str(" NULLS NOT DISTINCT");
    }
    if let Some(w) = &i.with_ {
        s.push_str(&format!(" WITH ({w})"));
    }
    if let Some(ts) = &i.tablespace {
        s.push_str(&format!(" TABLESPACE {}", quote_ident(ts)));
    }
    if let Some(w) = &i.where_ {
        s.push_str(&format!(" WHERE {w}"));
    }
    s.push(';');
    s
}

/// Renders `COMMENT ON TABLE … IS '…';` from [`Table::comment`] (`IS NULL` when unset).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let genres = model.table("public", "genres").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::comment_on_table(genres),
///     "COMMENT ON TABLE public.genres IS '`genres`: many-to-many with books.';"
/// );
/// ```
pub fn comment_on_table(t: &Table) -> String {
    format!(
        "COMMENT ON TABLE {} IS {};",
        t.qualified_name(),
        t.comment
            .as_deref()
            .map(quote_literal)
            .unwrap_or_else(|| "NULL".into())
    )
}

/// Renders `COMMENT ON COLUMN table.column IS '…';` from [`Column::comment`] (`IS NULL` when unset).
pub fn comment_on_column(t: &Table, c: &Column) -> String {
    format!(
        "COMMENT ON COLUMN {}.{} IS {};",
        t.qualified_name(),
        c.quoted(),
        c.comment
            .as_deref()
            .map(quote_literal)
            .unwrap_or_else(|| "NULL".into())
    )
}

/// Orders tables so that every table comes after the tables its foreign keys reference.
///
/// Returns the order and the foreign keys that can't be created inline
/// because of a reference cycle, as `(schema, table, constraint name)`; those
/// must be added with [`add_constraint`] once all tables exist. References to
/// tables outside `tables` are ignored, and the input order is kept where
/// possible.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let tables: Vec<_> = model.tables.iter().rev().collect();
/// let (order, deferred) = rooq::schema::ddl::creation_order(&tables);
///
/// let names: Vec<&str> = order.iter().map(|t| t.name.as_str()).collect();
/// assert_eq!(names, ["genres", "authors", "books", "book_genres"]);
/// assert!(deferred.is_empty());
/// ```
pub fn creation_order<'a>(
    tables: &[&'a Table],
) -> (Vec<&'a Table>, HashSet<(String, String, String)>) {
    let mut done: Vec<&Table> = Vec::new();
    let mut remaining: Vec<&Table> = tables.to_vec();
    let mut deferred = HashSet::new();
    let in_set = |s: &str, n: &str| tables.iter().any(|t| t.schema == s && t.name == n);
    while !remaining.is_empty() {
        let ready = remaining.iter().position(|t| {
            t.references()
                .iter()
                .all(|(s, n)| !in_set(s, n) || done.iter().any(|d| &d.schema == s && &d.name == n))
        });
        match ready {
            Some(i) => done.push(remaining.remove(i)),
            None => {
                // A cycle: create the first table and defer its FKs to pending tables.
                let t = remaining.remove(0);
                for c in &t.constraints {
                    if let ConstraintKind::ForeignKey {
                        ref_schema,
                        ref_table,
                        ..
                    } = &c.kind
                    {
                        let pending = remaining
                            .iter()
                            .any(|r| &r.schema == ref_schema && &r.name == ref_table);
                        if pending {
                            deferred.insert((t.schema.clone(), t.name.clone(), c.name.clone()));
                        }
                    }
                }
                done.push(t);
            }
        }
    }
    (done, deferred)
}

/// Renders `CREATE TABLE` statements for `tables` in dependency order.
///
/// Foreign keys are inline where possible; those in a reference cycle follow
/// as `ALTER TABLE … ADD CONSTRAINT` statements after all tables (see
/// [`creation_order`]).
pub fn create_tables(tables: &[&Table]) -> Vec<String> {
    let (order, deferred) = creation_order(tables);
    let mut out = Vec::new();
    let mut later = Vec::new();
    for t in &order {
        let mut tt = (*t).clone();
        let mut postponed = Vec::new();
        tt.constraints.retain(|c| {
            let defer = deferred.contains(&(t.schema.clone(), t.name.clone(), c.name.clone()));
            if defer {
                postponed.push(c.clone());
            }
            !defer
        });
        out.push(create_table(&tt, true));
        for c in postponed {
            later.push(add_constraint(t, &c, false));
        }
    }
    out.extend(later);
    out
}

/// Renders the complete DDL for a model, statements separated by blank lines.
///
/// This is what the CLI's `schema print` command shows and what a shadow
/// database executes to build the entities' schema. Statements come in an
/// order that runs on an empty database: extensions, schemas, collations,
/// types, sequences, tables (in [dependency order](create_tables)), indexes,
/// [table extras](table_extras), functions, triggers, views, comments,
/// privileges, publications and finally the raw SQL from `schema!`.
/// `external` tables and views are left out unless `include_external` is set.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let ddl = rooq::schema::ddl::render_schema(&AppSchema::model(), false);
///
/// let creates: Vec<&str> = ddl.lines().filter(|l| l.starts_with("CREATE TABLE")).collect();
/// assert_eq!(
///     creates,
///     [
///         "CREATE TABLE public.authors (",
///         "CREATE TABLE public.books (",
///         "CREATE TABLE public.genres (",
///         "CREATE TABLE public.book_genres (",
///     ]
/// );
/// ```
pub fn render_schema(model: &SchemaModel, include_external: bool) -> String {
    let mut stmts: Vec<String> = Vec::new();
    for e in &model.extensions {
        stmts.push(format!(
            "CREATE EXTENSION IF NOT EXISTS {};",
            quote_ident(e)
        ));
    }
    for s in &model.schemas {
        stmts.push(format!("CREATE SCHEMA IF NOT EXISTS {};", quote_ident(s)));
    }
    for c in &model.collations {
        stmts.push(create_collation(c));
    }
    for e in &model.enums {
        stmts.push(create_enum(e));
    }
    stmts.extend(type_statements(model).into_iter().map(|(_, sql)| sql));
    for sq in &model.sequences {
        stmts.push(create_sequence(sq));
    }
    let tables: Vec<&Table> = model
        .tables
        .iter()
        .filter(|t| include_external || !t.external)
        .collect();
    stmts.extend(create_tables(&tables));
    for t in &tables {
        for i in &t.indexes {
            stmts.push(create_index(t, i, false));
        }
    }
    for t in &tables {
        stmts.extend(table_extras(t));
    }
    for f in &model.functions {
        stmts.push(create_function(f));
    }
    for t in &tables {
        for tr in &t.triggers {
            stmts.push(create_trigger(tr));
        }
    }
    for v in model
        .views
        .iter()
        .filter(|v| include_external || !v.external)
    {
        stmts.push(create_view(v));
        let vt = v.as_table();
        for i in &v.indexes {
            stmts.push(create_index(&vt, i, false));
        }
        if let Some(c) = &v.comment {
            let kind = if v.materialized {
                "MATERIALIZED VIEW"
            } else {
                "VIEW"
            };
            stmts.push(format!(
                "COMMENT ON {kind} {} IS {};",
                v.qualified_name(),
                quote_literal(c)
            ));
        }
    }
    for t in &tables {
        if t.comment.is_some() {
            stmts.push(comment_on_table(t));
        }
        for c in &t.columns {
            if c.comment.is_some() {
                stmts.push(comment_on_column(t, c));
            }
        }
    }
    for p in &model.privileges {
        stmts.push(p.sql(false));
    }
    for p in &model.publications {
        stmts.push(create_publication(p));
    }
    for raw in &model.raw_sql {
        stmts.push(raw.trim().to_string());
    }
    let mut out = stmts.join("\n\n");
    out.push('\n');
    out
}

/// Renders `CREATE COLLATION schema.name (provider = …, locale = '…'[, deterministic = false]);`.
///
/// # Examples
///
/// ```
/// use rooq::schema::Collation;
///
/// let ci = Collation {
///     schema: "public".into(),
///     name: "case_insensitive".into(),
///     provider: "icu".into(),
///     locale: "und-u-ks-level2".into(),
///     deterministic: false,
/// };
/// assert_eq!(
///     rooq::schema::ddl::create_collation(&ci),
///     "CREATE COLLATION public.case_insensitive (provider = icu, locale = 'und-u-ks-level2', deterministic = false);"
/// );
/// ```
pub fn create_collation(c: &crate::model::Collation) -> String {
    let mut opts = vec![format!("provider = {}", c.provider)];
    opts.push(format!("locale = {}", quote_literal(&c.locale)));
    if !c.deterministic {
        opts.push("deterministic = false".into());
    }
    format!("CREATE COLLATION {} ({});", c.qualified_name(), opts.join(", "))
}

/// Renders `CREATE SEQUENCE schema.name [INCREMENT BY …] [MINVALUE …] [MAXVALUE …] [START WITH …] [CACHE …] [CYCLE];`.
///
/// Only options that differ from PostgreSQL's defaults are written.
///
/// # Examples
///
/// ```
/// use rooq::schema::Sequence;
///
/// let mut seq = Sequence::new("public", "order_number_seq");
/// seq.start = Some(10_000);
/// assert_eq!(
///     rooq::schema::ddl::create_sequence(&seq),
///     "CREATE SEQUENCE public.order_number_seq START WITH 10000;"
/// );
/// ```
pub fn create_sequence(sq: &crate::model::Sequence) -> String {
    format!("CREATE SEQUENCE {}{};", sq.qualified_name(), sequence_options(sq, None))
}

/// Renders the sequence options of `sq` that differ from `old`, each with a leading space.
///
/// Without `old`, renders every option that differs from PostgreSQL's
/// defaults (the tail of `CREATE SEQUENCE`). With `old`, renders the changes
/// for `ALTER SEQUENCE`, including resets such as `NO MAXVALUE` and
/// `NO CYCLE`. Empty when nothing differs.
///
/// # Examples
///
/// ```
/// use rooq::schema::Sequence;
/// use rooq::schema::ddl::sequence_options;
///
/// let old = Sequence::new("public", "order_number_seq");
/// let mut new = old.clone();
/// new.cache = 20;
/// assert_eq!(sequence_options(&new, Some(&old)), " CACHE 20");
/// assert_eq!(sequence_options(&old, Some(&old)), "");
/// ```
pub fn sequence_options(sq: &crate::model::Sequence, old: Option<&crate::model::Sequence>) -> String {
    let mut o = String::new();
    let changed = |f: &dyn Fn(&crate::model::Sequence) -> String| old.is_none_or(|old| f(old) != f(sq));
    if sq.increment != 1 && old.is_none() || old.is_some_and(|x| x.increment != sq.increment) {
        o.push_str(&format!(" INCREMENT BY {}", sq.increment));
    }
    if changed(&|x| format!("{:?}", x.min)) && (old.is_some() || sq.min.is_some()) {
        match sq.min {
            Some(v) => o.push_str(&format!(" MINVALUE {v}")),
            None => o.push_str(" NO MINVALUE"),
        }
    }
    if changed(&|x| format!("{:?}", x.max)) && (old.is_some() || sq.max.is_some()) {
        match sq.max {
            Some(v) => o.push_str(&format!(" MAXVALUE {v}")),
            None => o.push_str(" NO MAXVALUE"),
        }
    }
    if changed(&|x| x.start_value().to_string()) && (old.is_some() || sq.start.is_some()) {
        o.push_str(&format!(" START WITH {}", sq.start_value()));
    }
    if sq.cache != 1 && old.is_none() || old.is_some_and(|x| x.cache != sq.cache) {
        o.push_str(&format!(" CACHE {}", sq.cache));
    }
    if sq.cycle && old.is_none() {
        o.push_str(" CYCLE");
    } else if old.is_some_and(|x| x.cycle != sq.cycle) {
        o.push_str(if sq.cycle { " CYCLE" } else { " NO CYCLE" });
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RLS and FORCE are independent: a table can be forced with RLS off.
    #[test]
    fn force_without_enable() {
        let mut t = Table::new("public", "t");
        (t.rls, t.rls_force) = (false, true);
        let x = table_extras(&t);
        assert_eq!(x, ["ALTER TABLE public.t FORCE ROW LEVEL SECURITY;"]);
        (t.rls, t.rls_force) = (true, true);
        assert_eq!(table_extras(&t).len(), 2);
        (t.rls, t.rls_force) = (true, false);
        assert_eq!(table_extras(&t), ["ALTER TABLE public.t ENABLE ROW LEVEL SECURITY;"]);
    }
}
