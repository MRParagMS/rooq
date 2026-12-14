//! Database-first generation: an introspected [`SchemaModel`] →
//! `#[derive(Entity)]` source files.
//!
//! [`generate`] turns a model read with [`introspect`](crate::introspect()) into
//! a Rust module: `mod.rs`, `schema.rs` (the `schema!` registry), `types.rs`
//! (enums, composites, domains, ranges), `entities/<table>.rs` (one entity per
//! table, with relationships inferred from foreign keys), `views/<view>.rs`,
//! and `routines.rs` when the database has functions whose types map to Rust.
//! The `rooq entities scaffold` command and the standalone `rooq-codegen`
//! binary write these files to disk; [`CodegenOptions`] (filled from
//! `rooq.toml` by the CLI) controls naming, relationships, extra attributes
//! and type overrides.
//!
//! The output is plain text, formatted as `rustfmt` would, and deterministic:
//! objects are sorted, so a schema change yields a minimal diff. Anything the
//! entity attributes can't express is kept as `raw_sql` in `schema!` or listed
//! in [`Generated::warnings`].
//!
//! The input is expected to come from introspection: type names in
//! PostgreSQL's `format_type()` spelling and expressions as the server
//! deparses them.
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::schema::codegen::{CodegenOptions, generate};
//!
//! # let model = AppSchema::model();
//! // `model` would normally come from `rooq::schema::introspect(&client)`.
//! let out = generate(&model, &CodegenOptions::default());
//! assert!(out.files.contains_key("schema.rs"));
//! assert!(out.files["entities/books.rs"].contains("pub struct Book {"));
//! assert!(out.files["types.rs"].contains("pub enum BookStatus {"));
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use rooq_exec::ident::{make_object_name, quote_ident};

use crate::model::{Column, ConstraintKind, SchemaModel, Table, View};

/// Who owns the schema after generation.
///
/// Chosen with `--mode scaffold|managed` or `[target] mode` in `rooq.toml`.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenMode, CodegenOptions, generate};
///
/// let opts = CodegenOptions { mode: CodegenMode::Managed, ..Default::default() };
/// let out = generate(&AppSchema::model(), &opts);
/// assert!(out.files["entities/books.rs"].starts_with("// @generated"));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CodegenMode {
    /// The database (and its SQL migrations) stays the source of truth: entities
    /// are `external`, files carry an `@generated` header and are overwritten
    /// on every run.
    Managed,
    /// Generated once; the code is yours and the entities own the schema from
    /// then on (adopt the database with `rooq migrate diff --baseline`).
    #[default]
    Scaffold,
}

/// How relationships are inferred from foreign keys.
///
/// Chosen with `--relations auto|to_one_only|off` or `[entities] relations` in
/// `rooq.toml`.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenOptions, RelationInference, generate};
///
/// let opts = CodegenOptions { relations: RelationInference::Off, ..Default::default() };
/// let out = generate(&AppSchema::model(), &opts);
/// assert!(!out.files["entities/books.rs"].contains("Rel<"));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RelationInference {
    /// Every relationship: `many_to_one` on the FK side, `one_to_many` on the
    /// referenced side (with [`CodegenOptions::inverse_fields`]), and
    /// `many_to_many` through junction tables with a two-column primary key.
    #[default]
    Auto,
    /// Only `many_to_one` fields on the side that holds the foreign key.
    ToOneOnly,
    /// No `Rel` fields; foreign keys stay plain `references` columns.
    Off,
}

/// Options for [`generate`]; the `rooq.toml` sections they come from are noted per field.
///
/// [`Default`] gives scaffold mode, automatic relationships with inverse
/// fields, `Debug, Clone, PartialEq` derives, a `schema!` struct named
/// `AppSchema`, doc comments from `COMMENT ON`, and full DDL fidelity.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenOptions, generate};
///
/// let opts = CodegenOptions {
///     schema_struct: "Catalog".into(),
///     exclude: vec!["book_genres".into()],
///     renames: vec![("authors".into(), "Writer".into())],
///     ..Default::default()
/// };
/// let out = generate(&AppSchema::model(), &opts);
/// assert!(out.files["schema.rs"].contains("pub struct Catalog;"));
/// assert!(!out.files.contains_key("entities/book_genres.rs"));
/// assert!(out.files["entities/authors.rs"].contains("pub struct Writer {"));
/// ```
#[derive(Clone, Debug)]
pub struct CodegenOptions {
    /// Who owns the schema afterwards (`[target] mode`).
    pub mode: CodegenMode,
    /// How relationships are inferred (`[entities] relations`).
    pub relations: RelationInference,
    /// `Rel` fields on the referenced side too.
    pub inverse_fields: bool,
    /// Derives added to every struct besides the Rooq derive.
    pub derives: Vec<String>,
    /// Name of the generated `schema!` struct.
    pub schema_struct: String,
    /// Schemas to generate (empty: every schema in the model).
    pub schemas: Vec<String>,
    /// Tables to skip (`schema.table` or `table`).
    pub exclude: Vec<String>,
    /// Struct names chosen instead of the singular PascalCase of the table:
    /// `(table, struct)`, the table as `schema.table` or `table` (`rooq.toml`
    /// `[[entities.rename]]`).
    pub renames: Vec<(String, String)>,
    /// Extra entity attributes per table, e.g. `soft_delete(column = "deleted_at")`
    /// (`[[entities.attr]] table = …`).
    pub table_attrs: Vec<(String, Vec<String>)>,
    /// Extra field attributes per column, `schema.table.column` or
    /// `table.column`, e.g. `pii` (`[[entities.attr]] column = …`).
    pub column_attrs: Vec<(String, Vec<String>)>,
    /// Rust types forced for columns (`[[types.force]]`), e.g. `Json<crate::Specs>`.
    pub force_types: Vec<(String, String)>,
    /// `COMMENT ON` → `///` doc comments.
    pub doc_comments: bool,
    /// Tables to skip by regular expression, matched against `table` and
    /// `schema.table` (`[include] exclude`).
    pub exclude_patterns: Vec<String>,
    /// `[entities] struct_name`.
    pub struct_naming: StructNaming,
    /// `[entities] const_name`.
    pub const_naming: ConstNaming,
    /// Table constants chosen per table (`[[entities.rename]] const`).
    pub const_names: Vec<(String, String)>,
    /// Field names chosen per column, `schema.table.column` or `table.column`
    /// → field (`[[entities.rename]] fields`).
    pub field_renames: Vec<(String, String)>,
    /// `[entities] fidelity`.
    pub fidelity: Fidelity,
    /// `[entities] validation`.
    pub validation: Validation,
    /// Single-column FKs to a primary key become `Ref<Target>` instead of the
    /// plain key type.
    pub typed_refs: bool,
    /// `[records] version_column`: columns of this name get `version`
    /// (integers) or `timestamp` (timestamps).
    pub version_column: Option<String>,
    /// `[[entities.relation]]`.
    pub relation_overrides: Vec<RelationOverride>,
    /// `[[entities.embeddable]]`.
    pub embeddables: Vec<Embeddable>,
    /// `[[entities.synthetic_pk]]`: `(table, columns)`.
    pub synthetic_pks: Vec<(String, Vec<String>)>,
    /// `[[entities.synthetic_fk]]`.
    pub synthetic_fks: Vec<SyntheticFk>,
}

/// How struct names are derived from table names (`[entities] struct_name`).
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::{pascal, singular_pascal};
///
/// assert_eq!(singular_pascal("categories"), "Category"); // StructNaming::SingularPascal
/// assert_eq!(pascal("categories"), "Categories");       // StructNaming::Pascal
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StructNaming {
    /// `users` → `User`.
    #[default]
    SingularPascal,
    /// `users` → `Users`.
    Pascal,
}

/// How the table constant (`USERS`) is named (`[entities] const_name`).
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::{CodegenOptions, ConstNaming};
///
/// // `users` gets `USERS` instead of the derive's default `USER`.
/// let opts = CodegenOptions { const_naming: ConstNaming::TableScreaming, ..Default::default() };
/// # let _ = opts;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConstNaming {
    /// The derive's default: the struct name in SCREAMING_SNAKE_CASE (`USER`).
    #[default]
    Struct,
    /// The table name in SCREAMING_SNAKE_CASE (`USERS`).
    TableScreaming,
}

/// How much of the DDL the entities carry (`[entities] fidelity`).
///
/// Use [`Runtime`](Self::Runtime) with [`CodegenMode::Managed`] when the
/// entities only query a database whose schema is owned elsewhere.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenOptions, Fidelity, generate};
///
/// let opts = CodegenOptions { fidelity: Fidelity::Runtime, ..Default::default() };
/// let out = generate(&AppSchema::model(), &opts);
/// assert!(!out.files["entities/books.rs"].contains("check("));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Fidelity {
    /// Every DDL detail, so the entities can own the schema.
    #[default]
    Full,
    /// Only what queries and records need: keys, uniques, FKs, defaults,
    /// identity and generated columns. Indexes, checks, statistics, policies,
    /// storage options and `raw_sql` are left out.
    Runtime,
}

/// Validation derives added to generated structs (`[entities] validation`).
///
/// Rules come from the catalog: length limits of `varchar(n)` columns and
/// integer ranges of single-column `CHECK` constraints.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::{CodegenOptions, Validation};
///
/// let opts = CodegenOptions { validation: Validation::Garde, ..Default::default() };
/// # let _ = opts;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Validation {
    /// No validation derive.
    #[default]
    None,
    /// `garde::Validate`; fields without a rule get `#[garde(skip)]`.
    Garde,
    /// `validator::Validate`.
    Validator,
}

/// Relationship options the catalog can't hold, for one FK or one junction
/// table (`[[entities.relation]]`).
///
/// Set either [`fk`](Self::fk) or [`join_table`](Self::join_table); every other
/// field is optional and overrides what inference would choose.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::{CodegenOptions, RelationOverride};
///
/// let books_by_title = RelationOverride {
///     fk: Some("books.books_author_id_fkey".into()),
///     to_one: Some("writer".into()),
///     order_by: Some("title".into()),
///     ..Default::default()
/// };
/// let opts = CodegenOptions { relation_overrides: vec![books_by_title], ..Default::default() };
/// # let _ = opts;
/// ```
#[derive(Clone, Debug, Default)]
pub struct RelationOverride {
    /// `schema.table.constraint` (or `table.constraint`).
    pub fk: Option<String>,
    /// A junction table, `schema.table` or `table`.
    pub join_table: Option<String>,
    /// The junction side that declares the relation.
    pub owner: Option<String>,
    /// The `Rel` field on the FK side.
    pub to_one: Option<String>,
    /// The `Rel` field on the referenced side.
    pub to_many: Option<String>,
    /// `order_by` of the to-many side, e.g. `"title"` or `"created_at DESC"`.
    pub order_by: Option<String>,
    /// `orphan_removal` of the to-many side.
    pub orphan_removal: Option<bool>,
    /// `always` or `explicit`.
    pub fetch: Option<String>,
    /// `batch`, `auto`, `subquery` or `join_aggregate`.
    pub strategy: Option<String>,
}

/// A Rust embeddable for any table with a group `<prefix><column>` of these
/// columns and types (`[[entities.embeddable]]`).
///
/// A table with columns `price_amount numeric` and `price_currency text`
/// gets one `price: Money` field instead of two, for the embeddable below.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::Embeddable;
///
/// let money = Embeddable {
///     rust: "crate::model::Money".into(),
///     columns: vec![("amount".into(), "numeric".into()), ("currency".into(), "text".into())],
/// };
/// # let _ = money;
/// ```
#[derive(Clone, Debug)]
pub struct Embeddable {
    /// Path of a `#[derive(Embeddable)]` struct, e.g. `crate::model::Money`.
    pub rust: String,
    /// `(column suffix, SQL type)`.
    pub columns: Vec<(String, String)>,
}

/// A foreign key the catalog doesn't have, on a view or a legacy table
/// (`[[entities.synthetic_fk]]`).
///
/// Generation treats it like a real foreign key: it gets `references` and
/// relationship fields, but no constraint is created in the database.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::SyntheticFk;
///
/// let fk = SyntheticFk {
///     table: "book_sales".into(),
///     columns: vec!["book_id".into()],
///     references: "books".into(),
///     ref_columns: vec![], // the primary key of `books`
/// };
/// # let _ = fk;
/// ```
#[derive(Clone, Debug)]
pub struct SyntheticFk {
    /// The table or view holding the key, `schema.table` or `table`.
    pub table: String,
    /// The referencing columns.
    pub columns: Vec<String>,
    /// The referenced table, `schema.table` or `table`.
    pub references: String,
    /// Defaults to the referenced primary key.
    pub ref_columns: Vec<String>,
}

/// `spec` names the table: `schema.table`, or `table` in any schema.
fn names_table(spec: &str, schema: &str, table: &str) -> bool {
    spec == table || spec == format!("{schema}.{table}")
}

/// `spec` names the column: `schema.table.column` or `table.column`.
fn names_column(spec: &str, schema: &str, table: &str, column: &str) -> bool {
    spec == format!("{table}.{column}") || spec == format!("{schema}.{table}.{column}")
}

impl Default for CodegenOptions {
    fn default() -> Self {
        CodegenOptions {
            mode: CodegenMode::Scaffold,
            relations: RelationInference::Auto,
            inverse_fields: true,
            derives: vec!["Debug".into(), "Clone".into(), "PartialEq".into()],
            schema_struct: "AppSchema".into(),
            schemas: Vec::new(),
            exclude: Vec::new(),
            renames: Vec::new(),
            table_attrs: Vec::new(),
            column_attrs: Vec::new(),
            force_types: Vec::new(),
            doc_comments: true,
            exclude_patterns: Vec::new(),
            struct_naming: StructNaming::SingularPascal,
            const_naming: ConstNaming::Struct,
            const_names: Vec::new(),
            field_renames: Vec::new(),
            fidelity: Fidelity::Full,
            validation: Validation::None,
            typed_refs: false,
            version_column: None,
            relation_overrides: Vec::new(),
            embeddables: Vec::new(),
            synthetic_pks: Vec::new(),
            synthetic_fks: Vec::new(),
        }
    }
}

/// The output of [`generate`]: source files and warnings.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenOptions, generate};
///
/// let out = generate(&AppSchema::model(), &CodegenOptions::default());
/// for (path, source) in &out.files {
///     println!("{path}: {} lines", source.lines().count());
/// }
/// for warning in &out.warnings {
///     eprintln!("warning: {warning}");
/// }
/// ```
#[derive(Clone, Debug, Default)]
pub struct Generated {
    /// File contents by path relative to the output directory, e.g.
    /// `entities/books.rs`, sorted by path.
    pub files: BTreeMap<String, String>,
    /// What could not be generated faithfully: unsupported types mapped with
    /// `sql_type`, skipped routines, ignored configuration entries.
    pub warnings: Vec<String>,
}

const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "gen", "macro",
    "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];

fn lit(s: &str) -> String {
    format!("{s:?}")
}

/// Converts a table name to a singular PascalCase struct name.
///
/// Handles the common English plurals (`users` → `User`, `categories` →
/// `Category`, `addresses` → `Address`) and leaves words ending in `ss`, `us`
/// or `is` alone. A name that would start with a digit gets a `T` prefix.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::singular_pascal;
///
/// assert_eq!(singular_pascal("book_genres"), "BookGenre");
/// assert_eq!(singular_pascal("categories"), "Category");
/// assert_eq!(singular_pascal("addresses"), "Address");
/// assert_eq!(singular_pascal("2fa"), "T2fa");
/// ```
pub fn singular_pascal(table: &str) -> String {
    let lower = table.to_ascii_lowercase();
    let singular = if let Some(stem) = lower.strip_suffix("ies") {
        format!("{stem}y")
    } else if lower.ends_with("sses")
        || lower.ends_with("xes")
        || lower.ends_with("ches")
        || lower.ends_with("shes")
    {
        lower[..lower.len() - 2].to_string()
    } else if lower.ends_with('s')
        && !lower.ends_with("ss")
        && !lower.ends_with("us")
        && !lower.ends_with("is")
    {
        lower[..lower.len() - 1].to_string()
    } else {
        lower
    };
    let s = singular.to_upper_camel_case();
    if s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit()) {
        format!("T{s}")
    } else {
        s
    }
}

/// Checks that `p` is a valid `[include] exclude` regular expression.
///
/// # Errors
///
/// Returns the regex parser's message when `p` does not compile.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::check_pattern;
///
/// assert!(check_pattern("^audit_.*").is_ok());
/// assert!(check_pattern("(unclosed").is_err());
/// ```
pub fn check_pattern(p: &str) -> Result<(), String> {
    regex::Regex::new(p).map(|_| ()).map_err(|e| e.to_string())
}

/// Converts a table name to PascalCase without singularizing it.
///
/// Used with `[entities] struct_name = "pascal"`. A name that would start with
/// a digit gets a `T` prefix.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::pascal;
///
/// assert_eq!(pascal("users"), "Users");
/// assert_eq!(pascal("user_roles"), "UserRoles");
/// ```
pub fn pascal(table: &str) -> String {
    let s = table.to_upper_camel_case();
    if s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit()) {
        format!("T{s}")
    } else {
        s
    }
}

fn plain_constraint(name: String, kind: ConstraintKind) -> crate::model::Constraint {
    crate::model::Constraint {
        name,
        kind,
        deferrable: false,
        initially_deferred: false,
        validated: true,
        not_valid: false,
        not_enforced: false,
        no_inherit: false,
        with_: None,
        tablespace: None,
        definition: None,
    }
}

fn primary_key_of(t: &Table) -> Vec<String> {
    t.constraints
        .iter()
        .find_map(|c| match &c.kind {
            ConstraintKind::PrimaryKey { columns, .. } => Some(columns.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// `[[entities.synthetic_pk]]` / `[[entities.synthetic_fk]]` on tables: keys
/// the catalog doesn't have, added to the model before generation. Keys on
/// views are applied by [`view_source`].
fn apply_synthetic(m: &mut SchemaModel, opts: &CodegenOptions, warnings: &mut Vec<String>) {
    for (spec, cols) in &opts.synthetic_pks {
        let Some(t) = m.tables.iter_mut().find(|t| names_table(spec, &t.schema, &t.name)) else {
            if !m.views.iter().any(|v| names_table(spec, &v.schema, &v.name)) {
                warnings.push(format!("synthetic_pk: no table or view {spec}"));
            }
            continue;
        };
        if !primary_key_of(t).is_empty() {
            warnings.push(format!("synthetic_pk: {spec} already has a primary key; ignored"));
            continue;
        }
        if let Some(c) = cols.iter().find(|c| !t.columns.iter().any(|x| &x.name == *c)) {
            warnings.push(format!("synthetic_pk: {spec} has no column {c}; ignored"));
            continue;
        }
        let name = format!("{}_pkey", t.name).chars().take(63).collect();
        t.constraints.push(plain_constraint(
            name,
            ConstraintKind::PrimaryKey { columns: cols.clone(), include: Vec::new(), without_overlaps: false },
        ));
    }
    for fk in &opts.synthetic_fks {
        let Some(target) = m.tables.iter().find(|t| names_table(&fk.references, &t.schema, &t.name)) else {
            warnings.push(format!("synthetic_fk: no table {} (references of {})", fk.references, fk.table));
            continue;
        };
        let (ref_schema, ref_table) = (target.schema.clone(), target.name.clone());
        let ref_columns = if fk.ref_columns.is_empty() { primary_key_of(target) } else { fk.ref_columns.clone() };
        if ref_columns.len() != fk.columns.len() {
            warnings.push(format!("synthetic_fk: {} ({}) and {} ({}) differ in column count; ignored", fk.table, fk.columns.join(", "), fk.references, ref_columns.join(", ")));
            continue;
        }
        let Some(t) = m.tables.iter_mut().find(|t| names_table(&fk.table, &t.schema, &t.name)) else {
            if !m.views.iter().any(|v| names_table(&fk.table, &v.schema, &v.name)) {
                warnings.push(format!("synthetic_fk: no table or view {}", fk.table));
            }
            continue;
        };
        if let Some(c) = fk.columns.iter().find(|c| !t.columns.iter().any(|x| &x.name == *c)) {
            warnings.push(format!("synthetic_fk: {} has no column {c}; ignored", fk.table));
            continue;
        }
        let name = make_object_name(&t.name, &fk.columns.join("_"), "fkey");
        t.constraints.push(plain_constraint(
            name,
            ConstraintKind::ForeignKey {
                columns: fk.columns.clone(),
                ref_schema,
                ref_table,
                ref_columns,
                on_delete: None,
                on_update: None,
                match_full: false,
                on_delete_columns: Vec::new(),
                period: false,
            },
        ));
    }
}

/// A field identifier for a column, and whether `column = "…"` is needed.
fn field_ident(column: &str) -> (String, bool) {
    let mut id = column.to_snake_case();
    if id.is_empty() || id.starts_with(|c: char| c.is_ascii_digit()) {
        id = format!("c_{id}");
    }
    if KEYWORDS.contains(&id.as_str()) {
        id.push('_');
    }
    let needs_column = id != column;
    (id, needs_column)
}

/// Splits `a, f(b, c), d` at top-level commas.
fn split_top(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut depth, mut quote, mut cur) = (0i32, false, String::new());
    for ch in s.chars() {
        match ch {
            '\'' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => depth -= 1,
            ',' if !quote && depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// The text inside the parenthesis that opens at `open` (a byte index of `(`),
/// and the index after the closing one.
fn paren_group(s: &str, open: usize) -> Option<(String, usize)> {
    let mut depth = 0;
    let mut quote = false;
    for (i, ch) in s[open..].char_indices() {
        match ch {
            '\'' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => {
                depth -= 1;
                if depth == 0 {
                    return Some((s[open + 1..open + i].to_string(), open + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// `((a > 0))` → `a > 0`: drops parentheses that enclose the whole expression.
fn strip_parens(s: &str) -> String {
    let mut s = s.trim().to_string();
    while s.starts_with('(') && paren_group(&s, 0).is_some_and(|(_, end)| end == s.len()) {
        s = s[1..s.len() - 1].trim().to_string();
    }
    s
}

fn is_plain_ident(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty()
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !KEYWORDS.contains(&s)
}

/// A Rust type for an introspected SQL type, plus refinement attributes.
struct Mapped {
    rust: String,
    attrs: Vec<String>,
}

struct Ctx<'a> {
    model: &'a SchemaModel,
    /// `schema.name` of user types → Rust type name.
    user_types: HashMap<String, String>,
    /// `schema.table` → struct name.
    structs: HashMap<String, String>,
    warnings: Vec<String>,
    raw_sql: Vec<String>,
    /// `schema.table.column` → field, from `[[entities.rename]] fields`.
    field_names: HashMap<String, String>,
}

impl Ctx<'_> {
    /// The field of a column, and whether `column = "…"` is needed.
    fn field(&self, schema: &str, table: &str, column: &str) -> (String, bool) {
        match self.field_names.get(&format!("{schema}.{table}.{column}")) {
            Some(f) => (f.clone(), f != column),
            None => field_ident(column),
        }
    }

    fn map_type(&self, sql: &str) -> Option<Mapped> {
        if let Some(elem) = sql.strip_suffix("[]") {
            let inner = self.map_type(elem)?;
            if inner.rust == "u8" {
                return None;
            }
            return Some(Mapped {
                rust: format!("Vec<{}>", inner.rust),
                attrs: inner.attrs,
            });
        }
        let (base, modifier) = match sql.find('(') {
            Some(i) if !sql.starts_with("timestamp") && !sql.starts_with("time") => (
                sql[..i].trim(),
                Some(sql[i + 1..sql.rfind(')')?].to_string()),
            ),
            _ => (sql, None),
        };
        let m = |rust: &str| {
            Some(Mapped {
                rust: rust.to_string(),
                attrs: Vec::new(),
            })
        };
        let with = |rust: &str, attr: String| {
            Some(Mapped {
                rust: rust.to_string(),
                attrs: vec![attr],
            })
        };
        // `timestamp(3) with time zone` and friends.
        let precision = |s: &str| -> Option<String> {
            let open = s.find('(')?;
            Some(s[open + 1..s.find(')')?].to_string())
        };
        if sql.starts_with("timestamp")
            || sql.starts_with("time ")
            || sql.starts_with("time(")
            || sql == "time"
        {
            let tz = sql.contains("with time zone");
            let rust = match (sql.starts_with("timestamp"), tz) {
                (true, true) => "DateTime<Utc>",
                (true, false) => "NaiveDateTime",
                (false, false) => "NaiveTime",
                (false, true) => return None,
            };
            return match precision(sql) {
                Some(p) => with(rust, format!("precision = {p}")),
                None => m(rust),
            };
        }
        match (base, modifier.as_deref()) {
            ("bigint", None) => m("i64"),
            ("integer", None) => m("i32"),
            ("smallint", None) => m("i16"),
            ("boolean", None) => m("bool"),
            ("real", None) => m("f32"),
            ("double precision", None) => m("f64"),
            ("text", None) => m("String"),
            ("character varying", None) => {
                with("String", "sql_type = \"character varying\"".into())
            }
            ("character varying", Some(n)) => with("String", format!("len = {n}")),
            ("character", Some(n)) => with("String", format!("char_len = {n}")),
            ("numeric", None) => m("Decimal"),
            ("numeric", Some(ps)) => with("Decimal", format!("numeric({ps})")),
            ("uuid", None) => m("Uuid"),
            ("date", None) => m("NaiveDate"),
            ("jsonb", None) => m("JsonValue"),
            ("json", None) => m("JsonText<JsonValue>"),
            ("bytea", None) => m("Vec<u8>"),
            ("interval", None) => m("PgInterval"),
            ("interval", Some(p)) => with("PgInterval", format!("precision = {p}")),
            ("money", None) => m("PgMoney"),
            ("inet", None) => m("std::net::IpAddr"),
            ("oid", None) => m("u32"),
            ("point", None) => m("PgPoint"),
            ("bit varying", None) => m("PgBits"),
            ("bit varying", Some(n)) => with("PgBits", format!("bits({n}, varying)")),
            ("bit", Some(n)) => with("PgBits", format!("bits = {n}")),
            ("int4range", None) => m("PgRange<i32>"),
            ("int8range", None) => m("PgRange<i64>"),
            ("numrange", None) => m("PgRange<Decimal>"),
            ("daterange", None) => m("PgRange<NaiveDate>"),
            ("tsrange", None) => m("PgRange<NaiveDateTime>"),
            ("tstzrange", None) => m("PgRange<DateTime<Utc>>"),
            (other, None) => {
                let key = if other.contains('.') {
                    other.to_string()
                } else {
                    format!("public.{other}")
                };
                self.user_types.get(&key).map(|r| Mapped {
                    rust: r.clone(),
                    attrs: Vec::new(),
                })
            }
            _ => None,
        }
    }

    fn struct_of(&self, schema: &str, table: &str) -> Option<&String> {
        self.structs.get(&format!("{schema}.{table}"))
    }
}

/// Formats Rust source with `prettyplease`, the way `rustfmt` would.
///
/// Plain `//` comments before the first item (the `@generated` header) are
/// kept; doc comments survive as attributes. Source that doesn't parse is
/// returned unchanged.
///
/// # Examples
///
/// ```
/// use rooq::schema::codegen::format_rust;
///
/// assert_eq!(format_rust("struct A{x:i32}"), "struct A {\n    x: i32,\n}\n");
/// assert_eq!(format_rust("not rust {"), "not rust {");
/// ```
pub fn format_rust(src: &str) -> String {
    let mut head = String::new();
    let mut rest = src;
    while let Some(line) = rest.lines().next() {
        let t = line.trim_start();
        if !(t.starts_with("//") && !t.starts_with("///") && !t.starts_with("//!")) {
            break;
        }
        head.push_str(line);
        head.push('\n');
        rest = rest[line.len()..].strip_prefix("\r\n").or_else(|| rest[line.len()..].strip_prefix('\n')).unwrap_or("");
    }
    match syn::parse_file(rest) {
        Ok(file) => format!("{head}{}", prettyplease::unparse(&file)),
        Err(_) => src.to_string(),
    }
}

/// Catalog text (names, types) made safe for a one-line comment: control
/// characters, which PostgreSQL allows in quoted identifiers, are escaped,
/// so a name like `"x\npub fn evil() {}"` can't end the comment and inject
/// code into the generated source.
fn comment_safe(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() })
        .collect()
}

fn header(mode: CodegenMode, what: &str) -> String {
    let what = comment_safe(what);
    match mode {
        CodegenMode::Managed => format!(
            "// @generated by rooq-codegen {} ({what}). Do not edit: change the database and run `rooq entities scaffold --mode managed`.\n",
            env!("CARGO_PKG_VERSION")
        ),
        CodegenMode::Scaffold => format!(
            "//! {what}, scaffolded from the database by rooq. This code is yours: edit freely.\n"
        ),
    }
}

fn doc_lines(out: &mut String, indent: &str, text: &Option<String>) {
    if let Some(t) = text {
        for line in t.lines() {
            // Each line gets its own `///`; other control characters (a
            // lone `\r` is a compile error in a doc comment) are escaped.
            let line = comment_safe(line);
            let _ = writeln!(
                out,
                "{indent}///{}{line}",
                if line.is_empty() { "" } else { " " }
            );
        }
    }
}

/// Generates entity sources for `model`.
///
/// The result maps paths to file contents; nothing is written to disk. The
/// layout is a Rust module meant to live at e.g. `src/db/`:
///
/// - `mod.rs`: declares and re-exports the submodules;
/// - `schema.rs`: the `rooq::schema!` registry naming every type and entity;
/// - `types.rs`: `PgEnum`, `PgComposite`, `PgDomain` and `PgRange` types;
/// - `entities/mod.rs` and `entities/<table>.rs`: one `#[derive(Entity)]`
///   struct per table;
/// - `views/mod.rs` and `views/<view>.rs`: one `#[derive(View)]` struct per view;
/// - `routines.rs`: typed wrappers for database functions, when there are any.
///
/// Tables and views are filtered by [`CodegenOptions::schemas`],
/// [`exclude`](CodegenOptions::exclude) and
/// [`exclude_patterns`](CodegenOptions::exclude_patterns). Anything that can't
/// be expressed faithfully is reported in [`Generated::warnings`].
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::codegen::{CodegenOptions, generate};
///
/// # let model = AppSchema::model();
/// // `model` would normally come from `rooq::schema::introspect(&client)`.
/// let out = generate(&model, &CodegenOptions::default());
/// let book = &out.files["entities/books.rs"];
/// assert!(book.contains("#[rooq(table = \"books\")]"));
/// assert!(book.contains("pub author: Rel<Option<Author>>,"));
/// assert!(out.files["schema.rs"].contains("entities = [Author, Book, BookGenre, Genre];"));
/// ```
pub fn generate(model: &SchemaModel, opts: &CodegenOptions) -> Generated {
    let mut pre_warnings = Vec::new();
    let owned;
    let model = if opts.doc_comments && opts.synthetic_pks.is_empty() && opts.synthetic_fks.is_empty() {
        model
    } else {
        let mut m = model.clone();
        if !opts.doc_comments {
            for t in &mut m.tables {
                t.comment = None;
                for c in &mut t.columns {
                    c.comment = None;
                }
            }
            for v in &mut m.views {
                v.comment = None;
            }
        }
        apply_synthetic(&mut m, opts, &mut pre_warnings);
        owned = m;
        &owned
    };
    let patterns: Vec<regex::Regex> = opts
        .exclude_patterns
        .iter()
        .filter_map(|p| match regex::Regex::new(p) {
            Ok(r) => Some(r),
            Err(e) => {
                pre_warnings.push(format!("exclude pattern {p:?} is not a valid regex ({e}); ignored"));
                None
            }
        })
        .collect();
    let wanted = |schema: &str, name: &str| {
        let qualified = format!("{schema}.{name}");
        (opts.schemas.is_empty() || opts.schemas.iter().any(|s| s == schema))
            && !opts.exclude.iter().any(|e| e == name || *e == qualified)
            && (name.is_empty() || !patterns.iter().any(|r| r.is_match(name) || r.is_match(&qualified)))
    };
    if opts.fidelity == Fidelity::Runtime && opts.mode == CodegenMode::Scaffold {
        pre_warnings.push(
            "fidelity = \"runtime\" with mode = \"scaffold\": the entities leave out indexes, checks and other DDL, so `migrate diff` would drop them; use mode = \"managed\""
                .into(),
        );
    }
    let mut ctx = Ctx {
        model,
        user_types: HashMap::new(),
        structs: HashMap::new(),
        warnings: pre_warnings,
        raw_sql: Vec::new(),
        field_names: HashMap::new(),
    };

    // ---- names -------------------------------------------------------------------------
    let mut taken: HashSet<String> = HashSet::new();
    let mut unique_name = |base: String| -> String {
        let mut n = base.clone();
        let mut i = 2;
        while !taken.insert(n.clone()) {
            n = format!("{base}{i}");
            i += 1;
        }
        n
    };
    for e in &model.enums {
        ctx.user_types.insert(
            format!("{}.{}", e.schema, e.name),
            unique_name(e.name.to_upper_camel_case()),
        );
    }
    for c in &model.composites {
        ctx.user_types.insert(
            format!("{}.{}", c.schema, c.name),
            unique_name(c.name.to_upper_camel_case()),
        );
    }
    for d in &model.domains {
        ctx.user_types.insert(
            format!("{}.{}", d.schema, d.name),
            unique_name(d.name.to_upper_camel_case()),
        );
    }
    for r in &model.ranges {
        ctx.user_types.insert(
            format!("{}.{}", r.schema, r.name),
            unique_name(r.name.to_upper_camel_case()),
        );
    }
    let tables: Vec<&Table> = model
        .tables
        .iter()
        .filter(|t| wanted(&t.schema, &t.name))
        .collect();
    let views: Vec<&View> = model
        .views
        .iter()
        .filter(|v| wanted(&v.schema, &v.name))
        .collect();
    let default_struct = |table: &str| match opts.struct_naming {
        StructNaming::SingularPascal => singular_pascal(table),
        StructNaming::Pascal => pascal(table),
    };
    for t in &tables {
        let name = match opts.renames.iter().find(|(spec, _)| names_table(spec, &t.schema, &t.name)) {
            Some((_, s)) => unique_name(s.clone()),
            None => unique_name(default_struct(&t.name)),
        };
        ctx.structs.insert(format!("{}.{}", t.schema, t.name), name);
    }
    for v in &views {
        let name = match opts.renames.iter().find(|(spec, _)| names_table(spec, &v.schema, &v.name)) {
            Some((_, s)) => unique_name(s.clone()),
            None => unique_name(default_struct(&v.name)),
        };
        ctx.structs.insert(format!("{}.{}", v.schema, v.name), name);
    }
    // Field renames (`[[entities.rename]] fields`), applied wherever a column is named.
    let columns_of = tables
        .iter()
        .map(|t| (&t.schema, &t.name, t.columns.iter().map(|c| &c.name).collect::<Vec<_>>()))
        .chain(views.iter().map(|v| (&v.schema, &v.name, v.columns.iter().map(|c| &c.0).collect())));
    for (schema, table, cols) in columns_of {
        for col in cols {
            if let Some((_, f)) = opts.field_renames.iter().find(|(spec, _)| names_column(spec, schema, table, col)) {
                if is_plain_ident(f) {
                    ctx.field_names.insert(format!("{schema}.{table}.{col}"), f.clone());
                } else {
                    ctx.warnings.push(format!("{schema}.{table}.{col}: field name {f:?} is not a snake_case identifier; ignored"));
                }
            }
        }
    }

    let mut files = BTreeMap::new();
    let derives = |rooq: &str| {
        let mut d = vec![rooq.to_string()];
        d.extend(opts.derives.iter().cloned());
        d.join(", ")
    };

    // ---- types.rs --------------------------------------------------------------------------
    let mut types = header(opts.mode, "PostgreSQL types");
    types.push_str("#![allow(unused_imports)]\n\nuse rooq::prelude::*;\n");
    let mut type_list: Vec<String> = Vec::new();
    for e in &model.enums {
        let rust = &ctx.user_types[&format!("{}.{}", e.schema, e.name)];
        let _ = write!(
            types,
            "\n#[derive({}, Copy, Eq, Hash)]\n",
            derives("PgEnum")
        );
        let schema = if e.schema == "public" {
            String::new()
        } else {
            format!(", schema = {}", lit(&e.schema))
        };
        let _ = writeln!(
            types,
            "#[rooq(name = {}{schema})]\npub enum {rust} {{",
            lit(&e.name)
        );
        let mut used = HashSet::new();
        for l in &e.labels {
            let mut v = l.to_upper_camel_case();
            if v.is_empty() || v.starts_with(|c: char| c.is_ascii_digit()) {
                v = format!("V{v}");
            }
            while !used.insert(v.clone()) {
                v.push('_');
            }
            if v.to_snake_case() == *l {
                let _ = writeln!(types, "    {v},");
            } else {
                let _ = writeln!(types, "    #[rooq(rename = {})]\n    {v},", lit(l));
            }
        }
        types.push_str("}\n");
        type_list.push(rust.clone());
    }
    for c in &model.composites {
        let rust = ctx.user_types[&format!("{}.{}", c.schema, c.name)].clone();
        let _ = write!(types, "\n#[derive({})]\n", derives("PgComposite"));
        let schema = if c.schema == "public" {
            String::new()
        } else {
            format!(", schema = {}", lit(&c.schema))
        };
        let _ = writeln!(
            types,
            "#[rooq(name = {}{schema})]\npub struct {rust} {{",
            lit(&c.name)
        );
        for (a, ty) in &c.attributes {
            let (id, rename) = field_ident(a);
            let (rust_ty, sql_override) = match ctx.map_type(ty) {
                Some(m) if m.attrs.is_empty() => (m.rust, None),
                Some(m) => (m.rust, Some(ty.clone())),
                None => {
                    ctx.warnings.push(format!(
                        "composite {}.{}: attribute {a} has unsupported type {ty}",
                        c.schema, c.name
                    ));
                    ("String".into(), Some(ty.clone()))
                }
            };
            let mut attrs = Vec::new();
            if rename {
                attrs.push(format!("rename = {}", lit(a)));
            }
            if let Some(s) = sql_override {
                attrs.push(format!("sql_type = {}", lit(&s)));
            }
            if !attrs.is_empty() {
                let _ = writeln!(types, "    #[rooq({})]", attrs.join(", "));
            }
            let _ = writeln!(types, "    pub {id}: Option<{rust_ty}>,");
        }
        types.push_str("}\n");
        type_list.push(rust);
    }
    for d in &model.domains {
        let rust = ctx.user_types[&format!("{}.{}", d.schema, d.name)].clone();
        let (inner, base_attr) = match ctx.map_type(&d.base) {
            Some(m) if m.attrs.is_empty() => (m.rust, String::new()),
            Some(m) => (m.rust, format!(", base = {}", lit(&d.base))),
            None => {
                ctx.warnings.push(format!(
                    "domain {}.{}: unsupported base type {}",
                    d.schema, d.name, d.base
                ));
                continue;
            }
        };
        let mut attrs = format!("name = {}{base_attr}", lit(&d.name));
        if d.schema != "public" {
            let _ = write!(attrs, ", schema = {}", lit(&d.schema));
        }
        if d.not_null {
            attrs.push_str(", not_null");
        }
        if let Some(v) = &d.default {
            let _ = write!(attrs, ", default = {}", lit(v));
        }
        if let Some(v) = &d.collation {
            let _ = write!(attrs, ", collate = {}", lit(v));
        }
        for (i, (name, expr)) in d.checks.iter().enumerate() {
            let expected = if i == 0 {
                format!("{}_check", d.name)
            } else {
                format!("{}_check{i}", d.name)
            };
            if *name != expected {
                ctx.warnings.push(format!(
                    "domain {}.{}: check {name} will be named {expected}",
                    d.schema, d.name
                ));
            }
            let e = strip_parens(expr.strip_prefix("CHECK ").unwrap_or(expr));
            let _ = write!(attrs, ", check = {}", lit(&e));
        }
        let _ = write!(
            types,
            "\n#[derive({})]\n#[rooq({attrs})]\npub struct {rust}(pub {inner});\n",
            derives("PgDomain")
        );
        type_list.push(rust);
    }
    for r in &model.ranges {
        let rust = ctx.user_types[&format!("{}.{}", r.schema, r.name)].clone();
        let Some(sub) = ctx.map_type(&r.subtype) else {
            ctx.warnings.push(format!(
                "range {}.{}: unsupported subtype {}",
                r.schema, r.name, r.subtype
            ));
            continue;
        };
        let mut attrs = format!("name = {}, subtype = {}", lit(&r.name), lit(&r.subtype));
        if r.schema != "public" {
            let _ = write!(attrs, ", schema = {}", lit(&r.schema));
        }
        if let Some(m) = &r.multirange {
            let _ = write!(
                attrs,
                ", multirange = {}",
                lit(m.rsplit('.').next().unwrap_or(m))
            );
        }
        let _ = write!(
            types,
            "\n#[derive({})]\n#[rooq({attrs})]\npub struct {rust}(pub PgRange<{}>);\n",
            derives("PgRange"),
            sub.rust
        );
        type_list.push(rust);
    }
    files.insert("types.rs".to_string(), types);

    // ---- relations --------------------------------------------------------------------------
    let (rels, rel_warnings) = infer_relations(&ctx, &tables, opts);
    ctx.warnings.extend(rel_warnings);

    // ---- entities ---------------------------------------------------------------------------
    let mut entity_mods = Vec::new();
    let mut entity_list = Vec::new();
    for t in &tables {
        let s = entity_source(&mut ctx, t, opts, &rels, &derives("Entity"));
        let module = t.name.to_snake_case();
        let module = if KEYWORDS.contains(&module.as_str()) {
            format!("{module}_")
        } else {
            module
        };
        files.insert(format!("entities/{module}.rs"), s);
        entity_mods.push(module);
        entity_list.push(ctx.struct_of(&t.schema, &t.name).unwrap().clone());
    }
    let mut emod = header(opts.mode, "Entities");
    emod.push('\n');
    for m in &entity_mods {
        let _ = writeln!(emod, "mod {m};");
    }
    if !entity_mods.is_empty() {
        emod.push('\n');
    }
    for m in &entity_mods {
        let _ = writeln!(emod, "pub use {m}::*;");
    }
    files.insert("entities/mod.rs".to_string(), emod);

    // ---- views -------------------------------------------------------------------------------
    let mut view_mods = Vec::new();
    for v in &views {
        let s = view_source(&mut ctx, v, opts, &derives("View"));
        let module = v.name.to_snake_case();
        let module = if KEYWORDS.contains(&module.as_str()) {
            format!("{module}_")
        } else {
            module
        };
        files.insert(format!("views/{module}.rs"), s);
        view_mods.push(module);
        entity_list.push(ctx.struct_of(&v.schema, &v.name).unwrap().clone());
    }
    let mut vmod = header(opts.mode, "Views");
    vmod.push('\n');
    for m in &view_mods {
        let _ = writeln!(vmod, "mod {m};");
    }
    if !view_mods.is_empty() {
        vmod.push('\n');
    }
    for m in &view_mods {
        let _ = writeln!(vmod, "pub use {m}::*;");
    }
    files.insert("views/mod.rs".to_string(), vmod);

    // ---- routines.rs: typed wrappers of functions and procedures (E5) ---------------
    let routines = routines_source(&mut ctx, opts, &wanted);
    let has_routines = routines.is_some();
    if let Some(r) = routines {
        files.insert("routines.rs".to_string(), r);
    }

    // ---- schema.rs / mod.rs --------------------------------------------------------------------
    let mut schema = header(opts.mode, "The schema registry");
    schema.push_str("#![allow(unused_imports)]\n\nuse super::entities::*;\nuse super::types::*;\nuse super::views::*;\n\nrooq::schema! {\n");
    let _ = writeln!(schema, "    pub struct {};", opts.schema_struct);
    let _ = writeln!(
        schema,
        "    pg_version = {};",
        model.pg_version.clamp(14, 19)
    );
    let extra_schemas: Vec<String> = model
        .schemas
        .iter()
        .filter(|s| *s != "public" && wanted(s, ""))
        .map(|s| lit(s))
        .collect();
    if !extra_schemas.is_empty() {
        let _ = writeln!(schema, "    schemas = [{}];", extra_schemas.join(", "));
    }
    if !model.extensions.is_empty() {
        let _ = writeln!(
            schema,
            "    extensions = [{}];",
            model
                .extensions
                .iter()
                .map(|e| lit(e))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !type_list.is_empty() {
        let _ = writeln!(schema, "    types = [{}];", type_list.join(", "));
    }
    let _ = writeln!(schema, "    entities = [{}];", entity_list.join(", "));
    if !ctx.raw_sql.is_empty() && opts.fidelity == Fidelity::Full {
        let _ = writeln!(
            schema,
            "    raw_sql = [{}];",
            ctx.raw_sql
                .iter()
                .map(|s| lit(s))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    schema.push_str("}\n");
    files.insert("schema.rs".to_string(), schema);

    let mut root = header(opts.mode, "Database model");
    root.push_str("\npub mod entities;\n");
    if has_routines {
        root.push_str("pub mod routines;\n");
    }
    root.push_str("pub mod schema;\npub mod types;\npub mod views;\n\npub use entities::*;\npub use schema::*;\npub use types::*;\npub use views::*;\n");
    files.insert("mod.rs".to_string(), root);
    // Deterministic formatting: a schema change gives a minimal diff.
    for (path, src) in files.iter_mut() {
        // prettyplease prints macro bodies on one line: `schema!` stays as written.
        if path.ends_with(".rs") && !src.contains("rooq::schema!") {
            *src = format_rust(src);
        }
    }

    Generated {
        files,
        warnings: ctx.warnings,
    }
}

/// `routines.rs`: one `async fn` per function or procedure whose argument
/// and result types map to Rust (others are skipped with a warning).
/// Arguments are cast to their declared types, so overloads resolve exactly.
fn routines_source(
    ctx: &mut Ctx,
    opts: &CodegenOptions,
    wanted: &dyn Fn(&str, &str) -> bool,
) -> Option<String> {
    let routines: Vec<crate::model::Routine> = ctx
        .model
        .routines
        .iter()
        .filter(|r| wanted(&r.schema, &r.name))
        .cloned()
        .collect();
    if routines.is_empty() {
        return None;
    }
    let mut s = header(opts.mode, "Typed wrappers of the database's functions and procedures");
    s.push_str("#![allow(unused_imports, clippy::too_many_arguments)]\n\nuse rooq::prelude::*;\nuse super::types::*;\n");
    let mut used: HashSet<String> = HashSet::new();
    let mut any = false;
    'routine: for r in &routines {
        let base = if r.schema == "public" {
            r.name.to_snake_case()
        } else {
            format!("{}_{}", r.schema, r.name).to_snake_case()
        };
        let mut fname = if KEYWORDS.contains(&base.as_str()) { format!("{base}_") } else { base.clone() };
        let mut n = 2;
        while !used.insert(fname.clone()) {
            fname = format!("{base}_{n}");
            n += 1;
        }
        let sig = comment_safe(&format!(
            "{}.{}({})",
            r.schema,
            r.name,
            r.args.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(", ")
        ))
        .replace('`', "'");
        let mut params = Vec::new();
        let mut binds = Vec::new();
        let mut placeholders = Vec::new();
        let mut pnames: HashSet<String> = HashSet::new();
        for (i, (name, ty)) in r.args.iter().enumerate() {
            let Some(m) = ctx.map_type(ty) else {
                ctx.warnings.push(format!("routine {sig}: argument type {ty} has no Rust mapping; skipped"));
                continue 'routine;
            };
            let (mut id, _) = if name.is_empty() { (format!("arg{}", i + 1), false) } else { field_ident(name) };
            while !pnames.insert(id.clone()) || id == "ctx" {
                id.push('_');
            }
            params.push(format!("{id}: &{}", m.rust));
            binds.push(id);
            placeholders.push(format!("${}::{ty}", i + 1));
        }
        let call = format!("{}({})", rooq_exec::ident::qualified(&r.schema, &r.name), placeholders.join(", "));
        let refs = binds.iter().map(|b| format!("{b} as &(dyn rooq::ToSql + Sync)")).collect::<Vec<_>>().join(", ");
        let args = if params.is_empty() { String::new() } else { format!(", {}", params.join(", ")) };
        let _ = write!(s, "\n/// `{sig}`\n");
        if r.procedure {
            let _ = write!(
                s,
                "pub async fn {fname}(ctx: &DslContext{args}) -> rooq::Result<()> {{\n    ctx.execute({}, &[{refs}]).await?;\n    Ok(())\n}}\n",
                lit(&format!("CALL {call}"))
            );
            any = true;
            continue;
        }
        match &r.returns {
            Some(ret) if ret == "void" => {
                let _ = write!(
                    s,
                    "pub async fn {fname}(ctx: &DslContext{args}) -> rooq::Result<()> {{\n    ctx.query({}, &[{refs}]).await?;\n    Ok(())\n}}\n",
                    lit(&format!("SELECT {call}"))
                );
            }
            Some(ret) => {
                let Some(m) = ctx.map_type(ret) else {
                    ctx.warnings.push(format!("routine {sig}: result type {ret} has no Rust mapping; skipped"));
                    continue;
                };
                let sql = lit(&format!("SELECT {call}"));
                if r.returns_set {
                    let _ = write!(
                        s,
                        "pub async fn {fname}(ctx: &DslContext{args}) -> rooq::Result<Vec<Option<{t}>>> {{\n    let rows = ctx.query({sql}, &[{refs}]).await?;\n    Ok(rows.iter().map(|r| r.get(0)).collect())\n}}\n",
                        t = m.rust
                    );
                } else {
                    let _ = write!(
                        s,
                        "pub async fn {fname}(ctx: &DslContext{args}) -> rooq::Result<Option<{t}>> {{\n    let rows = ctx.query({sql}, &[{refs}]).await?;\n    Ok(rows.first().and_then(|r| r.get(0)))\n}}\n",
                        t = m.rust
                    );
                }
            }
            None => {
                let row = format!("{}Row", fname.to_upper_camel_case());
                let mut fields = Vec::new();
                let mut gets = Vec::new();
                let mut seen: HashSet<String> = HashSet::new();
                for (i, (name, ty)) in r.columns.iter().enumerate() {
                    let Some(m) = ctx.map_type(ty) else {
                        ctx.warnings.push(format!("routine {sig}: result column type {ty} has no Rust mapping; skipped"));
                        continue 'routine;
                    };
                    let (mut id, _) = if name.is_empty() { (format!("column{}", i + 1), false) } else { field_ident(name) };
                    while !seen.insert(id.clone()) {
                        id.push('_');
                    }
                    fields.push(format!("    pub {id}: Option<{}>,", m.rust));
                    gets.push(format!("{id}: r.get({i})"));
                }
                let cols = (0..r.columns.len()).map(|i| format!("t.{}", rooq_exec::ident::quote_ident(&r.columns[i].0))).collect::<Vec<_>>();
                let select = if r.columns.iter().all(|(n, _)| !n.is_empty()) {
                    format!("SELECT {} FROM {call} AS t", cols.join(", "))
                } else {
                    format!("SELECT * FROM {call}")
                };
                let _ = write!(
                    s,
                    "#[derive(Debug, Clone, PartialEq)]\npub struct {row} {{\n{}\n}}\n\n/// `{sig}`\npub async fn {fname}(ctx: &DslContext{args}) -> rooq::Result<Vec<{row}>> {{\n    let rows = ctx.query({}, &[{refs}]).await?;\n    Ok(rows.iter().map(|r| {row} {{ {} }}).collect())\n}}\n",
                    fields.join("\n"),
                    lit(&select),
                    gets.join(", ")
                );
            }
        }
        any = true;
    }
    any.then_some(s)
}

/// A `Rel` field to add to a struct.
struct RelField {
    name: String,
    attr: String,
    ty: String,
}

fn infer_relations(
    ctx: &Ctx,
    tables: &[&Table],
    opts: &CodegenOptions,
) -> (HashMap<String, Vec<RelField>>, Vec<String>) {
    let mut out: HashMap<String, Vec<RelField>> = HashMap::new();
    let mut warnings = Vec::new();
    if opts.relations == RelationInference::Off {
        return (out, warnings);
    }
    let pk_of = |t: &Table| primary_key_of(t);
    let find = |schema: &str, name: &str| {
        tables
            .iter()
            .find(|t| t.schema == schema && t.name == name)
            .copied()
    };
    // Names already used per struct: columns first.
    let mut used: HashMap<String, HashSet<String>> = HashMap::new();
    for t in tables {
        let s = ctx.struct_of(&t.schema, &t.name).unwrap().clone();
        used.insert(
            s,
            t.columns.iter().map(|c| ctx.field(&t.schema, &t.name, &c.name).0).collect(),
        );
    }
    let mut claim = |strukt: &str, base: String, fallback: Option<String>| -> String {
        let set = used.entry(strukt.to_string()).or_default();
        let base = match fallback {
            Some(f) if set.contains(&base) => f,
            _ => base,
        };
        let mut n = base.clone();
        let mut i = 2;
        while !set.insert(n.clone()) || KEYWORDS.contains(&n.as_str()) {
            n = format!("{base}_{i}");
            i += 1;
        }
        n
    };
    // `fetch` / `strategy` from `[[entities.relation]]`.
    let loading = |o: Option<&RelationOverride>| -> String {
        let mut x = String::new();
        if let Some(o) = o {
            if let Some(f) = &o.fetch {
                let _ = write!(x, ", fetch = {}", lit(f));
            }
            if let Some(st) = &o.strategy {
                let _ = write!(x, ", strategy = {}", lit(st));
            }
        }
        x
    };
    for t in tables {
        let me = ctx.struct_of(&t.schema, &t.name).unwrap().clone();
        let pk = pk_of(t);
        // Single-column FKs to a single-column primary key.
        let fks: Vec<(String, &Table, bool, String)> = t
            .constraints
            .iter()
            .filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } if columns.len() == 1 => {
                    let target = find(ref_schema, ref_table)?;
                    (pk_of(target) == *ref_columns).then_some(())?;
                    let unique = pk == *columns
                        || t.constraints.iter().any(|u| matches!(&u.kind, ConstraintKind::Unique { columns: uc, .. } if uc == columns));
                    Some((columns[0].clone(), target, unique, c.name.clone()))
                }
                _ => None,
            })
            .collect();
        let per_target = |target: &Table| {
            fks.iter()
                .filter(|(_, x, _, _)| x.schema == target.schema && x.name == target.name)
                .count()
        };
        for (col, target, unique, cname) in &fks {
            let ov = opts.relation_overrides.iter().find(|o| {
                o.fk.as_deref().is_some_and(|f| names_column(f, &t.schema, &t.name, cname))
            });
            let target_struct = ctx.struct_of(&target.schema, &target.name).unwrap().clone();
            let target_ty = target_struct.clone();
            let column = t.columns.iter().find(|c| &c.name == col).unwrap();
            let (col_ident, _) = ctx.field(&t.schema, &t.name, col);
            let stem = col
                .strip_suffix("_id")
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{col}_ref"));
            let to_one = ov.and_then(|o| o.to_one.clone());
            let name = claim(&me, to_one.clone().unwrap_or_else(|| field_ident(&stem).0), None);
            let kind = if *unique { "one_to_one" } else { "many_to_one" };
            let ty = if column.not_null {
                format!("Rel<{target_ty}>")
            } else {
                format!("Rel<Option<{target_ty}>>")
            };
            out.entry(me.clone()).or_default().push(RelField {
                name: name.clone(),
                attr: format!("{kind}(join_column = {col_ident}{})", loading(ov)),
                ty,
            });
            if opts.inverse_fields && opts.relations == RelationInference::Auto {
                let base = if *unique {
                    t.name.to_snake_case().trim_end_matches('s').to_string()
                } else {
                    t.name.to_snake_case()
                };
                let ambiguous = per_target(target) > 1 || target_struct == me;
                let base = if target_struct == me && per_target(target) == 1 && !*unique {
                    "children".to_string()
                } else if ambiguous {
                    format!("{base}_by_{}", field_ident(&stem).0)
                } else {
                    base
                };
                let to_many = ov.and_then(|o| o.to_many.clone());
                let inv = claim(&target_struct, to_many.clone().unwrap_or_else(|| field_ident(&base).0), None);
                if ambiguous && (to_one.is_none() || to_many.is_none()) {
                    warnings.push(format!(
                        "{}.{}: relation names for {cname} fell back to `{me}::{name}` and `{target_struct}::{inv}`; to choose them add\n  [[entities.relation]]\n  fk = \"{}.{}.{cname}\"\n  to_one = \"{name}\"\n  to_many = \"{inv}\"",
                        t.schema, t.name, t.schema, t.name
                    ));
                }
                let (kind, ty) = if *unique {
                    ("one_to_one", format!("Rel<Option<{me}>>"))
                } else {
                    ("one_to_many", format!("Rel<Vec<{me}>>"))
                };
                // A NOT NULL child can't be detached by SET NULL: removing it deletes it.
                let mut orphan_removal = !*unique && column.not_null;
                match ov.and_then(|o| o.orphan_removal) {
                    Some(true) if *unique => warnings.push(format!(
                        "{}.{}: orphan_removal on {cname} ignored: the inverse side is one-to-one",
                        t.schema, t.name
                    )),
                    Some(true) => orphan_removal = true,
                    Some(false) if orphan_removal => warnings.push(format!(
                        "{}.{}: orphan_removal = false on {cname} ignored: {} is NOT NULL, so a removed child can only be deleted",
                        t.schema, t.name, col
                    )),
                    Some(false) => orphan_removal = false,
                    None => {}
                }
                let mut attr = format!("{kind}(mapped_by = {me}::{col_ident}");
                if let Some(o) = ov.and_then(|o| o.order_by.as_ref()) {
                    if *unique {
                        warnings.push(format!(
                            "{}.{}: order_by on {cname} ignored: the inverse side is one-to-one",
                            t.schema, t.name
                        ));
                    } else {
                        let _ = write!(attr, ", order_by = {}", lit(o));
                    }
                }
                if orphan_removal {
                    attr.push_str(", orphan_removal");
                }
                attr.push_str(&loading(ov));
                attr.push(')');
                out.entry(target_struct.clone())
                    .or_default()
                    .push(RelField { name: inv, attr, ty });
            }
        }
        // Junction: the primary key is exactly two FK columns to two other tables.
        if opts.relations == RelationInference::Auto && pk.len() == 2 {
            let ov = opts.relation_overrides.iter().find(|o| {
                o.join_table.as_deref().is_some_and(|j| names_table(j, &t.schema, &t.name))
            });
            let a = fks.iter().find(|(c, _, _, _)| *c == pk[0]);
            let b = fks.iter().find(|(c, _, _, _)| *c == pk[1]);
            if let (Some(mut a), Some(mut b)) = (a, b) {
                // The owner side: `owner` if set, else the table of the first key column.
                if let Some(owner) = ov.and_then(|o| o.owner.as_deref()) {
                    if names_table(owner, &b.1.schema, &b.1.name) && !names_table(owner, &a.1.schema, &a.1.name) {
                        std::mem::swap(&mut a, &mut b);
                    } else if !names_table(owner, &a.1.schema, &a.1.name) {
                        warnings.push(format!(
                            "{}.{}: owner {owner} is neither side of the junction; ignored",
                            t.schema, t.name
                        ));
                    }
                }
                let (ca, ta, _, _) = a;
                let (cb, tb, _, _) = b;
                let owner = ctx.struct_of(&ta.schema, &ta.name).unwrap().clone();
                let other = ctx.struct_of(&tb.schema, &tb.name).unwrap().clone();
                if owner != me && other != me {
                    let base = if owner == other {
                        format!("{}_by_{}", tb.name.to_snake_case(), field_ident(ca).0)
                    } else {
                        tb.name.to_snake_case()
                    };
                    let alt = format!("{}_via_{}", field_ident(&base).0, t.name.to_snake_case());
                    let name = claim(&owner, field_ident(&base).0, Some(alt));
                    let other_ty = other;
                    let mut attr = format!(
                        "many_to_many(through({me}, from = {}, to = {})",
                        ctx.field(&t.schema, &t.name, ca).0,
                        ctx.field(&t.schema, &t.name, cb).0
                    );
                    if let Some(o) = ov.and_then(|o| o.order_by.as_ref()) {
                        let _ = write!(attr, ", order_by = {}", lit(o));
                    }
                    attr.push_str(&loading(ov));
                    attr.push(')');
                    out.entry(owner).or_default().push(RelField {
                        name,
                        attr,
                        ty: format!("Rel<Vec<{other_ty}>>"),
                    });
                }
            }
        }
    }
    for o in &opts.relation_overrides {
        let hit = match (&o.fk, &o.join_table) {
            (Some(fk), _) => tables.iter().any(|t| {
                t.constraints.iter().any(|c| names_column(fk, &t.schema, &t.name, &c.name))
            }),
            (None, Some(j)) => tables.iter().any(|t| names_table(j, &t.schema, &t.name)),
            (None, None) => false,
        };
        if !hit {
            warnings.push(format!(
                "[[entities.relation]] {}: no such foreign key or junction table",
                o.fk.as_deref().or(o.join_table.as_deref()).unwrap_or("(neither fk nor join_table)")
            ));
        }
    }
    (out, warnings)
}

fn fk_options(
    on_delete: &Option<String>,
    on_update: &Option<String>,
    match_full: bool,
    c: &crate::model::Constraint,
    on_delete_columns: &[String],
    fid: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let mut o = Vec::new();
    if let Some(a) = on_delete {
        let a = a.to_ascii_lowercase();
        if on_delete_columns.is_empty() {
            o.push(format!("on_delete = {}", lit(&a)));
        } else {
            let f = if a == "set null" {
                "set_null"
            } else {
                "set_default"
            };
            let cols: Vec<String> = on_delete_columns.iter().map(|c| fid(c)).collect();
            o.push(format!("on_delete = {f}({})", cols.join(", ")));
        }
    }
    if let Some(a) = on_update {
        o.push(format!("on_update = {}", lit(&a.to_ascii_lowercase())));
    }
    if match_full {
        o.push("match_ = \"full\"".into());
    }
    if c.deferrable {
        o.push("deferrable".into());
    }
    if c.initially_deferred {
        o.push("initially_deferred".into());
    }
    if c.not_enforced {
        o.push("not_enforced".into());
    } else if !c.validated {
        o.push("not_valid".into());
    }
    o
}

fn entity_source(
    ctx: &mut Ctx,
    t: &Table,
    opts: &CodegenOptions,
    rels: &HashMap<String, Vec<RelField>>,
    derives: &str,
) -> String {
    let me = ctx.struct_of(&t.schema, &t.name).unwrap().clone();
    let mut s = header(opts.mode, &format!("Table `{}.{}`", t.schema, t.name));
    s.push_str("#![allow(unused_imports)]\n\nuse rooq::prelude::*;\n\nuse super::*;\nuse super::super::types::*;\n\n");

    let mut entity_attrs: Vec<String> = vec![format!("table = {}", lit(&t.name))];
    if t.schema != "public" {
        entity_attrs.push(format!("schema = {}", lit(&t.schema)));
    }
    if opts.mode == CodegenMode::Managed {
        entity_attrs.push("external".into());
    }
    let const_name = opts
        .const_names
        .iter()
        .find(|(spec, _)| names_table(spec, &t.schema, &t.name))
        .map(|(_, c)| c.clone())
        .or_else(|| (opts.const_naming == ConstNaming::TableScreaming).then(|| t.name.to_shouty_snake_case()));
    if let Some(c) = const_name.filter(|c| *c != me.to_shouty_snake_case()) {
        entity_attrs.push(format!("const_name = {}", lit(&c)));
    }
    let mut field_attrs: HashMap<String, Vec<String>> = HashMap::new();
    let fields: HashMap<String, (String, bool)> = t
        .columns
        .iter()
        .map(|c| (c.name.clone(), ctx.field(&t.schema, &t.name, &c.name)))
        .collect();
    let fid = |c: &str| fields.get(c).map_or_else(|| field_ident(c).0, |f| f.0.clone());
    // FK column → target struct, for `typed_refs`.
    let mut ref_targets: HashMap<String, String> = HashMap::new();

    let mut pk_cols: Vec<String> = Vec::new();
    for c in &t.constraints {
        let default_name =
            |label: &str, cols: &[String]| make_object_name(&t.name, &cols.join("_"), label);
        match &c.kind {
            ConstraintKind::PrimaryKey {
                columns,
                include,
                without_overlaps,
            } => {
                pk_cols = columns.clone();
                let named = c.name
                    != format!("{}_pkey", t.name)
                        .chars()
                        .take(63)
                        .collect::<String>();
                if columns.len() == 1 && include.is_empty() && !without_overlaps {
                    let a = if named {
                        format!("primary_key(name = {})", lit(&c.name))
                    } else {
                        "primary_key".into()
                    };
                    field_attrs.entry(columns[0].clone()).or_default().push(a);
                } else {
                    let mut parts: Vec<String> = columns.iter().map(|x| fid(x)).collect();
                    if named {
                        parts.push(format!("name = {}", lit(&c.name)));
                    }
                    if *without_overlaps {
                        parts.push("without_overlaps".into());
                    }
                    if !include.is_empty() {
                        parts.push(format!(
                            "include({})",
                            include
                                .iter()
                                .map(|x| fid(x))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    entity_attrs.push(format!("primary_key({})", parts.join(", ")));
                }
            }
            ConstraintKind::Unique {
                columns,
                nulls_not_distinct,
                include,
                without_overlaps,
            } => {
                let named = c.name != default_name("key", columns);
                let mut opts_ = Vec::new();
                if named {
                    opts_.push(format!("name = {}", lit(&c.name)));
                }
                if *nulls_not_distinct {
                    opts_.push("nulls_not_distinct".into());
                }
                if c.deferrable {
                    opts_.push("deferrable".into());
                }
                if c.initially_deferred {
                    opts_.push("initially_deferred".into());
                }
                if !include.is_empty() {
                    opts_.push(format!(
                        "include({})",
                        include
                            .iter()
                            .map(|x| fid(x))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                if columns.len() == 1 && !without_overlaps {
                    let a = if opts_.is_empty() {
                        "unique".into()
                    } else {
                        format!("unique({})", opts_.join(", "))
                    };
                    field_attrs.entry(columns[0].clone()).or_default().push(a);
                } else {
                    let mut parts = vec![format!(
                        "columns({})",
                        columns
                            .iter()
                            .map(|x| fid(x))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )];
                    if *without_overlaps {
                        parts.push("without_overlaps".into());
                    }
                    parts.extend(opts_);
                    entity_attrs.push(format!("unique({})", parts.join(", ")));
                }
            }
            ConstraintKind::Check { expr } => {
                let e = strip_parens(expr.split(" NOT ENFORCED").next().unwrap_or(expr));
                let mut parts = vec![
                    format!("name = {}", lit(&c.name)),
                    format!("sql = {}", lit(&e)),
                ];
                if c.not_enforced {
                    parts.push("not_enforced".into());
                } else if !c.validated {
                    parts.push("not_valid".into());
                }
                if c.no_inherit {
                    parts.push("no_inherit".into());
                }
                entity_attrs.push(format!("check({})", parts.join(", ")));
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
                let Some(target) = ctx.struct_of(ref_schema, ref_table).cloned() else {
                    ctx.warnings.push(format!("{}.{}: foreign key {} references {ref_schema}.{ref_table}, which isn't generated; kept as raw_sql", t.schema, t.name, c.name));
                    if let Some(d) = &c.definition {
                        ctx.raw_sql.push(format!(
                            "ALTER TABLE {}.{} ADD CONSTRAINT {} {d}",
                            quote_ident(&t.schema),
                            quote_ident(&t.name),
                            quote_ident(&c.name)
                        ));
                    }
                    continue;
                };
                let target_ty = if target == me {
                    "Self".to_string()
                } else {
                    target
                };
                let target_pk: Vec<String> = ctx
                    .model
                    .tables
                    .iter()
                    .find(|x| x.schema == *ref_schema && x.name == *ref_table)
                    .and_then(|x| {
                        x.constraints.iter().find_map(|k| match &k.kind {
                            ConstraintKind::PrimaryKey { columns, .. } => Some(columns.clone()),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                let mut o = fk_options(on_delete, on_update, *match_full, c, on_delete_columns, &fid);
                if c.name != default_name("fkey", columns) {
                    o.push(format!("name = {}", lit(&c.name)));
                }
                if *period {
                    o.push("period".into());
                }
                if columns.len() == 1 && !*period {
                    if *ref_columns == target_pk {
                        ref_targets.insert(
                            columns[0].clone(),
                            ctx.struct_of(ref_schema, ref_table).cloned().unwrap_or_default(),
                        );
                    }
                    let mut opts_ = Vec::new();
                    if *ref_columns != target_pk {
                        opts_.push(format!("ref_column = {}", lit(&ref_columns[0])));
                    }
                    opts_.extend(o);
                    // A field-level `name = …` would be ambiguous: a named FK
                    // takes the nested form `references(Target, name = …)`.
                    let a = if opts_.iter().any(|x| x.starts_with("name = ")) {
                        vec![format!("references({target_ty}, {})", opts_.join(", "))]
                    } else {
                        let mut a = vec![format!("references = {target_ty}")];
                        a.extend(opts_);
                        a
                    };
                    field_attrs.entry(columns[0].clone()).or_default().extend(a);
                } else if !ref_columns.iter().all(|c| is_plain_ident(c)) {
                    // `ref_columns(…)` takes identifiers: other names stay SQL.
                    ctx.warnings.push(format!(
                        "{}.{}: foreign key {} references columns that aren't plain identifiers; kept as raw_sql",
                        t.schema, t.name, c.name
                    ));
                    if let Some(d) = &c.definition {
                        ctx.raw_sql.push(format!(
                            "ALTER TABLE {}.{} ADD CONSTRAINT {} {d}",
                            quote_ident(&t.schema),
                            quote_ident(&t.name),
                            quote_ident(&c.name)
                        ));
                    }
                } else {
                    let mut parts = vec![
                        format!(
                            "columns({})",
                            columns
                                .iter()
                                .map(|x| fid(x))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        format!("references = {target_ty}"),
                    ];
                    if *ref_columns != target_pk {
                        parts.push(format!("ref_columns({})", ref_columns.join(", ")));
                    }
                    parts.extend(o);
                    entity_attrs.push(format!("foreign_key({})", parts.join(", ")));
                }
            }
            ConstraintKind::Exclusion { body } => {
                let def = c
                    .definition
                    .clone()
                    .unwrap_or_else(|| format!("EXCLUDE {body}"));
                match parse_exclusion(&def) {
                    Some((using, elements, include, where_)) => {
                        let mut parts = vec![
                            format!("name = {}", lit(&c.name)),
                            format!("using = {}", lit(&using)),
                            format!(
                                "elements({})",
                                elements
                                    .iter()
                                    .map(|e| lit(e))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                        ];
                        if !include.is_empty() {
                            parts.push(format!(
                                "include({})",
                                include
                                    .iter()
                                    .map(|x| fid(x))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ));
                        }
                        if let Some(w) = where_ {
                            parts.push(format!("where_ = {}", lit(&w)));
                        }
                        if c.deferrable {
                            parts.push("deferrable".into());
                        }
                        if c.initially_deferred {
                            parts.push("initially_deferred".into());
                        }
                        entity_attrs.push(format!("exclude({})", parts.join(", ")));
                    }
                    None => ctx.raw_sql.push(format!(
                        "ALTER TABLE {}.{} ADD CONSTRAINT {} {def}",
                        quote_ident(&t.schema),
                        quote_ident(&t.name),
                        quote_ident(&c.name)
                    )),
                }
            }
        }
    }
    if pk_cols.is_empty() {
        entity_attrs.push("no_primary_key".into());
    }

    // Indexes.
    for i in &t.indexes {
        let def = i.definition.clone().unwrap_or_default();
        match parse_index(&def) {
            Some(p)
                if (p.columns
                    .iter()
                    .all(|c| t.columns.iter().any(|x| x.name == *c))
                    || p.expr.is_some())
                    && p.with_.as_deref().is_none_or(|w| storage_options(w).is_some()) =>
            {
                let default = rooq_exec::ident::index_name(
                    &t.name,
                    &p.columns.iter().map(String::as_str).collect::<Vec<_>>(),
                    p.expr.as_deref(),
                    i.unique,
                );
                let mut parts = Vec::new();
                let simple_field = p.columns.len() == 1 && p.expr.is_none();
                if !simple_field
                    || !p.include.is_empty()
                    || p.where_.is_some()
                    || p.method.is_some()
                    || i.unique
                    || p.nulls_not_distinct
                    || p.with_.is_some()
                    || p.opclass.is_some()
                    || i.name != default
                {
                    match &p.expr {
                        Some(e) => parts.push(format!("expr = {}", lit(e))),
                        None => parts.push(format!(
                            "columns({})",
                            p.columns
                                .iter()
                                .map(|x| fid(x))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                    }
                    if i.name != default {
                        parts.push(format!("name = {}", lit(&i.name)));
                    }
                    if i.unique {
                        parts.push("unique".into());
                    }
                    if let Some(m) = &p.method {
                        parts.push(format!("method = {}", lit(m)));
                    }
                    if let Some(o) = &p.opclass {
                        parts.push(format!("opclass = {}", lit(o)));
                    }
                    if !p.include.is_empty() {
                        parts.push(format!(
                            "include({})",
                            p.include
                                .iter()
                                .map(|x| fid(x))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if p.nulls_not_distinct {
                        parts.push("nulls_not_distinct".into());
                    }
                    if let Some(w) = &p.where_ {
                        parts.push(format!("where_ = {}", lit(w)));
                    }
                    if let Some(w) = p.with_.as_deref().and_then(storage_options) {
                        parts.push(format!("with_({w})"));
                    }
                    entity_attrs.push(format!("index({})", parts.join(", ")));
                } else {
                    field_attrs
                        .entry(p.columns[0].clone())
                        .or_default()
                        .push("index".into());
                }
            }
            _ => ctx.raw_sql.push(def),
        }
    }

    // Statistics, partitions, RLS, storage.
    for st in &t.statistics {
        let mut parts = vec![format!("name = {}", lit(&st.name))];
        if !st.kinds.is_empty() {
            parts.push(format!("kinds({})", st.kinds.join(", ")));
        }
        if !st.columns.is_empty() {
            parts.push(format!(
                "columns({})",
                st.columns
                    .iter()
                    .map(|x| fid(x))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !st.exprs.is_empty() {
            parts.push(format!(
                "exprs({})",
                st.exprs
                    .iter()
                    .map(|e| lit(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        entity_attrs.push(format!("statistics({})", parts.join(", ")));
    }
    if let Some(p) = &t.partition_by {
        entity_attrs.push(format!("partition_by = {}", lit(p)));
    }
    for p in &t.partitions {
        if p.bound.eq_ignore_ascii_case("DEFAULT") {
            entity_attrs.push(format!("partition(name = {}, default)", lit(&p.name)));
        } else {
            entity_attrs.push(format!(
                "partition(name = {}, values = {})",
                lit(&p.name),
                lit(&p.bound)
            ));
        }
    }
    // RLS and FORCE are independent flags in PostgreSQL; policies may exist
    // with RLS off (inactive). Mirror the table exactly.
    match (t.rls, t.rls_force) {
        (true, true) => entity_attrs.push("rls(enable, force)".into()),
        (true, false) => entity_attrs.push("rls".into()),
        (false, true) => entity_attrs.push("rls(disabled, force)".into()),
        (false, false) if !t.policies.is_empty() => entity_attrs.push("rls(disabled)".into()),
        (false, false) => {}
    }
    if !t.rls && !t.policies.is_empty() {
        ctx.warnings.push(format!(
            "{}.{}: has policies but row-level security is disabled, so they don't apply; generated as rls(disabled{})",
            t.schema,
            t.name,
            if t.rls_force { ", force" } else { "" }
        ));
    }
    for p in &t.policies {
        let mut parts = vec![format!("name = {}", lit(&p.name))];
        if p.command != "ALL" {
            parts.push(format!("for_ = {}", lit(&p.command.to_ascii_lowercase())));
        }
        if p.roles != ["public"] {
            parts.push(format!("to = {}", lit(&p.roles.join(", "))));
        }
        if let Some(u) = &p.using {
            parts.push(format!("using = {}", lit(u)));
        }
        if let Some(w) = &p.with_check {
            parts.push(format!("with_check = {}", lit(w)));
        }
        if !p.permissive {
            parts.push("restrictive".into());
        }
        entity_attrs.push(format!("policy({})", parts.join(", ")));
    }
    if t.unlogged {
        entity_attrs.push("unlogged".into());
    }
    if !t.storage_params.is_empty() {
        let ps: Vec<String> = t
            .storage_params
            .iter()
            .filter(|(k, _)| is_option_name(k))
            .map(|(k, v)| format!("{k} = {}", param_value(v)))
            .collect();
        if ps.len() < t.storage_params.len() {
            ctx.warnings.push(format!(
                "{}.{}: storage parameters with unexpected names were left out",
                t.schema, t.name
            ));
        }
        if !ps.is_empty() {
            entity_attrs.push(format!("with_({})", ps.join(", ")));
        }
    }
    let table_grants: Vec<_> = t.grants.iter().filter(|g| g.columns.is_empty()).collect();
    if opts.fidelity == Fidelity::Runtime {
        entity_attrs.retain(|a| runtime_keeps(a));
        for v in field_attrs.values_mut() {
            v.retain(|a| runtime_keeps(a));
        }
    } else if !table_grants.is_empty() {
        ctx.warnings.push(format!(
            "{}.{}: table-level privileges aren't generated; kept as raw_sql",
            t.schema, t.name
        ));
        for g in table_grants {
            ctx.raw_sql.push(format!(
                "GRANT {} ON {}.{} TO {}",
                g.privilege,
                quote_ident(&t.schema),
                quote_ident(&t.name),
                quote_ident(&g.role)
            ));
        }
    }

    for (spec, extra) in &opts.table_attrs {
        if names_table(spec, &t.schema, &t.name) {
            entity_attrs.extend(extra.iter().cloned());
        }
    }

    // ---- struct ---------------------------------------------------------------------------
    doc_lines(&mut s, "", &t.comment);
    let _ = writeln!(s, "#[derive({derives})]");
    // One attribute per line keeps the diff of a schema change small.
    let _ = writeln!(s, "#[rooq({})]", entity_attrs[0]);
    for a in &entity_attrs[1..] {
        let _ = writeln!(s, "#[rooq({a})]");
    }
    let _ = writeln!(s, "pub struct {me} {{");
    let embeds = find_embeds(ctx, t, opts, &fields);
    let ranges = check_ranges(t);
    let skip_line = match opts.validation {
        Validation::Garde => Some("#[garde(skip)]".to_string()),
        _ => None,
    };
    for col in &t.columns {
        if let Some(e) = embeds.iter().find(|e| e.columns.contains(&col.name)) {
            if e.columns[0] == col.name {
                if let Some(l) = &skip_line {
                    let _ = writeln!(s, "    {l}");
                }
                let attr = if e.prefix.is_empty() {
                    "embed".to_string()
                } else {
                    format!("embed(prefix = {})", lit(&e.prefix))
                };
                let _ = writeln!(s, "    #[rooq({attr})]\n    pub {}: {},", e.field, e.rust);
            }
            continue;
        }
        let ident = fields[&col.name].clone();
        let mut attrs = field_attrs.remove(&col.name).unwrap_or_default();
        let Some(mapped) = ctx.map_type(&col.ty) else {
            ctx.warnings.push(format!(
                "{}.{}.{}: unsupported type {}; mapped with sql_type to String",
                t.schema, t.name, col.name, col.ty
            ));
            attrs.push(format!("sql_type = {}", lit(&col.ty)));
            let extra: Vec<String> = skip_line.iter().cloned().collect();
            write_field(&mut s, col, ident, "String", attrs, &pk_cols, &extra);
            continue;
        };
        let refines = !mapped.attrs.is_empty();
        let max_len = mapped.attrs.iter().find_map(|a| {
            a.strip_prefix("len = ")
                .or_else(|| a.strip_prefix("char_len = "))
                .map(str::to_string)
        });
        attrs.extend(mapped.attrs.iter().cloned());
        column_attrs(col, &mut attrs);
        if opts.fidelity == Fidelity::Runtime {
            attrs.retain(|a| runtime_keeps(a));
        }
        for (spec, extra) in &opts.column_attrs {
            if names_column(spec, &t.schema, &t.name, &col.name) {
                attrs.extend(extra.iter().cloned());
            }
        }
        let forced = opts
            .force_types
            .iter()
            .find(|(spec, _)| names_column(spec, &t.schema, &t.name, &col.name))
            .map(|(_, r)| r.clone());
        let mut rust = forced.clone().unwrap_or_else(|| mapped.rust.clone());
        if opts.typed_refs && forced.is_none() {
            if let Some(target) = ref_targets.get(&col.name).filter(|x| !x.is_empty()) {
                if pk_cols.contains(&col.name) {
                    // A shared primary key stays the plain key type.
                } else if refines {
                    ctx.warnings.push(format!(
                        "{}.{}.{}: typed_refs skipped: the key type needs refinement attributes",
                        t.schema, t.name, col.name
                    ));
                } else {
                    rust = format!("Ref<{target}>");
                }
            }
        }
        if opts.version_column.as_deref() == Some(col.name.as_str()) {
            match mapped.rust.as_str() {
                "i16" | "i32" | "i64" if col.not_null => attrs.push("version".into()),
                "DateTime<Utc>" | "NaiveDateTime" if col.not_null => attrs.push("timestamp".into()),
                _ => ctx.warnings.push(format!(
                    "{}.{}.{}: version_column needs a NOT NULL integer or timestamp; not marked",
                    t.schema, t.name, col.name
                )),
            }
        }
        // Validation rules: varchar(n) / char(n) lengths, integer CHECK ranges.
        let mut rules = Vec::new();
        if let Some(n) = max_len.filter(|_| rust == "String") {
            rules.push(format!("length(max = {n})"));
        }
        if let Some((lo, hi)) = ranges
            .get(&col.name)
            .filter(|_| matches!(rust.as_str(), "i16" | "i32" | "i64"))
        {
            let mut r = Vec::new();
            if let Some(lo) = lo {
                r.push(format!("min = {lo}"));
            }
            if let Some(hi) = hi {
                r.push(format!("max = {hi}"));
            }
            rules.push(format!("range({})", r.join(", ")));
        }
        let extra: Vec<String> = match opts.validation {
            Validation::None => Vec::new(),
            Validation::Garde if rules.is_empty() => vec!["#[garde(skip)]".into()],
            Validation::Garde => vec![format!("#[garde({})]", rules.join(", "))],
            Validation::Validator if rules.is_empty() => Vec::new(),
            Validation::Validator => vec![format!("#[validate({})]", rules.join(", "))],
        };
        write_field(&mut s, col, ident, &rust, attrs, &pk_cols, &extra);
    }
    if let Some(list) = rels.get(&me) {
        for r in list {
            if let Some(l) = &skip_line {
                let _ = writeln!(s, "    {l}");
            }
            let _ = writeln!(s, "    #[rooq({})]\n    pub {}: {},", r.attr, r.name, r.ty);
        }
    }
    s.push_str("}\n");
    s
}

/// Attributes kept with `fidelity = "runtime"`: what queries and records need.
fn runtime_keeps(attr: &str) -> bool {
    const DROPPED: &[&str] = &[
        "check(", "exclude(", "index", "statistics", "partition(", "rls", "policy(", "unlogged",
        "with_(", "collate", "storage", "compression", "not_null(",
    ];
    !DROPPED.iter().any(|d| attr.starts_with(d))
}

/// An `[[entities.embeddable]]` group found in a table.
struct EmbedGroup {
    prefix: String,
    field: String,
    rust: String,
    /// Columns in the table's order; the field goes where the first one was.
    columns: Vec<String>,
}

/// `varchar(3)` → `character varying(3)`, so config types compare with `format_type`.
fn norm_sql_type(t: &str) -> String {
    let t = t.trim().to_ascii_lowercase().replace(", ", ",");
    let (base, rest) = match t.find('(') {
        Some(i) => (t[..i].trim().to_string(), t[i..].to_string()),
        None => (t.clone(), String::new()),
    };
    let base = match base.as_str() {
        "varchar" => "character varying",
        "char" | "bpchar" => "character",
        "int" | "int4" => "integer",
        "int8" => "bigint",
        "int2" => "smallint",
        "bool" => "boolean",
        "float8" => "double precision",
        "float4" => "real",
        "decimal" => "numeric",
        "timestamptz" => "timestamp with time zone",
        b => b,
    };
    format!("{base}{rest}")
}

/// Whether `word` occurs in `text` as an identifier.
fn mentions(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(i, _)| {
        let ok = |c: Option<char>| !c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        ok(text[..i].chars().next_back()) && ok(text[i + word.len()..].chars().next())
    })
}

/// `[[entities.embeddable]]` groups in `t`: every column `<prefix><suffix>`
/// with the configured type, NOT NULL, without column attributes, and not
/// named by a constraint, index, statistics object or policy (those name
/// columns the embeddable would hide). Other matches are reported.
fn find_embeds(
    ctx: &mut Ctx,
    t: &Table,
    opts: &CodegenOptions,
    fields: &HashMap<String, (String, bool)>,
) -> Vec<EmbedGroup> {
    let mut out: Vec<EmbedGroup> = Vec::new();
    if opts.embeddables.is_empty() {
        return out;
    }
    let mut texts: Vec<String> = Vec::new();
    for c in &t.constraints {
        texts.push(format!("{:?}", c.kind));
        texts.extend(c.definition.clone());
    }
    for i in &t.indexes {
        texts.extend(i.definition.clone());
    }
    for st in &t.statistics {
        texts.extend(st.columns.clone());
        texts.extend(st.exprs.clone());
    }
    for p in &t.policies {
        texts.extend(p.using.clone());
        texts.extend(p.with_check.clone());
    }
    for c in &t.columns {
        if let Some(g) = &c.generated {
            texts.push(g.expr.clone());
        }
    }
    let configured = |col: &str| {
        opts.column_attrs
            .iter()
            .map(|(spec, _)| spec)
            .chain(opts.force_types.iter().map(|(spec, _)| spec))
            .any(|spec| names_column(spec, &t.schema, &t.name, col))
    };
    for e in &opts.embeddables {
        let Some((first, _)) = e.columns.first() else {
            continue;
        };
        for c in t.columns.iter().filter(|c| c.name.ends_with(first.as_str())) {
            let prefix = c.name[..c.name.len() - first.len()].to_string();
            let group: Option<Vec<&Column>> = e
                .columns
                .iter()
                .map(|(suffix, ty)| {
                    t.columns.iter().find(|x| {
                        x.name == format!("{prefix}{suffix}")
                            && norm_sql_type(&x.ty) == norm_sql_type(ty)
                    })
                })
                .collect();
            let Some(group) = group else {
                continue;
            };
            if group
                .iter()
                .any(|g| out.iter().any(|o| o.columns.contains(&g.name)))
            {
                continue;
            }
            let where_ = format!("{}.{} ({prefix}*)", t.schema, t.name);
            let blocked = group.iter().find_map(|g| {
                let mut a = Vec::new();
                column_attrs(g, &mut a);
                if !g.not_null {
                    Some(format!("{} is nullable", g.name))
                } else if !a.is_empty() {
                    Some(format!("{} has {}", g.name, a.join(", ")))
                } else if texts.iter().any(|x| mentions(x, &g.name)) {
                    Some(format!(
                        "{} is used by a constraint, index, statistics object or policy",
                        g.name
                    ))
                } else if fields[&g.name].0 != field_ident(&g.name).0 || configured(&g.name) {
                    Some(format!("{} is renamed or configured in rooq.toml", g.name))
                } else {
                    None
                }
            });
            if let Some(why) = blocked {
                ctx.warnings
                    .push(format!("{where_}: not embedded as {}: {why}", e.rust));
                continue;
            }
            let base = prefix.trim_end_matches('_');
            let field = if base.is_empty() {
                e.rust.rsplit("::").next().unwrap_or(&e.rust).to_snake_case()
            } else {
                field_ident(base).0
            };
            if fields.values().any(|f| f.0 == field) {
                ctx.warnings.push(format!(
                    "{where_}: not embedded as {}: field `{field}` is taken",
                    e.rust
                ));
                continue;
            }
            let mut columns: Vec<String> = group.iter().map(|g| g.name.clone()).collect();
            columns.sort_by_key(|n| t.columns.iter().position(|c| &c.name == n));
            out.push(EmbedGroup {
                prefix,
                field,
                rust: e.rust.clone(),
                columns,
            });
        }
    }
    out
}

/// Integer ranges from single-column CHECKs: `x >= 0`, `x > 0 AND x <= 10`,
/// `x BETWEEN 1 AND 5` (deparsed as two comparisons). A CHECK with any other
/// part gives nothing.
fn check_ranges(t: &Table) -> HashMap<String, (Option<i64>, Option<i64>)> {
    let re = regex::Regex::new(
        r"^([a-z_][a-z0-9_]*)\s*(>=|>|<=|<)\s*\(*'?(-?\d+)'?\)*(?:::[a-z ]+)?$",
    )
    .expect("valid regex");
    let mut out: HashMap<String, (Option<i64>, Option<i64>)> = HashMap::new();
    for c in &t.constraints {
        let ConstraintKind::Check { expr } = &c.kind else {
            continue;
        };
        if c.not_enforced {
            continue;
        }
        let e = strip_parens(expr.split(" NOT ENFORCED").next().unwrap_or(expr));
        let e = strip_parens(e.strip_prefix("CHECK ").unwrap_or(&e));
        let mut found: Vec<(String, Option<i64>, Option<i64>)> = Vec::new();
        for p in e.split(" AND ").map(strip_parens) {
            let parsed = re.captures(&p).and_then(|m| {
                let v = m[3].parse::<i64>().ok()?;
                let col = m[1].to_string();
                Some(match &m[2] {
                    ">=" => (col, Some(v), None),
                    ">" => (col, v.checked_add(1), None),
                    "<=" => (col, None, Some(v)),
                    _ => (col, None, v.checked_sub(1)),
                })
            });
            match parsed {
                Some(x) => found.push(x),
                None => {
                    found.clear();
                    break;
                }
            }
        }
        for (col, lo, hi) in found {
            if !t.columns.iter().any(|x| x.name == col) {
                continue;
            }
            let r = out.entry(col).or_default();
            if lo.is_some() {
                r.0 = lo;
            }
            if hi.is_some() {
                r.1 = hi;
            }
        }
    }
    out
}

/// A storage-parameter name: lower-case words joined by `_` or `.`
/// (`fillfactor`, `toast.autovacuum_enabled`).
fn is_option_name(k: &str) -> bool {
    !k.is_empty()
        && k.split('.').all(|w| {
            w.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// An index's `WITH (k='v', …)` text as `k = v` attribute pairs, values as
/// literals. `None` when a part isn't `name = value`.
fn storage_options(w: &str) -> Option<String> {
    let parts: Option<Vec<String>> = split_top(w)
        .iter()
        .map(|p| {
            let (k, v) = p.split_once('=')?;
            let k = k.trim();
            let v = v.trim();
            let v = v
                .strip_prefix('\'')
                .and_then(|x| x.strip_suffix('\''))
                .map_or_else(|| v.to_string(), |x| x.replace("''", "'"));
            is_option_name(k).then(|| format!("{k} = {}", param_value(&v)))
        })
        .collect();
    parts.filter(|p| !p.is_empty()).map(|p| p.join(", "))
}

fn param_value(v: &str) -> String {
    if v.parse::<f64>().is_ok() || v == "true" || v == "false" {
        v.to_string()
    } else {
        lit(v)
    }
}

fn column_attrs(col: &Column, attrs: &mut Vec<String>) {
    if let Some(id) = &col.identity {
        let kind = if id.always { "always" } else { "by_default" };
        let mut extra = Vec::new();
        if let Some(v) = id.start {
            extra.push(format!("start = {v}"));
        }
        if let Some(v) = id.increment {
            extra.push(format!("increment = {v}"));
        }
        if let Some(v) = id.min_value {
            extra.push(format!("minvalue = {v}"));
        }
        if let Some(v) = id.max_value {
            extra.push(format!("maxvalue = {v}"));
        }
        if let Some(v) = id.cache {
            extra.push(format!("cache = {v}"));
        }
        if id.cycle {
            extra.push("cycle".into());
        }
        if extra.is_empty() {
            attrs.push(format!("identity = {}", lit(kind)));
        } else {
            attrs.push(format!("identity({kind}, {})", extra.join(", ")));
        }
    }
    if let Some(g) = &col.generated {
        attrs.push(format!("generated = {}", lit(&g.expr)));
        attrs.push(if g.stored {
            "stored".into()
        } else {
            "virtual".into()
        });
    }
    if let Some(d) = &col.default {
        attrs.push(format!("default = {}", lit(d)));
    }
    if let Some(c) = &col.collation {
        attrs.push(format!("collate = {}", lit(c)));
    }
    if let Some(n) = &col.not_null_name {
        attrs.push(format!("not_null(name = {})", lit(n)));
    }
    if let Some(v) = &col.storage {
        attrs.push(format!("storage = {}", lit(&v.to_ascii_lowercase())));
    }
    if let Some(v) = &col.compression {
        attrs.push(format!("compression = {}", lit(v)));
    }
    if let Some(v) = col.statistics {
        attrs.push(format!("statistics = {v}"));
    }
    for (k, v) in &col.options {
        attrs.push(format!("{k} = {v}"));
    }
}

fn write_field(
    s: &mut String,
    col: &Column,
    (id, needs_column): (String, bool),
    rust: &str,
    mut attrs: Vec<String>,
    pk: &[String],
    extra_lines: &[String],
) {
    if needs_column {
        attrs.insert(0, format!("column = {}", lit(&col.name)));
    }
    doc_lines(s, "    ", &col.comment);
    for l in extra_lines {
        let _ = writeln!(s, "    {l}");
    }
    if !attrs.is_empty() {
        let _ = writeln!(s, "    #[rooq({})]", attrs.join(", "));
    }
    let nullable = !col.not_null && !pk.contains(&col.name);
    let ty = if nullable {
        format!("Option<{rust}>")
    } else {
        rust.to_string()
    };
    let _ = writeln!(s, "    pub {id}: {ty},");
}

/// `EXCLUDE USING gist (a WITH =, b WITH &&) INCLUDE (c) WHERE (d)`.
#[allow(clippy::type_complexity)]
fn parse_exclusion(def: &str) -> Option<(String, Vec<String>, Vec<String>, Option<String>)> {
    let rest = def.strip_prefix("EXCLUDE USING ")?;
    let open = rest.find('(')?;
    let using = rest[..open].trim().to_string();
    let (elems, after) = paren_group(rest, open)?;
    let mut tail = rest[after..].trim().to_string();
    let mut include = Vec::new();
    if let Some(t) = tail.strip_prefix("INCLUDE ") {
        let (inc, a) = paren_group(t, t.find('(')?)?;
        include = split_top(&inc);
        tail = t[a..].trim().to_string();
    }
    for suffix in [
        " DEFERRABLE INITIALLY DEFERRED",
        " DEFERRABLE",
        "INITIALLY DEFERRED",
        "DEFERRABLE",
    ] {
        if let Some(t) = tail.strip_suffix(suffix) {
            tail = t.trim().to_string();
        }
    }
    let where_ = match tail.strip_prefix("WHERE ") {
        Some(w) => {
            let w = w.trim();
            Some(
                w.strip_prefix('(')
                    .and_then(|x| x.strip_suffix(')'))
                    .unwrap_or(w)
                    .to_string(),
            )
        }
        None if tail.is_empty() => None,
        None => return None,
    };
    Some((using, split_top(&elems), include, where_))
}

struct ParsedIndex {
    columns: Vec<String>,
    expr: Option<String>,
    method: Option<String>,
    opclass: Option<String>,
    include: Vec<String>,
    nulls_not_distinct: bool,
    where_: Option<String>,
    with_: Option<String>,
}

/// Parses `pg_get_indexdef` output into the `index(…)` attribute's options.
fn parse_index(def: &str) -> Option<ParsedIndex> {
    let using_at = def.find(" USING ")?;
    let rest = &def[using_at + 7..];
    let open = rest.find('(')?;
    let method = rest[..open].trim().to_string();
    let (elems, after) = paren_group(rest, open)?;
    let mut tail = rest[after..].trim().to_string();
    let mut p = ParsedIndex {
        columns: Vec::new(),
        expr: None,
        method: if method == "btree" {
            None
        } else {
            Some(method)
        },
        opclass: None,
        include: Vec::new(),
        nulls_not_distinct: false,
        where_: None,
        with_: None,
    };
    if let Some(t) = tail.strip_prefix("INCLUDE ") {
        let (inc, a) = paren_group(t, t.find('(')?)?;
        p.include = split_top(&inc);
        tail = t[a..].trim().to_string();
    }
    if let Some(t) = tail.strip_prefix("NULLS NOT DISTINCT") {
        p.nulls_not_distinct = true;
        tail = t.trim().to_string();
    }
    if let Some(t) = tail.strip_prefix("WITH ") {
        let (w, a) = paren_group(t, t.find('(')?)?;
        p.with_ = Some(w);
        tail = t[a..].trim().to_string();
    }
    if let Some(w) = tail.strip_prefix("WHERE ") {
        let w = w.trim();
        p.where_ = Some(
            w.strip_prefix('(')
                .and_then(|x| x.strip_suffix(')'))
                .unwrap_or(w)
                .to_string(),
        );
        tail.clear();
    }
    if !tail.is_empty() {
        return None;
    }
    let parts = split_top(&elems);
    // `col` or `col opclass` for every element (one shared opclass).
    let mut opclass: Option<Option<String>> = None;
    let mut cols = Vec::new();
    for e in &parts {
        let words: Vec<&str> = e.split_whitespace().collect();
        match words.as_slice() {
            [c] if is_plain_ident(c) => {
                if opclass.get_or_insert(None).is_some() {
                    cols.clear();
                    break;
                }
                cols.push(c.to_string());
            }
            [c, o]
                if is_plain_ident(c)
                    && !o.contains('(')
                    && !o.eq_ignore_ascii_case("DESC")
                    && !o.eq_ignore_ascii_case("ASC") =>
            {
                if opclass.get_or_insert(Some(o.to_string())).as_deref() != Some(*o) {
                    cols.clear();
                    break;
                }
                cols.push(c.to_string());
            }
            _ => {
                cols.clear();
                break;
            }
        }
    }
    if cols.len() == parts.len() {
        p.columns = cols;
        p.opclass = opclass.flatten();
        return Some(p);
    }
    // A single expression.
    if parts.len() == 1 {
        let e = parts[0].trim();
        let e = e
            .strip_prefix('(')
            .and_then(|x| x.strip_suffix(')'))
            .filter(|x| paren_group(&format!("({x})"), 0).map(|(_, a)| a) == Some(x.len() + 2))
            .unwrap_or(e);
        p.expr = Some(e.to_string());
        return Some(p);
    }
    None
}

fn view_source(ctx: &mut Ctx, v: &View, opts: &CodegenOptions, derives: &str) -> String {
    let me = ctx.struct_of(&v.schema, &v.name).unwrap().clone();
    let mut s = header(opts.mode, &format!("View `{}.{}`", v.schema, v.name));
    s.push_str(
        "#![allow(unused_imports)]\n\nuse rooq::prelude::*;\n\nuse super::super::types::*;\n\n",
    );
    let mut attrs = vec![format!("view = {}", lit(&v.name))];
    if v.schema != "public" {
        attrs.push(format!("schema = {}", lit(&v.schema)));
    }
    if v.materialized {
        attrs.push("materialized".into());
    }
    if opts.mode == CodegenMode::Managed {
        attrs.push("external".into());
    }
    attrs.push(format!("sql = {}", lit(v.sql.trim().trim_end_matches(';'))));
    let const_name = opts
        .const_names
        .iter()
        .find(|(spec, _)| names_table(spec, &v.schema, &v.name))
        .map(|(_, c)| c.clone())
        .or_else(|| (opts.const_naming == ConstNaming::TableScreaming).then(|| v.name.to_shouty_snake_case()));
    if let Some(c) = const_name.filter(|c| *c != me.to_shouty_snake_case()) {
        attrs.push(format!("const_name = {}", lit(&c)));
    }
    let names: HashMap<String, (String, bool)> = v
        .columns
        .iter()
        .map(|c| (c.0.clone(), ctx.field(&v.schema, &v.name, &c.0)))
        .collect();
    let fid = |c: &str| names.get(c).cloned().unwrap_or_else(|| field_ident(c));
    // Synthetic keys (`[[entities.synthetic_pk]]` / `synthetic_fk`): known to
    // Rust (key type, lookups, `Rel` paths), never part of the view's DDL.
    let mut key: Vec<String> = Vec::new();
    if let Some((_, cols)) = opts.synthetic_pks.iter().find(|(spec, _)| names_table(spec, &v.schema, &v.name)) {
        match cols.iter().find(|c| !v.columns.iter().any(|x| &x.0 == *c)) {
            Some(c) => ctx.warnings.push(format!("synthetic_pk: view {}.{} has no column {c}; ignored", v.schema, v.name)),
            None => key = cols.clone(),
        }
    }
    let mut refs: HashMap<String, String> = HashMap::new();
    let mut rel_fields: Vec<String> = Vec::new();
    let mut taken: HashSet<String> = v.columns.iter().map(|c| fid(&c.0).0).collect();
    for fk in opts.synthetic_fks.iter().filter(|f| names_table(&f.table, &v.schema, &v.name)) {
        let target = ctx.model.tables.iter().find(|t| names_table(&fk.references, &t.schema, &t.name));
        let Some(target_struct) = target.and_then(|t| ctx.struct_of(&t.schema, &t.name)).cloned() else {
            ctx.warnings.push(format!("synthetic_fk: {} references {}, which isn't generated; ignored", fk.table, fk.references));
            continue;
        };
        let target_pk = target.map(primary_key_of).unwrap_or_default();
        let ok = fk.columns.len() == 1
            && (fk.ref_columns.is_empty() || fk.ref_columns == target_pk)
            && target_pk.len() == 1
            && v.columns.iter().any(|x| x.0 == fk.columns[0]);
        if !ok {
            ctx.warnings.push(format!(
                "synthetic_fk: on view {}.{} only single-column keys to a primary key are supported; ignored",
                v.schema, v.name
            ));
            continue;
        }
        let col = fk.columns[0].clone();
        refs.insert(col.clone(), target_struct.clone());
        if opts.relations != RelationInference::Off {
            let stem = col.strip_suffix("_id").filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{col}_ref"));
            let mut name = field_ident(&stem).0;
            while !taken.insert(name.clone()) {
                name.push('_');
            }
            let ty = if v.not_null.contains(&col) || key.contains(&col) {
                format!("Rel<{target_struct}>")
            } else {
                format!("Rel<Option<{target_struct}>>")
            };
            rel_fields.push(format!(
                "    #[rooq(many_to_one(join_column = {}))]\n    pub {name}: {ty},",
                fid(&col).0
            ));
        }
    }
    let mut idx_attrs = Vec::new();
    for i in &v.indexes {
        if opts.fidelity == Fidelity::Runtime {
            break;
        }
        let def = i.definition.clone().unwrap_or_default();
        match parse_index(&def) {
            Some(p) if p.expr.is_none() && p.where_.is_none() => {
                let mut parts = vec![format!(
                    "columns({})",
                    p.columns
                        .iter()
                        .map(|x| fid(x).0)
                        .collect::<Vec<_>>()
                        .join(", ")
                )];
                parts.push(format!("name = {}", lit(&i.name)));
                if i.unique {
                    parts.push("unique".into());
                }
                if let Some(m) = &p.method {
                    parts.push(format!("method = {}", lit(m)));
                }
                idx_attrs.push(format!("index({})", parts.join(", ")));
            }
            _ => ctx.raw_sql.push(def),
        }
    }
    doc_lines(&mut s, "", &v.comment);
    let _ = writeln!(s, "#[derive({derives})]");
    let _ = writeln!(s, "#[rooq({})]", attrs.join(", "));
    for a in idx_attrs {
        let _ = writeln!(s, "#[rooq({a})]");
    }
    let _ = writeln!(s, "pub struct {me} {{");
    for (name, ty) in &v.columns {
        let (id, needs_column) = fid(name);
        let mut a = Vec::new();
        if needs_column {
            a.push(format!("column = {}", lit(name)));
        }
        if key.contains(name) {
            a.push("primary_key".into());
        }
        if let Some(target) = refs.get(name) {
            a.push(format!("references = {target}"));
        }
        let rust = match ctx.map_type(ty) {
            Some(m) => {
                a.extend(m.attrs);
                m.rust
            }
            None => {
                a.push(format!("sql_type = {}", lit(ty)));
                "String".into()
            }
        };
        if !a.is_empty() {
            let _ = writeln!(s, "    #[rooq({})]", a.join(", "));
        }
        // NOT NULL only where the stored rule shows a plain reference to a
        // NOT NULL column and no outer join (E5); otherwise Option.
        if v.not_null.iter().any(|c| c == name) || key.contains(name) {
            let _ = writeln!(s, "    pub {id}: {rust},");
        } else {
            let _ = writeln!(s, "    pub {id}: Option<{rust}>,");
        }
    }
    for r in rel_fields {
        let _ = writeln!(s, "{r}");
    }
    s.push_str("}\n");
    if !refs.is_empty() {
        s = s.replacen(
            "use super::super::types::*;\n",
            "use super::super::entities::*;\nuse super::super::types::*;\n",
            1,
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_options() {
        let mut t = Table::new("public", "tbl_usr");
        let mut phone = Column::new("phone", "text", false);
        phone.comment = Some("Phone number".into());
        t.columns = vec![
            Column::new("id", "bigint", true),
            phone,
            Column::new("specs", "jsonb", false),
        ];
        t.constraints.push(crate::model::Constraint {
            name: "tbl_usr_pkey".into(),
            kind: ConstraintKind::PrimaryKey {
                columns: vec!["id".into()],
                include: Vec::new(),
                without_overlaps: false,
            },
            deferrable: false,
            initially_deferred: false,
            validated: true,
            not_valid: false,
            not_enforced: false,
            no_inherit: false,
            with_: None,
            tablespace: None,
            definition: None,
        });
        let model = SchemaModel {
            tables: vec![t],
            ..Default::default()
        };
        let opts = CodegenOptions {
            renames: vec![("public.tbl_usr".into(), "User".into())],
            table_attrs: vec![("tbl_usr".into(), vec!["read_from = \"primary\"".into()])],
            column_attrs: vec![("tbl_usr.phone".into(), vec!["pii".into()])],
            force_types: vec![("public.tbl_usr.specs".into(), "Json<crate::Specs>".into())],
            doc_comments: false,
            ..CodegenOptions::default()
        };
        let out = generate(&model, &opts);
        let src = &out.files["entities/tbl_usr.rs"];
        assert!(src.contains("pub struct User {"), "{src}");
        assert!(src.contains("#[rooq(read_from = \"primary\")]"), "{src}");
        assert!(src.contains("#[rooq(pii)]"), "{src}");
        assert!(src.contains("pub specs: Option<Json<crate::Specs>>"), "{src}");
        assert!(!src.contains("Phone number"), "{src}");
    }

    fn pk(t: &str, cols: &[&str]) -> crate::model::Constraint {
        plain_constraint(
            format!("{t}_pkey"),
            ConstraintKind::PrimaryKey {
                columns: cols.iter().map(|c| c.to_string()).collect(),
                include: Vec::new(),
                without_overlaps: false,
            },
        )
    }

    fn fk(t: &str, col: &str, target: &str) -> crate::model::Constraint {
        plain_constraint(
            format!("{t}_{col}_fkey"),
            ConstraintKind::ForeignKey {
                columns: vec![col.into()],
                ref_schema: "public".into(),
                ref_table: target.into(),
                ref_columns: vec!["id".into()],
                on_delete: None,
                on_update: None,
                match_full: false,
                on_delete_columns: Vec::new(),
                period: false,
            },
        )
    }

    /// Users, roles and the `user_roles` junction; users have two FKs to users.
    fn people() -> SchemaModel {
        let mut users = Table::new("public", "users");
        users.columns = vec![
            Column::new("id", "bigint", true),
            Column::new("email", "character varying(120)", true),
            Column::new("age", "integer", false),
            Column::new("created_by", "bigint", false),
            Column::new("updated_by", "bigint", false),
        ];
        users.constraints = vec![
            pk("users", &["id"]),
            plain_constraint(
                "users_age_check".into(),
                ConstraintKind::Check { expr: "(age >= 18) AND (age < 130)".into() },
            ),
            fk("users", "created_by", "users"),
            fk("users", "updated_by", "users"),
        ];
        let mut roles = Table::new("public", "roles");
        roles.columns = vec![Column::new("id", "bigint", true), Column::new("code", "text", true)];
        roles.constraints = vec![pk("roles", &["id"])];
        let mut ur = Table::new("public", "user_roles");
        ur.columns = vec![Column::new("user_id", "bigint", true), Column::new("role_id", "bigint", true)];
        ur.constraints = vec![
            pk("user_roles", &["user_id", "role_id"]),
            fk("user_roles", "user_id", "users"),
            fk("user_roles", "role_id", "roles"),
        ];
        SchemaModel {
            tables: vec![users, roles, ur],
            ..Default::default()
        }
    }

    #[test]
    fn validation_naming_and_relation_options() {
        let model = people();
        let mut opts = CodegenOptions {
            struct_naming: StructNaming::Pascal,
            validation: Validation::Garde,
            relation_overrides: vec![RelationOverride {
                join_table: Some("public.user_roles".into()),
                owner: Some("public.roles".into()),
                order_by: Some("email".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = generate(&model, &opts);
        let users = &out.files["entities/users.rs"];
        assert!(users.contains("pub struct Users {"), "{users}");
        assert!(users.contains("#[garde(length(max = 120))]"), "{users}");
        assert!(users.contains("#[garde(range(min = 18, max = 129))]"), "{users}");
        assert!(users.contains("#[garde(skip)]\n    #[rooq(primary_key)]\n    pub id: i64"), "{users}");
        // Every Rel field is skipped too.
        assert_eq!(
            users.matches("#[garde(skip)]").count(),
            // id, created_by, updated_by + 5 Rel fields (two to-one, three inverse)
            3 + 5,
            "{users}"
        );
        // The junction is declared on the configured owner.
        let roles = &out.files["entities/roles.rs"];
        assert!(roles.contains("through(UserRoles, from = role_id, to = user_id),"), "{roles}");
        assert!(roles.contains("order_by = \"email\""), "{roles}");
        assert!(!out.files["entities/users.rs"].contains("many_to_many"));
        // Two FKs to the same table: fallback names, with the snippet that renames them.
        assert!(
            out.warnings.iter().any(|w| w.contains("fk = \"public.users.users_created_by_fkey\"")),
            "{:?}",
            out.warnings
        );

        opts.validation = Validation::Validator;
        opts.relation_overrides = vec![RelationOverride {
            fk: Some("public.users.users_created_by_fkey".into()),
            to_one: Some("creator".into()),
            to_many: Some("created".into()),
            strategy: Some("batch".into()),
            ..Default::default()
        }];
        let out = generate(&model, &opts);
        let users = &out.files["entities/users.rs"];
        assert!(users.contains("#[validate(range(min = 18, max = 129))]"), "{users}");
        assert!(!users.contains("garde"), "{users}");
        assert!(users.contains("many_to_one(join_column = created_by, strategy = \"batch\")"), "{users}");
        assert!(users.contains("pub creator: Rel<Option<Users>>"), "{users}");
        assert!(users.contains("pub created: Rel<Vec<Users>>"), "{users}");
        assert!(!out.warnings.iter().any(|w| w.contains("users_created_by_fkey")), "{:?}", out.warnings);
    }

    #[test]
    fn catalog_names_cannot_escape_comments() {
        let mut t = Table::new("public", "x\n}\npub fn injected() {}\n//");
        t.columns = vec![Column::new("id", "bigint", true)];
        t.constraints = vec![pk("x", &["id"])];
        t.comment = Some("line one\rstill one\nline two".into());
        let model = SchemaModel { tables: vec![t], ..Default::default() };
        for mode in [CodegenMode::Managed, CodegenMode::Scaffold] {
            let out = generate(&model, &CodegenOptions { mode, ..Default::default() });
            for (path, src) in &out.files {
                assert!(!src.contains("\npub fn injected"), "{path}:\n{src}");
                assert!(!src.contains('\r'), "{path}");
                // Every file still parses: the name stayed inside comments and literals.
                assert!(syn::parse_file(src).is_ok(), "{path}:\n{src}");
            }
        }
    }

    #[test]
    fn storage_options_are_checked() {
        assert_eq!(
            storage_options("fillfactor='70', deduplicate_items=off").as_deref(),
            Some("fillfactor = 70, deduplicate_items = \"off\"")
        );
        assert_eq!(storage_options("x)] pub struct Evil; #[y='1'"), None);
        assert_eq!(storage_options("fillfactor"), None);
        assert!(is_option_name("toast.autovacuum_enabled"));
        assert!(!is_option_name("a b") && !is_option_name("A") && !is_option_name(""));
    }

    #[test]
    fn rls_flags_are_mirrored() {
        let mut model = people();
        let policy = crate::model::Policy {
            name: "p".into(),
            command: "ALL".into(),
            roles: vec!["public".into()],
            using: Some("true".into()),
            with_check: None,
            permissive: true,
        };
        for (rls, force, want) in [
            (true, true, Some("rls(enable, force)")),
            (true, false, Some("rls")),
            (false, true, Some("rls(disabled, force)")),
            (false, false, Some("rls(disabled)")),
        ] {
            let t = &mut model.tables[1];
            (t.rls, t.rls_force, t.policies) = (rls, force, vec![policy.clone()]);
            let out = generate(&model, &CodegenOptions::default());
            let src = &out.files["entities/roles.rs"];
            let got = ["rls(enable, force)", "rls(disabled, force)", "rls(disabled)", "#[rooq(rls)]"]
                .into_iter()
                .find(|a| src.contains(a));
            assert_eq!(got.map(|g| g.trim_start_matches("#[rooq(").trim_end_matches(")]")), want, "{src}");
        }
    }

    #[test]
    fn check_range_parsing() {
        let mut t = Table::new("public", "t");
        t.columns = vec![Column::new("a", "integer", true), Column::new("b", "integer", true)];
        let check = |e: &str| plain_constraint("c".into(), ConstraintKind::Check { expr: e.into() });
        t.constraints = vec![check("CHECK ((a > 0))"), check("CHECK ((b <= '10'::integer))")];
        let r = check_ranges(&t);
        assert_eq!(r["a"], (Some(1), None));
        assert_eq!(r["b"], (None, Some(10)));
        t.constraints = vec![check("CHECK (((a > 0) OR (b > 0)))"), check("CHECK ((a > b))")];
        assert!(check_ranges(&t).is_empty());
        assert_eq!(norm_sql_type("varchar(3)"), "character varying(3)");
        assert_eq!(norm_sql_type("numeric(12, 2)"), "numeric(12,2)");
        assert!(mentions("(price_amount > 0)", "price_amount"));
        assert!(!mentions("(price_amount_x > 0)", "price_amount"));
    }

    #[test]
    fn singular() {
        assert_eq!(singular_pascal("users"), "User");
        assert_eq!(singular_pascal("categories"), "Category");
        assert_eq!(singular_pascal("addresses"), "Address");
        assert_eq!(singular_pascal("status"), "Status");
        assert_eq!(singular_pascal("user_roles"), "UserRole");
        assert_eq!(singular_pascal("boxes"), "Box");
    }

    #[test]
    fn index_parsing() {
        let p = parse_index("CREATE INDEX a_b_idx ON public.a USING btree (b)").unwrap();
        assert_eq!(p.columns, vec!["b"]);
        let p = parse_index("CREATE UNIQUE INDEX x ON public.a USING btree (lower(email)) WHERE (deleted_at IS NULL)").unwrap();
        assert_eq!(p.expr.as_deref(), Some("lower(email)"));
        assert_eq!(p.where_.as_deref(), Some("deleted_at IS NULL"));
        let p = parse_index("CREATE INDEX x ON public.a USING gin (doc jsonb_path_ops)").unwrap();
        assert_eq!(p.opclass.as_deref(), Some("jsonb_path_ops"));
        assert_eq!(p.method.as_deref(), Some("gin"));
        let p = parse_index("CREATE INDEX x ON public.a USING btree (a) INCLUDE (b, c)").unwrap();
        assert_eq!(p.include, vec!["b", "c"]);
    }

    #[test]
    fn exclusion_parsing() {
        let (u, e, i, w) =
            parse_exclusion("EXCLUDE USING gist (room_id WITH =, during WITH &&) WHERE (active)")
                .unwrap();
        assert_eq!(u, "gist");
        assert_eq!(e, vec!["room_id WITH =", "during WITH &&"]);
        assert!(i.is_empty());
        assert_eq!(w.as_deref(), Some("active"));
    }

    #[test]
    fn idents() {
        assert_eq!(field_ident("type"), ("type_".into(), true));
        assert_eq!(field_ident("userName"), ("user_name".into(), true));
        assert_eq!(field_ident("id"), ("id".into(), false));
    }
}
