//! Reads a [`SchemaModel`] from a live catalog (PostgreSQL 14–19).
//!
//! [`introspect`] queries `pg_catalog` and returns the same model the entity
//! builder produces: schemas, extensions, enums, composites, domains, ranges,
//! tables with their columns, constraints, indexes, partitions, policies,
//! grants and statistics, views, functions, triggers, publications,
//! collations and sequences. Type names come back in `format_type()` spelling
//! and expressions as the server deparses them (`pg_get_expr`,
//! `pg_get_indexdef`), with user types schema-qualified.
//!
//! Three parts of Rooq build on it:
//!
//! - the migration pipeline reads both sides of a diff through it from shadow
//!   databases, so expressions and type names are normalised by the same server
//!   and never compared with source text;
//! - runtime verification ([`verify`](crate::verify())) compares the entities
//!   with an introspected live database;
//! - database-first generation ([`codegen::generate`](crate::codegen::generate))
//!   turns an introspected model into entity sources.
//!
//! # Examples
//!
//! ```no_run
//! # use rooq::prelude::*;
//! # async fn example(ctx: DslContext) -> rooq::Result<()> {
//! let model = ctx
//!     .with_connection(async |client| rooq::schema::introspect(client).await)
//!     .await??;
//! for table in &model.tables {
//!     println!("{}.{}: {} columns", table.schema, table.name, table.columns.len());
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;

use rooq_exec::ident::quote_ident;
use tokio_postgres::Client;

use crate::model::{
    Column, CompositeType, Constraint, ConstraintKind, DomainType, EnumType, Function, Generated,
    Grant, Identity, Index, Partition, Policy, Publication, PublicationTable, RangeType,
    SchemaModel, Statistics, Table, Trigger, View,
};

/// Name of the table that records applied migrations, `rooq_schema_migrations`.
///
/// The migration runner creates it; [`introspect`] leaves it out of the model,
/// so it never shows up in diffs, verification or generated entities.
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::schema::HISTORY_TABLE, "rooq_schema_migrations");
/// ```
pub const HISTORY_TABLE: &str = "rooq_schema_migrations";

const NOT_SYSTEM: &str = "n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'";

/// Introspects the database `client` is connected to.
///
/// Runs in its own read-only transaction with `search_path = pg_catalog`, so
/// every user type and expression comes back schema-qualified. System schemas
/// (`pg_*`, `information_schema`) and the [`HISTORY_TABLE`] are left out. The
/// client must not be inside a transaction. `pg_version` of the result is the
/// server's major version.
///
/// With a [`DslContext`](rooq_exec::DslContext), borrow a connection with
/// `with_connection`; the error converts into `rooq::Error` with `?`.
///
/// # Errors
///
/// Returns the driver's error when a catalog query fails, e.g. when the
/// connection is lost or the client is already inside a transaction.
///
/// # Examples
///
/// ```no_run
/// # use rooq::prelude::*;
/// # use rooq_doc_schema::*;
/// use rooq::schema::{VerifyMode, introspect, verify};
///
/// # async fn example(ctx: DslContext) -> rooq::Result<()> {
/// let live = ctx.with_connection(async |client| introspect(client).await).await??;
/// let report = verify(&live, &AppSchema::model(), VerifyMode::Strict);
/// print!("{report}");
/// # Ok(())
/// # }
/// ```
pub async fn introspect(client: &Client) -> Result<SchemaModel, tokio_postgres::Error> {
    client
        .batch_execute(
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path = pg_catalog",
        )
        .await?;
    let result = read_model(client).await;
    let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
    client.batch_execute(end).await?;
    result
}

async fn read_model(client: &Client) -> Result<SchemaModel, tokio_postgres::Error> {
    let version: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int", &[])
        .await?
        .get(0);
    let mut model = SchemaModel {
        pg_version: (version / 10000) as u32,
        ..Default::default()
    };

    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text FROM pg_namespace n
                 WHERE {NOT_SYSTEM} AND n.nspname <> 'public'
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_namespace'::regclass
                                   AND d.objid = n.oid AND d.deptype = 'e')
                 ORDER BY 1"
            ),
            &[],
        )
        .await?
    {
        model.schemas.push(row.get(0));
    }

    for row in client
        .query(
            "SELECT extname::text FROM pg_extension WHERE extname <> 'plpgsql' ORDER BY 1",
            &[],
        )
        .await?
    {
        model.extensions.push(row.get(0));
    }

    // Collations; `colllocale` is PG17+, `colliculocale` PG15–16.
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, c.collname::text,
                        CASE c.collprovider WHEN 'i' THEN 'icu' WHEN 'b' THEN 'builtin' ELSE 'libc' END,
                        COALESCE(to_jsonb(c) ->> 'colllocale', to_jsonb(c) ->> 'colliculocale', c.collcollate::text, ''),
                        c.collisdeterministic
                 FROM pg_collation c
                 JOIN pg_namespace n ON n.oid = c.collnamespace
                 WHERE {NOT_SYSTEM}
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_collation'::regclass
                                   AND d.objid = c.oid AND d.deptype = 'e')
                 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        model.collations.push(crate::model::Collation {
            schema: row.get(0),
            name: row.get(1),
            provider: row.get(2),
            locale: row.get(3),
            deterministic: row.get(4),
        });
    }

    // Standalone sequences: not owned by a column (identity, serial) or an extension.
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, c.relname::text, s.seqstart, s.seqincrement, s.seqmin, s.seqmax,
                        s.seqcycle, s.seqcache, format_type(s.seqtypid, NULL)
                 FROM pg_sequence s
                 JOIN pg_class c ON c.oid = s.seqrelid
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE {NOT_SYSTEM}
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                                   AND d.objid = c.oid AND d.deptype IN ('a', 'i', 'e'))
                 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        let mut sq = crate::model::Sequence::new(row.get::<_, String>(0), row.get::<_, String>(1));
        let (start, inc, min, max): (i64, i64, i64, i64) = (row.get(2), row.get(3), row.get(4), row.get(5));
        let ty: String = row.get(8);
        let type_max = match ty.as_str() {
            "smallint" => i16::MAX as i64,
            "integer" => i32::MAX as i64,
            _ => i64::MAX,
        };
        let type_min = match ty.as_str() {
            "smallint" => i16::MIN as i64,
            "integer" => i32::MIN as i64,
            _ => i64::MIN,
        };
        sq.increment = inc;
        let (dmin, dmax) = if inc > 0 { (1, type_max) } else { (type_min, -1) };
        sq.min = (min != dmin).then_some(min);
        sq.max = (max != dmax).then_some(max);
        sq.start = (start != sq.start_value()).then_some(start);
        sq.cycle = row.get(6);
        sq.cache = row.get(7);
        model.sequences.push(sq);
    }

    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, t.typname::text,
                        array_agg(e.enumlabel::text ORDER BY e.enumsortorder)
                 FROM pg_type t
                 JOIN pg_namespace n ON n.oid = t.typnamespace
                 JOIN pg_enum e ON e.enumtypid = t.oid
                 WHERE {NOT_SYSTEM}
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_type'::regclass
                                   AND d.objid = t.oid AND d.deptype = 'e')
                 GROUP BY 1, 2 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        model.enums.push(EnumType {
            schema: row.get(0),
            name: row.get(1),
            labels: row.get(2),
            renamed_from: None,
            renamed_labels: Vec::new(),
        });
    }

    let mut oids: Vec<u32> = Vec::new();
    let mut by_oid: HashMap<u32, usize> = HashMap::new();
    for row in client
        .query(
            &format!(
                "SELECT c.oid, n.nspname::text, c.relname::text, obj_description(c.oid, 'pg_class'),
                        CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END,
                        c.relrowsecurity, c.relforcerowsecurity, c.relpersistence = 'u',
                        coalesce(c.reloptions, '{{}}')::text[],
                        CASE c.relreplident WHEN 'f' THEN 'FULL' WHEN 'n' THEN 'NOTHING'
                             WHEN 'i' THEN 'USING INDEX ' || (SELECT ic.relname::text FROM pg_index i
                                  JOIN pg_class ic ON ic.oid = i.indexrelid WHERE i.indrelid = c.oid AND i.indisreplident)
                        END
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind IN ('r', 'p', 'f') AND NOT c.relispartition AND {NOT_SYSTEM}
                   AND NOT (n.nspname = 'public' AND c.relname = '{HISTORY_TABLE}')
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                                   AND d.objid = c.oid AND d.deptype = 'e')
                 ORDER BY 2, 3"
            ),
            &[],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let mut t = Table::new(row.get::<_, String>(1), row.get::<_, String>(2));
        t.comment = row.get(3);
        t.partition_by = row.get(4);
        t.rls = row.get(5);
        t.rls_force = row.get(6);
        t.unlogged = row.get(7);
        t.storage_params = split_options(row.get(8));
        t.replica_identity = row.get(9);
        by_oid.insert(oid, model.tables.len());
        oids.push(oid);
        model.tables.push(t);
    }

    for row in client
        .query(
            "SELECT a.attrelid, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull,
                    pg_get_expr(ad.adbin, ad.adrelid), a.attidentity::text, a.attgenerated::text,
                    CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN
                         CASE WHEN cn.nspname = 'pg_catalog' THEN quote_ident(co.collname)
                              ELSE quote_ident(cn.nspname) || '.' || quote_ident(co.collname) END
                    END,
                    col_description(a.attrelid, a.attnum),
                    seq.seqstart, seq.seqincrement, seq.seqmin, seq.seqmax, seq.seqcache, seq.seqcycle,
                    t.typname::text,
                    CASE WHEN a.attstorage <> t.typstorage THEN a.attstorage::text END,
                    a.attcompression::text,
                    NULLIF(a.attstattarget::int, -1),
                    coalesce(a.attoptions, '{}')::text[],
                    seq.seqname
             FROM pg_attribute a
             JOIN pg_type t ON t.oid = a.atttypid
             LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
             LEFT JOIN pg_collation co ON co.oid = a.attcollation
             LEFT JOIN pg_namespace cn ON cn.oid = co.collnamespace
             LEFT JOIN LATERAL (
                 SELECT s.*, sc.relname::text AS seqname FROM pg_depend d JOIN pg_sequence s ON s.seqrelid = d.objid
                 JOIN pg_class sc ON sc.oid = s.seqrelid
                 WHERE d.refobjid = a.attrelid AND d.refobjsubid = a.attnum AND d.deptype = 'i'
                 LIMIT 1
             ) seq ON a.attidentity <> ''
             WHERE a.attrelid = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped
             ORDER BY a.attrelid, a.attnum",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let expr: Option<String> = row.get(4);
        let identity: String = row.get(5);
        let generated: String = row.get(6);
        let mut c = Column::new(row.get::<_, String>(1), row.get::<_, String>(2), row.get(3));
        c.collation = row.get(7);
        c.comment = row.get(8);
        c.storage = row.get::<_, Option<String>>(16).map(|s| storage_name(&s));
        c.compression = match row.get::<_, String>(17).as_str() {
            "p" => Some("pglz".into()),
            "l" => Some("lz4".into()),
            _ => None,
        };
        c.statistics = row.get(18);
        // Only the options Rooq manages; servers keep internal entries here too.
        c.options = split_options(row.get(19))
            .into_iter()
            .filter(|(k, _)| k == "n_distinct" || k == "n_distinct_inherited")
            .collect();
        if generated.is_empty() {
            c.default = expr;
        } else {
            c.generated = Some(Generated { expr: expr.unwrap_or_default(), stored: generated == "s" });
        }
        if !identity.is_empty() {
            let typname: String = row.get(15);
            c.identity = Some(normalize_identity(
                &typname,
                Identity {
                    always: identity == "a",
                    start: row.get(9),
                    increment: row.get(10),
                    min_value: row.get(11),
                    max_value: row.get(12),
                    cache: row.get(13),
                    cycle: row.get::<_, Option<bool>>(14).unwrap_or(false),
                    sequence_name: row.get::<_, Option<String>>(20).filter(|n| {
                        *n != rooq_exec::ident::make_object_name(&model.tables[by_oid[&oid]].name, c.name.as_str(), "seq")
                    }),
                },
            ));
        }
        model.tables[by_oid[&oid]].columns.push(c);
    }

    // Foreign tables: server, table and column options.
    for row in client
        .query(
            "SELECT ft.ftrelid, s.srvname::text, coalesce(ft.ftoptions, '{}')::text[]
             FROM pg_foreign_table ft JOIN pg_foreign_server s ON s.oid = ft.ftserver
             WHERE ft.ftrelid = ANY($1)",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let mut options = split_fdw_options(row.get(2));
        options.sort();
        model.tables[by_oid[&oid]].foreign = Some(crate::model::ForeignTable {
            server: row.get(1),
            options,
        });
    }
    for row in client
        .query(
            "SELECT a.attrelid, a.attname::text, a.attfdwoptions::text[]
             FROM pg_attribute a
             WHERE a.attrelid = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped AND a.attfdwoptions IS NOT NULL",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let col: String = row.get(1);
        if let Some(c) = model.tables[by_oid[&oid]].columns.iter_mut().find(|c| c.name == col) {
            c.fdw_options = split_fdw_options(row.get(2));
            c.fdw_options.sort();
        }
    }

    // Column security labels.
    for row in client
        .query(
            "SELECT l.objoid, a.attname::text, l.provider, l.label
             FROM pg_seclabel l
             JOIN pg_attribute a ON a.attrelid = l.objoid AND a.attnum = l.objsubid
             WHERE l.classoid = 'pg_class'::regclass AND l.objoid = ANY($1) AND l.objsubid > 0
             ORDER BY 1, 2, 3",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let col: String = row.get(1);
        if let Some(c) = model.tables[by_oid[&oid]].columns.iter_mut().find(|c| c.name == col) {
            c.security_labels.push((row.get(2), row.get(3)));
        }
    }

    // Catalogued NOT NULL constraints (PG18+): names other than the default,
    // NOT VALID and NO INHERIT.
    if model.pg_version >= 18 {
        for row in client
            .query(
                "SELECT con.conrelid, a.attname::text, con.conname::text, con.convalidated, con.connoinherit
                 FROM pg_constraint con
                 JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = con.conkey[1]
                 WHERE con.conrelid = ANY($1) AND con.contype = 'n'",
                &[&oids],
            )
            .await?
        {
            let oid: u32 = row.get(0);
            let t = &mut model.tables[by_oid[&oid]];
            let table = t.name.clone();
            let col: String = row.get(1);
            if let Some(c) = t.columns.iter_mut().find(|c| c.name == col) {
                let name: String = row.get(2);
                if name != rooq_exec::ident::not_null_name(&table, &col) {
                    c.not_null_name = Some(name);
                }
                c.not_null_validated = row.get(3);
                c.not_null_no_inherit = row.get(4);
                // An unvalidated NOT NULL leaves attnotnull set; the column
                // still counts as NOT NULL for the diff.
                c.not_null = true;
            }
        }
    }

    for row in client
        .query(
            "SELECT con.conrelid, con.conname::text, con.contype::text, pg_get_constraintdef(con.oid),
                    con.condeferrable, con.condeferred, con.convalidated,
                    ARRAY(SELECT a.attname::text FROM unnest(con.conkey) WITH ORDINALITY k(attnum, ord)
                          JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                          ORDER BY k.ord),
                    fn.nspname::text, fc.relname::text,
                    ARRAY(SELECT a.attname::text FROM unnest(con.confkey) WITH ORDINALITY k(attnum, ord)
                          JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.attnum
                          ORDER BY k.ord),
                    con.confdeltype::text, con.confupdtype::text, con.confmatchtype::text,
                    array_to_string(ix.reloptions, ', '), ts.spcname::text
             FROM pg_constraint con
             LEFT JOIN pg_class ix ON ix.oid = con.conindid AND con.contype IN ('p', 'u')
             LEFT JOIN pg_tablespace ts ON ts.oid = ix.reltablespace
             LEFT JOIN pg_class fc ON fc.oid = con.confrelid
             LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace
             WHERE con.conrelid = ANY($1) AND con.contype IN ('p', 'u', 'c', 'f', 'x')
             ORDER BY con.conrelid, con.conname",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let contype: String = row.get(2);
        let mut def: String = row.get(3);
        let columns: Vec<String> = row.get(7);
        // Index parameters aren't part of pg_get_constraintdef.
        let with_: Option<String> = row.get::<_, Option<String>>(14).filter(|w| !w.is_empty());
        let tablespace: Option<String> = row.get(15);
        if let Some(w) = &with_ {
            def.push_str(&format!(" WITH ({w})"));
        }
        if let Some(ts) = &tablespace {
            def.push_str(&format!(" USING INDEX TABLESPACE {}", quote_ident(ts)));
        }
        let include = |d: &str| -> Vec<String> {
            d.split_once(" INCLUDE (")
                .and_then(|(_, r)| r.split_once(')'))
                .map(|(cols, _)| cols.split(", ").map(|c| c.trim_matches('"').to_string()).collect())
                .unwrap_or_default()
        };
        let kind = match contype.as_str() {
            "p" => ConstraintKind::PrimaryKey {
                columns,
                include: include(&def),
                without_overlaps: def.contains("WITHOUT OVERLAPS"),
            },
            "u" => ConstraintKind::Unique {
                columns,
                nulls_not_distinct: def.contains("NULLS NOT DISTINCT"),
                include: include(&def),
                without_overlaps: def.contains("WITHOUT OVERLAPS"),
            },
            "c" => ConstraintKind::Check { expr: check_expr(&def) },
            "f" => ConstraintKind::ForeignKey {
                columns,
                ref_schema: row.get(8),
                ref_table: row.get(9),
                ref_columns: row.get(10),
                on_delete: fk_action(&row.get::<_, String>(11)),
                on_update: fk_action(&row.get::<_, String>(12)),
                match_full: row.get::<_, String>(13) == "f",
                on_delete_columns: Vec::new(),
                period: def.contains("PERIOD "),
            },
            _ => ConstraintKind::Exclusion { body: def.strip_prefix("EXCLUDE ").unwrap_or(&def).to_string() },
        };
        model.tables[by_oid[&oid]].constraints.push(Constraint {
            name: row.get(1),
            kind,
            deferrable: row.get(4),
            initially_deferred: row.get(5),
            validated: row.get(6),
            not_valid: false,
            not_enforced: def.contains(" NOT ENFORCED"),
            no_inherit: def.contains(" NO INHERIT"),
            with_,
            tablespace,
            definition: Some(def),
        });
    }
    for t in &mut model.tables {
        t.constraints.sort_by(|a, b| {
            a.kind
                .order()
                .cmp(&b.kind.order())
                .then(a.name.cmp(&b.name))
        });
    }

    for row in client
        .query(
            "SELECT i.indrelid, ic.relname::text, pg_get_indexdef(i.indexrelid), i.indisunique, am.amname::text,
                    ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(attnum, ord)
                          JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                          WHERE k.ord <= i.indnkeyatts ORDER BY k.ord),
                    ts.spcname::text
             FROM pg_index i
             JOIN pg_class ic ON ic.oid = i.indexrelid
             LEFT JOIN pg_tablespace ts ON ts.oid = ic.reltablespace
             JOIN pg_am am ON am.oid = ic.relam
             WHERE i.indrelid = ANY($1)
               AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid
                               AND c.conrelid = i.indrelid AND c.contype IN ('p', 'u', 'x'))
             ORDER BY i.indrelid, ic.relname",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let method: String = row.get(4);
        let tablespace: Option<String> = row.get(6);
        let mut def: String = row.get(2);
        if let Some(ts) = &tablespace {
            // pg_get_indexdef omits the tablespace; it goes before WHERE.
            let clause = format!(" TABLESPACE {}", quote_ident(ts));
            match def.find(" WHERE ") {
                Some(at) => def.insert_str(at, &clause),
                None => def.push_str(&clause),
            }
        }
        model.tables[by_oid[&oid]].indexes.push(Index {
            name: row.get(1),
            unique: row.get(3),
            method: if method == "btree" { None } else { Some(method) },
            columns: row.get(5),
            expr: None,
            where_: None,
            include: Vec::new(),
            nulls_not_distinct: false,
            opclass: None,
            with_: None,
            tablespace,
            definition: Some(def),
        });
    }

    read_table_extras(client, &mut model, &oids, &by_oid).await?;
    read_types(client, &mut model).await?;
    read_views(client, &mut model).await?;
    read_routines(client, &mut model, &oids, &by_oid).await?;
    read_privileges(client, &mut model).await?;
    read_signatures(client, &mut model).await?;
    Ok(model)
}

/// Functions and procedures with their argument and result types, for
/// typed routine wrappers. Trigger functions, aggregates, window functions
/// and extension members are left out.
async fn read_signatures(client: &Client, model: &mut SchemaModel) -> Result<(), tokio_postgres::Error> {
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, p.proname::text, p.prokind = 'p', p.proretset,
                        format_type(p.prorettype, NULL),
                        COALESCE(p.proargnames, '{{}}'::text[]),
                        COALESCE(p.proargmodes::text[], '{{}}'::text[]),
                        ARRAY(SELECT format_type(t, NULL)
                              FROM unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) WITH ORDINALITY AS u(t, o)
                              ORDER BY o)
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE {NOT_SYSTEM} AND p.prokind IN ('f', 'p')
                   AND p.prorettype NOT IN ('trigger'::regtype, 'event_trigger'::regtype)
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass
                                   AND d.objid = p.oid AND d.deptype = 'e')
                 ORDER BY 1, 2, p.oid"
            ),
            &[],
        )
        .await?
    {
        let (names, modes, types): (Vec<String>, Vec<String>, Vec<String>) = (row.get(5), row.get(6), row.get(7));
        let mut args = Vec::new();
        let mut columns = Vec::new();
        for (i, ty) in types.iter().enumerate() {
            let name = names.get(i).cloned().unwrap_or_default();
            let mode = modes.get(i).map(String::as_str).unwrap_or("i");
            if matches!(mode, "i" | "b" | "v") {
                args.push((name.clone(), ty.clone()));
            }
            if matches!(mode, "o" | "b" | "t") {
                columns.push((name, ty.clone()));
            }
        }
        let ret: String = row.get(4);
        model.routines.push(crate::model::Routine {
            schema: row.get(0),
            name: row.get(1),
            procedure: row.get(2),
            returns_set: row.get(3),
            returns: if columns.is_empty() { Some(ret) } else { None },
            args,
            columns,
        });
    }
    Ok(())
}

/// Schema `USAGE`, standalone-sequence grants and default privileges.
/// Grants to `PUBLIC` and to an object's owner are not reported.
async fn read_privileges(client: &Client, model: &mut SchemaModel) -> Result<(), tokio_postgres::Error> {
    use crate::model::Privilege;
    let mut out = Vec::new();
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, pg_get_userbyid(a.grantee)::text
                 FROM pg_namespace n, aclexplode(n.nspacl) a
                 WHERE {NOT_SYSTEM} AND a.privilege_type = 'USAGE'
                   AND a.grantee <> 0 AND a.grantee <> n.nspowner"
            ),
            &[],
        )
        .await?
    {
        out.push(Privilege::SchemaUsage {
            schema: row.get(0),
            role: row.get(1),
        });
    }
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, c.relname::text, a.privilege_type::text, pg_get_userbyid(a.grantee)::text
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace, aclexplode(c.relacl) a
                 WHERE {NOT_SYSTEM} AND c.relkind = 'S' AND a.grantee <> 0 AND a.grantee <> c.relowner"
            ),
            &[],
        )
        .await?
    {
        let (schema, sequence): (String, String) = (row.get(0), row.get(1));
        if model
            .sequences
            .iter()
            .any(|s| s.schema == schema && s.name == sequence)
        {
            out.push(Privilege::Sequence {
                schema,
                sequence,
                privilege: row.get(2),
                role: row.get(3),
            });
        }
    }
    for row in client
        .query(
            "SELECT pg_get_userbyid(d.defaclrole)::text, n.nspname::text,
                    CASE d.defaclobjtype WHEN 'r' THEN 'TABLES' WHEN 'S' THEN 'SEQUENCES'
                         WHEN 'f' THEN 'FUNCTIONS' WHEN 'T' THEN 'TYPES' ELSE 'SCHEMAS' END,
                    a.privilege_type::text, pg_get_userbyid(a.grantee)::text
             FROM pg_default_acl d JOIN pg_namespace n ON n.oid = d.defaclnamespace, aclexplode(d.defaclacl) a
             WHERE a.grantee <> 0",
            &[],
        )
        .await?
    {
        out.push(Privilege::Default {
            owner: row.get(0),
            schema: row.get(1),
            objects: row.get(2),
            privilege: row.get(3),
            role: row.get(4),
        });
    }
    out.sort();
    out.dedup();
    model.privileges = out;
    Ok(())
}

/// Functions, table triggers and publications.
async fn read_routines(
    client: &Client,
    model: &mut SchemaModel,
    oids: &[u32],
    by_oid: &HashMap<u32, usize>,
) -> Result<(), tokio_postgres::Error> {
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, p.proname::text, pg_get_function_identity_arguments(p.oid), pg_get_functiondef(p.oid)
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE {NOT_SYSTEM} AND p.prokind IN ('f', 'p')
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass
                                   AND d.objid = p.oid AND d.deptype IN ('e', 'i'))
                 ORDER BY 1, 2, 3"
            ),
            &[],
        )
        .await?
    {
        model.functions.push(Function { schema: row.get(0), name: row.get(1), args: row.get(2), definition: row.get(3) });
    }
    for row in client
        .query(
            "SELECT t.tgrelid, t.tgname::text, pg_get_triggerdef(t.oid)
             FROM pg_trigger t WHERE t.tgrelid = ANY($1) AND NOT t.tgisinternal ORDER BY 1, 2",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        model.tables[by_oid[&oid]].triggers.push(Trigger {
            name: row.get(1),
            definition: row.get(2),
        });
    }
    let (cols, qual) = if model.pg_version >= 15 {
        (
            "coalesce((SELECT array_agg(a.attname::text ORDER BY a.attname) FROM pg_attribute a
                       WHERE a.attrelid = pr.prrelid AND a.attnum = ANY(pr.prattrs::int2[])), '{}')",
            "pg_get_expr(pr.prqual, pr.prrelid)",
        )
    } else {
        ("'{}'::text[]", "NULL::text")
    };
    for row in client
        .query(
            &format!(
                "SELECT p.pubname::text, n.nspname::text, c.relname::text, {cols}, {qual}
                 FROM pg_publication p
                 LEFT JOIN pg_publication_rel pr ON pr.prpubid = p.oid
                 LEFT JOIN pg_class c ON c.oid = pr.prrelid
                 LEFT JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE NOT p.puballtables
                 ORDER BY 1, 2, 3"
            ),
            &[],
        )
        .await?
    {
        let name: String = row.get(0);
        if model.publication(&name).is_none() {
            model.publications.push(Publication {
                name: name.clone(),
                tables: Vec::new(),
            });
        }
        let schema: Option<String> = row.get(1);
        if let Some(schema) = schema {
            let p = model
                .publications
                .iter_mut()
                .find(|p| p.name == name)
                .expect("publication");
            p.tables.push(PublicationTable {
                schema,
                table: row.get(2),
                columns: row.get(3),
                where_: row.get(4),
            });
        }
    }
    Ok(())
}

/// Partitions, policies, grants and extended statistics of the tables.
async fn read_table_extras(
    client: &Client,
    model: &mut SchemaModel,
    oids: &[u32],
    by_oid: &HashMap<u32, usize>,
) -> Result<(), tokio_postgres::Error> {
    for row in client
        .query(
            "SELECT i.inhparent, c.relname::text, pg_get_expr(c.relpartbound, c.oid)
             FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
             WHERE i.inhparent = ANY($1) AND c.relispartition
             ORDER BY 1, 2",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        model.tables[by_oid[&oid]].partitions.push(Partition {
            name: row.get(1),
            bound: row.get(2),
        });
    }
    for row in client
        .query(
            "SELECT p.polrelid, p.polname::text, p.polcmd::text, p.polpermissive,
                    ARRAY(SELECT CASE WHEN r = 0 THEN 'public' ELSE pg_get_userbyid(r)::text END
                          FROM unnest(p.polroles) r ORDER BY 1),
                    pg_get_expr(p.polqual, p.polrelid), pg_get_expr(p.polwithcheck, p.polrelid)
             FROM pg_policy p WHERE p.polrelid = ANY($1) ORDER BY 1, 2",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let command = match row.get::<_, String>(2).as_str() {
            "r" => "SELECT",
            "a" => "INSERT",
            "w" => "UPDATE",
            "d" => "DELETE",
            _ => "ALL",
        };
        model.tables[by_oid[&oid]].policies.push(Policy {
            name: row.get(1),
            command: command.into(),
            permissive: row.get(3),
            roles: row.get(4),
            using: row.get(5),
            with_check: row.get(6),
        });
    }
    for row in client
        .query(
            "SELECT c.oid, a.privilege_type::text,
                    CASE WHEN a.grantee = 0 THEN 'public' ELSE pg_get_userbyid(a.grantee)::text END, NULL::text
             FROM pg_class c, aclexplode(c.relacl) a
             WHERE c.oid = ANY($1) AND a.grantee <> c.relowner
             UNION ALL
             SELECT c.oid, a.privilege_type::text,
                    CASE WHEN a.grantee = 0 THEN 'public' ELSE pg_get_userbyid(a.grantee)::text END, att.attname::text
             FROM pg_class c JOIN pg_attribute att ON att.attrelid = c.oid AND att.attnum > 0 AND NOT att.attisdropped,
                  aclexplode(att.attacl) a
             WHERE c.oid = ANY($1) AND a.grantee <> c.relowner
             ORDER BY 1, 2, 3, 4",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let t = &mut model.tables[by_oid[&oid]];
        let (privilege, role, column): (String, String, Option<String>) = (row.get(1), row.get(2), row.get(3));
        match column {
            None => t.grants.push(Grant { privilege, role, columns: Vec::new() }),
            Some(col) => match t.grants.iter_mut().find(|g| g.privilege == privilege && g.role == role && !g.columns.is_empty()) {
                Some(g) => g.columns.push(col),
                None => t.grants.push(Grant { privilege, role, columns: vec![col] }),
            },
        }
    }
    for t in &mut model.tables {
        for g in &mut t.grants {
            g.columns.sort();
        }
        t.grants.sort();
    }
    for row in client
        .query(
            "SELECT s.stxrelid, s.stxname::text, pg_get_statisticsobjdef(s.oid)
             FROM pg_statistic_ext s WHERE s.stxrelid = ANY($1) ORDER BY 1, 2",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        model.tables[by_oid[&oid]].statistics.push(Statistics {
            name: row.get(1),
            kinds: Vec::new(),
            columns: Vec::new(),
            exprs: Vec::new(),
            definition: Some(row.get(2)),
        });
    }
    Ok(())
}

/// Composites, domains and ranges.
async fn read_types(client: &Client, model: &mut SchemaModel) -> Result<(), tokio_postgres::Error> {
    let not_ext = "NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_type'::regclass
                   AND d.objid = t.oid AND d.deptype = 'e')";
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, t.typname::text,
                        ARRAY(SELECT a.attname::text FROM pg_attribute a WHERE a.attrelid = t.typrelid
                              AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum),
                        ARRAY(SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = t.typrelid
                              AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum)
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
                 JOIN pg_class c ON c.oid = t.typrelid AND c.relkind = 'c'
                 WHERE t.typtype = 'c' AND {NOT_SYSTEM} AND {not_ext}
                 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        let names: Vec<String> = row.get(2);
        let types: Vec<String> = row.get(3);
        model.composites.push(CompositeType {
            schema: row.get(0),
            name: row.get(1),
            attributes: names.into_iter().zip(types).collect(),
        });
    }
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, t.typname::text, format_type(t.typbasetype, t.typtypmod), t.typnotnull,
                        t.typdefault,
                        CASE WHEN t.typcollation <> 0 AND t.typcollation <> bt.typcollation THEN quote_ident(co.collname) END,
                        ARRAY(SELECT c.conname::text FROM pg_constraint c WHERE c.contypid = t.oid AND c.contype = 'c' ORDER BY 1),
                        ARRAY(SELECT pg_get_constraintdef(c.oid) FROM pg_constraint c WHERE c.contypid = t.oid AND c.contype = 'c' ORDER BY c.conname)
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
                 JOIN pg_type bt ON bt.oid = t.typbasetype
                 LEFT JOIN pg_collation co ON co.oid = t.typcollation
                 WHERE t.typtype = 'd' AND {NOT_SYSTEM} AND {not_ext}
                 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        let names: Vec<String> = row.get(6);
        let defs: Vec<String> = row.get(7);
        model.domains.push(DomainType {
            schema: row.get(0),
            name: row.get(1),
            base: row.get(2),
            not_null: row.get(3),
            default: row.get(4),
            collation: row.get(5),
            checks: names.into_iter().zip(defs).collect(),
        });
    }
    for row in client
        .query(
            &format!(
                "SELECT n.nspname::text, t.typname::text, format_type(r.rngsubtype, NULL), mt.typname::text
                 FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
                 JOIN pg_range r ON r.rngtypid = t.oid
                 LEFT JOIN pg_type mt ON mt.oid = r.rngmultitypid
                 WHERE t.typtype = 'r' AND {NOT_SYSTEM} AND {not_ext}
                 ORDER BY 1, 2"
            ),
            &[],
        )
        .await?
    {
        model.ranges.push(RangeType {
            schema: row.get(0),
            name: row.get(1),
            subtype: row.get(2),
            multirange: row.get(3),
        });
    }
    Ok(())
}

/// Views and materialized views with their columns and indexes.
async fn read_views(client: &Client, model: &mut SchemaModel) -> Result<(), tokio_postgres::Error> {
    let mut by_oid: HashMap<u32, usize> = HashMap::new();
    let mut oids: Vec<u32> = Vec::new();
    for row in client
        .query(
            &format!(
                "SELECT c.oid, n.nspname::text, c.relname::text, pg_get_viewdef(c.oid), c.relkind = 'm',
                        obj_description(c.oid, 'pg_class'),
                        ARRAY(SELECT a.attname::text FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0
                              AND NOT a.attisdropped ORDER BY a.attnum),
                        ARRAY(SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = c.oid
                              AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum)
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind IN ('v', 'm') AND {NOT_SYSTEM}
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                                   AND d.objid = c.oid AND d.deptype = 'e')
                 ORDER BY 2, 3"
            ),
            &[],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let names: Vec<String> = row.get(6);
        let types: Vec<String> = row.get(7);
        by_oid.insert(oid, model.views.len());
        oids.push(oid);
        model.views.push(View {
            schema: row.get(1),
            name: row.get(2),
            sql: row.get::<_, String>(3).trim().trim_end_matches(';').to_string(),
            materialized: row.get(4),
            comment: row.get(5),
            columns: names.into_iter().zip(types).collect(),
            indexes: Vec::new(),
            external: false,
            not_null: Vec::new(),
        });
    }
    // E5: nullability from the stored rule. Each target entry records the
    // base column it comes from (`resorigtbl`, `resorigcol`); an outer join
    // anywhere makes every column possibly NULL.
    for row in client
        .query(
            "SELECT r.ev_class, r.ev_action::text FROM pg_rewrite r
             WHERE r.ev_class = ANY($1) AND r.rulename = '_RETURN'",
            &[&oids],
        )
        .await?
    {
        let (oid, action): (u32, String) = (row.get(0), row.get(1));
        if [":jointype 1", ":jointype 2", ":jointype 3"]
            .iter()
            .any(|j| action.contains(j))
        {
            continue;
        }
        let origins = target_origins(&action);
        let pairs: Vec<(i32, u32, i32)> = origins
            .into_iter()
            .filter(|(_, tbl, _)| *tbl != 0)
            .collect();
        if pairs.is_empty() {
            continue;
        }
        let tbls: Vec<u32> = pairs.iter().map(|p| p.1).collect();
        let cols: Vec<i16> = pairs.iter().map(|p| p.2 as i16).collect();
        let not_null: Vec<bool> = client
            .query(
                "SELECT COALESCE((SELECT a.attnotnull FROM pg_attribute a WHERE a.attrelid = t.tbl AND a.attnum = t.col), false)
                 FROM unnest($1::oid[], $2::int2[]) WITH ORDINALITY AS t(tbl, col, ord) ORDER BY t.ord",
                &[&tbls, &cols],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        let v = &mut model.views[by_oid[&oid]];
        for ((resno, _, _), nn) in pairs.iter().zip(not_null) {
            if let Some((name, _)) = v.columns.get((*resno - 1) as usize) {
                if nn {
                    v.not_null.push(name.clone());
                }
            }
        }
    }
    for row in client
        .query(
            "SELECT i.indrelid, ic.relname::text, pg_get_indexdef(i.indexrelid), i.indisunique, am.amname::text,
                    ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(attnum, ord)
                          JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                          WHERE k.ord <= i.indnkeyatts ORDER BY k.ord)
             FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam
             WHERE i.indrelid = ANY($1) ORDER BY 1, 2",
            &[&oids],
        )
        .await?
    {
        let oid: u32 = row.get(0);
        let method: String = row.get(4);
        model.views[by_oid[&oid]].indexes.push(Index {
            name: row.get(1),
            unique: row.get(3),
            method: if method == "btree" { None } else { Some(method) },
            columns: row.get(5),
            expr: None,
            where_: None,
            include: Vec::new(),
            nulls_not_distinct: false,
            opclass: None,
            with_: None,
            tablespace: None,
            definition: Some(row.get(2)),
        });
    }
    Ok(())
}

/// `(resno, resorigtbl, resorigcol)` of the top-level target list of a
/// stored rule's query (the first `:targetList`), non-junk entries only.
fn target_origins(action: &str) -> Vec<(i32, u32, i32)> {
    // The top-level query's fields sit at brace depth 1 (`({QUERY …})`);
    // subqueries in the range table have target lists of their own, deeper.
    let bytes = action.as_bytes();
    let (mut depth, mut start, mut end) = (0i32, None, action.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'{' => depth += 1,
            b'}' => {
                if start.is_some() && depth == 1 {
                    end = i;
                    break;
                }
                depth -= 1;
            }
            b':' if depth == 1 => {
                if start.is_none() && action[i..].starts_with(":targetList") {
                    start = Some(i);
                } else if start.is_some() && !action[i..].starts_with(":targetList") {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let Some(start) = start else {
        return Vec::new();
    };
    let tl = &action[start..end];
    let num = |s: &str, key: &str| -> Option<i64> {
        let i = s.find(key)? + key.len();
        s[i..].trim_start().split(|c: char| !(c.is_ascii_digit() || c == '-')).next()?.parse().ok()
    };
    let mut out = Vec::new();
    for entry in tl.split("{TARGETENTRY").skip(1) {
        if entry.contains(":resjunk true") {
            continue;
        }
        if let (Some(resno), Some(tbl), Some(col)) =
            (num(entry, ":resno "), num(entry, ":resorigtbl "), num(entry, ":resorigcol "))
        {
            out.push((resno as i32, tbl as u32, col as i32));
        }
    }
    out
}

/// `{a=1,b=x}` reloptions / attoptions → sorted `(key, value)`.
fn split_options(v: Vec<String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = v
        .into_iter()
        .filter_map(|o| {
            o.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    out.sort();
    out
}

fn storage_name(code: &str) -> String {
    match code {
        "p" => "PLAIN",
        "e" => "EXTERNAL",
        "m" => "MAIN",
        _ => "EXTENDED",
    }
    .to_string()
}

fn fk_action(code: &str) -> Option<String> {
    match code {
        "r" => Some("RESTRICT".into()),
        "c" => Some("CASCADE".into()),
        "n" => Some("SET NULL".into()),
        "d" => Some("SET DEFAULT".into()),
        _ => None,
    }
}

fn check_expr(def: &str) -> String {
    let inner = def.strip_prefix("CHECK ").unwrap_or(def);
    let inner = inner.split(" NOT VALID").next().unwrap_or(inner);
    let inner = inner.split(" NO INHERIT").next().unwrap_or(inner);
    inner.to_string()
}

/// Drops sequence options that equal PostgreSQL's defaults for the column type,
/// so a catalog identity reads like the declaration that created it.
fn normalize_identity(typname: &str, mut id: Identity) -> Identity {
    let type_max = match typname {
        "int2" => i16::MAX as i64,
        "int4" => i32::MAX as i64,
        _ => i64::MAX,
    };
    let ascending = id.increment.unwrap_or(1) > 0;
    if ascending {
        if id.min_value == Some(1) {
            id.min_value = None;
        }
        if id.max_value == Some(type_max) {
            id.max_value = None;
        }
        if id.start == Some(id.min_value.unwrap_or(1)) {
            id.start = None;
        }
    }
    if id.increment == Some(1) {
        id.increment = None;
    }
    if id.cache == Some(1) {
        id.cache = None;
    }
    id
}

/// Formats `schema.name` for messages, quoting each part only when needed.
///
/// # Examples
///
/// ```
/// use rooq::schema::introspect::display_name;
///
/// assert_eq!(display_name("public", "books"), "public.books");
/// assert_eq!(display_name("public", "Books"), r#"public."Books""#);
/// ```
pub fn display_name(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// `{"column_name=remote", …}` → `[("column_name", "remote")]`.
fn split_fdw_options(raw: Vec<String>) -> Vec<(String, String)> {
    raw.into_iter()
        .filter_map(|o| o.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

#[cfg(test)]
mod origin_tests {
    #[test]
    fn top_level_target_list() {
        let action = "({QUERY :commandType 1 :rtable ({RANGETBLENTRY :subquery {QUERY :targetList ({TARGETENTRY :resno 1 :resorigtbl 9 :resorigcol 9 :resjunk false})}}) :targetList ({TARGETENTRY :expr {VAR :varno 1} :resno 1 :resname id :ressortgroupref 0 :resorigtbl 550002 :resorigcol 1 :resjunk false} {TARGETENTRY :resno 2 :resname u :ressortgroupref 0 :resorigtbl 0 :resorigcol 0 :resjunk false}) :override 0})";
        assert_eq!(super::target_origins(action), [(1, 550002, 1), (2, 0, 0)]);
    }
}
