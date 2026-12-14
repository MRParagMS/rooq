//! `rooq.toml`: the configuration file of the database-first generator.
//!
//! `rooq entities scaffold` and the standalone `rooq-codegen` binary read
//! `rooq.toml` from the current directory (or the file named by `--config`)
//! when it exists. [`RooqToml::parse`] reads the file into the structs of this
//! module, one per table of the file, and [`RooqToml::apply`] turns it into the
//! generator's [`CodegenOptions`]. Command-line flags given with a non-default
//! value win over the file.
//!
//! # Example
//!
//! ```
//! use rooq::config::RooqToml;
//! use rooq::schema::codegen::{CodegenMode, CodegenOptions};
//!
//! let cfg = RooqToml::parse(r#"
//!     [target]
//!     mode = "managed"
//!     output_dir = "src/db"
//!
//!     [include]
//!     exclude = ["^flyway_schema_history$", "public.tmp"]
//! "#)?;
//!
//! let mut opts = CodegenOptions::default();
//! cfg.apply(&mut opts)?;
//! assert_eq!(opts.mode, CodegenMode::Managed);
//! assert_eq!(opts.exclude, ["public.tmp"]);
//! assert_eq!(opts.exclude_patterns, ["^flyway_schema_history$"]);
//! # Ok::<(), String>(())
//! ```
//!
//! # Keys
//!
//! Every supported key, with its allowed values:
//!
//! ```toml
//! [source]                     # optional: where the schema comes from
//! database_url = "postgres://…"                      # or:
//! migrations = { path = "./db/migrations", migrator = "flyway", pg_image = "postgres:19" }
//! shadow_database_url = "postgres://…"               # instead of pg_image (or ROOQ_SHADOW_DATABASE_URL)
//!
//! [target]
//! style      = "entities"          # only "entities"
//! mode       = "managed"           # managed | scaffold
//! output_dir = "src/db"
//! schema_struct = "AppSchema"
//!
//! [include]
//! schemas = ["public"]
//! exclude = ["^flyway_schema_history$", "public.tmp", "^tmp_.*"]   # names, or regexes
//!
//! [entities]
//! struct_name    = "singular_pascal"   # singular_pascal | pascal
//! const_name     = "table_screaming"   # table_screaming (USERS) | struct (USER, the default)
//! derives        = ["Debug", "Clone"]
//! relations      = "auto"              # auto | to_one_only | off
//! inverse_fields = true
//! fidelity       = "full"              # full | runtime
//! validation     = "none"              # none | garde | validator
//! typed_refs     = false               # FK fields become Ref<Target>
//! doc_comments   = true
//!
//! [records]
//! version_column = "version"           # → #[rooq(version)] (timestamps: #[rooq(timestamp)])
//!
//! [[entities.rename]]
//! table  = "public.tbl_usr"
//! struct = "User"
//! const  = "USERS"
//! fields = { usr_mail = "email" }
//!
//! [[entities.relation]]                # an FK: names and loading options
//! fk       = "public.users.users_manager_id_fkey"
//! to_one   = "manager"
//! to_many  = "reports"
//! order_by = "name"
//! orphan_removal = true
//! fetch    = "explicit"                # always | explicit
//! strategy = "batch"                   # batch | auto | subquery | join_aggregate
//!
//! [[entities.relation]]                # a junction table
//! join_table = "public.user_roles"
//! owner      = "public.users"
//! order_by   = "code"
//!
//! [[entities.embeddable]]
//! rust    = "crate::model::Money"
//! columns = { amount = "numeric(12,2)", currency = "varchar(3)" }
//!
//! [[entities.synthetic_pk]]
//! table   = "public.active_users_v"
//! columns = ["id"]
//!
//! [[entities.synthetic_fk]]
//! table      = "public.active_users_v"
//! columns    = ["org_id"]
//! references = "public.orgs"
//! ref_columns = ["id"]                 # default: the referenced primary key
//!
//! [[entities.attr]]
//! column = "public.users.phone"
//! attrs  = ["pii"]
//!
//! [[entities.attr]]
//! table = "public.invoices"
//! attrs = ['soft_delete(column = "deleted_at")']
//!
//! [[types.force]]
//! column = "public.products.specs"
//! rust   = "Json<crate::model::ProductSpecs>"
//! ```
//!
//! With `[source] migrations`, `entities scaffold` applies the files to a
//! shadow database (`shadow_database_url`, else `ROOQ_SHADOW_DATABASE_URL`,
//! else a `pg_image` container) and introspects that; `--database-url` is
//! then not used. `[source] database_url` is the fallback when no
//! `--database-url` / `DATABASE_URL` is given.
//!
//! `[include] exclude` entries made only of letters, digits, `_` and `.` are
//! exact names; anything else is a regular expression matched against
//! `table` and `schema.table`.
//!
//! Any other key is an error naming it, so a misspelt setting is never
//! silently ignored.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use rooq_schema::codegen::{
    CodegenMode, CodegenOptions, ConstNaming, Embeddable, Fidelity, RelationInference,
    RelationOverride, StructNaming, SyntheticFk, Validation,
};

/// A parsed `rooq.toml` file.
///
/// Every table is optional; a missing table is its `Default`. Unknown keys are
/// rejected by [`parse`](Self::parse), so a misspelt setting is never silently
/// ignored. Values are checked by [`apply`](Self::apply).
///
/// # Examples
///
/// ```
/// use rooq::config::RooqToml;
///
/// let cfg = RooqToml::parse("[target]\noutput_dir = \"src/db\"\n")?;
/// assert_eq!(cfg.target.output_dir.as_deref(), Some("src/db"));
/// assert!(cfg.source.database_url.is_none());
///
/// let err = RooqToml::parse("[entities]\ntyped_ref = true\n").unwrap_err();
/// assert!(err.contains("typed_ref"));
/// # Ok::<(), String>(())
/// ```
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RooqToml {
    /// `[source]`: where the schema comes from.
    #[serde(default)]
    pub source: Source,
    /// `[target]`: what to generate and where.
    #[serde(default)]
    pub target: Target,
    /// `[include]`: which schemas and tables to generate.
    #[serde(default)]
    pub include: Include,
    /// `[entities]`: naming, derives, relationships and per-table overrides.
    #[serde(default)]
    pub entities: Entities,
    /// `[records]`: record behavior inferred from column names.
    #[serde(default)]
    pub records: Records,
    /// `[types]`: Rust type overrides for columns.
    #[serde(default)]
    pub types: Types,
}

/// The `[source]` table: where `entities scaffold` reads the schema from.
///
/// Give either `database_url` or `migrations`, not both. Without a `[source]`,
/// the schema is read from `--database-url` / `DATABASE_URL`.
///
/// # Examples
///
/// ```
/// use rooq::config::RooqToml;
///
/// let cfg = RooqToml::parse(r#"
///     [source]
///     migrations = { path = "./db/migrations", migrator = "flyway" }
/// "#)?;
/// let m = cfg.source.migrations.as_ref().unwrap();
/// assert_eq!(m.path, "./db/migrations");
/// assert_eq!(m.migrator.as_deref(), Some("flyway"));
/// # Ok::<(), String>(())
/// ```
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// `database_url`: the database to introspect when neither `--database-url`
    /// nor `DATABASE_URL` is given.
    pub database_url: Option<String>,
    /// `migrations`: migration files to apply to a shadow database, which is
    /// then introspected; `--database-url` is not used.
    pub migrations: Option<SourceMigrations>,
    /// `shadow_database_url`: a server where the generator may create the
    /// shadow database for `migrations`. Falls back to
    /// `ROOQ_SHADOW_DATABASE_URL`, then to a Docker container running
    /// `migrations.pg_image`.
    pub shadow_database_url: Option<String>,
}

/// The `[source] migrations` value: migration files applied to a shadow database, which is then introspected.
///
/// Use it when the schema is owned by another migration tool and there is no
/// database to point the generator at.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceMigrations {
    /// `path`: the directory holding the migration files, relative to the
    /// `rooq.toml` file.
    pub path: String,
    /// `migrator`: the file layout (`rooq`, `sqlx`, `refinery`, `flyway`, `dbmate`).
    /// Files are recognised by name either way; when set, every file must
    /// follow this layout.
    pub migrator: Option<String>,
    /// `pg_image`: the Docker image of the shadow container (default `postgres:19`).
    pub pg_image: Option<String>,
}

/// The `[target]` table: what to generate and where.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// `style`: only `"entities"` is supported; any other value is an error.
    pub style: Option<String>,
    /// `mode`: `"scaffold"` (generate once; the code is yours) or `"managed"`
    /// (entities are `external` and regenerated on every run). See [`RooqToml::mode`].
    pub mode: Option<String>,
    /// `output_dir`: the output directory, used when `--out` is not given
    /// (default `src/db`).
    pub output_dir: Option<String>,
    /// `schema_struct`: the name of the generated `schema!` struct (default `AppSchema`).
    pub schema_struct: Option<String>,
}

/// The `[include]` table: which schemas and tables to generate.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Include {
    /// `schemas`: the schemas to generate (default: every introspected schema).
    #[serde(default)]
    pub schemas: Vec<String>,
    /// `exclude`: tables to skip. An entry made only of letters, digits, `_`
    /// and `.` is an exact name (`table` or `schema.table`); anything else is a
    /// regular expression matched against `table` and `schema.table`.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// The `[entities]` table: naming, derives, relationships and per-table overrides.
///
/// # Examples
///
/// ```
/// use rooq::config::RooqToml;
/// use rooq::schema::codegen::{CodegenOptions, RelationInference};
///
/// let cfg = RooqToml::parse(r#"
///     [entities]
///     derives   = ["Debug", "Clone", "PartialEq"]
///     relations = "to_one_only"
///
///     [[entities.rename]]
///     table  = "public.tbl_usr"
///     struct = "User"
/// "#)?;
/// let mut opts = CodegenOptions::default();
/// cfg.apply(&mut opts)?;
/// assert_eq!(opts.relations, RelationInference::ToOneOnly);
/// assert_eq!(opts.renames, [("public.tbl_usr".to_string(), "User".to_string())]);
/// # Ok::<(), String>(())
/// ```
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entities {
    /// `struct_name`: `"singular_pascal"` (`users` → `User`, the default) or
    /// `"pascal"` (`users` → `Users`).
    pub struct_name: Option<String>,
    /// `const_name`: `"struct"` (`USER`, the default) or `"table_screaming"`
    /// (`USERS`) for the table constant.
    pub const_name: Option<String>,
    /// `derives`: the derives added to every generated struct besides `Entity`.
    pub derives: Option<Vec<String>>,
    /// `relations`: relationship inference from foreign keys: `"auto"`,
    /// `"to_one_only"` or `"off"`.
    pub relations: Option<String>,
    /// `inverse_fields`: whether the referenced side gets `Rel` fields (default `true`).
    pub inverse_fields: Option<bool>,
    /// `fidelity`: `"full"` (every DDL detail, so the entities can own the
    /// schema) or `"runtime"` (only what queries and records need: indexes,
    /// checks, policies and `raw_sql` are left out).
    pub fidelity: Option<String>,
    /// `validation`: `"none"`, `"garde"` or `"validator"`. The latter two add
    /// that crate's `Validate` derive, with rules from `varchar(n)` lengths and
    /// single-column integer `CHECK` ranges.
    pub validation: Option<String>,
    /// `typed_refs`: single-column foreign keys to a primary key become
    /// `Ref<Target>` instead of the plain key type.
    pub typed_refs: Option<bool>,
    /// `doc_comments`: turn `COMMENT ON` text into `///` doc comments.
    pub doc_comments: Option<bool>,
    /// `[[entities.rename]]`: struct, constant and field names for one table.
    #[serde(default)]
    pub rename: Vec<Rename>,
    /// `[[entities.relation]]`: names and loading options for one foreign key
    /// or junction table.
    #[serde(default)]
    pub relation: Vec<Relation>,
    /// `[[entities.embeddable]]`: column groups generated as an `Embeddable` type.
    #[serde(default)]
    pub embeddable: Vec<EmbeddableCfg>,
    /// `[[entities.synthetic_pk]]`: a primary key for a table or view that has none.
    #[serde(default)]
    pub synthetic_pk: Vec<SyntheticPk>,
    /// `[[entities.synthetic_fk]]`: a foreign key the catalog doesn't declare
    /// (for example on a view), so relationships can be generated.
    #[serde(default)]
    pub synthetic_fk: Vec<SyntheticFkCfg>,
    /// `[[entities.attr]]`: extra `#[rooq(…)]` attributes for a table or column.
    #[serde(default)]
    pub attr: Vec<Attr>,
}

/// The `[records]` table: record behavior inferred from column names.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Records {
    /// `version_column`: columns with this name become the optimistic-lock
    /// version: `#[rooq(version)]` for integers, `#[rooq(timestamp)]` for
    /// timestamps.
    pub version_column: Option<String>,
}

/// One `[[entities.rename]]` entry: the Rust names of one table.
///
/// At least one of `struct`, `const` or `fields` must be set.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    /// `table`: the table, as `schema.table` or `table`.
    pub table: String,
    /// `struct`: the struct name.
    #[serde(rename = "struct")]
    pub struct_name: Option<String>,
    /// `const`: the table constant's name.
    #[serde(rename = "const")]
    pub const_name: Option<String>,
    /// `fields`: column name → field name.
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

/// One `[[entities.relation]]` entry: names and loading options of one relationship.
///
/// Exactly one of `fk` (a foreign key) or `join_table` (a many-to-many junction
/// table) must be set. `to_one`, `to_many` and `orphan_removal` apply to `fk`;
/// `owner` applies to `join_table`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    /// `fk`: the foreign key constraint, as `schema.table.constraint`.
    pub fk: Option<String>,
    /// `join_table`: the junction table, as `schema.table`.
    pub join_table: Option<String>,
    /// `owner`: the side of a `join_table` relationship that owns it (`schema.table`).
    pub owner: Option<String>,
    /// `to_one`: the name of the `many_to_one` field on the referencing side.
    pub to_one: Option<String>,
    /// `to_many`: the name of the `one_to_many` field on the referenced side.
    pub to_many: Option<String>,
    /// `order_by`: the column the collection is ordered by when loaded.
    pub order_by: Option<String>,
    /// `orphan_removal`: rows removed from the collection are deleted on save.
    pub orphan_removal: Option<bool>,
    /// `fetch`: `"always"` (loaded with the owner) or `"explicit"` (loaded on request).
    pub fetch: Option<String>,
    /// `strategy`: the loading strategy: `"batch"`, `"auto"`, `"subquery"` or `"join_aggregate"`.
    pub strategy: Option<String>,
}

/// One `[[entities.embeddable]]` entry: a column group mapped to an `Embeddable` type.
///
/// Wherever a table has all the listed columns with these types, the
/// generator emits one field of the Rust type instead of the separate columns.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmbeddableCfg {
    /// `rust`: the path of the `#[derive(Embeddable)]` type, e.g. `crate::model::Money`.
    pub rust: String,
    /// `columns`: column name → PostgreSQL type (as `format_type` prints it);
    /// must not be empty.
    pub columns: BTreeMap<String, String>,
}

/// One `[[entities.synthetic_pk]]` entry: a primary key for a table or view without one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticPk {
    /// `table`: the table or view, as `schema.table`.
    pub table: String,
    /// `columns`: the key columns; must not be empty.
    pub columns: Vec<String>,
}

/// One `[[entities.synthetic_fk]]` entry: a foreign key the catalog doesn't declare.
///
/// Relationships are generated from it as from a real foreign key; no
/// constraint is created in the database.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticFkCfg {
    /// `table`: the referencing table or view, as `schema.table`.
    pub table: String,
    /// `columns`: the referencing columns; must not be empty.
    pub columns: Vec<String>,
    /// `references`: the referenced table, as `schema.table`.
    pub references: String,
    /// `ref_columns`: the referenced columns (default: its primary key).
    #[serde(default)]
    pub ref_columns: Vec<String>,
}

/// One `[[entities.attr]]` entry: extra `#[rooq(…)]` attributes for a table or a column.
///
/// Exactly one of `table` or `column` must be set. Use it for what the catalog
/// can't tell, such as `pii` or `soft_delete(column = "deleted_at")`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attr {
    /// `table`: the table, as `schema.table`; the attributes go on the struct.
    pub table: Option<String>,
    /// `column`: the column, as `schema.table.column` or `table.column`; the
    /// attributes go on the field.
    pub column: Option<String>,
    /// `attrs`: the attribute contents, without `#[rooq(` and `)]`.
    pub attrs: Vec<String>,
}

/// The `[types]` table: Rust type overrides.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Types {
    /// `[[types.force]]`: one column's Rust type.
    #[serde(default)]
    pub force: Vec<Force>,
}

/// One `[[types.force]]` entry: the Rust type of one column, used as written.
///
/// Typical for `jsonb` columns with a known shape: `rust = "Json<crate::model::ProductSpecs>"`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Force {
    /// `column`: the column, as `schema.table.column`.
    pub column: String,
    /// `rust`: the Rust type.
    pub rust: String,
}

fn one_of<T: Copy>(key: &str, value: &str, choices: &[(&str, T)]) -> Result<T, String> {
    choices
        .iter()
        .find(|(n, _)| *n == value)
        .map(|(_, v)| *v)
        .ok_or_else(|| {
            let names: Vec<&str> = choices.iter().map(|(n, _)| *n).collect();
            format!("rooq.toml: {key} = {value:?} (expected {})", names.join(", "))
        })
}

/// A plain name (`flyway_schema_history`, `public.tmp`), not a pattern.
fn is_plain_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

impl RooqToml {
    /// Parses the text of a `rooq.toml` file.
    ///
    /// Only the structure is checked here; values are checked by [`apply`](Self::apply).
    ///
    /// # Errors
    ///
    /// A message starting with `rooq.toml:` for invalid TOML, an unknown key
    /// (the message names it) or a value of the wrong type.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::config::RooqToml;
    ///
    /// let cfg = RooqToml::parse("[target]\nmode = \"managed\"\n")?;
    /// assert_eq!(cfg.target.mode.as_deref(), Some("managed"));
    /// assert!(RooqToml::parse("[target]\nmood = \"managed\"\n").is_err());
    /// # Ok::<(), String>(())
    /// ```
    pub fn parse(text: &str) -> Result<RooqToml, String> {
        toml::from_str(text).map_err(|e| format!("rooq.toml: {e}"))
    }

    /// Reads and parses the file at `path`; `Ok(None)` when it doesn't exist.
    ///
    /// # Errors
    ///
    /// The file exists but can't be read, or [`parse`](Self::parse) fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::config::RooqToml;
    ///
    /// let missing = std::env::temp_dir().join("rooq-doc-no-such-dir/rooq.toml");
    /// assert!(RooqToml::load(&missing)?.is_none());
    /// # Ok::<(), String>(())
    /// ```
    pub fn load(path: &Path) -> Result<Option<RooqToml>, String> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The `[target] mode` as a [`CodegenMode`]; `Ok(None)` when it isn't set.
    ///
    /// # Errors
    ///
    /// A value other than `"scaffold"` or `"managed"`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::config::RooqToml;
    /// use rooq::schema::codegen::CodegenMode;
    ///
    /// let cfg = RooqToml::parse("[target]\nmode = \"scaffold\"\n")?;
    /// assert_eq!(cfg.mode()?, Some(CodegenMode::Scaffold));
    /// assert_eq!(RooqToml::default().mode()?, None);
    /// # Ok::<(), String>(())
    /// ```
    pub fn mode(&self) -> Result<Option<CodegenMode>, String> {
        Ok(match self.target.mode.as_deref() {
            None => None,
            Some("scaffold") => Some(CodegenMode::Scaffold),
            Some("managed") => Some(CodegenMode::Managed),
            Some(m) => return Err(format!("rooq.toml: target.mode = {m:?} (expected scaffold or managed)")),
        })
    }

    /// Applies the file's settings on top of `opts`.
    ///
    /// Settings present in the file replace the corresponding option; list
    /// settings (`include.schemas`, `include.exclude`, renames, overrides) are
    /// appended. `[target] output_dir` and `[source]` are not codegen options:
    /// the CLI reads them from the struct directly.
    ///
    /// # Errors
    ///
    /// A message naming the key for any invalid value: an unknown enumeration
    /// value (`fidelity = "most"`), an invalid `include.exclude` pattern, a
    /// `[[entities.relation]]` with both or neither of `fk` and `join_table`, a
    /// `[source]` with both `database_url` and `migrations`, an empty column
    /// list, and so on. `opts` may be partly updated when an error is returned.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::config::RooqToml;
    /// use rooq::schema::codegen::CodegenOptions;
    ///
    /// let cfg = RooqToml::parse("[entities]\nvalidation = \"garde\"\n")?;
    /// let mut opts = CodegenOptions::default();
    /// cfg.apply(&mut opts)?;
    /// assert!(opts.derives.contains(&"garde::Validate".to_string()));
    ///
    /// let bad = RooqToml::parse("[entities]\nfidelity = \"most\"\n")?;
    /// let err = bad.apply(&mut CodegenOptions::default()).unwrap_err();
    /// assert!(err.contains("expected full, runtime"));
    /// # Ok::<(), String>(())
    /// ```
    pub fn apply(&self, opts: &mut CodegenOptions) -> Result<(), String> {
        if let Some(s) = self.target.style.as_deref() {
            if s != "entities" {
                return Err(format!(
                    "rooq.toml: target.style = {s:?}: this generator writes entities only"
                ));
            }
        }
        if let Some(m) = &self.source.migrations {
            if let Some(f) = &m.migrator {
                f.parse::<rooq_migrate::files::Format>()
                    .map_err(|e| format!("rooq.toml: source.migrations.migrator: {e}"))?;
            }
            if self.source.database_url.is_some() {
                return Err("rooq.toml: [source] takes database_url or migrations, not both".into());
            }
        }
        if let Some(m) = self.mode()? {
            opts.mode = m;
        }
        if let Some(s) = &self.target.schema_struct {
            opts.schema_struct = s.clone();
        }
        opts.schemas.extend(self.include.schemas.iter().cloned());
        for e in &self.include.exclude {
            if is_plain_name(e) {
                opts.exclude.push(e.clone());
            } else {
                rooq_schema::codegen::check_pattern(e)
                    .map_err(|err| format!("rooq.toml: include.exclude {e:?}: {err}"))?;
                opts.exclude_patterns.push(e.clone());
            }
        }
        let e = &self.entities;
        if let Some(v) = e.struct_name.as_deref() {
            opts.struct_naming = one_of(
                "entities.struct_name",
                v,
                &[("singular_pascal", StructNaming::SingularPascal), ("pascal", StructNaming::Pascal)],
            )?;
        }
        if let Some(v) = e.const_name.as_deref() {
            opts.const_naming = one_of(
                "entities.const_name",
                v,
                &[("table_screaming", ConstNaming::TableScreaming), ("struct", ConstNaming::Struct)],
            )?;
        }
        if let Some(d) = &e.derives {
            opts.derives = d.clone();
        }
        if let Some(r) = e.relations.as_deref() {
            opts.relations = one_of(
                "entities.relations",
                r,
                &[
                    ("auto", RelationInference::Auto),
                    ("to_one_only", RelationInference::ToOneOnly),
                    ("off", RelationInference::Off),
                ],
            )?;
        }
        if let Some(b) = e.inverse_fields {
            opts.inverse_fields = b;
        }
        if let Some(v) = e.fidelity.as_deref() {
            opts.fidelity = one_of(
                "entities.fidelity",
                v,
                &[("full", Fidelity::Full), ("runtime", Fidelity::Runtime)],
            )?;
        }
        if let Some(v) = e.validation.as_deref() {
            opts.validation = one_of(
                "entities.validation",
                v,
                &[
                    ("none", Validation::None),
                    ("garde", Validation::Garde),
                    ("validator", Validation::Validator),
                ],
            )?;
            match opts.validation {
                Validation::Garde => opts.derives.push("garde::Validate".into()),
                Validation::Validator => opts.derives.push("validator::Validate".into()),
                Validation::None => {}
            }
        }
        if let Some(b) = e.typed_refs {
            opts.typed_refs = b;
        }
        if let Some(b) = e.doc_comments {
            opts.doc_comments = b;
        }
        opts.version_column = self.records.version_column.clone();
        for r in &e.rename {
            if let Some(s) = &r.struct_name {
                opts.renames.push((r.table.clone(), s.clone()));
            }
            if let Some(c) = &r.const_name {
                opts.const_names.push((r.table.clone(), c.clone()));
            }
            for (col, field) in &r.fields {
                opts.field_renames.push((format!("{}.{col}", r.table), field.clone()));
            }
            if r.struct_name.is_none() && r.const_name.is_none() && r.fields.is_empty() {
                return Err(format!("rooq.toml: [[entities.rename]] {} renames nothing (set struct, const or fields)", r.table));
            }
        }
        for r in &e.relation {
            if r.fk.is_some() == r.join_table.is_some() {
                return Err("rooq.toml: [[entities.relation]] needs exactly one of `fk` or `join_table`".into());
            }
            if r.join_table.is_some() && (r.to_one.is_some() || r.to_many.is_some() || r.orphan_removal.is_some()) {
                return Err("rooq.toml: [[entities.relation]] join_table takes owner, order_by, fetch and strategy".into());
            }
            if r.fk.is_some() && r.owner.is_some() {
                return Err("rooq.toml: [[entities.relation]] owner applies to a join_table".into());
            }
            if let Some(f) = r.fetch.as_deref() {
                one_of("entities.relation.fetch", f, &[("always", ()), ("explicit", ())])?;
            }
            if let Some(s) = r.strategy.as_deref() {
                one_of(
                    "entities.relation.strategy",
                    s,
                    &[("batch", ()), ("auto", ()), ("subquery", ()), ("join_aggregate", ())],
                )?;
            }
            opts.relation_overrides.push(RelationOverride {
                fk: r.fk.clone(),
                join_table: r.join_table.clone(),
                owner: r.owner.clone(),
                to_one: r.to_one.clone(),
                to_many: r.to_many.clone(),
                order_by: r.order_by.clone(),
                orphan_removal: r.orphan_removal,
                fetch: r.fetch.clone(),
                strategy: r.strategy.clone(),
            });
        }
        for x in &e.embeddable {
            if x.columns.is_empty() {
                return Err(format!("rooq.toml: [[entities.embeddable]] {} lists no columns", x.rust));
            }
            opts.embeddables.push(Embeddable {
                rust: x.rust.clone(),
                columns: x.columns.iter().map(|(a, b)| (a.clone(), b.clone())).collect(),
            });
        }
        for k in &e.synthetic_pk {
            if k.columns.is_empty() {
                return Err(format!("rooq.toml: [[entities.synthetic_pk]] {} lists no columns", k.table));
            }
            opts.synthetic_pks.push((k.table.clone(), k.columns.clone()));
        }
        for k in &e.synthetic_fk {
            if k.columns.is_empty() {
                return Err(format!("rooq.toml: [[entities.synthetic_fk]] {} lists no columns", k.table));
            }
            opts.synthetic_fks.push(SyntheticFk {
                table: k.table.clone(),
                columns: k.columns.clone(),
                references: k.references.clone(),
                ref_columns: k.ref_columns.clone(),
            });
        }
        for a in &e.attr {
            match (&a.table, &a.column) {
                (Some(t), None) => opts.table_attrs.push((t.clone(), a.attrs.clone())),
                (None, Some(c)) => opts.column_attrs.push((c.clone(), a.attrs.clone())),
                _ => return Err("rooq.toml: [[entities.attr]] needs exactly one of `table` or `column`".into()),
            }
        }
        for f in &self.types.force {
            opts.force_types.push((f.column.clone(), f.rust.clone()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_applies() {
        let cfg = RooqToml::parse(
            r#"
            [source]
            migrations = { path = "db/migrations", migrator = "flyway", pg_image = "postgres:19" }
            [target]
            mode = "managed"
            output_dir = "src/db"
            [include]
            exclude = ["^flyway_schema_history$", "public.tmp"]
            [entities]
            struct_name = "pascal"
            const_name = "table_screaming"
            derives = ["Debug"]
            relations = "to_one_only"
            fidelity = "runtime"
            validation = "garde"
            typed_refs = true
            [records]
            version_column = "version"
            [[entities.rename]]
            table = "public.tbl_usr"
            struct = "User"
            const = "USERS"
            fields = { usr_mail = "email" }
            [[entities.relation]]
            fk = "public.users.users_manager_id_fkey"
            to_one = "manager"
            to_many = "reports"
            fetch = "explicit"
            [[entities.relation]]
            join_table = "public.user_roles"
            owner = "public.roles"
            order_by = "code"
            [[entities.embeddable]]
            rust = "crate::model::Money"
            columns = { amount = "numeric(12,2)", currency = "varchar(3)" }
            [[entities.synthetic_pk]]
            table = "public.active_users_v"
            columns = ["id"]
            [[entities.synthetic_fk]]
            table = "public.active_users_v"
            columns = ["org_id"]
            references = "public.orgs"
            [[entities.attr]]
            column = "users.phone"
            attrs = ["pii"]
            [[types.force]]
            column = "products.specs"
            rust = "Json<Specs>"
            "#,
        )
        .unwrap();
        let mut o = CodegenOptions::default();
        cfg.apply(&mut o).unwrap();
        assert_eq!(o.mode, CodegenMode::Managed);
        assert_eq!(o.exclude, ["public.tmp"]);
        assert_eq!(o.exclude_patterns, ["^flyway_schema_history$"]);
        assert_eq!(o.struct_naming, StructNaming::Pascal);
        assert_eq!(o.const_naming, ConstNaming::TableScreaming);
        assert_eq!(o.derives, ["Debug", "garde::Validate"]);
        assert_eq!(o.fidelity, Fidelity::Runtime);
        assert_eq!(o.validation, Validation::Garde);
        assert!(o.typed_refs);
        assert_eq!(o.version_column.as_deref(), Some("version"));
        assert_eq!(o.renames, [("public.tbl_usr".to_string(), "User".to_string())]);
        assert_eq!(o.const_names, [("public.tbl_usr".to_string(), "USERS".to_string())]);
        assert_eq!(o.field_renames, [("public.tbl_usr.usr_mail".to_string(), "email".to_string())]);
        assert_eq!(o.relation_overrides.len(), 2);
        assert_eq!(o.relation_overrides[0].to_many.as_deref(), Some("reports"));
        assert_eq!(o.relation_overrides[1].owner.as_deref(), Some("public.roles"));
        assert_eq!(o.embeddables[0].columns.len(), 2);
        assert_eq!(o.synthetic_pks[0].1, ["id"]);
        assert_eq!(o.synthetic_fks[0].references, "public.orgs");
        assert_eq!(o.column_attrs[0].1, ["pii"]);
        assert_eq!(o.force_types[0].1, "Json<Specs>");
        assert_eq!(cfg.target.output_dir.as_deref(), Some("src/db"));
        assert_eq!(cfg.source.migrations.as_ref().unwrap().path, "db/migrations");
    }

    #[test]
    fn unknown_keys_and_bad_values_are_errors() {
        let e = RooqToml::parse("[entities]\ntyped_ref = true\n").unwrap_err();
        assert!(e.contains("typed_ref"), "{e}");
        let apply = |text: &str| {
            RooqToml::parse(text)
                .unwrap()
                .apply(&mut CodegenOptions::default())
                .unwrap_err()
        };
        assert!(apply("[target]\nstyle = \"tables\"\n").contains("entities only"));
        let e = apply("[entities]\nfidelity = \"most\"\n");
        assert!(e.contains("expected full, runtime"), "{e}");
        let e = apply("[include]\nexclude = [\"^tmp_(\"]\n");
        assert!(e.contains("include.exclude"), "{e}");
        let e = apply("[[entities.relation]]\nfk = \"a.b\"\njoin_table = \"c\"\n");
        assert!(e.contains("exactly one of"), "{e}");
        let e = apply("[[entities.relation]]\nfk = \"a.b\"\nfetch = \"lazy\"\n");
        assert!(e.contains("always, explicit"), "{e}");
        let e = apply("[source]\ndatabase_url = \"x\"\nmigrations = { path = \"m\" }\n");
        assert!(e.contains("not both"), "{e}");
        let e = apply("[source]\nmigrations = { path = \"m\", migrator = \"liquibase\" }\n");
        assert!(e.contains("migrator"), "{e}");
    }
}
