//! The schema model: plain data describing a PostgreSQL schema.
//!
//! A [`SchemaModel`] is produced either from entities
//! ([`SchemaDef::model`](crate::SchemaDef::model), through
//! [`ModelBuilder`](crate::ModelBuilder)) or from a live database's catalog
//! ([`introspect`](crate::introspect())). Both sides use the same types, so
//! the [diff engine](crate::diff()) and the [verifier](crate::verify()) can
//! compare them field by field, and the [DDL renderer](crate::ddl) can render
//! either.
//!
//! The types mirror PostgreSQL's objects: a model holds [`Table`]s with
//! [`Column`]s, [`Constraint`]s and [`Index`]es, user-defined types
//! ([`EnumType`], [`CompositeType`], [`DomainType`], [`RangeType`]),
//! [`View`]s, [`Function`]s, [`Publication`]s, [`Sequence`]s,
//! [`Collation`]s and [`Privilege`]s. Names are stored unquoted; SQL
//! fragments (types, defaults, expressions) are stored as SQL text. Fields
//! that only one side can know are documented as "catalog only" or "source
//! only".
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::schema::ConstraintKind;
//!
//! let model = AppSchema::model();
//! let books = model.table("public", "books").unwrap();
//!
//! let price = books.column("price").unwrap();
//! assert_eq!(price.ty, "numeric(10,2)");
//! assert!(price.not_null);
//! assert_eq!(price.default.as_deref(), Some("0"));
//!
//! let fk = books.constraint("books_author_id_fkey").unwrap();
//! assert!(matches!(&fk.kind, ConstraintKind::ForeignKey { ref_table, .. } if ref_table == "authors"));
//! ```

use rooq_exec::ident::{qualified, quote_ident};

/// A complete PostgreSQL schema: types, tables, views, functions and privileges.
///
/// Built from entities by [`SchemaDef::model`](crate::SchemaDef::model) or
/// read from a database by [`introspect`](crate::introspect()). The
/// `Default` value is an empty model (with `pg_version` 0), useful as the
/// starting point of a diff against an empty database.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// assert_eq!(model.pg_version, 18);
/// assert_eq!(model.enum_type("public", "book_status").unwrap().labels, ["draft", "published", "out_of_print"]);
/// assert_eq!(model.managed_tables().count(), 4);
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaModel {
    /// Target PostgreSQL major version (`pg_version` in `schema!`).
    pub pg_version: u32,
    /// Schemas besides `public`.
    pub schemas: Vec<String>,
    /// Extensions created with `CREATE EXTENSION IF NOT EXISTS`.
    pub extensions: Vec<String>,
    /// Enum types (`#[derive(PgEnum)]`).
    pub enums: Vec<EnumType>,
    /// Composite types (`#[derive(PgComposite)]`).
    pub composites: Vec<CompositeType>,
    /// Domain types (`#[derive(PgDomain)]`).
    pub domains: Vec<DomainType>,
    /// Range types (`#[derive(PgRange)]`).
    pub ranges: Vec<RangeType>,
    /// Tables, including join tables, companion tables and `external` ones.
    pub tables: Vec<Table>,
    /// Views and materialized views (`#[derive(View)]`).
    pub views: Vec<View>,
    /// Raw SQL from `schema!`, applied after the entities (functions, triggers, …).
    pub raw_sql: Vec<String>,
    /// Functions Rooq generates (history and change triggers) or reads from a catalog.
    pub functions: Vec<Function>,
    /// Logical replication publications.
    pub publications: Vec<Publication>,
    /// Collations declared with `collations = [...]` in `schema!`.
    pub collations: Vec<Collation>,
    /// Standalone sequences declared with `sequences = [...]` in `schema!`.
    pub sequences: Vec<Sequence>,
    /// Functions and procedures with their signatures (catalog only).
    ///
    /// Database-first code generation turns them into typed routine wrappers.
    pub routines: Vec<Routine>,
    /// Schema and sequence `USAGE` grants and `ALTER DEFAULT PRIVILEGES`.
    ///
    /// Sorted; the diff compares them exactly for the roles Rooq manages.
    pub privileges: Vec<Privilege>,
}

/// A function or procedure, as the catalog describes its signature.
///
/// Read by [`introspect`](crate::introspect()) only; entities never produce
/// routines. Database-first code generation renders a typed wrapper for each.
#[derive(Clone, Debug, PartialEq)]
pub struct Routine {
    /// The schema the routine lives in.
    pub schema: String,
    /// The routine's name.
    pub name: String,
    /// `CALL` instead of `SELECT`.
    pub procedure: bool,
    /// Input arguments `(name, type)` (`IN`, `INOUT`, `VARIADIC`); the name
    /// may be empty.
    pub args: Vec<(String, String)>,
    /// `RETURNS SETOF …` / `RETURNS TABLE`.
    pub returns_set: bool,
    /// The scalar result type (`void` for none); `None` when the result is
    /// a row of [`columns`](Self::columns).
    pub returns: Option<String>,
    /// `OUT` / `INOUT` / `TABLE` columns.
    pub columns: Vec<(String, String)>,
}

/// A privilege that is not a table grant: schema usage, sequence grants and default privileges.
///
/// Generated for the roles declared with `roles { … }` in `schema!`, so the
/// runtime and read-only roles can use the schema's objects. Table grants
/// are [`Grant`]s on their [`Table`].
///
/// # Examples
///
/// ```
/// use rooq::schema::model::Privilege;
///
/// let usage = Privilege::SchemaUsage { schema: "billing".into(), role: "app".into() };
/// assert_eq!(usage.role(), "app");
/// assert_eq!(usage.sql(false), "GRANT USAGE ON SCHEMA billing TO app;");
/// assert_eq!(usage.sql(true), "REVOKE USAGE ON SCHEMA billing FROM app;");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Privilege {
    /// `GRANT USAGE ON SCHEMA schema TO role`.
    SchemaUsage {
        /// The schema.
        schema: String,
        /// The grantee.
        role: String,
    },
    /// `GRANT privilege ON SEQUENCE schema.sequence TO role`.
    Sequence {
        /// The sequence's schema.
        schema: String,
        /// The sequence's name.
        sequence: String,
        /// The privilege, such as `USAGE` or `SELECT`.
        privilege: String,
        /// The grantee.
        role: String,
    },
    /// `ALTER DEFAULT PRIVILEGES FOR ROLE owner IN SCHEMA schema GRANT
    /// privilege ON objects TO role`.
    Default {
        /// The role whose future objects receive the privilege.
        owner: String,
        /// The schema the future objects are created in.
        schema: String,
        /// `TABLES` or `SEQUENCES`.
        objects: String,
        /// The privilege, such as `SELECT` or `USAGE`.
        privilege: String,
        /// The grantee.
        role: String,
    },
}

impl Privilege {
    /// Returns the grantee.
    pub fn role(&self) -> &str {
        match self {
            Privilege::SchemaUsage { role, .. }
            | Privilege::Sequence { role, .. }
            | Privilege::Default { role, .. } => role,
        }
    }

    /// Renders the `GRANT …;` statement, or the matching `REVOKE …;` when `revoke` is set.
    ///
    /// Identifiers are quoted only when they need it.
    pub fn sql(&self, revoke: bool) -> String {
        let (verb, prep) = if revoke { ("REVOKE", "FROM") } else { ("GRANT", "TO") };
        let r = |role: &str| quote_ident(role);
        match self {
            Privilege::SchemaUsage { schema, role } => {
                format!("{verb} USAGE ON SCHEMA {} {prep} {};", quote_ident(schema), r(role))
            }
            Privilege::Sequence {
                schema,
                sequence,
                privilege,
                role,
            } => format!(
                "{verb} {privilege} ON SEQUENCE {} {prep} {};",
                qualified(schema, sequence),
                r(role)
            ),
            Privilege::Default {
                owner,
                schema,
                objects,
                privilege,
                role,
            } => format!(
                "ALTER DEFAULT PRIVILEGES FOR ROLE {} IN SCHEMA {} {verb} {privilege} ON {objects} {prep} {};",
                quote_ident(owner),
                quote_ident(schema),
                r(role)
            ),
        }
    }
}

/// A collation: `CREATE COLLATION schema.name (provider = …, locale = …, deterministic = …)`.
///
/// Declared with `collations = [...]` in `schema!`. A nondeterministic ICU
/// collation gives case- or accent-insensitive comparisons.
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
/// assert_eq!(ci.qualified_name(), "public.case_insensitive");
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Collation {
    /// The schema the collation lives in.
    pub schema: String,
    /// The collation's name.
    pub name: String,
    /// `icu`, `libc` or `builtin`.
    pub provider: String,
    /// The locale, such as `und-u-ks-level2` for ICU.
    pub locale: String,
    /// `false` for a nondeterministic collation (strings that compare equal may differ in bytes).
    pub deterministic: bool,
}

impl Collation {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        rooq_exec::ident::qualified(&self.schema, &self.name)
    }
}

/// A standalone sequence: a `CREATE SEQUENCE` not owned by a column.
///
/// Declared with `sequences = [...]` in `schema!`. Identity and serial
/// sequences belong to their tables and are not modeled here.
///
/// # Examples
///
/// ```
/// use rooq::schema::Sequence;
///
/// let mut seq = Sequence::new("public", "order_number_seq");
/// assert_eq!(seq.start_value(), 1);
/// seq.start = Some(10_000);
/// assert_eq!(seq.start_value(), 10_000);
/// assert_eq!(seq.qualified_name(), "public.order_number_seq");
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Sequence {
    /// The schema the sequence lives in.
    pub schema: String,
    /// The sequence's name.
    pub name: String,
    /// `START WITH`; `None` is PostgreSQL's default (see [`start_value`](Self::start_value)).
    pub start: Option<i64>,
    /// `INCREMENT BY`; negative for a descending sequence.
    pub increment: i64,
    /// `MINVALUE`; `None` is the default for the direction.
    pub min: Option<i64>,
    /// `MAXVALUE`; `None` is the default for the direction.
    pub max: Option<i64>,
    /// `CYCLE`: wrap around instead of failing at the limit.
    pub cycle: bool,
    /// `CACHE`: values preallocated per session.
    pub cache: i64,
}

impl Sequence {
    /// Creates an ascending sequence with PostgreSQL's defaults: increment 1, cache 1, no cycle.
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Sequence {
            schema: schema.into(),
            name: name.into(),
            start: None,
            increment: 1,
            min: None,
            max: None,
            cycle: false,
            cache: 1,
        }
    }

    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        rooq_exec::ident::qualified(&self.schema, &self.name)
    }

    /// Returns the effective start value.
    ///
    /// That is [`start`](Self::start) when set, otherwise PostgreSQL's
    /// default: `min` (or 1) going up, `max` (or -1) going down.
    pub fn start_value(&self) -> i64 {
        self.start.unwrap_or(if self.increment > 0 {
            self.min.unwrap_or(1)
        } else {
            self.max.unwrap_or(-1)
        })
    }
}

impl Table {
    /// Returns whether the table is tuned for HOT updates.
    ///
    /// A table is HOT-tuned when its `fillfactor` storage parameter is below
    /// 100, as the `update_heavy` and `queue` profiles set it.
    pub fn hot_tuned(&self) -> bool {
        self.storage_params
            .iter()
            .any(|(k, v)| k == "fillfactor" && v.parse::<u32>().is_ok_and(|f| f < 100))
    }

    /// Returns the frequently updated columns that index `i` covers on a HOT-tuned table.
    ///
    /// An update that changes an indexed column can't be a HOT update, so
    /// such an index defeats the table's tuning; the `index-blocks-hot` lint
    /// reports it. Empty when the table is not [HOT-tuned](Self::hot_tuned),
    /// and for BRIN indexes on PostgreSQL 16 and later, which don't block HOT.
    pub fn index_blocks_hot(&self, i: &Index, pg_version: u32) -> Vec<String> {
        if !self.hot_tuned() || (pg_version >= 16 && i.method.as_deref() == Some("brin")) {
            return Vec::new();
        }
        self.hot_columns
            .iter()
            .filter(|c| {
                i.columns.iter().any(|x| x == *c)
                    || i.include.iter().any(|x| x == *c)
                    || i.expr.as_deref().is_some_and(|e| e.contains(c.as_str()))
                    || i.where_.as_deref().is_some_and(|e| e.contains(c.as_str()))
            })
            .cloned()
            .collect()
    }
}

impl SchemaModel {
    /// Finds a table by schema and name.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// let model = AppSchema::model();
    /// assert!(model.table("public", "book_genres").is_some());
    /// assert!(model.table("public", "missing").is_none());
    /// ```
    pub fn table(&self, schema: &str, name: &str) -> Option<&Table> {
        self.tables
            .iter()
            .find(|t| t.schema == schema && t.name == name)
    }

    /// Finds a table by schema and name, for modification.
    pub fn table_mut(&mut self, schema: &str, name: &str) -> Option<&mut Table> {
        self.tables
            .iter_mut()
            .find(|t| t.schema == schema && t.name == name)
    }

    /// Finds an enum type by schema and name.
    pub fn enum_type(&self, schema: &str, name: &str) -> Option<&EnumType> {
        self.enums
            .iter()
            .find(|e| e.schema == schema && e.name == name)
    }

    /// Finds a composite type by schema and name.
    pub fn composite(&self, schema: &str, name: &str) -> Option<&CompositeType> {
        self.composites
            .iter()
            .find(|e| e.schema == schema && e.name == name)
    }

    /// Finds a domain type by schema and name.
    pub fn domain(&self, schema: &str, name: &str) -> Option<&DomainType> {
        self.domains
            .iter()
            .find(|e| e.schema == schema && e.name == name)
    }

    /// Finds a range type by schema and name.
    pub fn range(&self, schema: &str, name: &str) -> Option<&RangeType> {
        self.ranges
            .iter()
            .find(|e| e.schema == schema && e.name == name)
    }

    /// Finds a view or materialized view by schema and name.
    pub fn view(&self, schema: &str, name: &str) -> Option<&View> {
        self.views
            .iter()
            .find(|v| v.schema == schema && v.name == name)
    }

    /// Finds a function by schema, name and identity arguments.
    ///
    /// Overloads share a name and differ by arguments; `args` is in the form
    /// `pg_get_function_identity_arguments()` gives (`""` for none).
    pub fn function(&self, schema: &str, name: &str, args: &str) -> Option<&Function> {
        self.functions
            .iter()
            .find(|f| f.schema == schema && f.name == name && f.args == args)
    }

    /// Finds a publication by name.
    pub fn publication(&self, name: &str) -> Option<&Publication> {
        self.publications.iter().find(|p| p.name == name)
    }

    /// Returns the foreign servers named by foreign tables, sorted and deduplicated.
    ///
    /// Shadow databases create placeholder servers for them so the DDL runs.
    pub fn referenced_servers(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .tables
            .iter()
            .filter_map(|t| t.foreign.as_ref().map(|f| f.server.clone()))
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Returns the roles named by table grants and policies, sorted, without `public`.
    ///
    /// They must exist before the DDL runs; Rooq never creates roles itself.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// // The example schema declares no roles.
    /// assert!(AppSchema::model().referenced_roles().is_empty());
    /// ```
    pub fn referenced_roles(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for t in &self.tables {
            let roles = t
                .grants
                .iter()
                .map(|g| &g.role)
                .chain(t.policies.iter().flat_map(|p| p.roles.iter()));
            for r in roles {
                if r != "public" && !out.contains(r) {
                    out.push(r.clone());
                }
            }
        }
        out.sort();
        out
    }

    /// Returns the tables Rooq migrates: every table not marked `external`.
    pub fn managed_tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.iter().filter(|t| !t.external)
    }
}

/// An enum type: `CREATE TYPE name AS ENUM ('label', …)`.
///
/// Produced by `#[derive(PgEnum)]` or read from a catalog. The diff adds new
/// labels with `ALTER TYPE … ADD VALUE` and renames labels listed in
/// [`renamed_labels`](Self::renamed_labels).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let status = model.enum_type("public", "book_status").unwrap();
/// assert_eq!(status.qualified_name(), "public.book_status");
/// assert_eq!(
///     rooq::schema::ddl::create_enum(status),
///     "CREATE TYPE public.book_status AS ENUM ('draft', 'published', 'out_of_print');"
/// );
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct EnumType {
    /// The schema the type lives in.
    pub schema: String,
    /// The type's name.
    pub name: String,
    /// The labels in sort order.
    pub labels: Vec<String>,
    /// The previous name, when the type was renamed (source only).
    pub renamed_from: Option<String>,
    /// `(old, new)` label renames (source only).
    pub renamed_labels: Vec<(String, String)>,
}

impl EnumType {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }
}

/// A composite type: `CREATE TYPE name AS (attr type, …)`.
///
/// Produced by `#[derive(PgComposite)]` or read from a catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct CompositeType {
    /// The schema the type lives in.
    pub schema: String,
    /// The type's name.
    pub name: String,
    /// `(attribute, type)` in order.
    pub attributes: Vec<(String, String)>,
}

impl CompositeType {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }
}

/// A domain type: `CREATE DOMAIN name AS base [COLLATE …] [DEFAULT …] [NOT NULL] [CONSTRAINT … CHECK (…)]`.
///
/// Produced by `#[derive(PgDomain)]` or read from a catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct DomainType {
    /// The schema the type lives in.
    pub schema: String,
    /// The type's name.
    pub name: String,
    /// The underlying type, as SQL (`text`, `numeric(12,2)`).
    pub base: String,
    /// `NOT NULL`.
    pub not_null: bool,
    /// `DEFAULT` expression, as SQL.
    pub default: Option<String>,
    /// `COLLATE` collation name.
    pub collation: Option<String>,
    /// `(constraint name, CHECK expression)`.
    pub checks: Vec<(String, String)>,
}

impl DomainType {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }
}

/// A range type: `CREATE TYPE name AS RANGE (SUBTYPE = …, MULTIRANGE_TYPE_NAME = …)`.
///
/// Produced by `#[derive(PgRange)]` or read from a catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct RangeType {
    /// The schema the type lives in.
    pub schema: String,
    /// The type's name.
    pub name: String,
    /// The element type, as SQL.
    pub subtype: String,
    /// `MULTIRANGE_TYPE_NAME`; `None` uses PostgreSQL's default name.
    pub multirange: Option<String>,
}

impl RangeType {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }
}

/// A view or materialized view: `CREATE [MATERIALIZED] VIEW name AS …`.
///
/// Produced by `#[derive(View)]` entities listed in `views = [...]`, or read
/// from a catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// The schema the view lives in.
    pub schema: String,
    /// The view's name.
    pub name: String,
    /// The query: source SQL (entities) or `pg_get_viewdef()` output (catalog).
    pub sql: String,
    /// `MATERIALIZED VIEW` rather than `VIEW`.
    pub materialized: bool,
    /// `(column, type)` as the struct declares them or the catalog reports them.
    pub columns: Vec<(String, String)>,
    /// Indexes (materialized views only).
    pub indexes: Vec<Index>,
    /// `COMMENT ON VIEW`, from the struct's doc comment.
    pub comment: Option<String>,
    /// Not created or migrated by Rooq (`#[rooq(external)]`).
    pub external: bool,
    /// Columns known never to be NULL (catalog only).
    ///
    /// These are plain references to `NOT NULL` base-table columns in a view
    /// without outer joins; code generation maps them to non-`Option` fields.
    pub not_null: Vec<String>,
}

impl View {
    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }

    /// Returns a column-less [`Table`] with this view's name and indexes.
    ///
    /// The index renderers take a table; this lets them render a
    /// materialized view's indexes.
    pub fn as_table(&self) -> Table {
        let mut t = Table::new(&self.schema, &self.name);
        t.indexes = self.indexes.clone();
        t
    }
}

/// An extended statistics object: `CREATE STATISTICS name (kinds) ON columns FROM table`.
///
/// Declared with `#[rooq(statistics(…))]` on an entity; it gives the planner
/// cross-column correlation estimates.
#[derive(Clone, Debug, PartialEq)]
pub struct Statistics {
    /// The statistics object's name.
    pub name: String,
    /// `ndistinct`, `dependencies` and/or `mcv`; empty means all kinds.
    pub kinds: Vec<String>,
    /// The columns covered.
    pub columns: Vec<String>,
    /// Expressions covered, as SQL.
    pub exprs: Vec<String>,
    /// `pg_get_statisticsobjdef()` output when read from a catalog.
    pub definition: Option<String>,
}

/// A partition created with its partitioned table: `CREATE TABLE name PARTITION OF … FOR VALUES …`.
#[derive(Clone, Debug, PartialEq)]
pub struct Partition {
    /// The partition's table name (in the parent's schema).
    pub name: String,
    /// `FOR VALUES …` or `DEFAULT`.
    pub bound: String,
}

/// A row-level security policy: `CREATE POLICY name ON table …`.
///
/// Declared with `#[rooq(policy(…))]` or generated by tenancy.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    /// The policy's name, unique per table.
    pub name: String,
    /// `ALL`, `SELECT`, `INSERT`, `UPDATE` or `DELETE`.
    pub command: String,
    /// The roles it applies to, sorted; `public` when empty in the source.
    pub roles: Vec<String>,
    /// `USING (…)`: which existing rows are visible, as SQL.
    pub using: Option<String>,
    /// `WITH CHECK (…)`: which new rows may be written, as SQL.
    pub with_check: Option<String>,
    /// `AS PERMISSIVE` (`true`) or `AS RESTRICTIVE` (`false`).
    pub permissive: bool,
}

/// A function Rooq manages, such as a history or change-capture trigger function.
///
/// The diff compares functions by [`definition`](Self::definition) and
/// replaces a changed one with `CREATE OR REPLACE FUNCTION`.
///
/// # Examples
///
/// ```
/// use rooq::schema::Function;
///
/// let f = Function {
///     schema: "public".into(),
///     name: "touch".into(),
///     args: "".into(),
///     definition: "CREATE OR REPLACE FUNCTION public.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$".into(),
/// };
/// assert_eq!(f.signature(), "public.touch()");
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Function {
    /// The schema the function lives in.
    pub schema: String,
    /// The function's name.
    pub name: String,
    /// Identity arguments, as `pg_get_function_identity_arguments()` gives them.
    pub args: String,
    /// A complete `CREATE OR REPLACE FUNCTION` statement (`pg_get_functiondef()` from a catalog).
    pub definition: String,
}

impl Function {
    /// Returns `schema.name(args)`, the form `DROP FUNCTION` takes.
    pub fn signature(&self) -> String {
        format!("{}({})", qualified(&self.schema, &self.name), self.args)
    }
}

/// A trigger on a table, compared by its `CREATE TRIGGER` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    /// The trigger's name, unique per table.
    pub name: String,
    /// A `CREATE TRIGGER` statement (`pg_get_triggerdef()` from a catalog).
    pub definition: String,
}

/// A logical replication publication: `CREATE PUBLICATION name FOR TABLE …`.
///
/// Declared with `publications = [...]` in `schema!`.
#[derive(Clone, Debug, PartialEq)]
pub struct Publication {
    /// The publication's name.
    pub name: String,
    /// The published tables, sorted by schema and table.
    pub tables: Vec<PublicationTable>,
}

/// One table of a [`Publication`], with an optional column list and row filter.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationTable {
    /// The table's schema.
    pub schema: String,
    /// The table's name.
    pub table: String,
    /// Column list (PG15+); empty means every column.
    pub columns: Vec<String>,
    /// Row filter (PG15+).
    pub where_: Option<String>,
}

/// A table privilege: `GRANT privilege [(columns)] ON table TO role`.
///
/// Generated for the roles declared with `roles { … }` in `schema!`, or
/// declared on the entity itself.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grant {
    /// `SELECT`, `INSERT`, `UPDATE`, `DELETE`, …
    pub privilege: String,
    /// The grantee.
    pub role: String,
    /// Column list for a column-level grant; empty for the whole table.
    pub columns: Vec<String>,
}

/// A table with its columns, constraints, indexes and table-level settings.
///
/// Each entity produces one table, plus join tables for many-to-many
/// relations and companion tables (history, archive, dead-letter) when the
/// entity asks for them.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
///
/// assert_eq!(books.qualified_name(), "public.books");
/// assert_eq!(books.comment.as_deref(), Some("`books`: belongs to an author (nullable FK), has genres through `book_genres`."));
/// assert_eq!(books.references(), [("public".to_string(), "authors".to_string())]);
/// assert!(books.index("books_author_id_idx").is_some());
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// The schema the table lives in.
    pub schema: String,
    /// The table's name.
    pub name: String,
    /// `COMMENT ON TABLE`, from the entity's doc comment.
    pub comment: Option<String>,
    /// Columns in declaration order.
    pub columns: Vec<Column>,
    /// Primary key, unique, check, exclusion and foreign-key constraints.
    pub constraints: Vec<Constraint>,
    /// Indexes, excluding those that back constraints.
    pub indexes: Vec<Index>,
    /// The previous name, when the table was renamed (source only).
    pub renamed_from: Option<String>,
    /// Not created or migrated by Rooq (`#[rooq(external)]`).
    pub external: bool,
    /// Extended statistics objects.
    pub statistics: Vec<Statistics>,
    /// The text after `PARTITION BY`, such as `RANGE (created_at)`.
    pub partition_by: Option<String>,
    /// Partitions created with the table.
    pub partitions: Vec<Partition>,
    /// `ENABLE ROW LEVEL SECURITY`.
    pub rls: bool,
    /// `FORCE ROW LEVEL SECURITY`: policies apply to the table owner too.
    pub rls_force: bool,
    /// Row-level security policies.
    pub policies: Vec<Policy>,
    /// `CREATE UNLOGGED TABLE`.
    pub unlogged: bool,
    /// `WITH (…)` storage parameters, sorted by name.
    pub storage_params: Vec<(String, String)>,
    /// Table privileges, sorted.
    pub grants: Vec<Grant>,
    /// Triggers, sorted by name; internal (FK) triggers are not included.
    pub triggers: Vec<Trigger>,
    /// `REPLICA IDENTITY …`: `FULL`, `NOTHING` or `USING INDEX name`; `None` is the default.
    pub replica_identity: Option<String>,
    /// Whether partitions are created at runtime by `maintain_partitions`.
    ///
    /// The diff then ignores the partition list once the table exists.
    pub managed_partitions: bool,
    /// Server and options of a foreign table (`CREATE FOREIGN TABLE … SERVER … OPTIONS (…)`).
    pub foreign: Option<ForeignTable>,
    /// Columns every update writes (version and update-timestamp columns).
    ///
    /// Known only for models built from entities; the HOT lints use it.
    pub hot_columns: Vec<String>,
}

/// A foreign table's server and options.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignTable {
    /// The foreign server's name.
    pub server: String,
    /// `OPTIONS (…)`, sorted by name.
    pub options: Vec<(String, String)>,
}

impl Table {
    /// Creates an empty table with default settings.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::{Column, Table};
    ///
    /// let mut t = Table::new("public", "tags");
    /// t.columns.push(Column::new("name", "text", true));
    /// assert_eq!(
    ///     rooq::schema::ddl::create_table(&t, true),
    ///     "CREATE TABLE public.tags (\n    name text NOT NULL\n);"
    /// );
    /// ```
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Table {
            schema: schema.into(),
            name: name.into(),
            comment: None,
            columns: Vec::new(),
            constraints: Vec::new(),
            indexes: Vec::new(),
            renamed_from: None,
            external: false,
            statistics: Vec::new(),
            partition_by: None,
            partitions: Vec::new(),
            rls: false,
            rls_force: false,
            policies: Vec::new(),
            unlogged: false,
            storage_params: Vec::new(),
            grants: Vec::new(),
            triggers: Vec::new(),
            replica_identity: None,
            managed_partitions: false,
            foreign: None,
            hot_columns: Vec::new(),
        }
    }

    /// Finds a policy by name.
    pub fn policy(&self, name: &str) -> Option<&Policy> {
        self.policies.iter().find(|p| p.name == name)
    }

    /// Finds an extended statistics object by name.
    pub fn statistics_object(&self, name: &str) -> Option<&Statistics> {
        self.statistics.iter().find(|s| s.name == name)
    }

    /// Returns `schema.name`, each part quoted only when needed.
    pub fn qualified_name(&self) -> String {
        qualified(&self.schema, &self.name)
    }

    /// Finds a column by name.
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// Finds a constraint by name.
    pub fn constraint(&self, name: &str) -> Option<&Constraint> {
        self.constraints.iter().find(|c| c.name == name)
    }

    /// Finds an index by name.
    pub fn index(&self, name: &str) -> Option<&Index> {
        self.indexes.iter().find(|i| i.name == name)
    }

    /// Returns the `(schema, table)` pairs this table's foreign keys point at, excluding itself.
    ///
    /// Each table appears once, in constraint order.
    pub fn references(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for c in &self.constraints {
            if let ConstraintKind::ForeignKey {
                ref_schema,
                ref_table,
                ..
            } = &c.kind
            {
                let key = (ref_schema.clone(), ref_table.clone());
                if (ref_schema != &self.schema || ref_table != &self.name) && !out.contains(&key) {
                    out.push(key);
                }
            }
        }
        out
    }
}

/// A table column: name, type, nullability, default and column-level settings.
///
/// # Examples
///
/// ```
/// use rooq::schema::Column;
///
/// let mut c = Column::new("price", "numeric(10,2)", true);
/// c.default = Some("0".into());
/// assert_eq!(rooq::schema::ddl::column_body(&c), "numeric(10,2) NOT NULL DEFAULT 0");
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// The column's name.
    pub name: String,
    /// SQL type as rendered in DDL; from a catalog this is `format_type()` output.
    pub ty: String,
    /// `NOT NULL`.
    pub not_null: bool,
    /// `DEFAULT` expression, as SQL.
    pub default: Option<String>,
    /// `GENERATED … AS IDENTITY`.
    pub identity: Option<Identity>,
    /// `GENERATED ALWAYS AS (…)`.
    pub generated: Option<Generated>,
    /// `COLLATE` collation name.
    pub collation: Option<String>,
    /// `COMMENT ON COLUMN`, from the field's doc comment.
    pub comment: Option<String>,
    /// The previous name, when the column was renamed (source only).
    pub renamed_from: Option<String>,
    /// Value for existing rows when the column is added `NOT NULL` (source only).
    pub backfill: Option<String>,
    /// The name of the `NOT NULL` constraint, when it is not the default (PG18+).
    pub not_null_name: Option<String>,
    /// `not_null(not_valid)`: an unvalidated `NOT NULL` constraint is acceptable (source only).
    pub not_null_not_valid: bool,
    /// `NOT NULL NO INHERIT` (PG18+).
    pub not_null_no_inherit: bool,
    /// `false` for a `NOT NULL … NOT VALID` constraint read from a catalog (PG18+).
    pub not_null_validated: bool,
    /// `STORAGE` when it differs from the type's default (upper case).
    pub storage: Option<String>,
    /// `pglz` / `lz4`; `None` is the server default.
    pub compression: Option<String>,
    /// `SET STATISTICS` target; `None` is the server default.
    pub statistics: Option<i32>,
    /// Attribute options (`n_distinct`), sorted.
    pub options: Vec<(String, String)>,
    /// `(provider, label)` of `SECURITY LABEL FOR provider … IS label`, sorted by provider.
    pub security_labels: Vec<(String, String)>,
    /// `using = "SQL"`: conversion for a type change (source only).
    pub using: Option<String>,
    /// Foreign-table column options, sorted (`column_name 'x'`).
    pub fdw_options: Vec<(String, String)>,
}

impl Column {
    /// Creates a column with a name, an SQL type and nullability; everything else is unset.
    pub fn new(name: impl Into<String>, ty: impl Into<String>, not_null: bool) -> Self {
        Column {
            name: name.into(),
            ty: ty.into(),
            not_null,
            default: None,
            identity: None,
            generated: None,
            collation: None,
            comment: None,
            renamed_from: None,
            backfill: None,
            not_null_name: None,
            not_null_not_valid: false,
            not_null_no_inherit: false,
            not_null_validated: true,
            storage: None,
            compression: None,
            statistics: None,
            options: Vec::new(),
            security_labels: Vec::new(),
            using: None,
            fdw_options: Vec::new(),
        }
    }

    /// Returns the column name as an identifier, quoted only when needed.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Column;
    ///
    /// assert_eq!(Column::new("title", "text", true).quoted(), "title");
    /// assert_eq!(Column::new("order", "int", true).quoted(), "\"order\"");
    /// ```
    pub fn quoted(&self) -> String {
        quote_ident(&self.name)
    }
}

/// An identity column's settings: `GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY (…)`.
///
/// `None` options use PostgreSQL's defaults.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Identity {
    /// `ALWAYS` (`true`) or `BY DEFAULT` (`false`).
    pub always: bool,
    /// `START WITH`.
    pub start: Option<i64>,
    /// `INCREMENT BY`.
    pub increment: Option<i64>,
    /// `MINVALUE`.
    pub min_value: Option<i64>,
    /// `MAXVALUE`.
    pub max_value: Option<i64>,
    /// `CACHE`.
    pub cache: Option<i64>,
    /// `CYCLE`.
    pub cycle: bool,
    /// `SEQUENCE NAME` when it differs from `<table>_<column>_seq`.
    pub sequence_name: Option<String>,
}

/// A generated column's expression: `GENERATED ALWAYS AS (expr) { STORED | VIRTUAL }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generated {
    /// The expression, as SQL.
    pub expr: String,
    /// `STORED` (`true`) or `VIRTUAL` (`false`, PG18+).
    pub stored: bool,
}

/// A table constraint: a named [`ConstraintKind`] plus its deferral and validation settings.
///
/// Constraint names are always explicit; entities get PostgreSQL's
/// default names (`books_pkey`, `books_isbn_key`, `books_author_id_fkey`).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let check = books.constraint("books_price_non_negative").unwrap();
/// assert_eq!(
///     rooq::schema::ddl::constraint_clause(check, false),
///     "CONSTRAINT books_price_non_negative CHECK (price >= 0)"
/// );
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Constraint {
    /// The constraint's name, unique per table.
    pub name: String,
    /// What the constraint enforces.
    pub kind: ConstraintKind,
    /// `DEFERRABLE`.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`.
    pub initially_deferred: bool,
    /// `false` for a `NOT VALID` constraint read from a catalog.
    pub validated: bool,
    /// The constraint may stay `NOT VALID` (source only).
    pub not_valid: bool,
    /// `NOT ENFORCED` (PG18+).
    pub not_enforced: bool,
    /// `NO INHERIT` (check constraints).
    pub no_inherit: bool,
    /// PRIMARY KEY / UNIQUE index parameters: `WITH (…)`.
    pub with_: Option<String>,
    /// `USING INDEX TABLESPACE …`.
    pub tablespace: Option<String>,
    /// `pg_get_constraintdef()` output when read from a catalog.
    pub definition: Option<String>,
}

/// The kind of a [`Constraint`] and its kind-specific details.
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintKind {
    /// `PRIMARY KEY (columns) [INCLUDE (…)]`.
    PrimaryKey {
        /// The key columns.
        columns: Vec<String>,
        /// `INCLUDE` columns.
        include: Vec<String>,
        /// `WITHOUT OVERLAPS` on the last column (temporal key, PG18+).
        without_overlaps: bool,
    },
    /// `UNIQUE [NULLS NOT DISTINCT] (columns) [INCLUDE (…)]`.
    Unique {
        /// The key columns.
        columns: Vec<String>,
        /// `NULLS NOT DISTINCT`: NULLs conflict with each other.
        nulls_not_distinct: bool,
        /// `INCLUDE` columns.
        include: Vec<String>,
        /// `WITHOUT OVERLAPS` on the last column (temporal key, PG18+).
        without_overlaps: bool,
    },
    /// `CHECK (expr)`.
    Check {
        /// The expression, as SQL.
        expr: String,
    },
    /// `FOREIGN KEY (columns) REFERENCES ref_schema.ref_table (ref_columns) …`.
    ForeignKey {
        /// The referencing columns.
        columns: Vec<String>,
        /// The referenced table's schema.
        ref_schema: String,
        /// The referenced table.
        ref_table: String,
        /// The referenced columns.
        ref_columns: Vec<String>,
        /// `ON DELETE` action (`CASCADE`, `SET NULL`, …); `None` is `NO ACTION`.
        on_delete: Option<String>,
        /// `ON UPDATE` action; `None` is `NO ACTION`.
        on_update: Option<String>,
        /// `MATCH FULL`.
        match_full: bool,
        /// Columns of `ON DELETE SET NULL (…)` / `SET DEFAULT (…)`; empty for all.
        on_delete_columns: Vec<String>,
        /// `PERIOD` on the last column (temporal foreign key, PG18+).
        period: bool,
    },
    /// `EXCLUDE …`: the body after `EXCLUDE` as declared; catalogs compare by definition.
    Exclusion {
        /// The text after `EXCLUDE`, such as `USING gist (room WITH =, during WITH &&)`.
        body: String,
    },
}

impl ConstraintKind {
    /// Returns a human-readable name of the kind, such as `"foreign key"`, for messages.
    pub fn label(&self) -> &'static str {
        match self {
            ConstraintKind::PrimaryKey { .. } => "primary key",
            ConstraintKind::Unique { .. } => "unique constraint",
            ConstraintKind::Check { .. } => "check constraint",
            ConstraintKind::ForeignKey { .. } => "foreign key",
            ConstraintKind::Exclusion { .. } => "exclusion constraint",
        }
    }

    /// Returns the kind's position within `CREATE TABLE`: primary key, unique, check, exclusion, foreign key.
    pub fn order(&self) -> u8 {
        match self {
            ConstraintKind::PrimaryKey { .. } => 0,
            ConstraintKind::Unique { .. } => 1,
            ConstraintKind::Check { .. } => 2,
            ConstraintKind::Exclusion { .. } => 3,
            ConstraintKind::ForeignKey { .. } => 4,
        }
    }
}

/// An index: `CREATE [UNIQUE] INDEX name ON table [USING method] (…) …`.
///
/// Indexes that back primary key and unique constraints are part of the
/// [`Constraint`], not listed here.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// let books = model.table("public", "books").unwrap();
/// let idx = books.index("books_author_id_idx").unwrap();
/// assert_eq!(idx.columns, ["author_id"]);
/// assert!(!idx.unique);
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    /// The index's name, unique per schema.
    pub name: String,
    /// `UNIQUE`.
    pub unique: bool,
    /// `USING` method (`gin`, `gist`, `brin`, …); `None` is `btree`.
    pub method: Option<String>,
    /// Key columns, in order.
    pub columns: Vec<String>,
    /// A key expression instead of columns, as SQL.
    pub expr: Option<String>,
    /// Partial-index predicate (`WHERE …`), as SQL.
    pub where_: Option<String>,
    /// `INCLUDE` columns.
    pub include: Vec<String>,
    /// `NULLS NOT DISTINCT` (unique indexes).
    pub nulls_not_distinct: bool,
    /// Operator class applied to the keys (`gin_trgm_ops`).
    pub opclass: Option<String>,
    /// `WITH (…)` storage parameters, as SQL.
    pub with_: Option<String>,
    /// `TABLESPACE`.
    pub tablespace: Option<String>,
    /// `pg_get_indexdef()` output when read from a catalog.
    pub definition: Option<String>,
}
