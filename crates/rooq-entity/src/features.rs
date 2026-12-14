//! Entity and field attributes of the operations, governance and distribution
//! features. Each feature validates and stores its attributes
//! here; `entity.rs` turns them into metadata.

use proc_macro2::Span;
use syn::meta::ParseNestedMeta;
use syn::{Ident, LitStr};

use crate::attrs::{has_list, lit_int, lit_str, not_yet, path_name, storage_params};

/// Entity-level feature keys.
pub const ENTITY_KEYS: &[&str] = &[
    "erase",
    "profile",
    "layout",
    "durability",
    "tenant_scoped",
    "global",
    "history",
    "soft_delete",
    "queue",
    "emit_changes",
    "retention",
    "replica_identity",
    "grants",
    "publication",
    "partitions",
    "storage",
    "warm",
    "lock_timeout",
    "read_from",
];

/// Field-level feature keys.
pub const FIELD_KEYS: &[&str] = &[
    "tenant",
    "pii",
    "skewed",
    "timestamp",
    "erase",
];

/// Workload profiles: table storage parameters.
pub fn profile_params(profile: &str) -> &'static [(&'static str, &'static str)] {
    match profile {
        "update_heavy" => &[
            ("fillfactor", "85"),
            ("autovacuum_vacuum_scale_factor", "0.02"),
            ("autovacuum_analyze_scale_factor", "0.02"),
        ],
        "append_only" => &[
            ("fillfactor", "100"),
            ("autovacuum_vacuum_insert_scale_factor", "0.02"),
        ],
        "queue" => &[
            ("fillfactor", "70"),
            ("autovacuum_vacuum_scale_factor", "0.01"),
            ("autovacuum_vacuum_cost_delay", "0"),
        ],
        _ => &[],
    }
}

pub struct QueueDef {
    pub lease: String,
    pub max_attempts: i32,
    pub backoff_base: String,
    pub backoff_max: String,
    pub notify: Option<String>,
}

pub struct PartitionsDef {
    /// `require_key_filter`: queries without a partition-key predicate fail.
    pub require_key_filter: bool,
    /// `external`: pg_partman or scripts create and expire partitions.
    pub external: bool,
    pub interval: Option<String>,
    pub premake: u32,
    pub retention: Option<String>,
    pub drop_expired: bool,
    pub default_partition: bool,
    pub modulus: Option<u32>,
    pub span: Span,
}

/// `history(…)`.
pub struct HistoryDef {
    pub actor: String,
    /// `mode = "changes"`: the shared `rooq_audit` table instead of `<table>_history`.
    pub changes: bool,
    /// `retention = "7 years"`.
    pub retention: Option<String>,
}

/// `soft_delete(…)`.
pub struct SoftDeleteDef {
    pub column: String,
    /// `cascade = [User::sessions, …]`: one_to_many relations deleted along.
    pub cascade: Vec<syn::Path>,
    /// `mode = "archive"`: rows move to `<table>_archive`.
    pub archive: bool,
}

/// `emit_changes(topic = "…", via = "app" | "trigger" | "logical", include_pii(…))`.
pub struct EmitChangesDef {
    pub topic: String,
    pub via_trigger: bool,
    pub via_logical: bool,
    pub include_pii: Vec<Ident>,
}

#[derive(Default)]
pub struct EntityFeatures {
    pub emit_changes: Option<EmitChangesDef>,
    /// `publication = "name"` or `publication = ["a", "b"]`.
    pub publications: Vec<String>,
    /// `warm`.
    pub warm: bool,
    /// `lock_timeout = "1s"` (entity floor).
    pub lock_timeout: Option<String>,
    /// `read_from = "primary" | "replica"`.
    pub read_from: Option<String>,
    pub profile: Option<String>,
    /// `storage(…)`: overrides of the profile's values.
    pub storage: Vec<(String, String)>,
    pub layout_packed: bool,
    pub relaxed: bool,
    pub tenant_scoped: Option<Span>,
    pub global: bool,
    pub history: Option<HistoryDef>,
    pub soft_delete: Option<SoftDeleteDef>,
    pub queue: Option<QueueDef>,
    pub retention: Option<(String, Ident)>,
    pub replica_identity: Option<String>,
    pub readonly_hidden: bool,
    pub partitions: Option<PartitionsDef>,
    /// `erase = "delete" | "anonymize"`: what `erase_subject` does with the subject row.
    pub erase: Option<String>,
}

fn one_of(lit: &LitStr, allowed: &[&str]) -> syn::Result<String> {
    let v = lit.value();
    if allowed.contains(&v.as_str()) {
        Ok(v)
    } else {
        Err(syn::Error::new(
            lit.span(),
            format!("expected one of: {}", allowed.join(", ")),
        ))
    }
}

/// `5 minutes`, `30s`, `1h` → an `interval` literal PostgreSQL accepts.
fn interval(lit: &LitStr) -> syn::Result<String> {
    let v = lit.value();
    let t = v.trim();
    let (num, unit) = t.split_at(t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len()));
    if num.is_empty() {
        return Err(syn::Error::new(
            lit.span(),
            "expected an interval such as \"5 minutes\", \"30s\" or \"1 month\"",
        ));
    }
    let unit = match unit.trim() {
        "s" | "sec" | "secs" | "second" | "seconds" => "seconds",
        "m" | "min" | "mins" | "minute" | "minutes" => "minutes",
        "h" | "hour" | "hours" => "hours",
        "d" | "day" | "days" => "days",
        "w" | "week" | "weeks" => "weeks",
        "mon" | "month" | "months" => "months",
        "y" | "year" | "years" => "years",
        _ => {
            return Err(syn::Error::new(
                lit.span(),
                "unknown interval unit (s, min, h, day, week, month, year)",
            ));
        }
    };
    Ok(format!("{num} {unit}"))
}

impl EntityFeatures {
    /// Any feature set (views accept none).
    pub fn any(&self) -> bool {
        self.profile.is_some()
            || !self.storage.is_empty()
            || self.layout_packed
            || self.relaxed
            || self.tenant_scoped.is_some()
            || self.global
            || self.history.is_some()
            || self.soft_delete.is_some()
            || self.queue.is_some()
            || self.retention.is_some()
            || self.replica_identity.is_some()
            || self.readonly_hidden
            || self.partitions.is_some()
            || self.emit_changes.is_some()
            || !self.publications.is_empty()
            || self.warm
            || self.lock_timeout.is_some()
    }

    pub fn parse(&mut self, meta: &ParseNestedMeta, key: &str) -> syn::Result<()> {
        match key {
            "erase" => self.erase = Some(one_of(&lit_str(meta)?, &["delete", "anonymize"])?),
            "profile" => {
                self.profile = Some(one_of(
                    &lit_str(meta)?,
                    &["update_heavy", "append_only", "queue", "general"],
                )?);
            }
            "storage" => self.storage.extend(storage_params(meta)?),
            "layout" => {
                self.layout_packed = one_of(&lit_str(meta)?, &["packed", "declared"])? == "packed"
            }
            "durability" => {
                self.relaxed = one_of(&lit_str(meta)?, &["relaxed", "strict"])? == "relaxed"
            }
            "tenant_scoped" => {
                self.tenant_scoped = Some(
                    meta.path
                        .get_ident()
                        .map(|i| i.span())
                        .unwrap_or_else(Span::call_site),
                )
            }
            "global" => self.global = true,
            "history" => {
                let mut h = HistoryDef {
                    actor: "app.actor".to_string(),
                    changes: false,
                    retention: None,
                };
                if has_list(meta) {
                    meta.parse_nested_meta(|inner| {
                        match path_name(&inner).as_str() {
                            "mode" => {
                                h.changes = one_of(&lit_str(&inner)?, &["system_versioned", "changes"])? == "changes"
                            }
                            "actor_setting" => h.actor = lit_str(&inner)?.value(),
                            "retention" => h.retention = Some(interval(&lit_str(&inner)?)?),
                            k => return Err(inner.error(format!("unknown history option `{k}`"))),
                        }
                        Ok(())
                    })?;
                }
                self.history = Some(h);
            }
            "soft_delete" => {
                let mut sd = SoftDeleteDef {
                    column: "deleted_at".to_string(),
                    cascade: Vec::new(),
                    archive: false,
                };
                if has_list(meta) {
                    meta.parse_nested_meta(|inner| {
                        match path_name(&inner).as_str() {
                            "column" => sd.column = lit_str(&inner)?.value(),
                            "cascade" => {
                                let arr: syn::ExprArray = inner.value()?.parse()?;
                                for e in arr.elems {
                                    match e {
                                        syn::Expr::Path(p) if p.path.segments.len() >= 2 => sd.cascade.push(p.path),
                                        other => return Err(syn::Error::new_spanned(other, "expected a relation such as User::sessions")),
                                    }
                                }
                            }
                            "mode" => {
                                sd.archive = one_of(&lit_str(&inner)?, &["column", "archive"])? == "archive"
                            }
                            k => return Err(inner.error(format!("unknown soft_delete option `{k}`"))),
                        }
                        Ok(())
                    })?;
                }
                if sd.archive && !sd.cascade.is_empty() {
                    return Err(meta.error("soft_delete(mode = \"archive\") moves rows; cascade applies to the column mode"));
                }
                self.soft_delete = Some(sd);
            }
            "emit_changes" => {
                let mut ec = EmitChangesDef {
                    topic: String::new(),
                    via_trigger: false,
                    via_logical: false,
                    include_pii: Vec::new(),
                };
                meta.parse_nested_meta(|inner| {
                    match path_name(&inner).as_str() {
                        "topic" => ec.topic = lit_str(&inner)?.value(),
                        "via" => {
                            let via = one_of(&lit_str(&inner)?, &["app", "trigger", "logical"])?;
                            ec.via_trigger = via == "trigger";
                            ec.via_logical = via == "logical";
                        }
                        "include_pii" => {
                            inner.parse_nested_meta(|f| {
                                ec.include_pii.push(f.path.get_ident().cloned().ok_or_else(|| f.error("expected a field name"))?);
                                Ok(())
                            })?;
                        }
                        k => return Err(inner.error(format!("unknown emit_changes option `{k}`"))),
                    }
                    Ok(())
                })?;
                if ec.topic.is_empty() {
                    return Err(meta.error("emit_changes(…) needs topic = \"…\""));
                }
                self.emit_changes = Some(ec);
            }
            "publication" => {
                let v = meta.value()?;
                if v.peek(syn::token::Bracket) {
                    let arr: syn::ExprArray = v.parse()?;
                    for e in arr.elems {
                        match e {
                            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) => self.publications.push(s.value()),
                            other => return Err(syn::Error::new_spanned(other, "expected a publication name string")),
                        }
                    }
                } else {
                    self.publications.push(v.parse::<LitStr>()?.value());
                }
            }
            "warm" => self.warm = true,
            "lock_timeout" => {
                let lit = lit_str(meta)?;
                let v = lit.value();
                let ok = v.trim_end_matches(|c: char| c.is_ascii_alphabetic()).chars().all(|c| c.is_ascii_digit())
                    && !v.is_empty()
                    && ["ms", "s", "min", ""].contains(&v.trim_start_matches(|c: char| c.is_ascii_digit()));
                if !ok {
                    return Err(syn::Error::new(lit.span(), "expected a duration such as \"500ms\", \"1s\" or \"2min\""));
                }
                self.lock_timeout = Some(v);
            }
            "read_from" => self.read_from = Some(one_of(&lit_str(meta)?, &["primary", "replica"])?),
            "queue" => {
                let mut q = QueueDef {
                    lease: "5 minutes".into(),
                    max_attempts: 8,
                    backoff_base: "30 seconds".into(),
                    backoff_max: "1 hours".into(),
                    notify: None,
                };
                if has_list(meta) {
                    meta.parse_nested_meta(|inner| {
                        match path_name(&inner).as_str() {
                            "lease" => q.lease = interval(&lit_str(&inner)?)?,
                            "max_attempts" => q.max_attempts = lit_int(&inner)?,
                            "backoff" => {
                                // exponential(30s, 1h)
                                let lit = lit_str(&inner)?;
                                let v = lit.value();
                                let body = v
                                    .strip_prefix("exponential(")
                                    .and_then(|r| r.strip_suffix(')'))
                                    .ok_or_else(|| {
                                        syn::Error::new(
                                            lit.span(),
                                            "expected \"exponential(<first>, <max>)\"",
                                        )
                                    })?;
                                let (a, b) = body.split_once(',').ok_or_else(|| {
                                    syn::Error::new(lit.span(), "expected two intervals")
                                })?;
                                q.backoff_base = interval(&LitStr::new(a.trim(), lit.span()))?;
                                q.backoff_max = interval(&LitStr::new(b.trim(), lit.span()))?;
                            }
                            "notify" => q.notify = Some(lit_str(&inner)?.value()),
                            k => return Err(inner.error(format!("unknown queue option `{k}`"))),
                        }
                        Ok(())
                    })?;
                }
                if self.profile.is_none() {
                    self.profile = Some("queue".into());
                }
                self.queue = Some(q);
            }
            "retention" => {
                let (mut keep, mut by) = (None, None);
                meta.parse_nested_meta(|inner| {
                    match path_name(&inner).as_str() {
                        "keep" => keep = Some(interval(&lit_str(&inner)?)?),
                        "by" => by = Some(inner.value()?.parse::<Ident>()?),
                        k => return Err(inner.error(format!("unknown retention option `{k}`"))),
                    }
                    Ok(())
                })?;
                let keep = keep.ok_or_else(|| meta.error("retention(…) needs keep = \"…\""))?;
                let by =
                    by.ok_or_else(|| meta.error("retention(…) needs by = <timestamp field>"))?;
                self.retention = Some((keep, by));
            }
            "replica_identity" => {
                let lit = lit_str(meta)?;
                let v = lit.value();
                self.replica_identity = Some(match v.as_str() {
                    "default" => "DEFAULT".into(),
                    "full" => "FULL".into(),
                    "nothing" => "NOTHING".into(),
                    other => match other
                        .strip_prefix("index(")
                        .and_then(|r| r.strip_suffix(')'))
                    {
                        Some(name) => format!("USING INDEX {}", name.trim().trim_matches('"')),
                        None => {
                            return Err(syn::Error::new(
                                lit.span(),
                                "expected default, full, nothing or index(<name>)",
                            ));
                        }
                    },
                });
            }
            "grants" => {
                meta.parse_nested_meta(|inner| {
                    match path_name(&inner).as_str() {
                        "readonly" => {
                            let lit = lit_str(&inner)?;
                            self.readonly_hidden = one_of(&lit, &["none", "select"])? == "none";
                        }
                        k => {
                            return Err(inner.error(format!(
                                "unknown grants option `{k}` (expected readonly)"
                            )));
                        }
                    }
                    Ok(())
                })?;
            }
            "partitions" => {
                let span = meta
                    .path
                    .get_ident()
                    .map(|i| i.span())
                    .unwrap_or_else(Span::call_site);
                let mut p = PartitionsDef {
                    require_key_filter: false,
                    external: false,
                    interval: None,
                    premake: 3,
                    retention: None,
                    drop_expired: false,
                    default_partition: false,
                    modulus: None,
                    span,
                };
                meta.parse_nested_meta(|inner| {
                    match path_name(&inner).as_str() {
                        "interval" => p.interval = Some(interval(&lit_str(&inner)?)?),
                        "premake" => p.premake = lit_int(&inner)?,
                        "retention" => p.retention = Some(interval(&lit_str(&inner)?)?),
                        "on_expire" => {
                            p.drop_expired =
                                one_of(&lit_str(&inner)?, &["detach", "drop"])? == "drop"
                        }
                        "default" => p.default_partition = true,
                        "modulus" => p.modulus = Some(lit_int(&inner)?),
                        "require_key_filter" => p.require_key_filter = true,
                        "external" => p.external = true,
                        k => return Err(inner.error(format!("unknown partitions option `{k}`"))),
                    }
                    Ok(())
                })?;
                if p.interval.is_none() && p.modulus.is_none() {
                    return Err(meta.error(
                        "partitions(…) needs interval = \"…\" (range) or modulus = N (hash)",
                    ));
                }
                self.partitions = Some(p);
            }
            _ => return Err(not_yet(meta)),
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct FieldFeatures {
    pub tenant: bool,
    pub pii: bool,
    /// `pii(erase = "null" | "redact" | "hash")`.
    pub pii_erase: Option<String>,
    /// `erase = "delete" | "anonymize" | "keep"` on a foreign-key field.
    pub erase: Option<String>,
    pub skewed: bool,
}

impl FieldFeatures {
    pub fn parse(&mut self, meta: &ParseNestedMeta, key: &str) -> syn::Result<()> {
        match key {
            "tenant" => self.tenant = true,
            "pii" => {
                self.pii = true;
                if has_list(meta) {
                    meta.parse_nested_meta(|inner| {
                        if inner.path.is_ident("erase") {
                            self.pii_erase = Some(one_of(&lit_str(&inner)?, &["null", "redact", "hash"])?);
                            Ok(())
                        } else {
                            Err(inner.error("expected pii(erase = \"null\" | \"redact\" | \"hash\")"))
                        }
                    })?;
                }
            }
            "erase" => self.erase = Some(one_of(&lit_str(meta)?, &["delete", "anonymize", "keep"])?),
            "skewed" => self.skewed = true,
            _ => return Err(not_yet(meta)),
        }
        Ok(())
    }
}
