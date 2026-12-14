//! Builds a [`SchemaModel`] from entity metadata.
//!
//! [`ModelBuilder`] is the bridge between the entity macros and the schema
//! model. The [`SchemaDef::model`](crate::SchemaDef::model) implementation
//! that `rooq::schema!` generates creates a builder, feeds it every
//! declaration of the `schema!` block (schemas, extensions, types, tenancy,
//! roles, entities, views, sequences, partitions, publications, raw SQL) and
//! calls [`ModelBuilder::build`].
//!
//! Building resolves what the entity metadata leaves open: foreign-key
//! targets, constraint and index names, the types used by columns, join
//! tables of many-to-many relations, and the tables, functions, triggers,
//! policies and grants that entity features imply (history, outbox, tenancy,
//! roles, …).
//!
//! You rarely need this module directly: declare the schema with
//! `rooq::schema!` and call `AppSchema::model()`.
//!
//! # Examples
//!
//! ```
//! # use rooq::prelude::*;
//! # use rooq_doc_schema::*;
//! // What `AppSchema::model()` does, by hand.
//! let model = rooq::schema::ModelBuilder::new(18)
//!     .custom_type(<BookStatus as PgType>::custom_type())
//!     .entity(<Author as Entity>::META)
//!     .entity(<Book as Entity>::META)
//!     .entity(<Genre as Entity>::META)
//!     .build();
//!
//! assert_eq!(model, AppSchema::model());
//! ```

use std::collections::HashSet;

use rooq_exec::ident;
use rooq_exec::meta::{ConstraintKind as MetaKind, EntityMeta, ViewMeta};
use rooq_exec::types::{CustomTypeKind, CustomTypeMeta};

use crate::model::{
    Column, CompositeType, Constraint, ConstraintKind, DomainType, EnumType, Function, Generated,
    Grant, Identity, Index, Partition, Policy, Publication, PublicationTable, RangeType,
    SchemaModel, Statistics, Table, Trigger, View,
};

/// Shared-table tenancy settings: `tenancy = shared(column = …, ty = …, setting = …)` in `schema!`.
///
/// Every tenant-scoped table gets the tenant column and a forced row-level
/// security policy that compares it with the transaction setting, so a
/// session sees only its tenant's rows. Set with [`ModelBuilder::tenancy`].
#[derive(Clone, Debug)]
pub struct Tenancy {
    /// The tenant column added to tenant-scoped tables, such as `tenant_id`.
    pub column: String,
    /// The tenant column's SQL type, such as `bigint` or `uuid`.
    pub sql_type: String,
    /// The setting holding the current tenant, such as `app.tenant_id`.
    pub setting: String,
}

/// Database roles that receive generated grants: `roles { owner, runtime, readonly }` in `schema!`.
///
/// Rooq never creates roles; they must exist before migrations run. Set with
/// [`ModelBuilder::roles`].
#[derive(Clone, Debug, Default)]
pub struct Roles {
    /// The role that owns the objects and runs migrations; default privileges are set for it.
    pub owner: Option<String>,
    /// The role the application connects as: read and write access to entity tables.
    pub runtime: Option<String>,
    /// A read-only role: `SELECT` on entity tables.
    pub readonly: Option<String>,
}

/// The transactional outbox table that every `publish` writes to and `rooq relay` reads.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::schema::OUTBOX_TABLE, "rooq_outbox");
/// ```
pub const OUTBOX_TABLE: &str = "rooq_outbox";
/// The table holding idempotency keys, added by `idempotency = true` in `schema!`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::schema::IDEMPOTENCY_TABLE, "rooq_idempotency");
/// ```
pub const IDEMPOTENCY_TABLE: &str = "rooq_idempotency";
/// The shared audit table of entities with `history(mode = "changes")`.
///
/// One row per change, with the changed columns as `jsonb`.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::schema::AUDIT_TABLE, "rooq_audit");
/// ```
pub const AUDIT_TABLE: &str = "rooq_audit";

struct PublicationDef {
    name: String,
    /// `(entity, field names, row filter)`.
    tables: Vec<(&'static EntityMeta, Vec<String>, Option<String>)>,
}

/// Collects a schema's declarations, then resolves them into a [`SchemaModel`].
///
/// The setters record declarations in any order and return `&mut Self` for
/// chaining; [`build`](Self::build) resolves names, foreign-key targets and
/// implied objects. Each setter corresponds to a `schema!` key; the code
/// `rooq::schema!` generates is the usual caller.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::ModelBuilder;
///
/// let mut b = ModelBuilder::new(18);
/// b.extension("pg_trgm")
///     .entity(<Author as Entity>::META)
///     .entity(<Book as Entity>::META)
///     .entity(<Genre as Entity>::META);
/// let model = b.build();
///
/// assert_eq!(model.extensions, ["pg_trgm"]);
/// // The join table of `Book::genres` and the enum used by `Book::status` come along.
/// assert!(model.table("public", "book_genres").is_some());
/// assert!(model.enum_type("public", "book_status").is_some());
/// ```
pub struct ModelBuilder {
    pg_version: u32,
    schemas: Vec<String>,
    extensions: Vec<String>,
    types: Vec<CustomTypeMeta>,
    entities: Vec<&'static EntityMeta>,
    raw_sql: Vec<String>,
    tenancy: Option<Tenancy>,
    roles: Roles,
    outbox: bool,
    idempotency: bool,
    subject_keys: bool,
    publications: Vec<PublicationDef>,
    /// Days since 1970-01-01 used as "today" for initial managed partitions.
    today: Option<i64>,
    collations: Vec<crate::model::Collation>,
    sequences: Vec<crate::model::Sequence>,
    /// `partitions = [E in name for "bound"]`.
    extra_partitions: Vec<(&'static EntityMeta, String, String)>,
}

impl ModelBuilder {
    /// Creates an empty builder for a schema targeting PostgreSQL `pg_version` (`pg_version` in `schema!`).
    pub fn new(pg_version: u32) -> Self {
        ModelBuilder {
            pg_version,
            schemas: Vec::new(),
            extensions: Vec::new(),
            types: Vec::new(),
            entities: Vec::new(),
            raw_sql: Vec::new(),
            tenancy: None,
            roles: Roles::default(),
            outbox: false,
            idempotency: false,
            subject_keys: false,
            publications: Vec::new(),
            today: None,
            collations: Vec::new(),
            sequences: Vec::new(),
            extra_partitions: Vec::new(),
        }
    }

    /// Declares shared-table tenancy: `tenancy = shared(column, ty, setting)` in `schema!`.
    ///
    /// See [`Tenancy`] for what the arguments mean.
    pub fn tenancy(&mut self, column: &str, sql_type: &str, setting: &str) -> &mut Self {
        self.tenancy = Some(Tenancy {
            column: column.into(),
            sql_type: sql_type.into(),
            setting: setting.into(),
        });
        self
    }

    /// Declares the roles that receive generated grants: `roles { … }` in `schema!`.
    ///
    /// See [`Roles`]. Rooq never creates roles.
    pub fn roles(
        &mut self,
        owner: Option<&str>,
        runtime: Option<&str>,
        readonly: Option<&str>,
    ) -> &mut Self {
        self.roles = Roles {
            owner: owner.map(Into::into),
            runtime: runtime.map(Into::into),
            readonly: readonly.map(Into::into),
        };
        self
    }

    /// Adds the transactional outbox table, [`OUTBOX_TABLE`].
    pub fn outbox(&mut self) -> &mut Self {
        self.outbox = true;
        self
    }

    /// Adds the idempotency-key table used by `ctx.idempotent`, [`IDEMPOTENCY_TABLE`].
    pub fn idempotency(&mut self) -> &mut Self {
        self.idempotency = true;
        self
    }

    /// Adds the `rooq_subject_keys` table, where `TableKeys` stores wrapped per-subject data keys.
    ///
    /// Deleting a subject's key makes its encrypted values unreadable
    /// (crypto-shredding).
    pub fn subject_keys(&mut self) -> &mut Self {
        self.subject_keys = true;
        self
    }

    /// Declares a logical replication publication; add tables with [`publication_table`](Self::publication_table).
    ///
    /// Declaring the same name twice has no further effect.
    pub fn publication(&mut self, name: &str) -> &mut Self {
        if !self.publications.iter().any(|p| p.name == name) {
            self.publications.push(PublicationDef {
                name: name.into(),
                tables: Vec::new(),
            });
        }
        self
    }

    /// Adds an entity's table to publication `name`, declaring the publication if needed.
    ///
    /// `fields` is the column list by Rust field name (empty for every
    /// column) and `where_` an optional row filter in SQL.
    ///
    /// # Panics
    ///
    /// [`build`](Self::build) panics when the publication can't be
    /// replicated safely: `meta` is a view, a field name doesn't exist, a
    /// `pii` column would be published, the column list leaves out the
    /// replica identity, or the row filter uses columns that updates and
    /// deletes can't provide.
    pub fn publication_table(
        &mut self,
        name: &str,
        meta: &'static EntityMeta,
        fields: &[&str],
        where_: Option<&str>,
    ) -> &mut Self {
        self.publication(name);
        let p = self
            .publications
            .iter_mut()
            .find(|p| p.name == name)
            .expect("publication");
        p.tables.push((
            meta,
            fields.iter().map(|f| f.to_string()).collect(),
            where_.map(Into::into),
        ));
        self
    }

    /// Fixes "today", in days since the Unix epoch, for the initial managed partitions.
    ///
    /// Entities with `partitions(interval = …)` get partitions around the
    /// current date when the table is created. Tests set this for
    /// reproducible output; otherwise the system clock is used.
    pub fn today(&mut self, days_since_epoch: i64) -> &mut Self {
        self.today = Some(days_since_epoch);
        self
    }

    /// Declares a schema to create (`schemas = [...]` in `schema!`); `public` and duplicates are ignored.
    pub fn schema(&mut self, name: &str) -> &mut Self {
        if name != "public" && !self.schemas.iter().any(|s| s == name) {
            self.schemas.push(name.to_string());
        }
        self
    }

    /// Declares an extension to create (`extensions = [...]` in `schema!`); duplicates are ignored.
    pub fn extension(&mut self, name: &str) -> &mut Self {
        if !self.extensions.iter().any(|s| s == name) {
            self.extensions.push(name.to_string());
        }
        self
    }

    /// Registers a user-defined type explicitly (`types = [...]` in `schema!`).
    ///
    /// Pass `<T as PgType>::custom_type()`; `None` (a built-in type) is
    /// ignored. Types used by entity columns are collected automatically, so
    /// this is needed only for types no column uses.
    pub fn custom_type(&mut self, meta: Option<CustomTypeMeta>) -> &mut Self {
        if let Some(meta) = meta {
            if !self
                .types
                .iter()
                .any(|t| t.schema == meta.schema && t.name == meta.name)
            {
                self.types.push(meta);
            }
        }
        self
    }

    /// Adds an entity (`entities = [...]` in `schema!`) and the tables its relations own.
    ///
    /// Owned tables are the join tables of many-to-many relations and the
    /// tables of element collections. Pass `<E as Entity>::META`.
    pub fn entity(&mut self, meta: &'static EntityMeta) -> &mut Self {
        self.entities.push(meta);
        for jt in meta.join_tables {
            self.entity(jt());
        }
        self
    }

    /// Declares a collation: `collations = [name(provider = "icu", locale = "…", deterministic = false)]`.
    pub fn collation(
        &mut self,
        schema: &str,
        name: &str,
        provider: &str,
        locale: &str,
        deterministic: bool,
    ) -> &mut Self {
        self.collations.push(crate::model::Collation {
            schema: schema.into(),
            name: name.into(),
            provider: provider.into(),
            locale: locale.into(),
            deterministic,
        });
        self
    }

    /// Declares a standalone sequence: `sequences = [order_number_seq(start = 10000)]`.
    ///
    /// A `start` equal to PostgreSQL's default is normalized to `None`, so it
    /// compares equal to the introspected sequence.
    pub fn sequence(&mut self, mut seq: crate::model::Sequence) -> &mut Self {
        // An explicit default start compares equal to an introspected one.
        if seq.start.is_some() {
            let given = seq.start;
            seq.start = None;
            if Some(seq.start_value()) != given {
                seq.start = given;
            }
        }
        self.sequences.push(seq);
        self
    }

    /// Declares a fixed partition of a partitioned entity: `partitions = [Event in events_2026 for "…"]`.
    ///
    /// `bound` is the partition bound, such as
    /// `FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')` or `DEFAULT`.
    pub fn partition(&mut self, meta: &'static EntityMeta, name: &str, bound: &str) -> &mut Self {
        self.extra_partitions.push((meta, name.into(), bound.into()));
        self
    }

    /// Adds a `#[derive(View)]` type (`views = [...]` in `schema!`).
    ///
    /// # Panics
    ///
    /// When `meta` describes a table rather than a view.
    pub fn view_entity(&mut self, meta: &'static EntityMeta) -> &mut Self {
        if meta.view.is_none() {
            panic!(
                "rooq::schema!: {} is listed in views but is a table; list it in entities",
                meta.rust_name
            );
        }
        self.entity(meta)
    }

    /// Adds raw SQL (`raw_sql = [...]` in `schema!`), applied after every generated statement.
    ///
    /// Rooq doesn't parse it; use it for objects the model can't express.
    pub fn raw_sql(&mut self, sql: &str) -> &mut Self {
        self.raw_sql.push(sql.to_string());
        self
    }

    /// Resolves the declarations into a [`SchemaModel`].
    ///
    /// The builder is not consumed; building twice gives equal models.
    ///
    /// # Panics
    ///
    /// When the schema definition is inconsistent, for example a foreign key
    /// to an entity that isn't listed, or duplicate tables. These are static
    /// configuration errors; the message names the entity and field.
    pub fn build(&self) -> SchemaModel {
        // Types: explicit ones and those used by columns, dependencies first.
        let mut types: Vec<CustomTypeMeta> = Vec::new();
        fn collect(types: &mut Vec<CustomTypeMeta>, t: CustomTypeMeta) {
            if types
                .iter()
                .any(|x| x.schema == t.schema && x.name == t.name)
            {
                return;
            }
            for d in (t.deps)() {
                collect(types, d);
            }
            if !types
                .iter()
                .any(|x| x.schema == t.schema && x.name == t.name)
            {
                types.push(t);
            }
        }
        for t in &self.types {
            collect(&mut types, t.clone());
        }
        for meta in &self.entities {
            for c in meta.columns {
                if let Some(t) = (c.custom_type)() {
                    collect(&mut types, t);
                }
            }
        }

        let mut schemas = self.schemas.clone();
        let mut seen_tables = HashSet::new();
        let mut tables = Vec::new();
        let mut views = Vec::new();
        for meta in &self.entities {
            if !seen_tables.insert((meta.schema, meta.table)) {
                panic!(
                    "rooq::schema!: table {}.{} is declared twice",
                    meta.schema, meta.table
                );
            }
            if meta.schema != "public" && !schemas.iter().any(|s| s == meta.schema) {
                schemas.push(meta.schema.to_string());
            }
            match &meta.view {
                Some(v) => views.push(self.view(meta, v)),
                None => tables.push(self.table(meta)),
            }
        }
        for t in &types {
            if t.schema != "public" && !schemas.iter().any(|s| s == t.schema) {
                schemas.push(t.schema.to_string());
            }
        }

        let mut model = SchemaModel {
            pg_version: self.pg_version,
            schemas,
            extensions: self.extensions.clone(),
            tables,
            views,
            raw_sql: self.raw_sql.clone(),
            collations: self.collations.clone(),
            sequences: self.sequences.clone(),
            ..Default::default()
        };
        for c in &self.collations {
            if c.schema != "public" && !model.schemas.contains(&c.schema) {
                model.schemas.push(c.schema.clone());
            }
        }
        for s in &self.sequences {
            if s.schema != "public" && !model.schemas.contains(&s.schema) {
                model.schemas.push(s.schema.clone());
            }
        }
        for (meta, name, bound) in &self.extra_partitions {
            let Some(t) = model.table_mut(meta.schema, meta.table) else {
                panic!(
                    "rooq::schema!: partition {name}: {} is not listed in entities",
                    meta.rust_name
                );
            };
            if t.partition_by.is_none() {
                panic!(
                    "rooq::schema!: partition {name}: {} has no partition_by = \"…\"",
                    meta.rust_name
                );
            }
            if t.partitions.iter().any(|p| p.name == *name) {
                panic!("rooq::schema!: partition {name} is declared twice");
            }
            let bound = bound.trim();
            let bound = if bound.to_ascii_uppercase().starts_with("VALUES") {
                format!("FOR {bound}")
            } else {
                bound.to_string()
            };
            t.partitions.push(Partition {
                name: name.clone(),
                bound,
            });
        }
        for t in &types {
            let (schema, name) = (t.schema.to_string(), t.name.to_string());
            match &t.kind {
                CustomTypeKind::Enum {
                    labels,
                    renamed_labels,
                    renamed_from,
                } => model.enums.push(EnumType {
                    schema,
                    name,
                    labels: labels.iter().map(|l| l.to_string()).collect(),
                    renamed_from: renamed_from.map(str::to_string),
                    renamed_labels: renamed_labels
                        .iter()
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                        .collect(),
                }),
                CustomTypeKind::Composite { attributes } => model.composites.push(CompositeType {
                    schema,
                    name,
                    attributes: attributes()
                        .into_iter()
                        .map(|(n, t)| (n.to_string(), t.to_string()))
                        .collect(),
                }),
                CustomTypeKind::Domain {
                    base,
                    not_null,
                    default,
                    collate,
                    checks,
                } => model.domains.push(DomainType {
                    schema,
                    name,
                    base: base().to_string(),
                    not_null: *not_null,
                    default: default.map(str::to_string),
                    collation: collate.map(str::to_string),
                    checks: checks
                        .iter()
                        .map(|(n, e)| (n.to_string(), e.to_string()))
                        .collect(),
                }),
                CustomTypeKind::Range {
                    subtype,
                    multirange,
                } => model.ranges.push(RangeType {
                    schema,
                    name,
                    subtype: subtype.to_string(),
                    multirange: multirange.map(str::to_string),
                }),
            }
        }
        self.features(&mut model);
        model.privileges = self.privileges(&model);
        model
    }

    /// Role privileges: `USAGE` on every schema holding tables, `USAGE` on standalone
    /// sequences, and default privileges so objects the owner creates later
    /// are usable without another migration.
    fn privileges(&self, model: &SchemaModel) -> Vec<crate::model::Privilege> {
        use crate::model::Privilege;
        let mut out = Vec::new();
        let mut schemas: Vec<&str> = model
            .tables
            .iter()
            .filter(|t| !t.external)
            .map(|t| t.schema.as_str())
            .chain(model.views.iter().filter(|v| !v.external).map(|v| v.schema.as_str()))
            .chain(model.sequences.iter().map(|s| s.schema.as_str()))
            .collect();
        schemas.sort();
        schemas.dedup();
        let grantees: Vec<&String> = [&self.roles.runtime, &self.roles.readonly]
            .into_iter()
            .flatten()
            .collect();
        for schema in &schemas {
            for role in &grantees {
                out.push(Privilege::SchemaUsage {
                    schema: schema.to_string(),
                    role: role.to_string(),
                });
            }
        }
        if let Some(rt) = &self.roles.runtime {
            for sq in &model.sequences {
                out.push(Privilege::Sequence {
                    schema: sq.schema.clone(),
                    sequence: sq.name.clone(),
                    privilege: "USAGE".into(),
                    role: rt.clone(),
                });
            }
        }
        if let Some(owner) = &self.roles.owner {
            for schema in &schemas {
                let mut push = |objects: &str, privilege: &str, role: &str| {
                    out.push(Privilege::Default {
                        owner: owner.clone(),
                        schema: schema.to_string(),
                        objects: objects.into(),
                        privilege: privilege.into(),
                        role: role.into(),
                    })
                };
                if let Some(rt) = &self.roles.runtime {
                    for p in ["DELETE", "INSERT", "SELECT", "UPDATE"] {
                        push("TABLES", p, rt);
                    }
                    push("SEQUENCES", "USAGE", rt);
                }
                // A schema with a hidden table gets no readonly default:
                // the table would receive the grant at creation.
                let hidden = self
                    .entities
                    .iter()
                    .any(|m| m.schema == *schema && m.readonly_hidden);
                if let Some(ro) = self.roles.readonly.as_ref().filter(|_| !hidden) {
                    push("TABLES", "SELECT", ro);
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Companion tables, functions, triggers, grants and publications.
    fn features(&self, model: &mut SchemaModel) {
        let mut extra: Vec<Table> = Vec::new();
        let mut audit = false;
        for meta in self
            .entities
            .iter()
            .filter(|m| m.view.is_none() && !m.external)
        {
            let Some(t) = model.table(meta.schema, meta.table).cloned() else {
                continue;
            };
            if let Some(h) = meta.history {
                if h.changes {
                    audit = true;
                    let (func, triggers) = row_triggers(
                        meta,
                        &t,
                        "audit",
                        &audit_body(meta, &t, h.actor_setting),
                    );
                    model.functions.push(func);
                    let tm = model.table_mut(meta.schema, meta.table).expect("table");
                    tm.triggers.extend(triggers);
                    tm.triggers.sort_by(|a, b| a.name.cmp(&b.name));
                } else {
                    let (mut h, funcs) = history_objects(meta, &t, self.extensions.iter().any(|e| e == "btree_gist"));
                    // Written by SECURITY DEFINER triggers, also for changes made
                    // without a tenant setting (a platform admin).
                    inherit_tenant_rls(&t, &mut h, true);
                    extra.push(h);
                    model.functions.extend(funcs);
                    let tm = model.table_mut(meta.schema, meta.table).expect("table");
                    tm.triggers.extend(history_triggers(meta));
                    tm.triggers.sort_by(|a, b| a.name.cmp(&b.name));
                }
            }
            // Change events written by triggers.
            if let Some(ec) = meta.emit_changes.filter(|e| e.via_trigger) {
                let (func, triggers) =
                    row_triggers(meta, &t, "changes", &changes_body(meta, &t, &ec));
                model.functions.push(func);
                let tm = model.table_mut(meta.schema, meta.table).expect("table");
                tm.triggers.extend(triggers);
                tm.triggers.sort_by(|a, b| a.name.cmp(&b.name));
            }
            // Archive mode.
            if meta.archive {
                let mut at = Column::new("archived_at", "timestamptz", true);
                at.default = Some("now()".into());
                let mut arch = companion(&t, &format!("{}_archive", meta.table), &[at]);
                arch.comment = Some(format!("rooq: archive of {}", t.qualified_name()));
                let pk = meta.primary_key();
                if !pk.is_empty() {
                    arch.constraints.push(plain_constraint(
                        ident::pkey_name(&arch.name),
                        ConstraintKind::PrimaryKey {
                            columns: strings(pk),
                            include: Vec::new(),
                            without_overlaps: false,
                        },
                    ));
                }
                if let Some(rt) = &self.roles.runtime {
                    arch.grants = privileges(rt, &["DELETE", "INSERT", "SELECT"]);
                }
                inherit_tenant_rls(&t, &mut arch, false);
                extra.push(arch);
            }
            if meta.queue.is_some() {
                let mut dead = companion(&t, &format!("{}_dead", meta.table), &[]);
                let mut failed = Column::new("failed_at", "timestamptz", true);
                failed.default = Some("now()".into());
                dead.columns.push(failed);
                let pk = meta.primary_key();
                if !pk.is_empty() {
                    dead.constraints.push(plain_constraint(
                        ident::pkey_name(&dead.name),
                        ConstraintKind::PrimaryKey {
                            columns: strings(pk),
                            include: Vec::new(),
                            without_overlaps: false,
                        },
                    ));
                }
                if let Some(rt) = &self.roles.runtime {
                    dead.grants = privileges(rt, &["DELETE", "INSERT", "SELECT"]);
                }
                inherit_tenant_rls(&t, &mut dead, false);
                extra.push(dead);
            }
        }
        if self.outbox || self.entities.iter().any(|m| m.emit_changes.is_some()) {
            extra.push(self.outbox_table());
        }
        if audit {
            extra.push(self.audit_table());
        }
        if self.subject_keys {
            extra.push(self.subject_keys_table());
        }
        if self.idempotency {
            extra.push(self.idempotency_table());
        }
        for t in extra {
            if model.table(&t.schema, &t.name).is_some() {
                panic!(
                    "rooq::schema!: table {}.{} is generated by an operations feature and also declared",
                    t.schema, t.name
                );
            }
            model.tables.push(t);
        }
        model
            .functions
            .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

        // `publication = "…"` on entities joins the schema!'s publications.
        let mut publications: Vec<PublicationDef> = self
            .publications
            .iter()
            .map(|p| PublicationDef {
                name: p.name.clone(),
                tables: p.tables.clone(),
            })
            .collect();
        for meta in &self.entities {
            for name in meta.publications {
                let idx = match publications.iter().position(|p| p.name == *name) {
                    Some(i) => i,
                    None => {
                        publications.push(PublicationDef {
                            name: name.to_string(),
                            tables: Vec::new(),
                        });
                        publications.len() - 1
                    }
                };
                let p = &mut publications[idx];
                if !p.tables.iter().any(|(m, _, _)| std::ptr::eq(*m, *meta)) {
                    p.tables.push((meta, Vec::new(), None));
                }
            }
        }
        for p in &publications {
            let mut tables = Vec::new();
            for (meta, fields, where_) in &p.tables {
                if meta.view.is_some() {
                    panic!(
                        "rooq::schema!: publication {} lists the view {}",
                        p.name, meta.rust_name
                    );
                }
                let mut columns: Vec<String> = fields
                    .iter()
                    .map(|f| {
                        meta.columns
                            .iter()
                            .find(|c| c.field == f)
                            .map(|c| c.name.to_string())
                            .unwrap_or_else(|| {
                                panic!(
                                    "rooq::schema!: publication {}: {} has no field `{f}`",
                                    p.name, meta.rust_name
                                )
                            })
                    })
                    .collect();
                columns.sort();
                let published = |c: &str| columns.is_empty() || columns.iter().any(|x| x == c);
                if let Some(c) = meta.columns.iter().find(|c| c.pii && published(c.name)) {
                    panic!(
                        "rooq::schema!: publication {} would publish the pii field {}.{}: list the columns with columns({})",
                        p.name, meta.rust_name, c.field, meta.rust_name
                    );
                }
                if !columns.is_empty() {
                    if meta.replica_identity == Some("FULL") {
                        panic!(
                            "rooq::schema!: publication {}: {} has replica_identity = \"full\", so a column list must include every column",
                            p.name, meta.rust_name
                        );
                    }
                    if let Some(k) = meta.primary_key().iter().find(|k| !published(k)) {
                        panic!(
                            "rooq::schema!: publication {}: the column list of {} must include the replica identity column {k}",
                            p.name, meta.rust_name
                        );
                    }
                }
                // A row filter on a publication that publishes UPDATE and
                // DELETE may only use replica identity columns.
                if let Some(w) = where_ {
                    let identity: Option<Vec<&str>> = match meta.replica_identity {
                        Some("FULL") => None,
                        Some(ri) if ri.starts_with("USING INDEX ") => {
                            let name = &ri["USING INDEX ".len()..];
                            Some(
                                meta.indexes
                                    .iter()
                                    .find(|i| i.name == Some(name))
                                    .map(|i| i.columns.to_vec())
                                    .unwrap_or_default(),
                            )
                        }
                        Some("NOTHING") => Some(Vec::new()),
                        _ => Some(meta.primary_key().to_vec()),
                    };
                    if let Some(identity) = identity {
                        let used = filter_identifiers(w);
                        if let Some(c) = meta
                            .columns
                            .iter()
                            .map(|c| c.name)
                            .find(|c| used.iter().any(|u| u == c) && !identity.contains(c))
                        {
                            panic!(
                                "rooq::schema!: publication {}: the row filter of {} uses {c}, which is not part of the replica identity ({}); set replica_identity = \"full\" or index(…) on {}",
                                p.name,
                                meta.rust_name,
                                if identity.is_empty() { "none".to_string() } else { identity.join(", ") },
                                meta.rust_name
                            );
                        }
                    }
                }
                if (!columns.is_empty() || where_.is_some()) && self.pg_version < 15 {
                    panic!(
                        "rooq::schema!: publication column lists and row filters need pg_version >= 15"
                    );
                }
                tables.push(PublicationTable {
                    schema: meta.schema.into(),
                    table: meta.table.into(),
                    columns,
                    where_: where_.clone(),
                });
            }
            tables.sort_by(|a, b| (&a.schema, &a.table).cmp(&(&b.schema, &b.table)));
            model.publications.push(Publication {
                name: p.name.clone(),
                tables,
            });
        }
        model.publications.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// `history(mode = "changes")`: one shared table, changed columns as `jsonb`.
    fn audit_table(&self) -> Table {
        let mut t = Table::new("public", AUDIT_TABLE);
        t.comment = Some("rooq: change audit (mode = \"changes\")".into());
        let mut id = Column::new("id", "bigint", true);
        id.identity = Some(Identity {
            always: true,
            ..Default::default()
        });
        let mut at = Column::new("at", "timestamptz", true);
        at.default = Some("now()".into());
        t.columns = vec![
            id,
            at,
            Column::new("table_name", "text", true),
            Column::new("op", "\"char\"", true),
            Column::new("row_key", "jsonb", true),
            Column::new("changed", "jsonb", false),
            Column::new("actor", "text", false),
            Column::new("txid", "xid8", true),
        ];
        t.constraints.push(plain_constraint(
            ident::pkey_name(AUDIT_TABLE),
            ConstraintKind::PrimaryKey {
                columns: vec!["id".into()],
                include: Vec::new(),
                without_overlaps: false,
            },
        ));
        t.indexes.push(Index {
            name: ident::index_name(AUDIT_TABLE, &["table_name", "row_key"], None, false),
            unique: false,
            method: None,
            columns: vec!["table_name".into(), "row_key".into()],
            expr: None,
            where_: None,
            include: Vec::new(),
            nulls_not_distinct: false,
            opclass: None,
            with_: None,
            tablespace: None,
            definition: None,
        });
        if let Some(rt) = &self.roles.runtime {
            t.grants = privileges(rt, &["SELECT"]);
        }
        self.shared_tenant_rls(&mut t);
        t
    }

    /// Tenancy on `rooq_audit` / `rooq_outbox`, which every tenant writes to:
    /// a `tenant` column (the row's tenant, else the session's) and RLS, so a
    /// tenant session reads only its own rows and rows of no tenant. RLS is
    /// not forced: the owner (migrations, `SECURITY DEFINER` triggers, the
    /// relay) and `BYPASSRLS` roles see every row, so run `rooq relay` as one
    /// of those.
    fn shared_tenant_rls(&self, t: &mut Table) {
        let Some(ten) = &self.tenancy else {
            return;
        };
        let current = format!(
            "NULLIF(current_setting('{}', true), '')::{}",
            ten.setting.replace('\'', "''"),
            ten.sql_type
        );
        let mut c = Column::new("tenant", &ten.sql_type, false);
        c.default = Some(current.clone());
        t.columns.push(c);
        t.rls = true;
        let check = format!("((tenant IS NULL) OR (tenant = {current}))");
        t.policies.push(Policy {
            name: "tenant_rows".into(),
            command: "ALL".into(),
            roles: vec!["public".into()],
            using: Some(check.clone()),
            with_check: Some(check),
            permissive: true,
        });
    }

    fn outbox_table(&self) -> Table {
        let mut t = Table::new("public", OUTBOX_TABLE);
        t.comment = Some("rooq: transactional outbox".into());
        // UUIDv7: time-ordered ids, no sequence contention between writers.
        let mut id = Column::new("id", "uuid", true);
        id.default = Some(if self.pg_version >= 18 {
            "uuidv7()".into()
        } else {
            // Before PG18: a v4 UUID with the millisecond clock in its
            // first 48 bits and the version nibble set to 7.
            "(encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid()) placing substring(int8send((floor(extract(epoch FROM clock_timestamp()) * 1000))::bigint) FROM 3) FROM 1 FOR 6), 52, 1), 53, 1), 'hex'))::uuid".into()
        });
        let mut headers = Column::new("headers", "jsonb", true);
        headers.default = Some("'{}'::jsonb".into());
        let mut created = Column::new("created_at", "timestamptz", true);
        created.default = Some("now()".into());
        let mut attempts = Column::new("attempts", "integer", true);
        attempts.default = Some("0".into());
        t.columns = vec![
            id,
            Column::new("topic", "text", true),
            Column::new("key", "text", false),
            Column::new("payload", "jsonb", true),
            headers,
            created,
            Column::new("locked_until", "timestamptz", false),
            attempts,
        ];
        t.constraints.push(plain_constraint(
            ident::pkey_name(OUTBOX_TABLE),
            ConstraintKind::PrimaryKey {
                columns: vec!["id".into()],
                include: Vec::new(),
                without_overlaps: false,
            },
        ));
        t.storage_params = profile(&[
            "fillfactor=70",
            "autovacuum_vacuum_cost_delay=0",
            "autovacuum_vacuum_scale_factor=0.01",
        ]);
        if let Some(rt) = &self.roles.runtime {
            t.grants = privileges(rt, &["DELETE", "INSERT", "SELECT", "UPDATE"]);
        }
        self.shared_tenant_rls(&mut t);
        t
    }

    fn subject_keys_table(&self) -> Table {
        let name = rooq_exec::crypto::SUBJECT_KEYS_TABLE;
        let mut t = Table::new("public", name);
        t.comment = Some("rooq: wrapped per-subject data keys; NULL wrapped = forgotten".into());
        let mut created = Column::new("created_at", "timestamptz", true);
        created.default = Some("now()".into());
        t.columns = vec![
            Column::new("key_name", "text", true),
            Column::new("subject", "text", true),
            Column::new("master_id", "integer", true),
            Column::new("wrapped", "bytea", false),
            created,
            Column::new("forgotten_at", "timestamptz", false),
        ];
        t.constraints.push(plain_constraint(
            ident::pkey_name(name),
            ConstraintKind::PrimaryKey {
                columns: vec!["key_name".into(), "subject".into()],
                include: Vec::new(),
                without_overlaps: false,
            },
        ));
        if let Some(rt) = &self.roles.runtime {
            t.grants = privileges(rt, &["INSERT", "SELECT", "UPDATE"]);
        }
        t
    }

    fn idempotency_table(&self) -> Table {
        let mut t = Table::new("public", IDEMPOTENCY_TABLE);
        t.comment = Some("rooq: idempotency keys".into());
        let mut created = Column::new("created_at", "timestamptz", true);
        created.default = Some("now()".into());
        t.columns = vec![
            Column::new("key", "text", true),
            Column::new("result", "jsonb", false),
            created,
        ];
        t.constraints.push(plain_constraint(
            ident::pkey_name(IDEMPOTENCY_TABLE),
            ConstraintKind::PrimaryKey {
                columns: vec!["key".into()],
                include: Vec::new(),
                without_overlaps: false,
            },
        ));
        if let Some(rt) = &self.roles.runtime {
            t.grants = privileges(rt, &["DELETE", "INSERT", "SELECT", "UPDATE"]);
        }
        t
    }

    /// Entity-level features applied to one entity table: tenancy, role
    /// grants, replica identity, column order, managed partitions, …
    fn table_features(&self, meta: &'static EntityMeta, t: &mut Table) {
        // Queue columns and the run_at index.
        if meta.queue.is_some() {
            let mut run_at = Column::new("run_at", "timestamptz", true);
            run_at.default = Some("now()".into());
            let mut attempts = Column::new("attempts", "integer", true);
            attempts.default = Some("0".into());
            t.columns.push(run_at);
            t.columns.push(attempts);
            t.columns
                .push(Column::new("locked_until", "timestamptz", false));
            t.columns.push(Column::new("last_error", "text", false));
            t.indexes.push(Index {
                name: ident::index_name(meta.table, &["run_at"], None, false),
                unique: false,
                method: None,
                columns: vec!["run_at".into()],
                expr: None,
                where_: None,
                include: Vec::new(),
                nulls_not_distinct: false,
                opclass: None,
                with_: None,
                tablespace: None,
                definition: None,
            });
        }
        // The system period.
        if meta.history.is_some_and(|h| !h.changes) {
            if t.column("sys_period").is_some() {
                panic!(
                    "rooq::schema!: {} has history(…), which adds `sys_period` itself",
                    meta.rust_name
                );
            }
            let mut sp = Column::new("sys_period", "tstzrange", true);
            sp.default = Some("tstzrange(now(), NULL::timestamp with time zone)".into());
            t.columns.push(sp);
        }
        // Catalog marker.
        for c in &mut t.columns {
            if meta.columns.iter().any(|m| m.name == c.name && m.pii) {
                c.comment = Some(match &c.comment {
                    Some(existing) => format!("rooq:pii {existing}"),
                    None => "rooq:pii".into(),
                });
            }
        }
        // RLS, the tenant default, (tenant, key) uniqueness and composite FKs.
        if let Some(tc) = meta.tenant_column {
            let Some(ten) = &self.tenancy else {
                panic!(
                    "rooq::schema!: {} is tenant_scoped; add `tenancy = shared(column = \"{tc}\", ty = …, setting = …);`",
                    meta.rust_name
                );
            };
            if ten.column != tc {
                panic!(
                    "rooq::schema!: {}'s tenant column is `{tc}`, but tenancy uses `{}`",
                    meta.rust_name, ten.column
                );
            }
            let current = format!(
                "NULLIF(current_setting('{}', true), '')::{}",
                ten.setting.replace('\'', "''"),
                ten.sql_type
            );
            if let Some(c) = t.columns.iter_mut().find(|c| c.name == tc) {
                if c.default.is_none() {
                    c.default = Some(current.clone());
                }
            }
            t.rls = true;
            t.rls_force = true;
            // Generated (non-unique, B-tree, column) indexes lead with the
            // tenant column; unique ones keep their meaning and are left to
            // the `index-without-tenant` lint.
            for ix in &mut t.indexes {
                if !ix.unique
                    && ix.expr.is_none()
                    && ix.method.as_deref().is_none_or(|m| m.eq_ignore_ascii_case("btree"))
                    && ix.columns.first().map(String::as_str) != Some(tc)
                {
                    ix.columns.retain(|c| c != tc);
                    ix.columns.insert(0, tc.to_string());
                }
            }
            if t.policy("tenant_isolation").is_none() {
                let check = format!("({} = {current})", ident::quote_ident(tc));
                t.policies.push(Policy {
                    name: "tenant_isolation".into(),
                    command: "ALL".into(),
                    roles: vec!["public".into()],
                    using: Some(check.clone()),
                    with_check: Some(check),
                    permissive: true,
                });
            }
            let pk = meta.primary_key();
            if !pk.is_empty() {
                let mut cols = vec![tc];
                cols.extend(pk.iter().copied());
                let exists = t.constraints.iter().any(|c| matches!(&c.kind, ConstraintKind::Unique { columns, .. } if columns.iter().map(String::as_str).eq(cols.iter().copied())));
                if !exists {
                    t.constraints.push(plain_constraint(
                        ident::unique_name(meta.table, &cols),
                        ConstraintKind::Unique {
                            columns: strings(&cols),
                            nulls_not_distinct: false,
                            include: Vec::new(),
                            without_overlaps: false,
                        },
                    ));
                }
            }
            for c in &mut t.constraints {
                if let ConstraintKind::ForeignKey {
                    columns,
                    ref_schema,
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_delete_columns,
                    ..
                } = &mut c.kind
                {
                    let target = self
                        .entities
                        .iter()
                        .find(|e| e.schema == ref_schema.as_str() && e.table == ref_table.as_str());
                    let Some(target_tc) = target.and_then(|e| e.tenant_column) else {
                        continue;
                    };
                    if columns.iter().any(|x| x == tc) {
                        continue;
                    }
                    if on_delete
                        .as_deref()
                        .is_some_and(|d| d.starts_with("SET NULL") || d.starts_with("SET DEFAULT"))
                        && on_delete_columns.is_empty()
                    {
                        if self.pg_version < 15 {
                            panic!(
                                "rooq::schema!: {}: use set_null({}): {tc} can't be NULL (needs pg_version >= 15)",
                                meta.rust_name,
                                columns.join(", ")
                            );
                        }
                        *on_delete_columns = columns.clone();
                    }
                    columns.insert(0, tc.to_string());
                    ref_columns.insert(0, target_tc.to_string());
                }
            }
            t.constraints.sort_by_key(|c| c.kind.order());
        }
        // Unique constraints become partial unique indexes over live rows.
        if let Some(sd) = meta.soft_delete {
            let pk = meta.primary_key();
            let mut kept = Vec::new();
            for c in std::mem::take(&mut t.constraints) {
                match c.kind {
                    // A key containing the whole primary key is unique per row
                    // anyway; it stays a constraint, so composite FKs
                    // can reference it.
                    ConstraintKind::Unique {
                        columns,
                        nulls_not_distinct,
                        include,
                        without_overlaps: false,
                    } if pk.is_empty() || !pk.iter().all(|k| columns.iter().any(|c| c == k)) => t.indexes.push(Index {
                        name: c.name,
                        unique: true,
                        method: None,
                        columns,
                        expr: None,
                        where_: Some(format!("({} IS NULL)", ident::quote_ident(sd))),
                        include,
                        nulls_not_distinct,
                        opclass: None,
                        with_: None,
                        tablespace: None,
                        definition: None,
                    }),
                    kind => kept.push(Constraint { kind, ..c }),
                }
            }
            t.constraints = kept;
        }
        // Alignment-aware column order (new tables only; the diff compares by name).
        if meta.layout_packed {
            let pk = meta.primary_key();
            let mut cols = std::mem::take(&mut t.columns);
            cols.sort_by_key(|c| match pk.iter().position(|k| *k == c.name) {
                Some(i) => (0, i),
                None => (1, align_rank(&c.ty)),
            });
            t.columns = cols;
        }
        // Initial managed partitions.
        if let Some(mp) = meta.managed_partitions.as_ref().filter(|m| !m.external) {
            t.managed_partitions = true;
            let today = self.today.unwrap_or_else(rooq_exec::ops::calendar::today);
            t.partitions = rooq_exec::ops::calendar::initial_partitions(
                meta.table,
                mp.interval,
                mp.premake,
                today,
            )
            .into_iter()
            .map(|(name, bound)| Partition { name, bound })
            .collect();
            if mp.default_partition {
                t.partitions.push(Partition {
                    name: format!("{}_default", meta.table),
                    bound: "DEFAULT".into(),
                });
            }
        }
        t.replica_identity = meta
            .replica_identity
            .map(str::to_string)
            .filter(|r| r != "DEFAULT");
        if let Some(rt) = &self.roles.runtime {
            t.grants
                .extend(privileges(rt, &["DELETE", "INSERT", "SELECT", "UPDATE"]));
        }
        if let Some(ro) = &self.roles.readonly {
            if !meta.readonly_hidden {
                t.grants.extend(privileges(ro, &["SELECT"]));
            }
        }
        t.grants.sort();
        t.grants.dedup();
    }

    fn view(&self, meta: &'static EntityMeta, v: &ViewMeta) -> View {
        let mut used: HashSet<String> = meta
            .indexes
            .iter()
            .filter_map(|i| i.name.map(str::to_string))
            .collect();
        View {
            schema: meta.schema.to_string(),
            name: meta.table.to_string(),
            sql: (v.sql)().trim().trim_end_matches(';').to_string(),
            materialized: v.materialized,
            columns: meta
                .columns
                .iter()
                .map(|c| (c.name.to_string(), (c.sql_type)().to_string()))
                .collect(),
            indexes: meta
                .indexes
                .iter()
                .map(|i| index(meta, i, &mut used))
                .collect(),
            comment: meta.comment.map(str::to_string),
            external: meta.external,
            not_null: Vec::new(),
        }
    }

    fn table(&self, meta: &'static EntityMeta) -> Table {
        let mut t = Table::new(meta.schema, meta.table);
        t.comment = meta.comment.map(str::to_string);
        t.renamed_from = meta.renamed_from.map(str::to_string);
        t.external = meta.external;
        t.partition_by = meta.partition_by.map(str::to_string);
        t.partitions = meta
            .partitions
            .iter()
            .map(|p| Partition {
                name: p.name.to_string(),
                bound: p.bound.to_string(),
            })
            .collect();
        t.rls = meta.rls;
        t.rls_force = meta.rls_force;
        t.policies = meta
            .policies
            .iter()
            .map(|p| {
                let mut roles: Vec<String> = p.roles.iter().map(|r| r.to_string()).collect();
                if roles.is_empty() {
                    roles.push("public".into());
                }
                roles.sort();
                Policy {
                    name: p.name.to_string(),
                    command: p
                        .command
                        .map(|c| c.to_ascii_uppercase())
                        .unwrap_or_else(|| "ALL".into()),
                    roles,
                    using: p.using.map(str::to_string),
                    with_check: p.with_check.map(str::to_string),
                    permissive: p.permissive,
                }
            })
            .collect();
        t.unlogged = meta.unlogged;
        t.storage_params = meta
            .storage_params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        t.storage_params.sort();
        t.hot_columns = meta
            .columns
            .iter()
            .filter(|c| c.version || c.version_timestamp)
            .map(|c| c.name.to_string())
            .collect();
        t.grants = grants(meta);
        for c in meta.columns {
            let mut col = Column::new(
                c.name,
                (c.sql_type)().to_string(),
                !c.nullable || c.identity.is_some(),
            );
            col.default = c.effective_default().map(str::to_string);
            col.identity = c.identity.map(|i| Identity {
                always: i.always,
                start: i.start,
                increment: i.increment,
                min_value: i.min_value,
                max_value: i.max_value,
                cache: i.cache,
                cycle: i.cycle,
                sequence_name: i.sequence_name.map(str::to_string),
            });
            col.generated = c.generated.map(|g| Generated {
                expr: g.expr.to_string(),
                stored: g.stored,
            });
            col.collation = c.collate.map(str::to_string);
            col.comment = c.comment.map(str::to_string);
            col.renamed_from = c.renamed_from.map(str::to_string);
            col.backfill = c.backfill.map(str::to_string);
            col.not_null_name = c.not_null_name.map(str::to_string);
            col.not_null_not_valid = c.not_null_not_valid;
            col.not_null_no_inherit = c.not_null_no_inherit;
            col.storage = c.storage.map(|s| s.to_ascii_uppercase());
            col.compression = c
                .compression
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| s != "default");
            col.statistics = c.statistics;
            col.options = c
                .options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            col.options.sort();
            col.security_labels = c
                .security_labels
                .iter()
                .map(|(p, l)| (p.to_string(), l.to_string()))
                .collect();
            col.security_labels.sort();
            col.using = c.using.map(str::to_string);
            col.fdw_options = c
                .fdw_options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            col.fdw_options.sort();
            t.columns.push(col);
        }

        // Explicit names are reserved first, so a default name never takes one.
        let mut used: HashSet<String> = meta
            .constraints
            .iter()
            .filter_map(|c| c.name.map(str::to_string))
            .collect();

        for c in meta.constraints {
            let (kind, default_name) = match &c.kind {
                MetaKind::PrimaryKey {
                    columns,
                    include,
                    without_overlaps,
                } => (
                    ConstraintKind::PrimaryKey {
                        columns: strings(columns),
                        include: strings(include),
                        without_overlaps: *without_overlaps,
                    },
                    ident::pkey_name(meta.table),
                ),
                MetaKind::Unique {
                    columns,
                    nulls_not_distinct,
                    include,
                    without_overlaps,
                } => (
                    ConstraintKind::Unique {
                        columns: strings(columns),
                        nulls_not_distinct: *nulls_not_distinct,
                        include: strings(include),
                        without_overlaps: *without_overlaps,
                    },
                    ident::unique_name(meta.table, columns),
                ),
                MetaKind::Check { sql, column } => (
                    ConstraintKind::Check {
                        expr: sql.to_string(),
                    },
                    ident::check_name(meta.table, *column),
                ),
                MetaKind::Exclusion {
                    using,
                    elements,
                    include,
                    where_,
                } => {
                    let mut body = format!("USING {using} ({})", elements.join(", "));
                    if !include.is_empty() {
                        body.push_str(&format!(
                            " INCLUDE ({})",
                            include
                                .iter()
                                .map(|c| ident::quote_ident(c))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if let Some(w) = where_ {
                        body.push_str(&format!(" WHERE ({w})"));
                    }
                    let first = elements
                        .first()
                        .and_then(|e| e.split_whitespace().next())
                        .unwrap_or("");
                    (
                        ConstraintKind::Exclusion { body },
                        ident::make_object_name(meta.table, first.trim_matches('"'), "excl"),
                    )
                }
                MetaKind::ForeignKey {
                    columns,
                    target,
                    ref_columns,
                    on_delete,
                    on_update,
                    match_full,
                    on_delete_columns,
                    period,
                } => {
                    let target = target();
                    if !self
                        .entities
                        .iter()
                        .any(|e| (e.schema, e.table) == (target.schema, target.table))
                    {
                        panic!(
                            "rooq::schema!: {} references {} ({}), which is not listed in `entities`",
                            meta.rust_name,
                            target.rust_name,
                            columns.join(", ")
                        );
                    }
                    let refs = if ref_columns.is_empty() {
                        target.primary_key()
                    } else {
                        ref_columns
                    };
                    if refs.len() != columns.len() {
                        panic!(
                            "rooq::schema!: foreign key {}({}) has {} columns but {}'s key has {}",
                            meta.rust_name,
                            columns.join(", "),
                            columns.len(),
                            target.rust_name,
                            refs.len()
                        );
                    }
                    (
                        ConstraintKind::ForeignKey {
                            columns: strings(columns),
                            ref_schema: target.schema.to_string(),
                            ref_table: target.table.to_string(),
                            ref_columns: strings(refs),
                            on_delete: on_delete.map(|s| s.to_ascii_uppercase()),
                            on_update: on_update.map(|s| s.to_ascii_uppercase()),
                            match_full: *match_full,
                            on_delete_columns: strings(on_delete_columns),
                            period: *period,
                        },
                        ident::fkey_name(meta.table, columns),
                    )
                }
            };
            let name = match c.name {
                Some(n) => n.to_string(),
                None => uniquify(&mut used, default_name),
            };
            t.constraints.push(Constraint {
                name,
                kind,
                deferrable: c.deferrable,
                initially_deferred: c.initially_deferred,
                validated: true,
                not_valid: c.not_valid,
                not_enforced: c.not_enforced,
                no_inherit: c.no_inherit,
                with_: c.with_.map(str::to_string),
                tablespace: c.tablespace.map(str::to_string),
                definition: None,
            });
        }
        // JSON type, shape and schema checks.
        for c in meta.columns {
            let Some(j) = c.json else { continue };
            let q = ident::quote_ident(c.name);
            let mut checks: Vec<(String, String)> = Vec::new();
            if let Some(kind) = j.require {
                let sql = if j.binary {
                    format!("jsonb_typeof({q}) = '{kind}'")
                } else {
                    format!("{q} IS JSON {}", kind.to_ascii_uppercase())
                };
                checks.push((ident::make_object_name(meta.table, c.name, "type"), sql));
            }
            if let Some(shape) = (j.shape)() {
                if j.shape_check != "none" {
                    let sql = if j.binary {
                        rooq_exec::json::shape_check_sql(&q, shape, j.shape_check, j.depth)
                    } else {
                        // `json` (text) columns: IS JSON OBJECT, then the shape on a jsonb cast.
                        rooq_exec::json::shape_check_sql(&format!("({q})::jsonb"), shape, j.shape_check, j.depth)
                            .map(|s| format!("{q} IS JSON OBJECT AND {s}"))
                    };
                    if let Some(sql) = sql {
                        checks.push((ident::make_object_name(meta.table, c.name, "shape"), sql));
                    }
                }
                if j.json_schema {
                    let schema = rooq_exec::json::json_schema(shape, j.depth).to_string();
                    let arg = if j.binary { q.clone() } else { format!("({q})::jsonb") };
                    checks.push((
                        ident::make_object_name(meta.table, c.name, "schema"),
                        format!("jsonb_matches_schema({}::json, {arg})", ident::quote_literal(&schema)),
                    ));
                }
            }
            for (name, sql) in checks {
                if t.constraint(&name).is_none() {
                    t.constraints.push(plain_constraint(name, ConstraintKind::Check { expr: sql }));
                }
            }
        }
        t.constraints.sort_by_key(|c| c.kind.order());

        used.extend(
            meta.indexes
                .iter()
                .filter_map(|i| i.name.map(str::to_string)),
        );
        for i in meta.indexes {
            t.indexes.push(index(meta, i, &mut used));
        }
        for st in meta.statistics {
            t.statistics.push(Statistics {
                name: st.name.to_string(),
                kinds: strings(st.kinds),
                columns: strings(st.columns),
                exprs: strings(st.exprs),
                definition: None,
            });
        }
        self.table_features(meta, &mut t);
        // Foreign tables carry columns only.
        if let Some(f) = meta.foreign_table {
            let mut options: Vec<(String, String)> = f
                .options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            options.sort();
            t.foreign = Some(crate::model::ForeignTable {
                server: f.server.to_string(),
                options,
            });
            t.constraints.clear();
            t.indexes.clear();
            t.statistics.clear();
            t.storage_params.clear();
            for c in &mut t.columns {
                c.not_null_name = None;
            }
        }
        t
    }
}

fn plain_constraint(name: String, kind: ConstraintKind) -> Constraint {
    Constraint {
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

fn privileges(role: &str, privs: &[&str]) -> Vec<Grant> {
    privs
        .iter()
        .map(|p| Grant {
            privilege: p.to_string(),
            role: role.to_string(),
            columns: Vec::new(),
        })
        .collect()
}

fn profile(kv: &[&str]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = kv
        .iter()
        .map(|s| {
            s.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .expect("k=v")
        })
        .collect();
    out.sort();
    out
}

/// A table with the same columns as `t` (no defaults, identities or
/// generation expressions) and no constraints: history and dead-letter tables.
/// A companion table (`_archive`, `_dead`, `_history`) of a
/// tenant-scoped table keeps the tenant column, so it gets the same forced
/// RLS and `tenant_isolation` policy. `trigger_writes` admits inserts made
/// inside a trigger (the history triggers), which may run without a tenant
/// setting; a session can't insert directly for another tenant.
fn inherit_tenant_rls(base: &Table, c: &mut Table, trigger_writes: bool) {
    let Some(p) = base.policy("tenant_isolation") else {
        return;
    };
    c.rls = true;
    c.rls_force = true;
    c.policies.push(p.clone());
    if trigger_writes {
        c.policies.push(Policy {
            name: "trigger_writes".into(),
            command: "INSERT".into(),
            roles: vec!["public".into()],
            using: None,
            with_check: Some("(pg_trigger_depth() > 0)".into()),
            permissive: true,
        });
    }
}

fn companion(t: &Table, name: &str, extra: &[Column]) -> Table {
    let mut c = Table::new(&t.schema, name);
    for col in &t.columns {
        let mut n = Column::new(&col.name, &col.ty, col.not_null);
        n.collation = col.collation.clone();
        c.columns.push(n);
    }
    c.columns.extend(extra.iter().cloned());
    c
}

/// Packed column order: 8-byte aligned fixed-width types first, then 4, 2, 1, then variable length.
fn align_rank(ty: &str) -> usize {
    let t = ty.trim().to_ascii_lowercase();
    if t.ends_with("[]") {
        return 9;
    }
    let base = t.split('(').next().unwrap_or("").trim();
    match base {
        "bigint"
        | "int8"
        | "double precision"
        | "float8"
        | "timestamptz"
        | "timestamp"
        | "timestamp with time zone"
        | "timestamp without time zone"
        | "time"
        | "time without time zone"
        | "timetz"
        | "time with time zone"
        | "interval"
        | "money"
        | "xid8"
        | "point" => 1,
        "integer" | "int" | "int4" | "real" | "float4" | "date" | "oid" => 4,
        "smallint" | "int2" => 6,
        "uuid" => 7,
        "boolean" | "bool" | "\"char\"" => 8,
        _ => 9,
    }
}

/// `history`: `<table>_history` plus its functions.
fn history_objects(meta: &'static EntityMeta, t: &Table, gist: bool) -> (Table, Vec<Function>) {
    let hname = format!("{}_history", meta.table);
    let mut op = Column::new("op", "\"char\"", true);
    op.comment = None;
    let h = {
        let mut h = companion(
            t,
            &hname,
            &[
                Column::new("txid", "xid8", true),
                Column::new("actor", "text", false),
                op,
            ],
        );
        let pk = meta.primary_key();
        let cols = pk
            .iter()
            .map(|k| ident::quote_ident(k))
            .collect::<Vec<_>>()
            .join(", ");
        let iname = ident::make_object_name(&hname, "period", "idx");
        h.indexes.push(Index {
            name: iname.clone(),
            unique: false,
            method: None,
            columns: Vec::new(),
            expr: None,
            where_: None,
            include: Vec::new(),
            nulls_not_distinct: false,
            opclass: None,
            with_: None,
            tablespace: None,
            // GiST on (key, sys_period) with btree_gist, else B-tree on the end.
            definition: Some(if gist {
                format!(
                    "CREATE INDEX {} ON {} USING gist ({cols}, sys_period)",
                    ident::quote_ident(&iname),
                    ident::qualified(meta.schema, &hname)
                )
            } else {
                format!(
                    "CREATE INDEX {} ON {} USING btree ({cols}, upper(sys_period))",
                    ident::quote_ident(&iname),
                    ident::qualified(meta.schema, &hname)
                )
            }),
        });
        h.comment = Some(format!("rooq: history of {}", t.qualified_name()));
        h
    };
    let actor = meta
        .history
        .map(|h| h.actor_setting)
        .unwrap_or("app.actor")
        .replace('\'', "''");
    let cols: Vec<String> = t
        .columns
        .iter()
        .filter(|c| c.name != "sys_period")
        .map(|c| ident::quote_ident(&c.name))
        .collect();
    let insert_cols = format!("{}, sys_period, txid, actor, op", cols.join(", "));
    let select_cols = cols
        .iter()
        .map(|c| format!("o.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let ht = ident::qualified(meta.schema, &hname);
    let fname = |suffix: &str| ident::make_object_name(meta.table, "", suffix);
    let func = |name: String, body: String| Function {
        schema: meta.schema.to_string(),
        name: name.clone(),
        args: String::new(),
        definition: format!(
            "CREATE OR REPLACE FUNCTION {}()\n RETURNS trigger\n LANGUAGE plpgsql\n SECURITY DEFINER\n SET search_path TO 'pg_catalog'\nAS $function$\nBEGIN\n{body}\nEND\n$function$\n",
            ident::qualified(meta.schema, &name)
        ),
    };
    let sys = func(
        fname("sys_period"),
        "  NEW.sys_period := tstzrange(now(), NULL);\n  RETURN NEW;".into(),
    );
    let upd = func(
        fname("history_upd"),
        format!(
            "  INSERT INTO {ht} ({insert_cols})\n  SELECT {select_cols}, tstzrange(lower(o.sys_period), now()), pg_current_xact_id(), current_setting('{actor}', true), 'U'\n  FROM old_rows AS o\n  WHERE lower(o.sys_period) < now();\n  RETURN NULL;"
        ),
    );
    let del = func(
        fname("history_del"),
        format!(
            "  INSERT INTO {ht} ({insert_cols})\n  SELECT {select_cols}, tstzrange(lower(o.sys_period), greatest(lower(o.sys_period), now())), pg_current_xact_id(), current_setting('{actor}', true), 'D'\n  FROM old_rows AS o;\n  RETURN NULL;"
        ),
    );
    (h, vec![sys, upd, del])
}

/// `jsonb_build_array(r."a", …)` / `r."id"::text`: a row's key in audit rows and events.
fn key_json(meta: &EntityMeta, r: &str) -> String {
    let cols: Vec<String> = meta
        .primary_key()
        .iter()
        .map(|c| format!("{r}.{}", ident::quote_ident(c)))
        .collect();
    format!("jsonb_build_array({})", cols.join(", "))
}

fn key_text(meta: &EntityMeta, r: &str) -> String {
    let pk = meta.primary_key();
    if pk.len() == 1 {
        format!("{r}.{}::text", ident::quote_ident(pk[0]))
    } else {
        format!("{}::text", key_json(meta, r))
    }
}

fn key_join(meta: &EntityMeta) -> String {
    meta.primary_key()
        .iter()
        .map(|c| {
            let q = ident::quote_ident(c);
            format!("o.{q} = n.{q}")
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// `to_jsonb(r) - '{a,b}'::text[]`: the row without the given columns.
fn row_json(r: &str, excluded: &[&str]) -> String {
    if excluded.is_empty() {
        format!("to_jsonb({r})")
    } else {
        let list = excluded
            .iter()
            .map(|c| c.replace('\'', "''").replace('"', "\\\""))
            .collect::<Vec<_>>()
            .join(",");
        format!("(to_jsonb({r}) - '{{{list}}}'::text[])")
    }
}

/// Columns kept out of audit rows: pii, encrypted and blind-index columns.
fn sensitive(meta: &EntityMeta) -> Vec<&'static str> {
    meta.columns
        .iter()
        .filter(|c| {
            c.pii || c.encrypted || meta.columns.iter().any(|o| o.blind_index == Some(c.name))
        })
        .map(|c| c.name)
        .collect()
}

/// `history(mode = "changes")`: the body of `<table>_audit()`.
fn audit_body(meta: &'static EntityMeta, t: &Table, actor: &str) -> String {
    let _ = t;
    let at = ident::qualified("public", AUDIT_TABLE);
    let name = format!("{}.{}", meta.schema, meta.table).replace('\'', "''");
    let actor = actor.replace('\'', "''");
    let ex = sensitive(meta);
    // A tenant-scoped row's audit entry carries the row's tenant.
    let (cols, tail, tn, to) = match meta.tenant_column {
        Some(tc) => {
            let q = ident::quote_ident(tc);
            (
                "table_name, op, row_key, changed, actor, txid, tenant",
                format!("current_setting('{actor}', true), pg_current_xact_id(), "),
                format!("n.{q}"),
                format!("o.{q}"),
            )
        }
        None => (
            "table_name, op, row_key, changed, actor, txid",
            format!("current_setting('{actor}', true), pg_current_xact_id()"),
            String::new(),
            String::new(),
        ),
    };
    let (tail_n, tail_o) = (format!("{tail}{tn}"), format!("{tail}{to}"));
    let tail = tail_n.clone();
    format!(
        "  IF TG_OP = 'INSERT' THEN\n    INSERT INTO {at} ({cols})\n    SELECT '{name}', 'I', {kn}, {nj}, {tail} FROM new_rows AS n;\n  ELSIF TG_OP = 'UPDATE' THEN\n    INSERT INTO {at} ({cols})\n    SELECT '{name}', 'U', {kn}, (SELECT jsonb_object_agg(e.key, e.value) FROM jsonb_each({nj}) AS e WHERE {oj} -> e.key IS DISTINCT FROM e.value), {tail}\n    FROM new_rows AS n JOIN old_rows AS o ON {join}\n    WHERE {nj} IS DISTINCT FROM {oj};\n  ELSE\n    INSERT INTO {at} ({cols})\n    SELECT '{name}', 'D', {ko}, {oj}, {tail_o} FROM old_rows AS o;\n  END IF;\n  RETURN NULL;",
        kn = key_json(meta, "n"),
        ko = key_json(meta, "o"),
        nj = row_json("n", &ex),
        oj = row_json("o", &ex),
        join = key_join(meta),
    )
}

/// `emit_changes(via = "trigger")`: the body of `<table>_changes()`.
fn changes_body(
    meta: &'static EntityMeta,
    t: &Table,
    ec: &rooq_exec::meta::EmitChangesMeta,
) -> String {
    let _ = t;
    let ob = ident::qualified("public", OUTBOX_TABLE);
    let topic = ec.topic.replace('\'', "''");
    let ex = ec.excluded(meta);
    let (nj, oj) = (row_json("n", &ex), row_json("o", &ex));
    let ev = |op: &str, before: &str, after: &str| {
        format!("jsonb_build_object('op', '{op}', 'before', {before}, 'after', {after})")
    };
    // A tenant-scoped row's event carries the row's tenant.
    let (cols, tn, to) = match meta.tenant_column {
        Some(tc) => {
            let q = ident::quote_ident(tc);
            ("topic, key, payload, tenant", format!(", n.{q}"), format!(", o.{q}"))
        }
        None => ("topic, key, payload", String::new(), String::new()),
    };
    format!(
        "  IF TG_OP = 'INSERT' THEN\n    INSERT INTO {ob} ({cols})\n    SELECT '{topic}', {kn}, {ins}{tn} FROM new_rows AS n;\n  ELSIF TG_OP = 'UPDATE' THEN\n    INSERT INTO {ob} ({cols})\n    SELECT '{topic}', {kn}, {upd}{tn} FROM new_rows AS n JOIN old_rows AS o ON {join};\n  ELSE\n    INSERT INTO {ob} ({cols})\n    SELECT '{topic}', {ko}, {del}{to} FROM old_rows AS o;\n  END IF;\n  RETURN NULL;",
        kn = key_text(meta, "n"),
        ko = key_text(meta, "o"),
        ins = ev("insert", "NULL", &nj),
        upd = ev("update", &oj, &nj),
        del = ev("delete", &oj, "NULL"),
        join = key_join(meta),
    )
}

/// One statement-level trigger function and its three triggers (transition
/// tables allow one event per trigger).
fn row_triggers(
    meta: &'static EntityMeta,
    t: &Table,
    suffix: &str,
    body: &str,
) -> (Function, Vec<Trigger>) {
    let _ = t;
    let fname = ident::make_object_name(meta.table, "", suffix);
    let fq = ident::qualified(meta.schema, &fname);
    let func = Function {
        schema: meta.schema.to_string(),
        name: fname.clone(),
        args: String::new(),
        definition: format!(
            "CREATE OR REPLACE FUNCTION {fq}()\n RETURNS trigger\n LANGUAGE plpgsql\n SECURITY DEFINER\n SET search_path TO 'pg_catalog'\nAS $function$\nBEGIN\n{body}\nEND\n$function$\n"
        ),
    };
    let tq = ident::qualified(meta.schema, meta.table);
    let trig = |event: &str, refs: &str| {
        let name = ident::make_object_name(meta.table, suffix, &event.to_ascii_lowercase()[..3]);
        Trigger {
            name: name.clone(),
            definition: format!(
                "CREATE TRIGGER {} AFTER {event} ON {tq} REFERENCING {refs} FOR EACH STATEMENT EXECUTE FUNCTION {fq}()",
                ident::quote_ident(&name)
            ),
        }
    };
    (
        func,
        vec![
            trig("INSERT", "NEW TABLE AS new_rows"),
            trig("UPDATE", "OLD TABLE AS old_rows NEW TABLE AS new_rows"),
            trig("DELETE", "OLD TABLE AS old_rows"),
        ],
    )
}

fn history_triggers(meta: &'static EntityMeta) -> Vec<Trigger> {
    let tq = ident::qualified(meta.schema, meta.table);
    let fname = |suffix: &str| ident::make_object_name(meta.table, "", suffix);
    let f = |n: &str| ident::qualified(meta.schema, &fname(n));
    vec![
        Trigger {
            name: fname("sys_period"),
            definition: format!(
                "CREATE TRIGGER {} BEFORE UPDATE ON {tq} FOR EACH ROW EXECUTE FUNCTION {}()",
                ident::quote_ident(&fname("sys_period")),
                f("sys_period")
            ),
        },
        Trigger {
            name: fname("history_upd"),
            definition: format!(
                "CREATE TRIGGER {} AFTER UPDATE ON {tq} REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION {}()",
                ident::quote_ident(&fname("history_upd")),
                f("history_upd")
            ),
        },
        Trigger {
            name: fname("history_del"),
            definition: format!(
                "CREATE TRIGGER {} AFTER DELETE ON {tq} REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION {}()",
                ident::quote_ident(&fname("history_del")),
                f("history_del")
            ),
        },
    ]
}

fn index(
    meta: &'static EntityMeta,
    i: &rooq_exec::meta::IndexMeta,
    used: &mut HashSet<String>,
) -> Index {
    let name = match i.name {
        Some(n) => n.to_string(),
        None => uniquify(
            used,
            ident::index_name(meta.table, i.columns, i.expr, i.unique),
        ),
    };
    // A typed path is rendered as the DSL renders it.
    let json_expr = i.json_path.map(|jp| {
        let shape = (jp.shape)().unwrap_or_else(|| {
            panic!(
                "rooq::schema!: index(json_path({}, …)) on {} needs #[derive(JsonFields)] on the field type",
                jp.column, meta.rust_name
            )
        });
        let (keys, cast, kind) = shape.resolve(jp.fields).unwrap_or_else(|e| {
            panic!("rooq::schema!: index(json_path(…)) on {}: {e}", meta.rust_name)
        });
        rooq_exec::json::path_sql(&ident::quote_ident(jp.column), &keys, cast, kind)
    });
    Index {
        name,
        unique: i.unique,
        method: i.method.map(str::to_string),
        columns: strings(i.columns),
        expr: json_expr.or_else(|| i.expr.map(str::to_string)),
        where_: i.where_.map(str::to_string),
        include: strings(i.include),
        nulls_not_distinct: i.nulls_not_distinct,
        opclass: i.opclass.map(str::to_string),
        with_: i.with_.map(str::to_string),
        tablespace: i.tablespace.map(str::to_string),
        definition: None,
    }
}

fn grants(meta: &'static EntityMeta) -> Vec<Grant> {
    let mut out: Vec<Grant> = meta
        .grants
        .iter()
        .map(|g| Grant {
            privilege: g.privilege.to_ascii_uppercase(),
            role: g.role.to_string(),
            columns: strings(g.columns),
        })
        .collect();
    out.sort();
    out
}

/// PostgreSQL's collision rule for generated names: append 1, 2, … until unused.
fn uniquify(used: &mut HashSet<String>, base: String) -> String {
    let mut name = base.clone();
    let mut n = 1;
    while !used.insert(name.clone()) {
        name = format!("{base}{n}");
        n += 1;
    }
    name
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Returns the tenant column of a table protected by Rooq's `tenant_isolation` policy.
///
/// Shared-table tenancy adds that policy to every tenant-scoped table; the
/// column is read back from the policy's `USING` expression. `None` for a
/// table without the policy.
///
/// # Examples
///
/// ```
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// let model = AppSchema::model();
/// // The example schema declares no tenancy.
/// assert_eq!(rooq::schema::tenant_column(model.table("public", "books").unwrap()), None);
/// ```
pub fn tenant_column(t: &Table) -> Option<String> {
    let using = t.policy("tenant_isolation")?.using.as_deref()?;
    let inner = using.trim().trim_start_matches('(');
    let col = inner.split_once(" =")?.0.trim();
    Some(col.trim_matches('"').to_string())
}

/// The identifiers of a publication row filter, outside string literals,
/// unquoted and lower-cased (quoted ones kept as written).
fn filter_identifiers(expr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = expr.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                while let Some(c) = chars.next() {
                    if c == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            '"' => {
                let mut id = String::new();
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                    id.push(c);
                }
                out.push(id);
            }
            c if c.is_alphabetic() || c == '_' => {
                let mut id = c.to_lowercase().to_string();
                while let Some(&n) = chars.peek() {
                    if n.is_alphanumeric() || n == '_' || n == '$' {
                        id.extend(n.to_lowercase());
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(id);
            }
            c if c.is_ascii_digit() => {
                while chars.peek().is_some_and(|n| n.is_alphanumeric() || *n == '.') {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod filter_tests {
    #[test]
    fn identifiers() {
        assert_eq!(
            super::filter_identifiers("status <> 'draft''s' AND \"Total\" > 10e3 AND x::text = y"),
            ["status", "and", "Total", "and", "x", "text", "y"]
        );
    }
}
