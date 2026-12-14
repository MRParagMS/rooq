//! The diff engine: the SQL statements that turn one schema model into another.
//!
//! [`diff(current, desired, src, opts)`](diff()) produces a [`Plan`]: the
//! statements that turn `current` into `desired`, ordered so that each one
//! can run (types before the tables that use them, tables before foreign keys,
//! drops of dependent views before the tables they read, destructive steps
//! last). In the migration pipeline both models come from shadow-database
//! introspection; `src` is the entity model, consulted for readable source
//! text (defaults, checks, type names), backfills and rename hints.
//!
//! Changes use lock-friendly recipes where PostgreSQL allows them: indexes on
//! existing tables are built `CONCURRENTLY` (in [`Plan::concurrent`]), `NOT
//! NULL` is added through a `NOT VALID` check, and binary-coercible type
//! changes avoid a table rewrite. Destructive statements (drops) are emitted
//! commented out unless [`DiffOptions::allow_destructive`] is set, and steps
//! that deserve a reviewer's attention carry a [`Lint`].
//!
//! Renames are never guessed: a dropped table plus a new one is a drop and a
//! create. Declare `renamed_from` on the entity, then turn the declarations
//! into [`RenameHints`] and apply them with [`rename_steps`] and
//! [`apply_renames`] before diffing.
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! use rooq::schema::{DiffOptions, SchemaModel, diff};
//!
//! let empty = SchemaModel { pg_version: 18, ..Default::default() };
//! let desired = AppSchema::model();
//! let opts = DiffOptions { pg_version: 18, allow_destructive: false };
//!
//! let plan = diff(&empty, &desired, Some(&desired), &opts);
//! assert!(plan.main[0].sql.starts_with("CREATE TYPE public.book_status AS ENUM"));
//! assert!(plan.steps().any(|s| s.sql.starts_with("CREATE TABLE public.books (")));
//!
//! // Going back drops everything, but only as commented-out steps.
//! let back = diff(&desired, &empty, None, &opts);
//! assert!(back.steps().all(|s| !s.live && s.sql.starts_with("DROP ")));
//! ```

use std::collections::HashSet;

use rooq_exec::ident::{self, qualified, quote_ident, quote_literal};

use crate::ddl;
use crate::model::{Column, Constraint, ConstraintKind, EnumType, Index, SchemaModel, Table, View};

/// Options that shape the SQL [`diff`](diff()) generates.
///
/// # Examples
///
/// ```
/// use rooq::schema::DiffOptions;
///
/// // What `rooq migrate diff --allow-destructive` uses for a PostgreSQL 18 schema.
/// let opts = DiffOptions { pg_version: 18, allow_destructive: true };
/// # let _ = opts;
/// ```
#[derive(Clone, Debug)]
pub struct DiffOptions {
    /// Target PostgreSQL major version (`pg_version` in `schema!`); picks the
    /// recipes and syntax the server supports.
    pub pg_version: u32,
    /// Emit destructive statements (drops) live instead of commented out.
    pub allow_destructive: bool,
}

/// A safety lint attached to a [`Step`]: something a reviewer should look at.
///
/// The diff engine attaches `destructive` (data is dropped),
/// `not-null-without-default` and `not-null-without-validation` (adding
/// `NOT NULL` to existing rows), `recompression` (a compression change that
/// only affects new values) and `index-blocks-hot` (an index that defeats HOT
/// updates). [`Step::render`] writes lints as `-- rooq: lint <id> — <message>`
/// comments above the statement.
///
/// # Examples
///
/// ```
/// use rooq::schema::Step;
///
/// let step = Step::live("ALTER TABLE public.books DROP COLUMN tags;")
///     .lint("destructive", "drops column public.books.tags");
/// assert_eq!(step.lints[0].id, "destructive");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lint {
    /// Stable identifier, e.g. `destructive`.
    pub id: &'static str,
    /// What the step does and why it deserves attention.
    pub message: String,
}

/// One statement (or a short recipe) in a migration.
///
/// A step is either live (emitted as SQL) or commented out (emitted as `--`
/// comments, for a reviewer to enable), with optional notes and [`Lint`]s that
/// [`render`](Self::render) writes as comments above it.
///
/// # Examples
///
/// ```
/// use rooq::schema::Step;
///
/// let step = Step::commented("DROP TABLE public.genres;")
///     .note("review: drops all genres")
///     .lint("destructive", "drops table public.genres");
/// assert_eq!(
///     step.render(),
///     "-- rooq: lint destructive — drops table public.genres\n\
///      -- review: drops all genres\n\
///      -- DROP TABLE public.genres;"
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The SQL text, terminated with `;`. May span several lines.
    pub sql: String,
    /// `false`: emitted commented out (destructive without `--allow-destructive`,
    /// or a placeholder the reviewer must fill in).
    pub live: bool,
    /// Explanations written as `-- ` comments above the statement.
    pub notes: Vec<String>,
    /// Safety lints for the statement.
    pub lints: Vec<Lint>,
}

impl Step {
    /// Creates a step that is emitted as SQL.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Step;
    ///
    /// let step = Step::live("CREATE INDEX books_title_idx ON public.books (title);");
    /// assert!(step.live);
    /// assert_eq!(step.render(), step.sql);
    /// ```
    pub fn live(sql: impl Into<String>) -> Self {
        Step {
            sql: sql.into(),
            live: true,
            notes: Vec::new(),
            lints: Vec::new(),
        }
    }

    /// Creates a step that is emitted commented out, for a reviewer to enable.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Step;
    ///
    /// let step = Step::commented("DROP TABLE public.genres;");
    /// assert_eq!(step.render(), "-- DROP TABLE public.genres;");
    /// ```
    pub fn commented(sql: impl Into<String>) -> Self {
        Step {
            sql: sql.into(),
            live: false,
            notes: Vec::new(),
            lints: Vec::new(),
        }
    }

    /// Adds a note, rendered as a `-- ` comment above the statement.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Step;
    ///
    /// let step = Step::live("SELECT 1;").note("a placeholder");
    /// assert_eq!(step.render(), "-- a placeholder\nSELECT 1;");
    /// ```
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Attaches a [`Lint`] with the given `id` and `message`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Step;
    ///
    /// let step = Step::live("ALTER TABLE public.books ALTER COLUMN title SET NOT NULL;")
    ///     .lint("not-null-without-validation", "scans public.books under ACCESS EXCLUSIVE");
    /// assert!(step.render().starts_with("-- rooq: lint not-null-without-validation — "));
    /// ```
    pub fn lint(mut self, id: &'static str, message: impl Into<String>) -> Self {
        self.lints.push(Lint {
            id,
            message: message.into(),
        });
        self
    }

    /// Renders the step as migration text.
    ///
    /// Lints come first (`-- rooq: lint <id> — <message>`), then notes
    /// (`-- <note>`), then the SQL, every line prefixed with `-- ` when the step
    /// is commented out. There is no trailing newline.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Step;
    ///
    /// let step = Step::commented("DROP TABLE public.genres;").note("review");
    /// assert_eq!(step.render(), "-- review\n-- DROP TABLE public.genres;");
    /// ```
    pub fn render(&self) -> String {
        let mut out = String::new();
        for l in &self.lints {
            out.push_str(&format!("-- rooq: lint {} — {}\n", l.id, l.message));
        }
        for n in &self.notes {
            out.push_str(&format!("-- {n}\n"));
        }
        if self.live {
            out.push_str(&self.sql);
        } else {
            for line in self.sql.lines() {
                out.push_str("-- ");
                out.push_str(line);
                out.push('\n');
            }
            out.pop();
        }
        out
    }
}

/// The statements for one migration, produced by [`diff`](diff()).
///
/// `main` runs in a transaction, in order. `concurrent` holds
/// `CREATE INDEX CONCURRENTLY` and similar statements, which PostgreSQL
/// refuses inside a transaction block; the migration pipeline writes them to a
/// separate migration file that runs without one.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{DiffOptions, Plan, diff};
///
/// let model = AppSchema::model();
/// let opts = DiffOptions { pg_version: 18, allow_destructive: false };
/// let plan = diff(&model, &model, Some(&model), &opts);
/// assert!(plan.is_empty());
/// assert_eq!(plan, Plan::default());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Steps that run in one transaction, in order.
    pub main: Vec<Step>,
    /// Steps that must run outside a transaction, after `main`.
    pub concurrent: Vec<Step>,
}

impl Plan {
    /// Returns `true` when there is nothing to do: the models already match.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::Plan;
    ///
    /// assert!(Plan::default().is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.main.is_empty() && self.concurrent.is_empty()
    }

    /// Iterates over every step: `main` first, then `concurrent`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::schema::{DiffOptions, SchemaModel, diff};
    ///
    /// let opts = DiffOptions { pg_version: 18, allow_destructive: false };
    /// let plan = diff(&SchemaModel::default(), &AppSchema::model(), None, &opts);
    /// let tables = plan.steps().filter(|s| s.sql.starts_with("CREATE TABLE")).count();
    /// assert_eq!(tables, 4); // authors, books, genres and the book_genres junction
    /// ```
    pub fn steps(&self) -> impl Iterator<Item = &Step> {
        self.main.iter().chain(self.concurrent.iter())
    }

    /// Iterates over the lints of every step, in step order.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::schema::{DiffOptions, SchemaModel, diff};
    ///
    /// let opts = DiffOptions { pg_version: 18, allow_destructive: false };
    /// let plan = diff(&AppSchema::model(), &SchemaModel::default(), None, &opts);
    /// assert!(plan.lints().all(|l| l.id == "destructive"));
    /// ```
    pub fn lints(&self) -> impl Iterator<Item = &Lint> {
        self.steps().flat_map(|s| s.lints.iter())
    }

    /// Renders a list of steps as a SQL script, separated by blank lines.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::{Plan, Step};
    ///
    /// let steps = [Step::live("SELECT 1;"), Step::commented("SELECT 2;")];
    /// assert_eq!(Plan::render_steps(&steps), "SELECT 1;\n\n-- SELECT 2;");
    /// ```
    pub fn render_steps(steps: &[Step]) -> String {
        steps
            .iter()
            .map(Step::render)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Inserts `steps` before the existing `main` steps.
    ///
    /// Used for renames, which must run before anything that refers to the new
    /// names.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::{Plan, Step};
    ///
    /// let mut plan = Plan { main: vec![Step::live("SELECT 2;")], concurrent: vec![] };
    /// plan.prepend(vec![Step::live("SELECT 1;")]);
    /// assert_eq!(plan.main[0].sql, "SELECT 1;");
    /// ```
    pub fn prepend(&mut self, steps: Vec<Step>) {
        let mut main = steps;
        main.append(&mut self.main);
        self.main = main;
    }
}

// ---------------------------------------------------------------------------
// Renames
// ---------------------------------------------------------------------------

/// Explicit renames declared with `renamed_from` on entities, enums, fields and
/// enum variants.
///
/// Each entry carries both the old and the new name, so the hints can be
/// [`reversed`](Self::reversed) for down migrations. Usually built with
/// [`from_model`](Self::from_model) from the entity model.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{RenameHints, rename_steps};
///
/// let hints = RenameHints {
///     tables: vec![("public".into(), "books".into(), "volumes".into())],
///     ..Default::default()
/// };
/// let steps = rename_steps(&AppSchema::model(), &hints);
/// assert_eq!(steps[0].sql, "ALTER TABLE public.books RENAME TO volumes;");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenameHints {
    /// Enum type renames: `(schema, old, new)`.
    pub enums: Vec<(String, String, String)>,
    /// Enum label renames: `(schema, enum_old, enum_new, label_old, label_new)`.
    pub labels: Vec<(String, String, String, String, String)>,
    /// Table renames: `(schema, old, new)`.
    pub tables: Vec<(String, String, String)>,
    /// Column renames: `(schema, table_old, table_new, column_old, column_new)`.
    pub columns: Vec<(String, String, String, String, String)>,
}

impl RenameHints {
    /// Collects the `renamed_from` declarations of an entity model.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rooq::prelude::*;
    /// # use rooq_doc_schema::*;
    /// use rooq::schema::RenameHints;
    ///
    /// // The example schema declares no renames.
    /// assert!(RenameHints::from_model(&AppSchema::model()).is_empty());
    /// ```
    pub fn from_model(src: &SchemaModel) -> Self {
        let mut h = RenameHints::default();
        for e in &src.enums {
            let old_name = e.renamed_from.clone().unwrap_or_else(|| e.name.clone());
            if let Some(old) = &e.renamed_from {
                h.enums
                    .push((e.schema.clone(), old.clone(), e.name.clone()));
            }
            for (lo, ln) in &e.renamed_labels {
                h.labels.push((
                    e.schema.clone(),
                    old_name.clone(),
                    e.name.clone(),
                    lo.clone(),
                    ln.clone(),
                ));
            }
        }
        for t in &src.tables {
            let old_table = t.renamed_from.clone().unwrap_or_else(|| t.name.clone());
            if let Some(old) = &t.renamed_from {
                h.tables
                    .push((t.schema.clone(), old.clone(), t.name.clone()));
            }
            for c in &t.columns {
                if let Some(old) = &c.renamed_from {
                    h.columns.push((
                        t.schema.clone(),
                        old_table.clone(),
                        t.name.clone(),
                        old.clone(),
                        c.name.clone(),
                    ));
                }
            }
        }
        h
    }

    /// The same renames, undone (for down migrations).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::RenameHints;
    ///
    /// let hints = RenameHints {
    ///     tables: vec![("public".into(), "books".into(), "volumes".into())],
    ///     ..Default::default()
    /// };
    /// let back = hints.reversed();
    /// assert_eq!(back.tables[0], ("public".into(), "volumes".into(), "books".into()));
    /// assert_eq!(back.reversed(), hints);
    /// ```
    pub fn reversed(&self) -> Self {
        RenameHints {
            enums: self
                .enums
                .iter()
                .map(|(s, o, n)| (s.clone(), n.clone(), o.clone()))
                .collect(),
            labels: self
                .labels
                .iter()
                .map(|(s, eo, en, lo, ln)| {
                    (s.clone(), en.clone(), eo.clone(), ln.clone(), lo.clone())
                })
                .collect(),
            tables: self
                .tables
                .iter()
                .map(|(s, o, n)| (s.clone(), n.clone(), o.clone()))
                .collect(),
            columns: self
                .columns
                .iter()
                .map(|(s, to, tn, co, cn)| {
                    (s.clone(), tn.clone(), to.clone(), cn.clone(), co.clone())
                })
                .collect(),
        }
    }

    /// Returns `true` when there are no renames at all.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::schema::RenameHints;
    ///
    /// assert!(RenameHints::default().is_empty());
    /// ```
    pub fn is_empty(&self) -> bool {
        self.enums.is_empty()
            && self.labels.is_empty()
            && self.tables.is_empty()
            && self.columns.is_empty()
    }
}

/// Returns the `ALTER … RENAME` statements that apply `hints` to `current`.
///
/// Enum types are renamed first, then enum labels, tables and columns. A hint
/// whose old name no longer exists (or whose new name already does) does
/// nothing, so `renamed_from` can stay in the code until it is convenient to
/// remove it.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{RenameHints, rename_steps};
///
/// let hints = RenameHints {
///     tables: vec![("public".into(), "books".into(), "volumes".into())],
///     ..Default::default()
/// };
/// let model = AppSchema::model();
/// assert_eq!(rename_steps(&model, &hints)[0].sql, "ALTER TABLE public.books RENAME TO volumes;");
///
/// // Already applied: nothing left to rename.
/// let mut renamed = model.clone();
/// rooq::schema::apply_renames(&mut renamed, &hints);
/// assert!(rename_steps(&renamed, &hints).is_empty());
/// ```
pub fn rename_steps(current: &SchemaModel, hints: &RenameHints) -> Vec<Step> {
    let mut model = current.clone();
    let mut steps = Vec::new();
    for (schema, old, new) in &hints.enums {
        if model.enum_type(schema, old).is_some() && model.enum_type(schema, new).is_none() {
            steps.push(Step::live(format!(
                "ALTER TYPE {} RENAME TO {};",
                qualified(schema, old),
                quote_ident(new)
            )));
            rename_enum(&mut model, schema, old, new);
        }
    }
    for (schema, _, enum_new, lo, ln) in &hints.labels {
        if let Some(e) = model
            .enums
            .iter_mut()
            .find(|e| &e.schema == schema && &e.name == enum_new)
        {
            if e.labels.contains(lo) && !e.labels.contains(ln) {
                steps.push(Step::live(format!(
                    "ALTER TYPE {} RENAME VALUE {} TO {};",
                    qualified(schema, enum_new),
                    quote_literal(lo),
                    quote_literal(ln)
                )));
                for l in &mut e.labels {
                    if l == lo {
                        *l = ln.clone();
                    }
                }
            }
        }
    }
    for (schema, old, new) in &hints.tables {
        if model.table(schema, old).is_some() && model.table(schema, new).is_none() {
            steps.push(Step::live(format!(
                "ALTER TABLE {} RENAME TO {};",
                qualified(schema, old),
                quote_ident(new)
            )));
            rename_table(&mut model, schema, old, new);
        }
    }
    for (schema, _, table_new, co, cn) in &hints.columns {
        if let Some(t) = model.table_mut(schema, table_new) {
            if t.column(co).is_some() && t.column(cn).is_none() {
                steps.push(Step::live(format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {};",
                    qualified(schema, table_new),
                    quote_ident(co),
                    quote_ident(cn)
                )));
                rename_column(t, co, cn);
            }
        }
    }
    steps
}

/// Applies `hints` to an in-memory model.
///
/// Only names and column lists change; catalog definitions (constraint and
/// index text, view queries) are not rewritten. The migration pipeline instead
/// executes the rename statements in the shadow database and introspects
/// again; this function serves tooling without a shadow database, such as
/// [`plan_in_memory`](crate::plan_in_memory).
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{RenameHints, apply_renames};
///
/// let hints = RenameHints {
///     tables: vec![("public".into(), "books".into(), "volumes".into())],
///     ..Default::default()
/// };
/// let mut model = AppSchema::model();
/// apply_renames(&mut model, &hints);
/// assert!(model.table("public", "volumes").is_some());
/// assert!(model.table("public", "books").is_none());
/// ```
pub fn apply_renames(model: &mut SchemaModel, hints: &RenameHints) {
    for (schema, old, new) in &hints.enums {
        if model.enum_type(schema, old).is_some() && model.enum_type(schema, new).is_none() {
            rename_enum(model, schema, old, new);
        }
    }
    for (schema, _, enum_new, lo, ln) in &hints.labels {
        if let Some(e) = model
            .enums
            .iter_mut()
            .find(|e| &e.schema == schema && &e.name == enum_new)
        {
            if !e.labels.contains(ln) {
                for l in &mut e.labels {
                    if l == lo {
                        *l = ln.clone();
                    }
                }
            }
        }
    }
    for (schema, old, new) in &hints.tables {
        if model.table(schema, old).is_some() && model.table(schema, new).is_none() {
            rename_table(model, schema, old, new);
        }
    }
    for (schema, _, table_new, co, cn) in &hints.columns {
        if let Some(t) = model.table_mut(schema, table_new) {
            if t.column(co).is_some() && t.column(cn).is_none() {
                rename_column(t, co, cn);
            }
        }
    }
}

fn rename_enum(model: &mut SchemaModel, schema: &str, old: &str, new: &str) {
    let old_q = qualified(schema, old);
    let new_q = qualified(schema, new);
    for e in &mut model.enums {
        if e.schema == schema && e.name == old {
            e.name = new.to_string();
        }
    }
    for t in &mut model.tables {
        for c in &mut t.columns {
            if c.ty == old_q || c.ty == format!("{old_q}[]") {
                c.ty = c.ty.replacen(&old_q, &new_q, 1);
            }
        }
    }
}

fn rename_table(model: &mut SchemaModel, schema: &str, old: &str, new: &str) {
    for t in &mut model.tables {
        if t.schema == schema && t.name == old {
            t.name = new.to_string();
        }
        for c in &mut t.constraints {
            if let ConstraintKind::ForeignKey {
                ref_schema,
                ref_table,
                ..
            } = &mut c.kind
            {
                if ref_schema == schema && ref_table == old {
                    *ref_table = new.to_string();
                }
            }
        }
    }
}

fn rename_column(t: &mut Table, old: &str, new: &str) {
    let fix = |v: &mut Vec<String>| {
        for s in v.iter_mut() {
            if s == old {
                *s = new.to_string();
            }
        }
    };
    for c in &mut t.columns {
        if c.name == old {
            c.name = new.to_string();
        }
    }
    for c in &mut t.constraints {
        match &mut c.kind {
            ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => {
                fix(columns)
            }
            ConstraintKind::ForeignKey { columns, .. } => fix(columns),
            _ => {}
        }
    }
    for i in &mut t.indexes {
        fix(&mut i.columns);
        fix(&mut i.include);
    }
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Phase {
    Extensions,
    Schemas,
    /// Publications that are no longer declared.
    DropPublications,
    /// Triggers that change or disappear.
    DropTriggers,
    /// Views that change or depend on changed tables are dropped first.
    DropViews,
    Types,
    DropConstraints,
    DropIndexes,
    CreateTables,
    AlterColumns,
    AddConstraints,
    AddForeignKeys,
    CreateIndexes,
    /// Partitions, column properties, statistics, RLS, policies, grants.
    TableExtras,
    /// `CREATE OR REPLACE FUNCTION` (history trigger functions).
    Functions,
    Triggers,
    Publications,
    CreateViews,
    Comments,
    /// Column drops.
    Destructive,
    DropTables,
    DropFunctions,
    DropTypes,
    DropSchemas,
    DropExtensions,
}

struct Builder<'a> {
    opts: &'a DiffOptions,
    src: Option<&'a SchemaModel>,
    main: Vec<(Phase, Step)>,
    concurrent: Vec<Step>,
}

impl Builder<'_> {
    fn push(&mut self, phase: Phase, step: Step) {
        self.main.push((phase, step));
    }

    /// A destructive step: live only with `allow_destructive`.
    fn destructive(&mut self, phase: Phase, sql: String, what: &str) {
        let step = if self.opts.allow_destructive {
            Step::live(sql)
        } else {
            Step::commented(sql)
                .note("rooq: review — destructive; re-run with --allow-destructive to emit it live")
        };
        self.push(phase, step.lint("destructive", what.to_string()));
    }

    fn src_table(&self, schema: &str, name: &str) -> Option<&Table> {
        self.src.and_then(|m| m.table(schema, name))
    }

    fn src_column(&self, t: &Table, name: &str) -> Option<&Column> {
        self.src_table(&t.schema, &t.name)
            .and_then(|s| s.column(name))
    }

    fn src_constraint(&self, t: &Table, name: &str) -> Option<&Constraint> {
        self.src_table(&t.schema, &t.name)
            .and_then(|s| s.constraint(name))
    }

    fn src_index(&self, t: &Table, name: &str) -> Option<&Index> {
        self.src_table(&t.schema, &t.name)
            .and_then(|s| s.index(name))
    }
}

/// Computes the statements that turn `current` into `desired`.
///
/// `src`, when given, is the entity model: its source text (defaults, check
/// expressions, type spellings, comments) is preferred over the catalog's
/// deparsed form, so generated migrations read like the declarations. Pass
/// `None` to work from the two models alone.
///
/// Renames must already be applied to `current` (see [`rename_steps`] and
/// [`apply_renames`]); otherwise a renamed table shows up as a drop plus a
/// create. The plan is ordered so that each step can run; drops are
/// commented out unless [`DiffOptions::allow_destructive`] is set.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{DiffOptions, diff};
///
/// let current = AppSchema::model();
/// let mut desired = current.clone();
/// desired.tables.retain(|t| t.name != "genres" && t.name != "book_genres");
///
/// let opts = DiffOptions { pg_version: 18, allow_destructive: true };
/// let plan = diff(&current, &desired, Some(&desired), &opts);
/// assert!(plan.steps().any(|s| s.live && s.sql == "DROP TABLE public.genres;"));
/// ```
pub fn diff(
    current: &SchemaModel,
    desired: &SchemaModel,
    src: Option<&SchemaModel>,
    opts: &DiffOptions,
) -> Plan {
    let mut b = Builder {
        opts,
        src,
        main: Vec::new(),
        concurrent: Vec::new(),
    };

    // Extensions and schemas.
    for e in &desired.extensions {
        if !current.extensions.contains(e) {
            b.push(
                Phase::Extensions,
                Step::live(format!(
                    "CREATE EXTENSION IF NOT EXISTS {};",
                    quote_ident(e)
                )),
            );
        }
    }
    for e in &current.extensions {
        if !desired.extensions.contains(e) {
            b.destructive(
                Phase::DropExtensions,
                format!("DROP EXTENSION {};", quote_ident(e)),
                "drops an extension",
            );
        }
    }
    for s in &desired.schemas {
        if !current.schemas.contains(s) {
            b.push(
                Phase::Schemas,
                Step::live(format!("CREATE SCHEMA {};", quote_ident(s))),
            );
        }
    }
    for s in &current.schemas {
        if !desired.schemas.contains(s) {
            b.destructive(
                Phase::DropSchemas,
                format!("DROP SCHEMA {};", quote_ident(s)),
                "drops a schema",
            );
        }
    }

    // Collations: changing one rewrites dependent columns, so a
    // change is a review step.
    for c in &desired.collations {
        match current
            .collations
            .iter()
            .find(|x| x.schema == c.schema && x.name == c.name)
        {
            None => b.push(Phase::Types, Step::live(ddl::create_collation(c))),
            Some(cur) if cur != c => b.push(
                Phase::Types,
                Step::commented(format!(
                    "-- collation {} changed: {} → {}",
                    c.qualified_name(),
                    ddl::create_collation(cur),
                    ddl::create_collation(c)
                ))
                .note("rooq: review — recreate the collation and rebuild the columns and indexes using it"),
            ),
            Some(_) => {}
        }
    }
    for c in &current.collations {
        if !desired
            .collations
            .iter()
            .any(|x| x.schema == c.schema && x.name == c.name)
        {
            b.destructive(
                Phase::DropTypes,
                format!("DROP COLLATION {};", c.qualified_name()),
                "drops a collation",
            );
        }
    }

    diff_types(&mut b, current, desired);

    // Standalone sequences.
    for sq in &desired.sequences {
        match current
            .sequences
            .iter()
            .find(|x| x.schema == sq.schema && x.name == sq.name)
        {
            None => b.push(Phase::Types, Step::live(ddl::create_sequence(sq))),
            Some(cur) if cur != sq => b.push(
                Phase::Types,
                Step::live(format!(
                    "ALTER SEQUENCE {}{};",
                    sq.qualified_name(),
                    ddl::sequence_options(sq, Some(cur))
                )),
            ),
            Some(_) => {}
        }
    }
    for sq in &current.sequences {
        if !desired
            .sequences
            .iter()
            .any(|x| x.schema == sq.schema && x.name == sq.name)
        {
            b.destructive(
                Phase::DropTables,
                format!("DROP SEQUENCE {};", sq.qualified_name()),
                "drops a sequence",
            );
        }
    }

    // Enums.
    for e in &desired.enums {
        match current.enum_type(&e.schema, &e.name) {
            None => b.push(Phase::Types, Step::live(ddl::create_enum(e))),
            Some(cur) if cur.labels != e.labels => diff_enum(&mut b, current, desired, cur, e),
            Some(_) => {}
        }
    }
    for e in &current.enums {
        if desired.enum_type(&e.schema, &e.name).is_none() {
            b.destructive(
                Phase::DropTypes,
                format!("DROP TYPE {};", e.qualified_name()),
                "drops a type",
            );
        }
    }

    // Tables.
    let new_tables: Vec<&Table> = desired
        .managed_tables()
        .filter(|t| current.table(&t.schema, &t.name).is_none())
        .collect();
    let rendered: Vec<Table> = new_tables
        .iter()
        .map(|t| {
            b.src_table(&t.schema, &t.name)
                .filter(|s| !s.external)
                .cloned()
                .unwrap_or_else(|| (*t).clone())
        })
        .collect();
    let rendered_refs: Vec<&Table> = rendered.iter().collect();
    for sql in ddl::create_tables(&rendered_refs) {
        let phase = if sql.starts_with("ALTER TABLE") {
            Phase::AddForeignKeys
        } else {
            Phase::CreateTables
        };
        b.push(phase, Step::live(sql));
    }
    for t in &rendered {
        for i in &t.indexes {
            let step = hot_lint(&b, t, i, Step::live(ddl::create_index(t, i, false)));
            b.push(Phase::CreateIndexes, step);
        }
        for sql in ddl::table_extras(t) {
            b.push(Phase::TableExtras, Step::live(sql));
        }
        // Default privileges already in force reach the new table.
        for sql in ddl::revoke_defaults(current, t) {
            b.push(Phase::TableExtras, Step::live(sql));
        }
        if t.comment.is_some() {
            b.push(Phase::Comments, Step::live(ddl::comment_on_table(t)));
        }
        for c in &t.columns {
            if c.comment.is_some() {
                b.push(Phase::Comments, Step::live(ddl::comment_on_column(t, c)));
            }
        }
    }

    let mut changed_tables: HashSet<String> = HashSet::new();
    for t in desired.managed_tables() {
        if let Some(cur) = current.table(&t.schema, &t.name) {
            let before = b.main.len();
            if t.foreign.is_some() || cur.foreign.is_some() {
                diff_foreign_table(&mut b, cur, t);
                continue;
            }
            diff_table(&mut b, cur, t);
            let touched = b.main[before..]
                .iter()
                .any(|(p, _)| matches!(p, Phase::AlterColumns | Phase::Destructive));
            if touched {
                changed_tables.insert(t.qualified_name());
            }
        }
    }
    for t in &current.tables {
        if desired.table(&t.schema, &t.name).is_none() {
            changed_tables.insert(t.qualified_name());
        }
    }
    diff_views(&mut b, current, desired, &changed_tables);
    diff_routines(&mut b, current, desired);
    // Dropped tables: referencing tables first (reverse creation order); FKs
    // inside a cycle are dropped before the tables.
    let dropped: Vec<&Table> = current
        .tables
        .iter()
        .filter(|t| desired.table(&t.schema, &t.name).is_none())
        .filter(|t| {
            !src.and_then(|s| s.table(&t.schema, &t.name))
                .is_some_and(|s| s.external)
        })
        .collect();
    let (order, cyclic) = ddl::creation_order(&dropped);
    let mut cyclic: Vec<_> = cyclic.into_iter().collect();
    cyclic.sort();
    for (schema, table, fk) in &cyclic {
        let t = dropped
            .iter()
            .find(|t| &t.schema == schema && &t.name == table)
            .expect("dropped table");
        b.destructive(
            Phase::DropTables,
            format!(
                "ALTER TABLE {} DROP CONSTRAINT {};",
                t.qualified_name(),
                quote_ident(fk)
            ),
            "drops a foreign key of a dropped table",
        );
    }
    for t in order.iter().rev() {
        if t.foreign.is_some() {
            b.push(
                Phase::DropTables,
                Step::live(format!("DROP FOREIGN TABLE {};", t.qualified_name())),
            );
            continue;
        }
        b.destructive(
            Phase::DropTables,
            format!("DROP TABLE {};", t.qualified_name()),
            "drops a table and its data",
        );
    }

    // Schema/sequence USAGE and default privileges, compared exactly
    // for the roles the desired model grants to.
    let managed: HashSet<&str> = desired
        .privileges
        .iter()
        .map(|p| p.role())
        .chain(desired.tables.iter().flat_map(|t| t.grants.iter().map(|g| g.role.as_str())))
        .collect();
    for p in &current.privileges {
        if managed.contains(p.role()) && !desired.privileges.contains(p) {
            let gone = match p {
                crate::model::Privilege::SchemaUsage { schema, .. } => {
                    schema != "public" && !desired.schemas.contains(schema)
                }
                crate::model::Privilege::Sequence { schema, sequence, .. } => !desired
                    .sequences
                    .iter()
                    .any(|s| &s.schema == schema && &s.name == sequence),
                crate::model::Privilege::Default { .. } => false,
            };
            if !gone {
                b.push(Phase::TableExtras, Step::live(p.sql(true)));
            }
        }
    }
    for p in &desired.privileges {
        if !current.privileges.contains(p) {
            b.push(Phase::TableExtras, Step::live(p.sql(false)));
        }
    }

    // Lint: new enum values used later in the same transaction.
    let mut main: Vec<(Phase, Step)> = b.main;
    main.sort_by_key(|(p, _)| *p);
    let main: Vec<Step> = main.into_iter().map(|(_, s)| s).collect();
    let main = lint_enum_values(main);

    Plan {
        main,
        concurrent: b.concurrent,
    }
}

/// A foreign table: the column changes of a table, written as
/// `ALTER FOREIGN TABLE`, plus server and option changes. A new server means
/// dropping and re-creating the table (it holds no local data).
fn diff_foreign_table(b: &mut Builder, cur: &Table, des: &Table) {
    let tq = des.qualified_name();
    let src = b.src_table(&des.schema, &des.name).cloned().unwrap_or_else(|| des.clone());
    let (Some(cf), Some(df)) = (&cur.foreign, &des.foreign) else {
        b.push(
            Phase::DropTables,
            Step::live(format!(
                "DROP {}TABLE {tq};",
                if cur.foreign.is_some() { "FOREIGN " } else { "" }
            ))
            .note("rooq: review: the table changes between a foreign and a local table"),
        );
        b.push(Phase::CreateTables, Step::live(ddl::create_table(&src, true)));
        return;
    };
    if cf.server != df.server {
        b.push(Phase::DropTables, Step::live(format!("DROP FOREIGN TABLE {tq};")));
        b.push(Phase::CreateTables, Step::live(ddl::create_table(&src, true)));
        return;
    }
    let before = b.main.len();
    let mut cur_plain = cur.clone();
    let mut des_plain = des.clone();
    for t in [&mut cur_plain, &mut des_plain] {
        t.foreign = None;
        for c in &mut t.columns {
            c.fdw_options.clear();
        }
    }
    diff_table(b, &cur_plain, &des_plain);
    let local = format!("ALTER TABLE {tq} ");
    let foreign = format!("ALTER FOREIGN TABLE {tq} ");
    for (_, step) in &mut b.main[before..] {
        step.sql = step.sql.replace(&local, &foreign);
    }
    let opts = option_changes(&cf.options, &df.options);
    if !opts.is_empty() {
        b.push(Phase::AlterColumns, Step::live(format!("ALTER FOREIGN TABLE {tq} OPTIONS ({opts});")));
    }
    for dc in &des.columns {
        let cur_opts = cur.column(&dc.name).map(|c| c.fdw_options.clone()).unwrap_or_default();
        let opts = option_changes(&cur_opts, &dc.fdw_options);
        if !opts.is_empty() {
            b.push(
                Phase::AlterColumns,
                Step::live(format!(
                    "ALTER FOREIGN TABLE {tq} ALTER COLUMN {} OPTIONS ({opts});",
                    dc.quoted()
                )),
            );
        }
    }
}

/// `SET k 'v', ADD k 'v', DROP k` between two option lists.
fn option_changes(cur: &[(String, String)], des: &[(String, String)]) -> String {
    let mut parts = Vec::new();
    for (k, v) in des {
        match cur.iter().find(|(ck, _)| ck == k) {
            Some((_, cv)) if cv == v => {}
            Some(_) => parts.push(format!("SET {} {}", quote_ident(k), quote_literal(v))),
            None => parts.push(format!("ADD {} {}", quote_ident(k), quote_literal(v))),
        }
    }
    for (k, _) in cur {
        if !des.iter().any(|(dk, _)| dk == k) {
            parts.push(format!("DROP {}", quote_ident(k)));
        }
    }
    parts.join(", ")
}

/// Composites, domains and ranges.
fn diff_types(b: &mut Builder, current: &SchemaModel, desired: &SchemaModel) {
    let order = ddl::type_statements(desired);
    for (name, sql) in &order {
        let (schema, n) = split_qualified(name);
        if let Some(d) = desired.composite(&schema, &n) {
            match current.composite(&schema, &n) {
                None => b.push(Phase::Types, Step::live(sql.clone())),
                Some(c) if c.attributes != d.attributes => {
                    let tq = d.qualified_name();
                    for (an, at) in &d.attributes {
                        match c.attributes.iter().find(|(cn, _)| cn == an) {
                            None => b.push(
                                Phase::Types,
                                Step::live(format!(
                                    "ALTER TYPE {tq} ADD ATTRIBUTE {} {at};",
                                    quote_ident(an)
                                )),
                            ),
                            Some((_, ct)) if ct != at => b.push(
                                Phase::Types,
                                Step::live(format!(
                                    "ALTER TYPE {tq} ALTER ATTRIBUTE {} TYPE {at};",
                                    quote_ident(an)
                                )),
                            ),
                            _ => {}
                        }
                    }
                    for (cn, _) in &c.attributes {
                        if !d.attributes.iter().any(|(an, _)| an == cn) {
                            b.destructive(
                                Phase::Types,
                                format!("ALTER TYPE {tq} DROP ATTRIBUTE {};", quote_ident(cn)),
                                &format!("drops attribute {cn} of composite {}", d.name),
                            );
                        }
                    }
                }
                Some(_) => {}
            }
        } else if let Some(d) = desired.domain(&schema, &n) {
            match current.domain(&schema, &n) {
                None => b.push(Phase::Types, Step::live(sql.clone())),
                Some(c) => {
                    let tq = d.qualified_name();
                    if c.base != d.base {
                        b.push(
                            Phase::Types,
                            Step::commented(format!("-- domain {tq}: base type {} → {}", c.base, d.base))
                                .note("rooq: review — PostgreSQL can't change a domain's base type; create a new domain and migrate columns"),
                        );
                    }
                    if c.not_null != d.not_null {
                        b.push(
                            Phase::Types,
                            Step::live(format!(
                                "ALTER DOMAIN {tq} {} NOT NULL;",
                                if d.not_null { "SET" } else { "DROP" }
                            )),
                        );
                    }
                    if c.default != d.default {
                        let src_default = b
                            .src
                            .and_then(|m| m.domain(&schema, &n))
                            .and_then(|s| s.default.clone())
                            .or(d.default.clone());
                        b.push(
                            Phase::Types,
                            Step::live(match src_default {
                                Some(v) => format!("ALTER DOMAIN {tq} SET DEFAULT {v};"),
                                None => format!("ALTER DOMAIN {tq} DROP DEFAULT;"),
                            }),
                        );
                    }
                    for (cn, cdef) in &c.checks {
                        if !d.checks.iter().any(|(dn, ddef)| dn == cn && ddef == cdef) {
                            b.push(
                                Phase::Types,
                                Step::live(format!(
                                    "ALTER DOMAIN {tq} DROP CONSTRAINT {};",
                                    quote_ident(cn)
                                )),
                            );
                        }
                    }
                    for (dn, ddef) in &d.checks {
                        if !c.checks.iter().any(|(cn, cdef)| dn == cn && ddef == cdef) {
                            let body = b
                                .src
                                .and_then(|m| m.domain(&schema, &n))
                                .and_then(|s| {
                                    s.checks
                                        .iter()
                                        .find(|(sn, _)| sn == dn)
                                        .map(|(_, e)| e.clone())
                                })
                                .unwrap_or_else(|| ddef.clone());
                            let body =
                                if body.trim_start().to_ascii_uppercase().starts_with("CHECK") {
                                    body
                                } else {
                                    format!("CHECK ({body})")
                                };
                            b.push(
                                Phase::Types,
                                Step::live(format!(
                                    "ALTER DOMAIN {tq} ADD CONSTRAINT {} {body} NOT VALID;",
                                    quote_ident(dn)
                                )),
                            );
                            b.push(
                                Phase::Types,
                                Step::live(format!(
                                    "ALTER DOMAIN {tq} VALIDATE CONSTRAINT {};",
                                    quote_ident(dn)
                                )),
                            );
                        }
                    }
                }
            }
        } else if let Some(d) = desired.range(&schema, &n) {
            match current.range(&schema, &n) {
                None => b.push(Phase::Types, Step::live(sql.clone())),
                Some(c) if c.subtype != d.subtype => b.push(
                    Phase::Types,
                    Step::commented(format!(
                        "-- range {}: subtype {} → {}",
                        d.qualified_name(),
                        c.subtype,
                        d.subtype
                    ))
                    .note("rooq: review — a range's subtype can't be changed in place"),
                ),
                Some(_) => {}
            }
        }
    }
    for c in &current.composites {
        if desired.composite(&c.schema, &c.name).is_none() {
            b.destructive(
                Phase::DropTypes,
                format!("DROP TYPE {};", c.qualified_name()),
                "drops a type",
            );
        }
    }
    for d in &current.domains {
        if desired.domain(&d.schema, &d.name).is_none() {
            b.destructive(
                Phase::DropTypes,
                format!("DROP DOMAIN {};", d.qualified_name()),
                "drops a domain",
            );
        }
    }
    for r in &current.ranges {
        if desired.range(&r.schema, &r.name).is_none() {
            b.destructive(
                Phase::DropTypes,
                format!("DROP TYPE {};", r.qualified_name()),
                "drops a range type",
            );
        }
    }
}

fn split_qualified(q: &str) -> (String, String) {
    let (s, n) = q.split_once('.').unwrap_or(("public", q));
    (
        s.trim_matches('"').replace("\"\"", "\""),
        n.trim_matches('"').replace("\"\"", "\""),
    )
}

/// Views are dropped and recreated when their definition, columns or indexes
/// change, or when a table they read is altered.
fn diff_views(
    b: &mut Builder,
    current: &SchemaModel,
    desired: &SchemaModel,
    changed_tables: &HashSet<String>,
) {
    let reads_changed = |v: &View| {
        changed_tables.iter().any(|t| {
            let bare = t.strip_prefix("public.").unwrap_or(t);
            mentions(&v.sql, t) || mentions(&v.sql, bare)
        })
    };
    let view_sig = |v: &View| {
        let t = v.as_table();
        (
            v.sql.clone(),
            v.materialized,
            v.columns.clone(),
            v.indexes
                .iter()
                .map(|i| index_sig(&t, i))
                .collect::<Vec<_>>(),
        )
    };
    let mut recreate: Vec<&View> = Vec::new();
    for v in desired.views.iter().filter(|v| !v.external) {
        match current.view(&v.schema, &v.name) {
            None => recreate.push(v),
            Some(c) if view_sig(c) != view_sig(v) || reads_changed(c) => {
                b.push(Phase::DropViews, Step::live(ddl::drop_view(c)));
                recreate.push(v);
            }
            Some(_) => {}
        }
    }
    // A view that reads a recreated view is recreated too.
    let mut i = 0;
    while i < desired.views.len() {
        let v = &desired.views[i];
        i += 1;
        if v.external
            || recreate
                .iter()
                .any(|r| r.name == v.name && r.schema == v.schema)
        {
            continue;
        }
        if recreate.iter().any(|r| mentions(&v.sql, &r.name)) {
            if let Some(c) = current.view(&v.schema, &v.name) {
                b.push(Phase::DropViews, Step::live(ddl::drop_view(c)));
            }
            recreate.push(v);
            i = 0;
        }
    }
    for v in &current.views {
        if desired.view(&v.schema, &v.name).is_none() {
            b.push(Phase::DropViews, Step::live(ddl::drop_view(v)));
        }
    }
    // Drops run dependents first: reverse declaration order.
    let drops: Vec<usize> = (0..b.main.len())
        .filter(|&i| b.main[i].0 == Phase::DropViews)
        .collect();
    let mut stmts: Vec<Step> = drops.iter().map(|&i| b.main[i].1.clone()).collect();
    stmts.reverse();
    for (k, &i) in drops.iter().enumerate() {
        b.main[i].1 = stmts[k].clone();
    }
    for v in desired.views.iter().filter(|v| {
        recreate
            .iter()
            .any(|r| r.name == v.name && r.schema == v.schema)
    }) {
        let src = b
            .src
            .and_then(|m| m.view(&v.schema, &v.name))
            .cloned()
            .unwrap_or_else(|| v.clone());
        b.push(Phase::CreateViews, Step::live(ddl::create_view(&src)));
        let t = src.as_table();
        for i in &src.indexes {
            b.push(
                Phase::CreateViews,
                Step::live(ddl::create_index(&t, i, false)),
            );
        }
        if let Some(c) = &src.comment {
            let kind = if src.materialized {
                "MATERIALIZED VIEW"
            } else {
                "VIEW"
            };
            b.push(
                Phase::Comments,
                Step::live(format!(
                    "COMMENT ON {kind} {} IS {};",
                    src.qualified_name(),
                    quote_literal(c)
                )),
            );
        }
    }
}

/// Functions, triggers and publications.
fn diff_routines(b: &mut Builder, current: &SchemaModel, desired: &SchemaModel) {
    for f in &desired.functions {
        if current
            .function(&f.schema, &f.name, &f.args)
            .map(|c| &c.definition)
            != Some(&f.definition)
        {
            b.push(Phase::Functions, Step::live(ddl::create_function(f)));
        }
    }
    for f in &current.functions {
        if desired.function(&f.schema, &f.name, &f.args).is_none() {
            b.push(Phase::DropFunctions, Step::live(ddl::drop_function(f)));
        }
    }
    let empty: Vec<crate::model::Trigger> = Vec::new();
    for t in desired.managed_tables() {
        let cur_triggers = current
            .table(&t.schema, &t.name)
            .map(|c| &c.triggers)
            .unwrap_or(&empty);
        for tr in cur_triggers {
            if !t.triggers.contains(tr) {
                b.push(Phase::DropTriggers, Step::live(ddl::drop_trigger(t, tr)));
            }
        }
        for tr in &t.triggers {
            if !cur_triggers.contains(tr) {
                b.push(Phase::Triggers, Step::live(ddl::create_trigger(tr)));
            }
        }
    }
    for p in &desired.publications {
        match current.publication(&p.name) {
            None => b.push(Phase::Publications, Step::live(ddl::create_publication(p))),
            Some(c) if c != p => {
                for sql in ddl::alter_publication(p) {
                    b.push(Phase::Publications, Step::live(sql));
                }
            }
            Some(_) => {}
        }
    }
    for p in &current.publications {
        if desired.publication(&p.name).is_none() {
            b.push(
                Phase::DropPublications,
                Step::live(ddl::drop_publication(p)),
            );
        }
    }
}

/// Partitions, RLS, policies, storage parameters, statistics and grants of an
/// existing table.
fn diff_table_extras(b: &mut Builder, cur: &Table, des: &Table) {
    let tq = des.qualified_name();
    let src = b
        .src_table(&des.schema, &des.name)
        .cloned()
        .unwrap_or_else(|| des.clone());
    if cur.replica_identity != des.replica_identity {
        b.push(Phase::TableExtras, Step::live(ddl::replica_identity(des)));
    }
    if cur.partition_by != des.partition_by {
        b.push(
            Phase::TableExtras,
            Step::commented(format!(
                "-- {tq}: PARTITION BY {} → {}",
                cur.partition_by.as_deref().unwrap_or("(none)"),
                des.partition_by.as_deref().unwrap_or("(none)")
            ))
            .note("rooq: review — partitioning can't be changed in place; create a new table and move the data"),
        );
    }
    // Managed partitions come and go with maintain_partitions.
    let managed = src.managed_partitions || des.managed_partitions;
    for p in des.partitions.iter().filter(|_| !managed) {
        if !cur.partitions.iter().any(|c| c.name == p.name) {
            let bound = src
                .partitions
                .iter()
                .find(|s| s.name == p.name)
                .map(|s| s.bound.clone())
                .unwrap_or_else(|| p.bound.clone());
            b.push(
                Phase::TableExtras,
                Step::live(ddl::create_partition(des, &p.name, &bound)),
            );
        }
    }
    for p in cur.partitions.iter().filter(|_| !managed) {
        if !des.partitions.iter().any(|d| d.name == p.name) {
            b.destructive(
                Phase::Destructive,
                format!("DROP TABLE {};", qualified(&des.schema, &p.name)),
                "drops a partition and its data",
            );
        }
    }
    if cur.unlogged != des.unlogged {
        b.push(
            Phase::TableExtras,
            Step::live(format!(
                "ALTER TABLE {tq} SET {};",
                if des.unlogged { "UNLOGGED" } else { "LOGGED" }
            ))
            .lint(
                "table-rewrite",
                format!("changing durability rewrites {}", des.name),
            ),
        );
    }
    if cur.storage_params != des.storage_params {
        let gone: Vec<&String> = cur
            .storage_params
            .iter()
            .filter(|(k, _)| !des.storage_params.iter().any(|(d, _)| d == k))
            .map(|(k, _)| k)
            .collect();
        if !gone.is_empty() {
            b.push(
                Phase::TableExtras,
                Step::live(format!(
                    "ALTER TABLE {tq} RESET ({});",
                    gone.iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            );
        }
        let set: Vec<String> = des
            .storage_params
            .iter()
            .filter(|p| !cur.storage_params.contains(p))
            .map(|(k, v)| format!("{k} = {v}"))
            .collect();
        if !set.is_empty() {
            let mut step = Step::live(format!("ALTER TABLE {tq} SET ({});", set.join(", ")));
            if set.iter().any(|p| p.starts_with("fillfactor ")) {
                step = step.note(
                    "rooq: fillfactor applies to pages written from now on; existing pages keep their fill until the table is rewritten (VACUUM FULL, REPACK or pg_repack)",
                );
            }
            b.push(Phase::TableExtras, step);
        }
    }
    if cur.rls != des.rls {
        b.push(
            Phase::TableExtras,
            Step::live(ddl::rls_statements(des, des.rls, des.rls_force).remove(0)),
        );
    }
    if cur.rls_force != des.rls_force {
        b.push(
            Phase::TableExtras,
            Step::live(ddl::rls_statements(des, des.rls, des.rls_force).remove(1)),
        );
    }
    for p in &cur.policies {
        if des.policy(&p.name) != Some(p) {
            b.push(Phase::DropConstraints, Step::live(ddl::drop_policy(des, p)));
        }
    }
    for p in &des.policies {
        if cur.policy(&p.name) != Some(p) {
            let sp = src.policy(&p.name).cloned().unwrap_or_else(|| p.clone());
            b.push(Phase::TableExtras, Step::live(ddl::create_policy(des, &sp)));
        }
    }
    let stat_sig = |st: &crate::model::Statistics, t: &Table| -> String {
        match &st.definition {
            Some(d) => d.replacen(&qualified(&t.schema, &st.name), "?", 1),
            None => ddl::create_statistics(t, st),
        }
    };
    for st in &cur.statistics {
        let keep = des
            .statistics_object(&st.name)
            .is_some_and(|d| stat_sig(d, des) == stat_sig(st, cur));
        if !keep {
            b.push(
                Phase::DropConstraints,
                Step::live(format!(
                    "DROP STATISTICS {};",
                    qualified(&des.schema, &st.name)
                )),
            );
        }
    }
    for st in &des.statistics {
        let exists = cur
            .statistics_object(&st.name)
            .is_some_and(|c| stat_sig(c, cur) == stat_sig(st, des));
        if !exists {
            let s = src
                .statistics_object(&st.name)
                .cloned()
                .unwrap_or_else(|| st.clone());
            b.push(
                Phase::TableExtras,
                Step::live(ddl::create_statistics(des, &s)),
            );
        }
    }
    for g in &cur.grants {
        if !des.grants.contains(g) {
            b.push(Phase::TableExtras, Step::live(ddl::grant(des, g, true)));
        }
    }
    for g in &des.grants {
        if !cur.grants.contains(g) {
            b.push(Phase::TableExtras, Step::live(ddl::grant(des, g, false)));
        }
    }
}

/// Storage, compression, statistics target and attribute options.
fn diff_column_properties(b: &mut Builder, t: &Table, cur: &Column, des: &Column) {
    let tq = t.qualified_name();
    let alter = |rest: String| format!("ALTER TABLE {tq} ALTER COLUMN {} {rest};", des.quoted());
    if cur.storage != des.storage {
        let st = des.storage.clone().unwrap_or_else(|| {
            if b.opts.pg_version >= 16 {
                "DEFAULT".into()
            } else {
                "EXTENDED".into()
            }
        });
        b.push(
            Phase::TableExtras,
            Step::live(alter(format!("SET STORAGE {st}"))),
        );
    }
    if cur.compression != des.compression {
        let c = des.compression.clone().unwrap_or_else(|| "default".into());
        b.push(
            Phase::TableExtras,
            Step::live(alter(format!("SET COMPRESSION {c}")))
                .lint("recompression", format!("{}.{}: existing values keep their compression until rewritten (REPACK / VACUUM FULL)", t.name, des.name)),
        );
    }
    if cur.statistics != des.statistics {
        b.push(
            Phase::TableExtras,
            Step::live(alter(format!(
                "SET STATISTICS {}",
                des.statistics.unwrap_or(-1)
            ))),
        );
    }
    if cur.options != des.options {
        let gone: Vec<&str> = cur
            .options
            .iter()
            .filter(|(k, _)| !des.options.iter().any(|(d, _)| d == k))
            .map(|(k, _)| k.as_str())
            .collect();
        if !gone.is_empty() {
            b.push(
                Phase::TableExtras,
                Step::live(alter(format!("RESET ({})", gone.join(", ")))),
            );
        }
        let set: Vec<String> = des
            .options
            .iter()
            .filter(|o| !cur.options.contains(o))
            .map(|(k, v)| format!("{k} = {v}"))
            .collect();
        if !set.is_empty() {
            b.push(
                Phase::TableExtras,
                Step::live(alter(format!("SET ({})", set.join(", ")))),
            );
        }
    }
    if cur.security_labels != des.security_labels {
        for (p, _) in &cur.security_labels {
            if !des.security_labels.iter().any(|(dp, _)| dp == p) {
                b.push(Phase::TableExtras, Step::live(ddl::security_label(t, des, p, None)));
            }
        }
        for (p, l) in &des.security_labels {
            if !cur.security_labels.contains(&(p.clone(), l.clone())) {
                b.push(Phase::TableExtras, Step::live(ddl::security_label(t, des, p, Some(l))));
            }
        }
    }
}

fn lint_enum_values(mut main: Vec<Step>) -> Vec<Step> {
    let added: Vec<(usize, String)> = main
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s.sql.split_once(" ADD VALUE ").map(|(_, rest)| {
                (
                    i,
                    rest.split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_end_matches(';')
                        .to_string(),
                )
            })
        })
        .collect();
    for (i, label) in added {
        let used = main
            .iter()
            .enumerate()
            .any(|(j, s)| j != i && s.live && s.sql.contains(&label));
        if used {
            main[i].lints.push(Lint {
                id: "enum-value-used-in-same-tx",
                message: format!("{label} is added and used in one migration; PostgreSQL rejects that inside a transaction. Move the ADD VALUE to its own migration"),
            });
        }
    }
    main
}

fn diff_enum(
    b: &mut Builder,
    current: &SchemaModel,
    desired: &SchemaModel,
    cur: &EnumType,
    des: &EnumType,
) {
    let q = des.qualified_name();
    // Additive: every current label survives, in the same relative order.
    let kept: Vec<&String> = des
        .labels
        .iter()
        .filter(|l| cur.labels.contains(l))
        .collect();
    let additive =
        kept.len() == cur.labels.len() && kept.iter().zip(&cur.labels).all(|(a, b)| *a == b);
    if additive {
        let mut present: Vec<String> = cur.labels.clone();
        for (i, label) in des.labels.iter().enumerate() {
            if present.contains(label) {
                continue;
            }
            let placement = match des.labels[..i].iter().rev().find(|l| present.contains(l)) {
                Some(prev) => format!(" AFTER {}", quote_literal(prev)),
                None => match des.labels[i + 1..].iter().find(|l| present.contains(l)) {
                    Some(next) => format!(" BEFORE {}", quote_literal(next)),
                    None => String::new(),
                },
            };
            b.push(
                Phase::Types,
                Step::live(format!(
                    "ALTER TYPE {q} ADD VALUE {}{placement};",
                    quote_literal(label)
                )),
            );
            present.push(label.clone());
        }
        return;
    }
    // Removal or reordering: rebuild the type.
    let old = format!("{}__rooq_old", des.name);
    let mut sql = vec![
        format!("ALTER TYPE {q} RENAME TO {};", quote_ident(&old)),
        ddl::create_enum(des),
    ];
    let old_q = qualified(&des.schema, &old);
    for t in &current.tables {
        for c in &t.columns {
            let array = c.ty == format!("{q}[]");
            if c.ty != q && !array {
                continue;
            }
            let target = if array { format!("{q}[]") } else { q.clone() };
            let via = if array { "text[]" } else { "text" };
            if c.default.is_some() {
                sql.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT;",
                    t.qualified_name(),
                    c.quoted()
                ));
            }
            sql.push(format!(
                "ALTER TABLE {} ALTER COLUMN {} TYPE {target} USING {}::{via}::{target};",
                t.qualified_name(),
                c.quoted(),
                c.quoted()
            ));
            let des_default = desired
                .table(&t.schema, &t.name)
                .and_then(|d| d.column(&c.name))
                .and_then(|d| {
                    b.src_column(t, &c.name)
                        .and_then(|s| s.default.clone())
                        .or_else(|| d.default.clone())
                });
            if let Some(d) = des_default {
                sql.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {d};",
                    t.qualified_name(),
                    c.quoted()
                ));
            }
        }
    }
    sql.push(format!("DROP TYPE {old_q};"));
    b.destructive(
        Phase::Types,
        sql.join("\n"),
        &format!("removes or reorders values of {q}; rows holding a removed value make the conversion fail"),
    );
}

fn is_volatile(expr: &str) -> bool {
    let e = expr.to_ascii_lowercase();
    [
        "clock_timestamp",
        "random(",
        "gen_random_uuid",
        "uuidv4",
        "uuidv7",
        "nextval(",
        "timeofday",
        "uuid_generate_v",
    ]
    .iter()
    .any(|f| e.contains(f))
}

/// Binary-coercible type changes that need no rewrite: widening `varchar`, or
/// `varchar` → `text`.
/// True when PostgreSQL changes the column type without rewriting the table
/// or checking values: a wider limit on the same type family.
fn binary_coercible(from: &str, to: &str) -> bool {
    // `name(args) suffix` → ("name suffix", args); `name` → (name, None).
    fn split(s: &str) -> (String, Option<Vec<u32>>) {
        let s = s.trim();
        match (s.find('('), s.find(')')) {
            (Some(open), Some(close)) if open < close => {
                let args = s[open + 1..close]
                    .split(',')
                    .map(|x| x.trim().parse().ok())
                    .collect();
                let name = format!("{} {}", s[..open].trim(), s[close + 1..].trim());
                (name.trim().to_string(), args)
            }
            _ => (s.to_string(), None),
        }
    }
    fn family(name: &str) -> &str {
        match name {
            "varchar" | "character varying" => "varchar",
            "varbit" | "bit varying" => "varbit",
            "timestamp" | "timestamp without time zone" => "timestamp",
            "timestamptz" | "timestamp with time zone" => "timestamptz",
            "time" | "time without time zone" => "time",
            "timetz" | "time with time zone" => "timetz",
            "interval" => "interval",
            other => other,
        }
    }
    let (fname, fargs) = split(from);
    let (tname, targs) = split(to);
    let (ff, tf) = (family(&fname), family(&tname));
    match (ff, tf) {
        // varchar(n) → varchar(m ≥ n), unconstrained varchar or text.
        ("varchar", "text") => true,
        ("text", "varchar") => targs.is_none(),
        ("varchar", "varchar") | ("varbit", "varbit") => match (fargs, targs) {
            (_, None) => true,
            (Some(a), Some(b)) => b[0] >= a[0],
            (None, Some(_)) => false,
        },
        // numeric(p, s) → numeric(p' ≥ p, s) or unconstrained numeric.
        ("numeric", "numeric") => match (fargs, targs) {
            (_, None) => true,
            (Some(a), Some(b)) => {
                let (ps, ss) = (a[0], a.get(1).copied().unwrap_or(0));
                let (pt, st) = (b[0], b.get(1).copied().unwrap_or(0));
                st == ss && pt >= ps
            }
            (None, Some(_)) => false,
        },
        // More fractional-second precision.
        (a, b)
            if a == b
                && matches!(
                    a,
                    "timestamp" | "timestamptz" | "time" | "timetz" | "interval"
                ) =>
        {
            match (fargs, targs) {
                (_, None) => true,
                (Some(x), Some(y)) => y[0] >= x[0],
                (None, Some(_)) => false,
            }
        }
        _ => false,
    }
}

fn mentions(def: &str, column: &str) -> bool {
    let bytes = def.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    def.match_indices(column).any(|(i, _)| {
        let before = i == 0 || !is_word(bytes[i - 1]);
        let end = i + column.len();
        let after = end >= bytes.len() || !is_word(bytes[end]);
        before && after
    })
}

/// Constraints compare by definition; the validation state is compared separately.
fn constraint_sig(c: &Constraint) -> String {
    ddl::constraint_body(c, false).replace(" NOT VALID", "")
}

fn index_sig(t: &Table, i: &Index) -> String {
    match &i.definition {
        Some(def) => def.replacen(&format!(" {} ON ", quote_ident(&i.name)), " ? ON ", 1),
        None => {
            let mut anon = i.clone();
            anon.name = "?".into();
            ddl::create_index(t, &anon, false)
        }
    }
}

fn diff_table(b: &mut Builder, cur: &Table, des: &Table) {
    let tq = des.qualified_name();
    let mut recreated: HashSet<String> = HashSet::new();

    // Columns.
    for c in &des.columns {
        match cur.column(&c.name) {
            None => {
                add_column(b, des, c);
                let s = source_column(b, des, c);
                for sql in ddl::column_properties(des, &s) {
                    b.push(Phase::TableExtras, Step::live(sql));
                }
            }
            Some(cc) => {
                if alter_column(b, des, cc, c) {
                    recreated.insert(c.name.clone());
                }
                diff_column_properties(b, des, cc, c);
            }
        }
    }
    for c in &cur.columns {
        if des.column(&c.name).is_none() {
            b.destructive(
                Phase::Destructive,
                format!("ALTER TABLE {tq} DROP COLUMN {};", c.quoted()),
                &format!("drops column {}.{} and its data", des.name, c.name),
            );
        }
    }
    let touches_recreated = |def: &str| recreated.iter().any(|c| mentions(def, c));

    // Constraints: matched by name, then by definition (renames).
    let mut renamed_from: HashSet<String> = HashSet::new();
    for c in &des.constraints {
        let sig = constraint_sig(c);
        match cur.constraint(&c.name) {
            Some(cc) if constraint_sig(cc) == sig && !touches_recreated(&sig) => {
                let tolerated = b.src_constraint(des, &c.name).is_some_and(|s| s.not_valid);
                if !cc.validated && !cc.not_enforced && !tolerated {
                    b.push(
                        Phase::AddConstraints,
                        Step::live(format!(
                            "ALTER TABLE {tq} VALIDATE CONSTRAINT {};",
                            quote_ident(&c.name)
                        )),
                    );
                }
            }
            Some(cc) => {
                if !touches_recreated(&sig) {
                    b.push(
                        Phase::DropConstraints,
                        Step::live(format!(
                            "ALTER TABLE {tq} DROP CONSTRAINT {};",
                            quote_ident(&cc.name)
                        )),
                    );
                }
                add_constraint(b, des, c);
            }
            None => {
                let twin = cur.constraints.iter().find(|cc| {
                    des.constraint(&cc.name).is_none()
                        && !renamed_from.contains(&cc.name)
                        && constraint_sig(cc) == sig
                });
                match twin {
                    Some(cc) => {
                        renamed_from.insert(cc.name.clone());
                        b.push(
                            Phase::DropConstraints,
                            Step::live(format!(
                                "ALTER TABLE {tq} RENAME CONSTRAINT {} TO {};",
                                quote_ident(&cc.name),
                                quote_ident(&c.name)
                            )),
                        );
                    }
                    None => add_constraint(b, des, c),
                }
            }
        }
    }
    for cc in &cur.constraints {
        if des.constraint(&cc.name).is_none() && !renamed_from.contains(&cc.name) {
            b.push(
                Phase::DropConstraints,
                Step::live(format!(
                    "ALTER TABLE {tq} DROP CONSTRAINT {};",
                    quote_ident(&cc.name)
                )),
            );
        }
    }

    // Indexes: matched by name, then by definition.
    let mut renamed_idx: HashSet<String> = HashSet::new();
    for i in &des.indexes {
        let sig = index_sig(des, i);
        match cur.index(&i.name) {
            Some(ci) if index_sig(cur, ci) == sig && !touches_recreated(&sig) => {}
            Some(ci) => {
                if !touches_recreated(&sig) {
                    b.push(
                        Phase::DropIndexes,
                        Step::live(format!("DROP INDEX {};", qualified(&des.schema, &ci.name))),
                    );
                }
                create_index_concurrently(b, des, i);
            }
            None => {
                let twin = cur.indexes.iter().find(|ci| {
                    des.index(&ci.name).is_none()
                        && !renamed_idx.contains(&ci.name)
                        && index_sig(cur, ci) == sig
                });
                match twin {
                    Some(ci) => {
                        renamed_idx.insert(ci.name.clone());
                        b.push(
                            Phase::DropIndexes,
                            Step::live(format!(
                                "ALTER INDEX {} RENAME TO {};",
                                qualified(&des.schema, &ci.name),
                                quote_ident(&i.name)
                            )),
                        );
                    }
                    None => create_index_concurrently(b, des, i),
                }
            }
        }
    }
    for ci in &cur.indexes {
        if des.index(&ci.name).is_none() && !renamed_idx.contains(&ci.name) {
            b.push(
                Phase::DropIndexes,
                Step::live(format!("DROP INDEX {};", qualified(&des.schema, &ci.name))),
            );
        }
    }

    diff_table_extras(b, cur, des);

    // Comments.
    let src_t = b.src_table(&des.schema, &des.name).cloned();
    let table_comment = src_t
        .as_ref()
        .map(|s| s.comment.clone())
        .unwrap_or_else(|| des.comment.clone());
    if cur.comment != des.comment {
        let mut t = des.clone();
        t.comment = table_comment;
        b.push(Phase::Comments, Step::live(ddl::comment_on_table(&t)));
    }
    for c in &des.columns {
        let cur_comment = cur.column(&c.name).and_then(|cc| cc.comment.clone());
        let existed = cur.column(&c.name).is_some();
        let changed = if existed {
            cur_comment != c.comment
        } else {
            c.comment.is_some()
        };
        if changed {
            b.push(Phase::Comments, Step::live(ddl::comment_on_column(des, c)));
        }
    }
}

/// The column as declared in source when available (readable defaults and
/// expressions), with the desired catalog state's flags.
fn source_column(b: &Builder, t: &Table, c: &Column) -> Column {
    match b.src_column(t, &c.name) {
        Some(s) => s.clone(),
        None => c.clone(),
    }
}

fn add_column(b: &mut Builder, t: &Table, c: &Column) {
    let tq = t.qualified_name();
    let s = source_column(b, t, c);
    let needs_value =
        c.not_null && c.default.is_none() && c.identity.is_none() && c.generated.is_none();
    if !needs_value {
        let mut step = Step::live(format!(
            "ALTER TABLE {tq} ADD COLUMN {} {};",
            c.quoted(),
            ddl::column_body(&s)
        ));
        if let Some(d) = &s.default {
            if is_volatile(d) {
                step = step.lint(
                    "volatile-default",
                    format!(
                        "DEFAULT {d} is volatile: adding {} rewrites {}",
                        c.name, t.name
                    ),
                );
            }
        }
        if c.identity.is_some() || c.generated.as_ref().is_some_and(|g| g.stored) {
            step = step.lint(
                "table-rewrite",
                format!("adding {} fills every existing row of {}", c.name, t.name),
            );
        }
        b.push(Phase::AlterColumns, step);
        return;
    }

    // `not_null(not_valid)`: existing rows may stay NULL; new rows need a value.
    if s.not_null_not_valid && b.opts.pg_version >= 18 {
        let mut nullable = s.clone();
        nullable.not_null = false;
        nullable.not_null_name = None;
        b.push(
            Phase::AlterColumns,
            Step::live(format!("ALTER TABLE {tq} ADD COLUMN {} {};", c.quoted(), ddl::column_body(&nullable))),
        );
        for step in set_not_null(b.opts.pg_version, t, &s) {
            b.push(Phase::AlterColumns, step);
        }
        return;
    }

    // NOT NULL without a default on an existing table: 3-step recipe.
    let mut nullable = s.clone();
    nullable.not_null = false;
    nullable.not_null_name = None;
    let lint_msg = format!("{} may have rows; {} needs a value", t.name, c.name);
    b.push(
        Phase::AlterColumns,
        Step::live(format!("ALTER TABLE {tq} ADD COLUMN {} {};", c.quoted(), ddl::column_body(&nullable)))
            .lint("not-null-without-default", lint_msg)
            .note("Provide #[rooq(backfill = \"…\")] or edit this migration. Generated as a 3-step recipe:"),
    );
    match &s.backfill {
        Some(expr) => b.push(
            Phase::AlterColumns,
            Step::live(format!(
                "UPDATE {tq} SET {} = {expr} WHERE {} IS NULL;",
                c.quoted(),
                c.quoted()
            )),
        ),
        None => b.push(
            Phase::AlterColumns,
            Step::commented(format!(
                "UPDATE {tq} SET {} = … ;            -- ← fill in (rooq: review)",
                c.quoted()
            )),
        ),
    }
    for step in set_not_null(b.opts.pg_version, t, &s) {
        b.push(Phase::AlterColumns, step);
    }
}

/// Adds `NOT NULL` to an existing column without a long `ACCESS EXCLUSIVE` scan.
fn set_not_null(pg_version: u32, t: &Table, c: &Column) -> Vec<Step> {
    let tq = t.qualified_name();
    if pg_version >= 18 {
        let name = c
            .not_null_name
            .clone()
            .unwrap_or_else(|| ident::not_null_name(&t.name, &c.name));
        let mut steps = vec![Step::live(format!(
            "ALTER TABLE {tq} ADD CONSTRAINT {} NOT NULL {}{} NOT VALID;",
            quote_ident(&name),
            c.quoted(),
            if c.not_null_no_inherit { " NO INHERIT" } else { "" }
        ))];
        if c.not_null_not_valid {
            // A tolerated state; validated once `not_valid` is removed.
            let first = steps.remove(0);
            steps.push(first.note(
                "not_null(not_valid): existing rows are not checked; remove not_valid after the backfill to VALIDATE",
            ));
        } else {
            steps.push(Step::live(format!(
                "ALTER TABLE {tq} VALIDATE CONSTRAINT {};",
                quote_ident(&name)
            )));
        }
        steps
    } else {
        let name = ident::make_object_name(&t.name, &c.name, "not_null");
        vec![
            Step::live(format!(
                "ALTER TABLE {tq} ADD CONSTRAINT {} CHECK ({} IS NOT NULL) NOT VALID;",
                quote_ident(&name),
                c.quoted()
            )),
            Step::live(format!(
                "ALTER TABLE {tq} VALIDATE CONSTRAINT {};",
                quote_ident(&name)
            )),
            Step::live(format!(
                "ALTER TABLE {tq} ALTER COLUMN {} SET NOT NULL;",
                c.quoted()
            )),
            Step::live(format!(
                "ALTER TABLE {tq} DROP CONSTRAINT {};",
                quote_ident(&name)
            )),
        ]
    }
}

/// Emits the statements that change column `cur` into `des`. Returns `true`
/// when the column had to be dropped and re-added (its indexes and constraints
/// then need recreating).
fn alter_column(b: &mut Builder, t: &Table, cur: &Column, des: &Column) -> bool {
    let tq = t.qualified_name();
    let col = des.quoted();
    let s = source_column(b, t, des);
    let alter = |rest: String| format!("ALTER TABLE {tq} ALTER COLUMN {col} {rest};");

    // Generated-ness changes that PostgreSQL can't do in place: drop and re-add.
    let gen_rebuild = match (&cur.generated, &des.generated) {
        (Some(cg), Some(dg)) => {
            cg.stored != dg.stored || (cg.expr != dg.expr && b.opts.pg_version < 17)
        }
        (None, Some(_)) => true,
        (Some(cg), None) => !cg.stored,
        (None, None) => false,
    };
    if gen_rebuild || (cur.ty != des.ty && des.generated.is_some()) {
        let step = Step::live(format!(
            "ALTER TABLE {tq} DROP COLUMN {col};\nALTER TABLE {tq} ADD COLUMN {col} {};",
            ddl::column_body(&s)
        ))
        .lint(
            "table-rewrite",
            format!(
                "{}.{} is dropped and re-added to change how it is generated",
                t.name, des.name
            ),
        );
        b.push(Phase::AlterColumns, step);
        if s.comment.is_some() {
            b.push(Phase::Comments, Step::live(ddl::comment_on_column(t, &s)));
        }
        return true;
    }

    let type_changed = cur.ty != des.ty || cur.collation != des.collation;
    // A change PostgreSQL makes without converting values (no rewrite).
    let cheap_type_change = cur.ty == des.ty || binary_coercible(&cur.ty, &des.ty);
    let default_changed = cur.default != des.default;
    // The default must be dropped before a converting type change: it may not cast.
    let recast_default = type_changed && !cheap_type_change;

    // The old default goes when it is removed, or before a converting type
    // change (the new one is set afterwards).
    if cur.default.is_some() && (recast_default || (default_changed && des.default.is_none())) {
        b.push(
            Phase::AlterColumns,
            Step::live(alter("DROP DEFAULT".into())),
        );
    }

    if type_changed {
        let ty = s.ty.clone();
        let collate = s
            .collation
            .as_ref()
            .map(|c| format!(" COLLATE {c}"))
            .unwrap_or_default();
        if cheap_type_change {
            let mut step = Step::live(alter(format!("TYPE {ty}{collate}")));
            if cur.collation != des.collation {
                step = step.lint(
                    "table-rewrite",
                    format!(
                        "changing the collation of {} rebuilds its indexes",
                        des.name
                    ),
                );
            }
            b.push(Phase::AlterColumns, step);
        } else {
            b.push(
                Phase::AlterColumns,
                Step::live(alter(format!(
                    "TYPE {ty}{collate} USING {}",
                    s.using.clone().unwrap_or_else(|| format!("{col}::{ty}"))
                )))
                .lint(
                    "table-rewrite",
                    format!(
                        "{}.{}: {} → {} rewrites the table under ACCESS EXCLUSIVE",
                        t.name, des.name, cur.ty, des.ty
                    ),
                ),
            );
        }
    }

    if cur.not_null && !des.not_null && des.identity.is_none() {
        b.push(
            Phase::AlterColumns,
            Step::live(alter("DROP NOT NULL".into())),
        );
    }

    // Generated expression change in place (PG17+).
    if let (Some(cg), Some(dg)) = (&cur.generated, &des.generated) {
        if cg.expr != dg.expr {
            let expr = s
                .generated
                .as_ref()
                .map(|g| g.expr.clone())
                .unwrap_or_else(|| dg.expr.clone());
            let mut step = Step::live(alter(format!("SET EXPRESSION AS ({expr})")));
            if dg.stored {
                step = step.lint(
                    "table-rewrite",
                    format!("a stored expression change rewrites {}", t.name),
                );
            }
            b.push(Phase::AlterColumns, step);
        }
    }
    if let (Some(cg), None) = (&cur.generated, &des.generated) {
        if cg.stored {
            b.push(
                Phase::AlterColumns,
                Step::live(alter("DROP EXPRESSION".into())),
            );
        }
    }

    // Identity.
    match (&cur.identity, &des.identity) {
        (None, Some(di)) => {
            if !cur.not_null {
                b.push(
                    Phase::AlterColumns,
                    Step::live(alter("SET NOT NULL".into())),
                );
            }
            let mut body = Column::new(&des.name, &des.ty, true);
            body.identity = Some(s.identity.clone().unwrap_or_else(|| di.clone()));
            let ident_sql = ddl::column_body(&body);
            let generated = ident_sql
                .split_once(' ')
                .map(|x| x.1)
                .unwrap_or("")
                .to_string();
            b.push(
                Phase::AlterColumns,
                Step::live(format!(
                    "{}\nSELECT setval(pg_get_serial_sequence({}, {}), COALESCE(max({col}), 0) + 1, false) FROM {tq};",
                    alter(format!("ADD {generated}")),
                    quote_literal(&tq),
                    quote_literal(&des.name)
                ))
                .note("the sequence continues after the largest existing value"),
            );
        }
        (Some(_), None) => b.push(
            Phase::AlterColumns,
            Step::live(alter("DROP IDENTITY".into())),
        ),
        (Some(ci), Some(di)) if ci != di => {
            let mut parts = Vec::new();
            if ci.always != di.always {
                parts.push(if di.always {
                    "SET GENERATED ALWAYS".to_string()
                } else {
                    "SET GENERATED BY DEFAULT".into()
                });
            }
            if ci.increment != di.increment {
                parts.push(format!("SET INCREMENT BY {}", di.increment.unwrap_or(1)));
            }
            if ci.start != di.start {
                if let Some(v) = di.start {
                    parts.push(format!("SET START WITH {v}"));
                }
            }
            if ci.min_value != di.min_value {
                parts.push(match di.min_value {
                    Some(v) => format!("SET MINVALUE {v}"),
                    None => "SET NO MINVALUE".into(),
                });
            }
            if ci.max_value != di.max_value {
                parts.push(match di.max_value {
                    Some(v) => format!("SET MAXVALUE {v}"),
                    None => "SET NO MAXVALUE".into(),
                });
            }
            if ci.cache != di.cache {
                parts.push(format!("SET CACHE {}", di.cache.unwrap_or(1)));
            }
            if ci.cycle != di.cycle {
                parts.push(if di.cycle {
                    "SET CYCLE".into()
                } else {
                    "SET NO CYCLE".into()
                });
            }
            if !parts.is_empty() {
                b.push(Phase::AlterColumns, Step::live(alter(parts.join(" "))));
            }
            if ci.sequence_name != di.sequence_name {
                let default = || ident::make_object_name(&t.name, &des.name, "seq");
                let old = ci.sequence_name.clone().unwrap_or_else(default);
                let new = di.sequence_name.clone().unwrap_or_else(default);
                b.push(
                    Phase::AlterColumns,
                    Step::live(format!(
                        "ALTER SEQUENCE {} RENAME TO {};",
                        rooq_exec::ident::qualified(&t.schema, &old),
                        quote_ident(&new)
                    )),
                );
            }
        }
        _ => {}
    }

    if cur.not_null && des.not_null && des.identity.is_none() && b.opts.pg_version >= 18 {
        let cur_name = cur
            .not_null_name
            .clone()
            .unwrap_or_else(|| ident::not_null_name(&t.name, &cur.name));
        let mut name = cur_name.clone();
        if let Some(wanted) = &s.not_null_name {
            if *wanted != cur_name {
                b.push(
                    Phase::AlterColumns,
                    Step::live(format!(
                        "ALTER TABLE {tq} RENAME CONSTRAINT {} TO {};",
                        quote_ident(&cur_name),
                        quote_ident(wanted)
                    )),
                );
                name = wanted.clone();
            }
        }
        if cur.not_null_no_inherit != s.not_null_no_inherit {
            b.push(
                Phase::AlterColumns,
                Step::live(format!(
                    "ALTER TABLE {tq} ALTER CONSTRAINT {} {}INHERIT;",
                    quote_ident(&name),
                    if s.not_null_no_inherit { "NO " } else { "" }
                )),
            );
        }
        if !cur.not_null_validated && !s.not_null_not_valid {
            b.push(
                Phase::AlterColumns,
                Step::live(format!(
                    "ALTER TABLE {tq} VALIDATE CONSTRAINT {};",
                    quote_ident(&name)
                ))
                .note("not_null(not_valid) was removed: existing rows are checked now"),
            );
        }
    }

    if !cur.not_null && des.not_null && des.identity.is_none() {
        let mut col_src = s.clone();
        col_src.name = des.name.clone();
        let mut steps = set_not_null(b.opts.pg_version, t, &col_src).into_iter();
        if let Some(first) = steps.next() {
            // With not_null(not_valid) nothing is validated: no lint.
            let first = if s.not_null_not_valid {
                first
            } else {
                first.lint("not-null-without-validation", format!(
                    "{}.{} becomes NOT NULL: validated separately to avoid a long ACCESS EXCLUSIVE scan; rows with NULL make VALIDATE fail",
                    t.name, des.name
                ))
            };
            b.push(Phase::AlterColumns, first);
        }
        for step in steps {
            b.push(Phase::AlterColumns, step);
        }
    }

    if let Some(d) = &des.default {
        if default_changed || (recast_default && cur.default.is_some()) {
            let text = s.default.clone().unwrap_or_else(|| d.clone());
            b.push(
                Phase::AlterColumns,
                Step::live(alter(format!("SET DEFAULT {text}"))),
            );
        }
    }
    false
}

fn add_constraint(b: &mut Builder, t: &Table, c: &Constraint) {
    let src = b
        .src_constraint(t, &c.name)
        .cloned()
        .unwrap_or_else(|| c.clone());
    let tq = t.qualified_name();
    match &c.kind {
        ConstraintKind::ForeignKey { .. } | ConstraintKind::Check { .. } => {
            let phase = if matches!(c.kind, ConstraintKind::ForeignKey { .. }) {
                Phase::AddForeignKeys
            } else {
                Phase::AddConstraints
            };
            let mut plain = src.clone();
            plain.definition = src.definition.as_ref().map(|d| d.replace(" NOT VALID", ""));
            // NOT ENFORCED constraints can't be NOT VALID (nothing is checked).
            let enforced = !c.not_enforced && !src.not_enforced;
            b.push(phase, Step::live(ddl::add_constraint(t, &plain, enforced)));
            if enforced && !src.not_valid {
                b.push(
                    phase,
                    Step::live(format!(
                        "ALTER TABLE {tq} VALIDATE CONSTRAINT {};",
                        quote_ident(&c.name)
                    )),
                );
            }
        }
        ConstraintKind::PrimaryKey {
            without_overlaps: true,
            ..
        }
        | ConstraintKind::Unique {
            without_overlaps: true,
            ..
        } => {
            b.push(
                Phase::AddConstraints,
                Step::live(ddl::add_constraint(t, &src, false)).lint(
                    "access-exclusive-lock",
                    format!(
                        "adding temporal key {} builds its GiST index under ACCESS EXCLUSIVE",
                        c.name
                    ),
                ),
            );
        }
        ConstraintKind::PrimaryKey {
            columns, include, ..
        }
        | ConstraintKind::Unique {
            columns, include, ..
        } => {
            // Build the index without blocking writes, then attach it.
            let nnd = matches!(
                c.kind,
                ConstraintKind::Unique {
                    nulls_not_distinct: true,
                    ..
                }
            );
            let idx = Index {
                name: c.name.clone(),
                unique: true,
                method: None,
                columns: columns.clone(),
                expr: None,
                where_: None,
                include: include.clone(),
                nulls_not_distinct: nnd,
                opclass: None,
                with_: None,
                tablespace: None,
                definition: None,
            };
            let kw = if matches!(c.kind, ConstraintKind::PrimaryKey { .. }) {
                "PRIMARY KEY"
            } else {
                "UNIQUE"
            };
            let mut attach = format!(
                "ALTER TABLE {tq} ADD CONSTRAINT {} {kw} USING INDEX {}",
                quote_ident(&c.name),
                quote_ident(&c.name)
            );
            if c.deferrable {
                attach.push_str(" DEFERRABLE");
                if c.initially_deferred {
                    attach.push_str(" INITIALLY DEFERRED");
                }
            }
            attach.push(';');
            b.concurrent
                .push(Step::live(ddl::create_index(t, &idx, true)));
            b.concurrent.push(Step::live(attach));
        }
        ConstraintKind::Exclusion { .. } => {
            b.push(
                Phase::AddConstraints,
                Step::live(ddl::add_constraint(t, &src, false)).lint(
                    "access-exclusive-lock",
                    format!(
                        "adding exclusion constraint {} scans {} under ACCESS EXCLUSIVE",
                        c.name, t.name
                    ),
                ),
            );
        }
    }
}

fn create_index_concurrently(b: &mut Builder, t: &Table, i: &Index) {
    let src = b
        .src_index(t, &i.name)
        .cloned()
        .unwrap_or_else(|| i.clone());
    let step = hot_lint(b, t, &src, Step::live(ddl::create_index(t, &src, true)));
    b.concurrent.push(step);
}

/// The `index-blocks-hot` lint: an index on a column every store writes, on a
/// table tuned for HOT updates, turns every update into a non-HOT one.
fn hot_lint(b: &Builder, t: &Table, i: &Index, step: Step) -> Step {
    let (src_t, pg) = match b.src.and_then(|s| s.table(&t.schema, &t.name).map(|st| (st, s.pg_version))) {
        Some((st, pg)) => (st, pg),
        None => (t, 16),
    };
    let mut probe = src_t.clone();
    probe.storage_params = if src_t.storage_params.is_empty() {
        t.storage_params.clone()
    } else {
        src_t.storage_params.clone()
    };
    let cols = probe.index_blocks_hot(i, pg);
    if cols.is_empty() {
        step
    } else {
        step.lint(
            "index-blocks-hot",
            format!(
                "{}: index {} covers {} which every update writes; updates of {} can no longer be HOT (drop the index, or use BRIN on PG16+)",
                t.name,
                i.name,
                cols.join(", "),
                t.name
            ),
        )
    }
}

#[cfg(test)]
mod coercion_tests {
    use super::binary_coercible as bc;

    #[test]
    fn widening_without_rewrite() {
        assert!(bc("character varying(10)", "character varying(20)"));
        assert!(bc("character varying(10)", "text"));
        assert!(!bc("character varying(20)", "character varying(10)"));
        assert!(!bc("text", "character varying(10)"));
        assert!(bc("numeric(10,2)", "numeric(12,2)"));
        assert!(bc("numeric(10,2)", "numeric"));
        assert!(!bc("numeric(10,2)", "numeric(12,3)"));
        assert!(!bc("numeric(10,2)", "numeric(8,2)"));
        assert!(!bc("numeric", "numeric(10,2)"));
        assert!(bc(
            "timestamp(3) with time zone",
            "timestamp(6) with time zone"
        ));
        assert!(bc("timestamptz(3)", "timestamptz"));
        assert!(!bc(
            "timestamp(3) without time zone",
            "timestamp(3) with time zone"
        ));
        assert!(!bc("integer", "bigint"));
    }
}
