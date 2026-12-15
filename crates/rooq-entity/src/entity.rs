//! `#[derive(Entity)]`.

use std::collections::HashSet;

use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{Data, DataStruct, DeriveInput, Fields, Ident, Path, Type};

use crate::attrs::{FieldAttrs, Refine, parse_entity_attrs, parse_field_attrs};
use crate::names::{const_ident, make_object_name};
use crate::relations::{self, ColumnInfo, Owner, RelDef, RelOut};

/// An embedded column's origin: `outer.inner` of an `embed` / `embedded_id` field.
struct EmbedSrc {
    outer: Ident,
    outer_ty: Type,
    inner: Ident,
    id: bool,
}

/// A column before parsing: a struct field, a field of an embeddable, or the
/// blind index of an `encrypted(searchable)` field.
struct Src {
    field: syn::Field,
    embed: Option<EmbedSrc>,
    bidx: bool,
}

/// How a column's value is bound and decoded.
enum Codec {
    Plain,
    /// `convert = C`: the converter type (wrapped for `Option`).
    Convert(TokenStream),
    /// `encrypted(key = …)`; `subject` is the field holding the
    /// subject of a `per_subject` key.
    Encrypt {
        key: String,
        subject: Option<usize>,
        per_subject: Option<(Path, Ident)>,
    },
    /// `<column>_bidx` of an `encrypted(searchable)` field.
    Bidx { key: String, source: usize },
}

struct Field<'a> {
    ident: &'a Ident,
    ty: &'a Type,
    attrs: FieldAttrs,
    column: String,
    embed: Option<&'a EmbedSrc>,
    /// The type PostgreSQL sees (`ty` unless a codec maps it).
    db_ty: Type,
    codec: Codec,
    /// The blind-index column computed from this one.
    bidx: Option<usize>,
}

impl Field<'_> {
    fn identity_always(&self) -> bool {
        self.attrs.identity.as_ref().is_some_and(|i| i.always)
    }
    fn writable(&self) -> bool {
        self.attrs.generated.is_none() && !self.identity_always()
    }
    fn defaulted(&self) -> bool {
        self.attrs.default.is_some()
            || self.attrs.identity.is_some()
            || self.attrs.version
            || self.attrs.features.tenant
            || self.attrs.numbered.is_some()
            || self.attrs.key_allocation.as_deref() == Some("client_generated")
    }
    fn is_virtual(&self) -> bool {
        self.attrs.generated.is_some() && self.attrs.stored == Some(false)
    }
    /// The path of the value inside the row, `NewX` and the table type.
    fn access(&self) -> TokenStream {
        match self.embed {
            Some(e) => {
                let (o, i) = (&e.outer, &e.inner);
                quote!(#o.#i)
            }
            None => {
                let id = self.ident;
                quote!(#id)
            }
        }
    }
    fn computed(&self) -> bool {
        !matches!(self.codec, Codec::Plain)
    }
    fn is_bidx(&self) -> bool {
        matches!(self.codec, Codec::Bidx { .. })
    }
    fn redacted(&self) -> bool {
        self.attrs.features.pii || self.attrs.encrypted.is_some()
    }
}

fn is_option(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.qself.is_none()
        && p.path.segments.last().is_some_and(|s| s.ident == "Option"))
}

/// Integer types PostgreSQL has no column type for (`T` or `Option<T>`;
/// `u32` maps to `oid`),
/// reported once, before any code is generated, rather than as a trail of
/// unsatisfied `PgType` bounds. A field with `convert = …` may use them.
fn check_unmapped_integer(ty: &Type) -> syn::Result<()> {
    let mut t = ty;
    if let Type::Path(p) = t
        && is_option(t)
        && let Some(syn::PathArguments::AngleBracketed(args)) =
            p.path.segments.last().map(|s| &s.arguments)
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        t = inner;
    }
    let Type::Path(p) = t else { return Ok(()) };
    let Some(id) = p.path.get_ident() else { return Ok(()) };
    let hint = match id.to_string().as_str() {
        "u8" | "u16" => "i16 or i32",
        "u64" | "usize" | "u128" | "i128" | "isize" => "i64 or Decimal",
        "i8" => "i16",
        _ => return Ok(()),
    };
    err(
        id.span(),
        format!(
            "`{id}` has no PostgreSQL mapping: PostgreSQL has no {} integer type. Use {hint}, or a converter (`#[rooq(convert = …)]`)",
            if id.to_string().starts_with('u') { "unsigned" } else { "such" }
        ),
    )
}

fn opt_str(v: &Option<String>) -> TokenStream {
    match v {
        Some(s) => quote!(::core::option::Option::Some(#s)),
        None => quote!(::core::option::Option::None),
    }
}

fn opt_i64(v: Option<i64>) -> TokenStream {
    match v {
        Some(n) => quote!(::core::option::Option::Some(#n)),
        None => quote!(::core::option::Option::None),
    }
}

fn err<T>(span: Span, msg: impl std::fmt::Display) -> syn::Result<T> {
    Err(syn::Error::new(span, msg))
}

/// `Self` in `references = Self` means the entity itself.
fn resolve_self(path: &Path, me: &Ident) -> Path {
    if path.is_ident("Self") {
        syn::parse_quote!(#me)
    } else {
        path.clone()
    }
}

/// `crate::model::Author` → `crate::model::AuthorTable` (inverse paths).
fn table_type_of(path: &Path) -> Path {
    let mut p = path.clone();
    if let Some(last) = p.segments.last_mut() {
        last.ident = format_ident!("{}Table", last.ident);
    }
    p
}

pub fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    derive_mode(input, false)
}

/// `#[derive(View)]`: the entity codegen with view metadata. Views are
/// read-only and have no keys or constraints.
pub fn derive_view(input: DeriveInput) -> syn::Result<TokenStream> {
    derive_mode(input, true)
}

fn derive_mode(input: DeriveInput, is_view: bool) -> syn::Result<TokenStream> {
    let embeds = crate::embed::embed_fields(&input)?;
    if !embeds.is_empty() {
        if is_view {
            return err(embeds[0].0.span(), "views can't have embedded fields");
        }
        // Ask each embeddable for its fields first.
        let out = crate::embed::chain_start(&embeds, &input);
        return apply_crate_path(&input, out);
    }
    let out = derive_mode_inner(input.clone(), is_view, Vec::new())?;
    apply_crate_path(&input, out)
}

/// `#[derive(Entity)]` once the embedded fields are known (`__entity_resolved!`).
pub fn derive_resolved(input: DeriveInput, embeds: Vec<EmbedPayload>) -> syn::Result<TokenStream> {
    let out = derive_mode_inner(input.clone(), false, embeds)?;
    apply_crate_path(&input, out)
}

/// The fields an embeddable reported for one entity field.
pub type EmbedPayload = (Ident, Vec<(Vec<syn::Attribute>, Ident)>);

/// Applies `#[rooq(crate = "…")]` of `input` to generated code.
pub fn apply_crate_path(input: &DeriveInput, out: TokenStream) -> syn::Result<TokenStream> {
    match parse_entity_attrs(&input.attrs)?.crate_path {
        Some(p) => rewrite_crate_lit(out, &p),
        None => Ok(out),
    }
}

pub fn rewrite_crate_lit(out: TokenStream, p: &syn::LitStr) -> syn::Result<TokenStream> {
    let text = p.value();
    let text = if text.starts_with("::") || text.starts_with("crate") {
        text
    } else {
        format!("::{text}")
    };
    let path: TokenStream = text
        .parse()
        .map_err(|_| syn::Error::new(p.span(), "expected a path such as \"my_reexport::rooq\""))?;
    Ok(rewrite_crate(out, &path))
}

/// Replaces every `::rooq` path root in generated code with `path`
/// (`#[rooq(crate = "my_reexport::rooq")]`).
fn rewrite_crate(ts: TokenStream, path: &TokenStream) -> TokenStream {
    use proc_macro2::{Group, TokenTree};
    let tokens: Vec<TokenTree> = ts.into_iter().collect();
    let mut out: Vec<TokenTree> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let is_root = matches!(
            (&tokens[i], tokens.get(i + 1), tokens.get(i + 2)),
            (TokenTree::Punct(a), Some(TokenTree::Punct(b)), Some(TokenTree::Ident(id)))
                if a.as_char() == ':' && b.as_char() == ':' && id == "rooq"
                    && !matches!(out.last(), Some(TokenTree::Ident(_)))
        );
        if is_root {
            out.extend(path.clone());
            i += 3;
            continue;
        }
        match &tokens[i] {
            TokenTree::Group(g) => {
                let mut ng = Group::new(g.delimiter(), rewrite_crate(g.stream(), path));
                ng.set_span(g.span());
                out.push(TokenTree::Group(ng));
            }
            t => out.push(t.clone()),
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn derive_mode_inner(input: DeriveInput, is_view: bool, embeds: Vec<EmbedPayload>) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let vis = &input.vis;
    if !input.generics.params.is_empty() {
        return err(input.generics.span(), "generic entities are not supported");
    }
    let named = match &input.data {
        Data::Struct(DataStruct {
            fields: Fields::Named(n),
            ..
        }) => &n.named,
        _ => {
            return err(
                me.span(),
                "#[derive(Entity)] needs a struct with named fields",
            );
        }
    };
    let mut ea = parse_entity_attrs(&input.attrs)?;
    let view_meta = if is_view {
        let Some((view_name, _)) = ea.view_name.clone() else {
            return err(
                me.span(),
                "#[derive(View)] needs #[rooq(view = \"name\", sql = … | query = fn)]",
            );
        };
        if ea.table.is_some() {
            return err(
                me.span(),
                "a view is named with `view = \"…\"`, not `table`",
            );
        }
        if ea.primary_key.is_some()
            || !ea.uniques.is_empty()
            || !ea.checks.is_empty()
            || !ea.foreign_keys.is_empty()
            || !ea.excludes.is_empty()
            || ea.partition_by.is_some()
            || ea.rls
            || ea.rls_force
            || ea.rls_disabled
            || !ea.policies.is_empty()
            || ea.unlogged
            || !ea.statistics.is_empty()
        {
            return err(
                me.span(),
                "views have no keys, constraints, partitions, statistics or row-level security; only `index(…)` on materialized views",
            );
        }
        if !ea.indexes.is_empty() && !ea.materialized {
            return err(me.span(), "only materialized views can have indexes");
        }
        ea.table = Some(view_name);
        ea.no_primary_key = true;
        let materialized = ea.materialized;
        match (&ea.view_sql, &ea.view_query) {
            (Some(sql), None) => quote! {
                ::core::option::Option::Some(::rooq::ViewMeta {
                    sql: || ::std::string::ToString::to_string(#sql),
                    materialized: #materialized,
                })
            },
            (None, Some(q)) => quote! {
                ::core::option::Option::Some(::rooq::ViewMeta {
                    sql: || ::rooq::__private::view_sql(#q()),
                    materialized: #materialized,
                })
            },
            _ => {
                return err(
                    me.span(),
                    "a view needs exactly one of `sql = …` (raw SQL) or `query = fn` (a Rooq query)",
                );
            }
        }
    } else {
        if let Some((_, span)) = &ea.view_name {
            return err(*span, "`view` is a #[derive(View)] attribute");
        }
        if ea.view_sql.is_some() || ea.view_query.is_some() || ea.materialized {
            return err(
                me.span(),
                "`sql`, `query` and `materialized` are #[derive(View)] attributes",
            );
        }
        quote!(::core::option::Option::None)
    };
    let ea = ea;
    let table = ea
        .table
        .clone()
        .unwrap_or_else(|| me.to_string().to_snake_case());
    let schema = ea.schema.clone().unwrap_or_else(|| "public".to_string());
    let rust_name = me.to_string();

    // ---- embedded fields and blind indexes become columns of their own ----
    let mut srcs: Vec<Src> = Vec::new();
    for f in named {
        let ident = f.ident.as_ref().expect("named field");
        let a = parse_field_attrs(&f.attrs)?;
        if a.convert.is_none() && a.json.is_none() && a.embed.is_none() {
            check_unmapped_integer(&f.ty)?;
        }
        let push_bidx = |srcs: &mut Vec<Src>, flat: &Ident, ty: &Type, a: &FieldAttrs| {
            if a.encrypted.as_ref().is_some_and(|e| e.searchable) {
                srcs.push(Src {
                    field: syn::Field {
                        attrs: Vec::new(),
                        vis: syn::Visibility::Inherited,
                        mutability: syn::FieldMutability::None,
                        ident: Some(format_ident!("{}_bidx", flat)),
                        colon_token: None,
                        ty: ty.clone(),
                    },
                    embed: None,
                    bidx: true,
                });
            }
        };
        let Some(e) = &a.embed else {
            srcs.push(Src { field: f.clone(), embed: None, bidx: false });
            push_bidx(&mut srcs, ident, &f.ty, &a);
            continue;
        };
        let Some((_, payload)) = embeds.iter().find(|(id, _)| id == ident) else {
            return err(e.span, "embedded fields were not resolved");
        };
        if a.primary_key
            || a.reference.is_some()
            || a.default.is_some()
            || a.column.is_some()
            || a.unique.is_some()
            || a.index.is_some()
            || !a.checks.is_empty()
            || a.convert.is_some()
            || a.encrypted.is_some()
            || a.json.is_some()
            || a.relation.is_some()
        {
            return err(
                e.span,
                "put column attributes on the embeddable's fields; the embed field takes only embed(prefix = \"…\")",
            );
        }
        let prefix = e
            .prefix
            .clone()
            .unwrap_or_else(|| if e.id { String::new() } else { format!("{ident}_") });
        let outer_ty = &f.ty;
        for (k, (attrs, inner)) in payload.iter().enumerate() {
            let ia = parse_field_attrs(attrs)?;
            let col = format!(
                "{prefix}{}",
                ia.column.clone().unwrap_or_else(|| inner.to_string())
            );
            let flat = if prefix.is_empty() {
                inner.clone()
            } else {
                format_ident!("{}_{}", ident, inner)
            };
            let mut attrs = attrs.clone();
            attrs.push(syn::parse_quote!(#[rooq(column = #col)]));
            if e.id {
                attrs.push(syn::parse_quote!(#[rooq(primary_key)]));
            }
            let ty: Type = syn::parse_quote!(<#outer_ty as ::rooq::__private::EmbedField<#k>>::Ty);
            srcs.push(Src {
                field: syn::Field {
                    attrs,
                    vis: f.vis.clone(),
                    mutability: syn::FieldMutability::None,
                    ident: Some(flat.clone()),
                    colon_token: None,
                    ty: ty.clone(),
                },
                embed: Some(EmbedSrc {
                    outer: ident.clone(),
                    outer_ty: f.ty.clone(),
                    inner: inner.clone(),
                    id: e.id,
                }),
                bidx: false,
            });
            push_bidx(&mut srcs, &flat, &ty, &ia);
        }
    }

    // ---- fields --------------------------------------------------------------
    let mut fields: Vec<Field> = Vec::new();
    let mut skipped: Vec<&Ident> = Vec::new();
    let mut rel_fields: Vec<(&Ident, &Type, RelDef)> = Vec::new();
    for s in &srcs {
        let f = &s.field;
        let ident = f.ident.as_ref().expect("named field");
        if s.bidx {
            let src = fields.last_mut().expect("the encrypted field precedes its blind index");
            // The blind-index key carries the normalization: `pii|lowercase`.
            let key = src
                .attrs
                .encrypted
                .as_ref()
                .map(|e| match &e.normalize {
                    Some(n) => format!("{}|{n}", e.key),
                    None => e.key.clone(),
                })
                .unwrap_or_default();
            let attrs = FieldAttrs {
                unique: src.attrs.unique.take(),
                index: src.attrs.index.take(),
                ..Default::default()
            };
            let column = format!("{}_bidx", src.column);
            let ty = &f.ty;
            let n = fields.len();
            fields[n - 1].bidx = Some(n);
            fields.push(Field {
                ident,
                ty,
                attrs,
                column,
                embed: None,
                db_ty: syn::parse_quote!(<#ty as ::rooq::crypto::Plaintext>::Cipher),
                codec: Codec::Bidx { key, source: n - 1 },
                bidx: None,
            });
            continue;
        }
        let mut attrs = parse_field_attrs(&f.attrs)?;
        let span = attrs.span.unwrap_or_else(|| ident.span());
        if let Some(def) = attrs.relation.take() {
            if attrs.primary_key
                || attrs.reference.is_some()
                || attrs.default.is_some()
                || attrs.column.is_some()
                || attrs.skip
            {
                return err(
                    span,
                    "a relation field holds loaded rows, not a column: put column attributes on its FK field",
                );
            }
            rel_fields.push((ident, &f.ty, def));
            continue;
        }
        if relations::rel_inner(&f.ty).is_some() && !attrs.skip {
            return err(
                syn::spanned::Spanned::span(&f.ty),
                "a Rel<…> field needs a relation attribute: many_to_one, one_to_one, one_to_many, many_to_many or element_collection",
            );
        }
        if attrs.skip {
            skipped.push(ident);
            continue;
        }
        if attrs.generated.is_some() && attrs.stored.is_none() {
            return err(
                span,
                "choose `stored` or `virtual` for a generated column: PostgreSQL's default differs between versions",
            );
        }
        if attrs.generated.is_none() && attrs.stored.is_some() {
            return err(span, "`stored` / `virtual` need `generated = \"...\"`");
        }
        if attrs.identity.is_some() && (attrs.default.is_some() || attrs.generated.is_some()) {
            return err(
                attrs.identity_span.unwrap_or(span),
                "an identity column can't also have `default` or `generated`",
            );
        }
        if attrs.default.is_some() && attrs.generated.is_some() {
            return err(span, "a generated column can't have a `default`");
        }
        let column = attrs.column.clone().unwrap_or_else(|| ident.to_string());
        // `convert = C` and `encrypted(…)`.
        let codec = match (&attrs.convert, &attrs.encrypted) {
            (Some(_), Some(_)) => return err(span, "a field takes either convert = … or encrypted(…)"),
            (Some(c), None) => Codec::Convert(if is_option(&f.ty) {
                quote!(::rooq::OptionConverter<#c>)
            } else {
                quote!(#c)
            }),
            (None, Some(e)) => Codec::Encrypt {
                key: e.key.clone(),
                subject: None,
                per_subject: e.per_subject.clone(),
            },
            (None, None) => Codec::Plain,
        };
        if !matches!(codec, Codec::Plain) {
            let a = &attrs;
            let clash = [
                (a.primary_key, "primary_key"),
                (a.identity.is_some(), "identity"),
                (a.generated.is_some(), "generated"),
                (a.default.is_some(), "default"),
                (a.version, "version"),
                (a.json.is_some(), "jsonb / json"),
                (a.reference.is_some(), "references"),
                (a.numbered.is_some(), "numbered"),
                (a.key_allocation.is_some(), "key_allocation"),
            ];
            if let Some((_, what)) = clash.iter().find(|(b, _)| *b) {
                return err(span, format!("`{what}` can't be combined with convert = … or encrypted(…)"));
            }
            if let Some(e) = &a.encrypted {
                if !a.checks.is_empty() || a.collate.is_some() || !a.refine.is_empty() || a.sql_type.is_some() {
                    return err(span, "an encrypted column is bytea: checks, collations and type refinements don't apply");
                }
                if (a.unique.is_some() || a.index.is_some()) && !e.searchable {
                    return err(span, "unique and index on an encrypted field need `searchable`: they move to the blind index");
                }
            }
        }
        let db_ty: Type = match &codec {
            Codec::Convert(conv) => syn::parse_quote!(<#conv as ::rooq::Converter>::Db),
            Codec::Encrypt { .. } => {
                let ty = &f.ty;
                syn::parse_quote!(<#ty as ::rooq::crypto::Plaintext>::Cipher)
            }
            _ => f.ty.clone(),
        };
        let field = Field {
            ident,
            ty: &f.ty,
            attrs,
            column,
            embed: s.embed.as_ref(),
            db_ty,
            codec,
            bidx: None,
        };
        if field.is_virtual()
            && (field.attrs.primary_key
                || field.attrs.unique.is_some()
                || field.attrs.index.is_some()
                || field.attrs.reference.is_some())
        {
            return err(
                span,
                "indexes, unique, primary key and foreign keys are not supported on virtual generated columns; use `stored`",
            );
        }
        fields.push(field);
    }
    // `encrypted(key = per_subject(Entity::field))`: the subject is this
    // entity's own field, or the FK field that points at the subject.
    for i in 0..fields.len() {
        let Codec::Encrypt { per_subject: Some((entity, field)), .. } = &fields[i].codec else {
            continue;
        };
        let target = entity.segments.last().map(|s| s.ident.to_string()).unwrap_or_default();
        let own = target == "Self" || *me == target;
        let found = fields.iter().position(|f| {
            if own {
                f.ident == field
            } else {
                f.attrs.reference.as_ref().is_some_and(|r| {
                    r.target.segments.last().is_some_and(|s| s.ident == target)
                        && r.ref_column.as_ref().is_none_or(|c| c == &field.to_string())
                })
            }
        });
        let span = fields[i].attrs.encrypted.as_ref().map(|e| e.span).unwrap_or_else(|| me.span());
        let Some(j) = found else {
            return err(
                span,
                format!("per_subject({target}::{field}): {rust_name} needs the field `{field}` or a field with references = {target}"),
            );
        };
        if fields[j].defaulted() {
            return err(
                span,
                "per_subject needs the subject's id before the insert: the subject field can't be an identity or have a default (use a client-generated key)",
            );
        }
        if let Codec::Encrypt { subject, .. } = &mut fields[i].codec {
            *subject = Some(j);
        }
    }
    let field_column = |id: &Ident| -> syn::Result<String> {
        fields
            .iter()
            .find(|f| f.ident == id)
            .map(|f| f.column.clone())
            .ok_or_else(|| syn::Error::new(id.span(), format!("no field `{id}` on {rust_name}")))
    };

    // ---- primary key -----------------------------------------------------------
    let field_pks: Vec<&Field> = fields.iter().filter(|f| f.attrs.primary_key).collect();
    let (pk_columns, pk_name): (Vec<String>, Option<String>) = match (
        &ea.primary_key,
        field_pks.is_empty(),
    ) {
        (Some((_, _, span)), false) => {
            return err(
                *span,
                "declare the primary key once: on fields or with primary_key(...) on the entity",
            );
        }
        (Some((cols, name, span)), true) => {
            if cols.is_empty() {
                return err(*span, "primary_key(...) needs at least one field");
            }
            (
                cols.iter().map(&field_column).collect::<syn::Result<_>>()?,
                name.clone(),
            )
        }
        (None, false) => {
            let names: Vec<_> = field_pks
                .iter()
                .filter_map(|f| f.attrs.pk_name.clone())
                .collect();
            (
                field_pks.iter().map(|f| f.column.clone()).collect(),
                names.into_iter().next(),
            )
        }
        (None, true) => (Vec::new(), None),
    };
    if pk_columns.is_empty() && !ea.no_primary_key {
        return err(
            me.span(),
            format!(
                "entity {rust_name} has no primary key; mark a field #[rooq(primary_key)] or add #[rooq(no_primary_key)]"
            ),
        );
    }
    let pk_fields: Vec<&Field> = pk_columns
        .iter()
        .map(|c| {
            fields
                .iter()
                .find(|f| &f.column == c)
                .expect("pk column is a field")
        })
        .collect();
    // `Option<…>` written out is caught here, with a span; aliases fall through
    // to the `PgType::NULLABLE` const assertion below.
    for f in &pk_fields {
        if let Type::Path(p) = f.ty {
            if p.qself.is_none() && p.path.segments.last().is_some_and(|s| s.ident == "Option") {
                return err(
                    syn::spanned::Spanned::span(f.ty),
                    format!(
                        "primary key columns can't be NULL: `{}` must not be Option<…>",
                        f.ident
                    ),
                );
            }
        }
    }

    // ---- constraints, named explicitly (PostgreSQL's defaults) ------------------
    let mut used: HashSet<String> = HashSet::new();
    for f in &fields {
        for n in [
            &f.attrs.pk_name,
            &f.attrs.unique.as_ref().and_then(|u| u.name.clone()),
            &f.attrs.reference.as_ref().and_then(|r| r.name.clone()),
        ]
        .into_iter()
        .flatten()
        {
            used.insert(n.clone());
        }
        used.extend(f.attrs.checks.iter().filter_map(|c| c.name.clone()));
    }
    used.extend(ea.uniques.iter().filter_map(|u| u.name.clone()));
    used.extend(ea.checks.iter().filter_map(|c| c.name.clone()));
    used.extend(ea.foreign_keys.iter().filter_map(|f| f.name.clone()));
    if let Some(n) = &pk_name {
        used.insert(n.clone());
    }
    let mut uniquify = |explicit: &Option<String>, base: String| -> String {
        if let Some(n) = explicit {
            return n.clone();
        }
        let mut name = base.clone();
        let mut i = 1;
        while !used.insert(name.clone()) {
            name = format!("{base}{i}");
            i += 1;
        }
        name
    };

    let mut constraints: Vec<TokenStream> = Vec::new();
    let mut key_consts: Vec<(String, String)> = Vec::new();
    let mut min_pg: u32 = 14;

    let constraint = |name: &str,
                      kind: TokenStream,
                      def: bool,
                      idef: bool,
                      nv: bool,
                      ne: bool,
                      ni: bool|
     -> TokenStream {
        quote! {
            ::rooq::ConstraintMeta { name: ::core::option::Option::Some(#name), kind: #kind,
                deferrable: #def, initially_deferred: #idef, not_valid: #nv, not_enforced: #ne, no_inherit: #ni,
                with_: ::core::option::Option::None, tablespace: ::core::option::Option::None }
        }
    };
    // PRIMARY KEY / UNIQUE with index parameters.
    let constraint_ix = |name: &str,
                         kind: TokenStream,
                         def: bool,
                         idef: bool,
                         with_: &Option<String>,
                         ts: &Option<String>|
     -> TokenStream {
        let (with_, ts) = (opt_str(with_), opt_str(ts));
        quote! {
            ::rooq::ConstraintMeta { name: ::core::option::Option::Some(#name), kind: #kind,
                deferrable: #def, initially_deferred: #idef, not_valid: false, not_enforced: false, no_inherit: false,
                with_: #with_, tablespace: #ts }
        }
    };
    if !pk_columns.is_empty() {
        let name = uniquify(&pk_name, make_object_name(&table, "", "pkey"));
        key_consts.push(("PKEY".into(), name.clone()));
        // Field-level `primary_key(include(…), with_(…), …)` or the entity-level form.
        let field_pk = fields.iter().find(|f| f.attrs.primary_key);
        let (pk_include, params) = match field_pk {
            Some(f) if ea.primary_key.is_none() => (&f.attrs.pk_include, f.attrs.pk_params.clone()),
            _ => (&ea.pk_include, ea.pk_params.clone()),
        };
        let include = pk_include
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        let wo = ea.pk_without_overlaps;
        if wo {
            min_pg = min_pg.max(18);
        }
        if params.initially_deferred && !params.deferrable {
            return err(me.span(), "primary_key(initially_deferred) requires deferrable");
        }
        constraints.push(constraint_ix(
            &name,
            quote!(::rooq::ConstraintKind::PrimaryKey { columns: &[#(#pk_columns),*], include: &[#(#include),*], without_overlaps: #wo }),
            params.deferrable, params.initially_deferred, &params.with_, &params.tablespace,
        ));
    }

    let mut unique_defs: Vec<(Vec<String>, crate::attrs::UniqueDef)> = Vec::new();
    for f in &fields {
        if let Some(u) = &f.attrs.unique {
            unique_defs.push((
                vec![f.column.clone()],
                crate::attrs::UniqueDef {
                    columns: Vec::new(),
                    name: u.name.clone(),
                    nulls_not_distinct: u.nulls_not_distinct,
                    deferrable: u.deferrable,
                    initially_deferred: u.initially_deferred,
                    include: u.include.clone(),
                    without_overlaps: false,
                    with_: u.with_.clone(),
                    tablespace: u.tablespace.clone(),
                },
            ));
        }
    }
    for u in &ea.uniques {
        let cols = u
            .columns
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        unique_defs.push((
            cols,
            crate::attrs::UniqueDef {
                columns: Vec::new(),
                name: u.name.clone(),
                nulls_not_distinct: u.nulls_not_distinct,
                deferrable: u.deferrable,
                initially_deferred: u.initially_deferred,
                include: u.include.clone(),
                without_overlaps: u.without_overlaps,
                with_: u.with_.clone(),
                tablespace: u.tablespace.clone(),
            },
        ));
    }
    for (cols, u) in &unique_defs {
        let name = uniquify(&u.name, make_object_name(&table, &cols.join("_"), "key"));
        key_consts.push((const_ident(&table, &name), name.clone()));
        if u.nulls_not_distinct {
            min_pg = min_pg.max(15);
        }
        let (nnd, def, idef, wo) = (
            u.nulls_not_distinct,
            u.deferrable,
            u.initially_deferred,
            u.without_overlaps,
        );
        if wo {
            min_pg = min_pg.max(18);
        }
        let include = u
            .include
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        constraints.push(constraint_ix(
            &name,
            quote!(::rooq::ConstraintKind::Unique { columns: &[#(#cols),*], nulls_not_distinct: #nnd,
                include: &[#(#include),*], without_overlaps: #wo }),
            def, idef, &u.with_, &u.tablespace,
        ));
    }

    // `enforce_dims` / `array_len`: PostgreSQL ignores declared array sizes.
    let mut array_checks: Vec<(String, crate::attrs::CheckDef)> = Vec::new();
    for f in &fields {
        let q = crate::names::quote_ident(&f.column);
        if f.attrs.enforce_dims {
            let n = f
                .attrs
                .refine
                .iter()
                .find_map(|r| match r {
                    Refine::ArrayDims(n) => Some(*n),
                    _ => None,
                })
                .unwrap_or(1);
            array_checks.push((
                f.column.clone(),
                crate::attrs::CheckDef {
                    sql: format!("array_ndims({q}) = {n}"),
                    name: Some(make_object_name(&table, &f.column, "dims")),
                    ..Default::default()
                },
            ));
        }
        if let Some(k) = f.attrs.array_len {
            array_checks.push((
                f.column.clone(),
                crate::attrs::CheckDef {
                    sql: format!("cardinality({q}) = {k}"),
                    name: Some(make_object_name(&table, &f.column, "len")),
                    ..Default::default()
                },
            ));
        }
    }
    let mut checks: Vec<(Option<String>, &crate::attrs::CheckDef)> = Vec::new();
    for f in &fields {
        for c in &f.attrs.checks {
            checks.push((Some(f.column.clone()), c));
        }
    }
    for (col, c) in &array_checks {
        checks.push((Some(col.clone()), c));
    }
    for c in &ea.checks {
        checks.push((None, c));
    }
    for (col, c) in checks {
        let name = uniquify(
            &c.name,
            make_object_name(&table, col.as_deref().unwrap_or(""), "check"),
        );
        key_consts.push((const_ident(&table, &name), name.clone()));
        let sql = &c.sql;
        let col = opt_str(&col);
        if c.not_enforced {
            min_pg = min_pg.max(18);
        }
        constraints.push(constraint(
            &name,
            quote!(::rooq::ConstraintKind::Check { sql: #sql, column: #col }),
            false,
            false,
            c.not_valid,
            c.not_enforced,
            c.no_inherit,
        ));
    }
    for x in &ea.excludes {
        let first = x.elements[0]
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        let name = uniquify(&x.name, make_object_name(&table, &first, "excl"));
        key_consts.push((const_ident(&table, &name), name.clone()));
        let (using, elements, where_) = (&x.using, &x.elements, opt_str(&x.where_));
        let include = x
            .include
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        constraints.push(constraint(
            &name,
            quote!(::rooq::ConstraintKind::Exclusion { using: #using, elements: &[#(#elements),*],
                include: &[#(#include),*], where_: #where_ }),
            x.deferrable,
            x.initially_deferred,
            false,
            false,
            false,
        ));
    }

    // Foreign keys, plus the paths and assertions they generate.
    let mut paths = Vec::new();
    let mut inverse_paths = Vec::new();
    let mut fk_asserts = Vec::new();
    let table_type = ea
        .table_type
        .clone()
        .unwrap_or_else(|| format_ident!("{}Table", me));
    for f in &fields {
        let Some(r) = &f.attrs.reference else {
            continue;
        };
        let target = resolve_self(&r.target, me);
        let col = &f.column;
        let name = uniquify(&r.name, make_object_name(&table, col, "fkey"));
        key_consts.push((const_ident(&table, &name), name.clone()));
        let ref_cols: Vec<&String> = r.ref_column.iter().collect();
        let on_delete = opt_str(&r.on_delete);
        let on_update = opt_str(&r.on_update);
        let (mf, def, idef) = (r.match_full, r.deferrable, r.initially_deferred);
        let (nv, ne, set_cols) = &f.attrs.fk_extra;
        let set_cols = set_cols
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        if *ne {
            min_pg = min_pg.max(18);
        }
        if !set_cols.is_empty() {
            min_pg = min_pg.max(15);
        }
        constraints.push(constraint(
            &name,
            quote!(::rooq::ConstraintKind::ForeignKey {
                columns: &[#col],
                target: { fn __target() -> &'static ::rooq::EntityMeta { <#target as ::rooq::Entity>::META } __target },
                ref_columns: &[#(#ref_cols),*],
                on_delete: #on_delete, on_update: #on_update, match_full: #mf,
                on_delete_columns: &[#(#set_cols),*], period: false }),
            def, idef, *nv, *ne, false,
        ));
        let ty = f.ty;
        // A `Ref<X>` field must name the referenced entity.
        let is_ref = quote!(#ty).to_string().replace(' ', "").contains("Ref<");
        if is_ref {
            fk_asserts.push(quote! {
                ::rooq::__private::assert_ref_target::<#ty, #target>();
            });
        }
        if r.ref_column.is_none() {
            fk_asserts.push(quote! {
                ::rooq::__private::assert_fk_compatible::<#ty, <#target as ::rooq::Entity>::Key>();
            });
        } else {
            fk_asserts.push(quote! { ::rooq::__private::assert_entity::<#target>(); });
        }

        let path_name = r
            .path
            .clone()
            .unwrap_or_else(|| col.strip_suffix("_id").unwrap_or(col).to_string());
        let path_ident = format_ident!("{}", path_name);
        let doc = format!("To-one path through `{table}.{col}` (implicit join).");
        paths.push(quote! {
            #[doc = #doc]
            pub fn #path_ident(&self) -> <#target as ::rooq::Entity>::TableOf<<#ty as ::rooq::PgType>::PathNullability<N>> {
                ::rooq::dsl::to_one_path::<#target, <#ty as ::rooq::PgType>::PathNullability<N>>(
                    self.__source, #path_name, &[#col], &[#(#ref_cols),*],
                    <#ty as ::rooq::PgType>::NULLABLE,
                )
            }
        });
        if let Some(inv) = &r.inverse {
            let inv_ident = format_ident!("{}", inv);
            let target_table = table_type_of(&target);
            let parent_cols = match &r.ref_column {
                Some(c) => quote!(&[#c]),
                None => quote!(<#target as ::rooq::Entity>::META.primary_key()),
            };
            let doc = format!("Inverse to-many path: `{table}` rows whose `{col}` points here.");
            inverse_paths.push(quote! {
                impl<N: ::rooq::Nullability> #target_table<N> {
                    #[doc = #doc]
                    pub fn #inv_ident(&self) -> ::rooq::ManyPath<#table_type> {
                        ::rooq::ManyPath::new(::rooq::Table::source(self), #inv, &[#col], #parent_cols)
                    }
                }
            });
        }
    }
    for fk in &ea.foreign_keys {
        let target = resolve_self(&fk.target, me);
        let cols = fk
            .columns
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        let name = uniquify(&fk.name, make_object_name(&table, &cols.join("_"), "fkey"));
        key_consts.push((const_ident(&table, &name), name.clone()));
        if !fk.ref_columns.is_empty() && fk.ref_columns.len() != cols.len() {
            return err(
                fk.span,
                "columns(...) and ref_columns(...) must have the same length",
            );
        }
        let ref_cols = &fk.ref_columns;
        let on_delete = opt_str(&fk.on_delete);
        let on_update = opt_str(&fk.on_update);
        let (mf, def, idef, period) = (
            fk.match_full,
            fk.deferrable,
            fk.initially_deferred,
            fk.period,
        );
        let set_cols = fk
            .on_delete_columns
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        if fk.not_enforced || period {
            min_pg = min_pg.max(18);
        }
        if !set_cols.is_empty() {
            min_pg = min_pg.max(15);
        }
        constraints.push(constraint(
            &name,
            quote!(::rooq::ConstraintKind::ForeignKey {
                columns: &[#(#cols),*],
                target: { fn __target() -> &'static ::rooq::EntityMeta { <#target as ::rooq::Entity>::META } __target },
                ref_columns: &[#(#ref_cols),*],
                on_delete: #on_delete, on_update: #on_update, match_full: #mf,
                on_delete_columns: &[#(#set_cols),*], period: #period }),
            def, idef, fk.not_valid, fk.not_enforced, false,
        ));
        fk_asserts.push(quote! { ::rooq::__private::assert_entity::<#target>(); });
    }

    // ---- indexes ---------------------------------------------------------------
    let mut index_tokens = Vec::new();
    let mut index_defs: Vec<(Vec<String>, &crate::attrs::IndexDef)> = Vec::new();
    for f in &fields {
        if let Some(i) = &f.attrs.index {
            index_defs.push((vec![f.column.clone()], i));
        }
    }
    for i in &ea.indexes {
        index_defs.push((
            i.columns
                .iter()
                .map(&field_column)
                .collect::<syn::Result<_>>()?,
            i,
        ));
    }
    for (mut cols, i) in index_defs {
        // `json_path(field, key, …)`: an expression index on a typed path.
        let mut json_path = quote!(::core::option::Option::None);
        let mut json_middle = None;
        if let Some((first, rest)) = i.json_path.split_first() {
            let f = fields
                .iter()
                .find(|f| f.ident == first)
                .ok_or_else(|| syn::Error::new(first.span(), format!("no field `{first}` on {rust_name}")))?;
            let (col, ty) = (&f.column, f.ty);
            let keys: Vec<String> = rest.iter().map(|k| k.to_string()).collect();
            json_middle = Some(format!("{col}_{}", keys.join("_")));
            json_path = quote!(::core::option::Option::Some(::rooq::JsonPathIndexMeta {
                column: #col,
                fields: &[#(#keys),*],
                shape: <#ty as ::rooq::json::JsonType>::shape,
            }));
            cols.clear();
        }
        let include = i
            .include
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        let label = if i.unique { "key" } else { "idx" };
        let middle = match &i.expr {
            Some(e) => {
                let id: String = e
                    .trim_start_matches('(')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if id.is_empty() {
                    "expr".to_string()
                } else {
                    id.to_ascii_lowercase()
                }
            }
            None => json_middle.clone().unwrap_or_else(|| cols.join("_")),
        };
        let name = uniquify(&i.name, make_object_name(&table, &middle, label));
        if i.nulls_not_distinct {
            min_pg = min_pg.max(15);
        }
        let expr = opt_str(&i.expr);
        let method = opt_str(&i.method);
        let where_ = opt_str(&i.where_);
        let (unique, nnd) = (i.unique, i.nulls_not_distinct);
        let (opclass, with_, ts) = (opt_str(&i.opclass), opt_str(&i.with_), opt_str(&i.tablespace));
        index_tokens.push(quote! {
            ::rooq::IndexMeta { name: ::core::option::Option::Some(#name), columns: &[#(#cols),*],
                expr: #expr, method: #method, unique: #unique, where_: #where_,
                include: &[#(#include),*], nulls_not_distinct: #nnd, opclass: #opclass, with_: #with_,
                tablespace: #ts, json_path: #json_path }
        });
    }

    // ---- table-level properties ------------------------------------
    let mut stat_tokens = Vec::new();
    for st in &ea.statistics {
        let cols = st
            .columns
            .iter()
            .map(&field_column)
            .collect::<syn::Result<Vec<_>>>()?;
        let middle = if cols.is_empty() {
            "expr".to_string()
        } else {
            cols.join("_")
        };
        let name = uniquify(&st.name, make_object_name(&table, &middle, "stat"));
        for c in &st.columns {
            if fields.iter().any(|f| f.ident == c && f.is_virtual()) {
                min_pg = min_pg.max(19);
            }
        }
        let _ = st.span;
        let (kinds, exprs) = (&st.kinds, &st.exprs);
        stat_tokens.push(quote! {
            ::rooq::StatisticsMeta { name: #name, kinds: &[#(#kinds),*], columns: &[#(#cols),*], exprs: &[#(#exprs),*] }
        });
    }
    let partition_by = opt_str(&ea.partition_by);
    let mut const_asserts_early: Vec<TokenStream> = Vec::new();
    let policy_tokens = ea.policies.iter().map(|p| {
        let (name, roles, perm) = (&p.name, &p.roles, p.permissive);
        let (cmd, using, check) = (opt_str(&p.command), opt_str(&p.using), opt_str(&p.with_check));
        quote!(::rooq::PolicyMeta { name: #name, command: #cmd, roles: &[#(#roles),*], using: #using,
            with_check: #check, permissive: #perm })
    });
    let (rls, rls_force, unlogged) = (ea.rls, ea.rls_force, ea.unlogged);
    // `rls(disabled)` keeps inactive policies on purpose (a database as found).
    if !ea.policies.is_empty() && !ea.rls && !ea.rls_disabled {
        return err(
            me.span(),
            "policy(…) has no effect without row-level security: add #[rooq(rls)] (or rls(enable, force))",
        );
    }
    // ---- features ---------------------------------------------------------------
    let feat = &ea.features;
    if is_view && feat.any() {
        return err(
            me.span(),
            "operations and governance features apply to tables, not views",
        );
    }
    // The profile's storage parameters, overridden by `storage(…)`, then by `with_(…)`.
    let mut storage_params: Vec<(String, String)> = Vec::new();
    let mut put_param = |k: &str, v: &str| match storage_params.iter_mut().find(|(x, _)| x == k) {
        Some(slot) => slot.1 = v.to_string(),
        None => storage_params.push((k.to_string(), v.to_string())),
    };
    if let Some(p) = &feat.profile {
        for (k, v) in crate::features::profile_params(p) {
            put_param(k, v);
        }
    }
    for (k, v) in feat.storage.iter().chain(ea.storage_params.iter()) {
        put_param(k, v);
    }
    let (sp_keys, sp_vals): (Vec<&String>, Vec<&String>) =
        storage_params.iter().map(|(k, v)| (k, v)).unzip();

    // Tenancy.
    let tenant_fields: Vec<&Field> = fields.iter().filter(|f| f.attrs.features.tenant).collect();
    if tenant_fields.len() > 1 {
        return err(
            tenant_fields[1].ident.span(),
            "only one field can be #[rooq(tenant)]",
        );
    }
    if feat.global && feat.tenant_scoped.is_some() {
        return err(me.span(), "an entity is either `tenant_scoped` or `global`");
    }
    let tenant_column = match (feat.tenant_scoped, tenant_fields.first()) {
        (Some(span), None) => {
            return err(span, "tenant_scoped needs a field marked #[rooq(tenant)]");
        }
        (None, Some(f)) => {
            return err(
                f.ident.span(),
                "#[rooq(tenant)] needs `tenant_scoped` on the entity",
            );
        }
        (Some(_), Some(f)) => {
            if pk_columns.contains(&f.column) {
                return err(
                    f.ident.span(),
                    "the tenant column is added to keys and foreign keys automatically; don't make it part of the primary key",
                );
            }
            let ty = &f.db_ty;
            let msg = format!(
                "tenant column `{}` of {rust_name} can't be Option<…>",
                f.column
            );
            const_asserts_early.push(quote! { assert!(!<#ty as ::rooq::PgType>::NULLABLE, #msg); });
            Some(f.column.clone())
        }
        (None, None) => None,
    };

    // Partition keys must be part of every unique constraint, and managed partitions.
    let partition_key: Option<(String, Vec<String>)> = ea.partition_by.as_ref().and_then(|p| {
        let (method, rest) = p
            .trim()
            .split_once(|c: char| c == '(' || c.is_whitespace())?;
        let inner = rest
            .trim()
            .trim_start_matches('(')
            .trim_end()
            .strip_suffix(')')?;
        let cols: Vec<String> = inner
            .split(',')
            .map(|c| c.trim().trim_matches('"').to_string())
            .collect();
        cols.iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
            .then(|| (method.trim().to_ascii_lowercase(), cols))
    });
    if let Some((_, key_cols)) = &partition_key {
        let missing = |cols: &[String]| key_cols.iter().find(|k| !cols.contains(k)).cloned();
        if let Some(m) = missing(&pk_columns).filter(|_| !pk_columns.is_empty()) {
            return err(
                me.span(),
                format!(
                    "the primary key of a partitioned table must include the partition key: add `{m}` (PostgreSQL rejects it otherwise)"
                ),
            );
        }
        for (cols, _) in &unique_defs {
            if let Some(m) = missing(cols) {
                return err(
                    me.span(),
                    format!(
                        "unique constraints on partitioned tables must include {m}: ({})",
                        cols.join(", ")
                    ),
                );
            }
        }
    }
    let mut partition_list: Vec<(String, String)> = ea.partitions.clone();
    let managed_partitions = match &feat.partitions {
        None => quote!(::core::option::Option::None),
        Some(p) => {
            let Some((method, key_cols)) = &partition_key else {
                return err(
                    p.span,
                    "partitions(…) needs `partition_by = \"range (column)\"` or `\"hash (column)\"`",
                );
            };
            if !ea.partitions.is_empty() {
                return err(
                    p.span,
                    "managed partitions(…) and explicit partition(…) can't be combined",
                );
            }
            match (&p.interval, p.modulus) {
                (Some(interval), None) => {
                    if method != "range" || key_cols.len() != 1 {
                        return err(
                            p.span,
                            "partitions(interval = …) needs `partition_by = \"range (column)\"` on one column",
                        );
                    }
                    if interval.ends_with("seconds")
                        || interval.ends_with("minutes")
                        || interval.ends_with("hours")
                    {
                        return err(
                            p.span,
                            "managed partition intervals are whole days, weeks, months or years",
                        );
                    }
                    let key = &key_cols[0];
                    let (premake, drop_expired, def, external) =
                        (p.premake, p.drop_expired, p.default_partition, p.external);
                    let retention = opt_str(&p.retention);
                    quote!(::core::option::Option::Some(::rooq::ManagedPartitionsMeta { key: #key, interval: #interval,
                        premake: #premake, retention: #retention, drop_expired: #drop_expired, default_partition: #def,
                        external: #external }))
                }
                (None, Some(modulus)) => {
                    if method != "hash" {
                        return err(
                            p.span,
                            "partitions(modulus = …) needs `partition_by = \"hash (…)\"`",
                        );
                    }
                    if p.external {
                        return err(p.span, "partitions(external) applies to range partitions created ahead by other tools");
                    }
                    if p.retention.is_some() || p.default_partition {
                        return err(
                            p.span,
                            "hash partitions have no retention or default partition",
                        );
                    }
                    for i in 0..modulus {
                        partition_list.push((
                            format!("{table}_p{i}"),
                            format!("FOR VALUES WITH (MODULUS {modulus}, REMAINDER {i})"),
                        ));
                    }
                    quote!(::core::option::Option::None)
                }
                _ => {
                    return err(
                        p.span,
                        "partitions(…) takes either interval = \"…\" or modulus = N",
                    );
                }
            }
        }
    };
    // The key column every query must constrain.
    let require_partition_key = match (&feat.partitions, &partition_key) {
        (Some(p), Some((_, cols))) if p.require_key_filter => {
            let c = &cols[0];
            quote!(::core::option::Option::Some(#c))
        }
        _ => quote!(::core::option::Option::None),
    };
    let partition_tokens = partition_list
        .iter()
        .map(|(n, b)| quote!(::rooq::PartitionMeta { name: #n, bound: #b }));

    if (feat.history.is_some() || feat.queue.is_some()) && pk_columns.is_empty() {
        return err(me.span(), "history(…) and queue(…) need a primary key");
    }
    // The hidden `sys_period` column of a system-versioned entity.
    let sys_period_method = match &feat.history {
        Some(h) if !h.changes => quote! {
            /// The row's validity period (`sys_period tstzrange`); not a struct field.
            pub fn sys_period(&self) -> ::rooq::Column<::rooq::PgRange<::rooq::__private::DateTime<::rooq::__private::Utc>>> {
                ::rooq::Column::new(self.__source, "sys_period")
            }
        },
        _ => quote!(),
    };
    let history = match &feat.history {
        Some(h) => {
            let (actor, changes) = (&h.actor, h.changes);
            let retention = opt_str(&h.retention);
            quote!(::core::option::Option::Some(::rooq::HistoryMeta { actor_setting: #actor, changes: #changes, retention: #retention }))
        }
        None => quote!(::core::option::Option::None),
    };
    // Cascade relations are checked to exist as relation constants.
    let mut soft_delete_cascade = Vec::new();
    if let Some(sd) = &feat.soft_delete {
        for p in &sd.cascade {
            let field = &p.segments.last().expect("path").ident;
            let mut owner = p.clone();
            owner.segments.pop();
            owner.segments.pop_punct();
            let name = format!("{rust_name}::{field}");
            const_asserts_early.push(quote! { let _ = #owner::#field; });
            soft_delete_cascade.push(name);
        }
    }
    let archive = feat.soft_delete.as_ref().is_some_and(|sd| sd.archive);
    let soft_delete = match feat.soft_delete.as_ref().filter(|sd| !sd.archive).map(|sd| &sd.column) {
        Some(col) => {
            let Some(f) = fields.iter().find(|f| &f.column == col) else {
                return err(
                    me.span(),
                    format!(
                        "soft_delete needs a field `{col}: Option<DateTime<Utc>>` (or name another with column = \"…\")"
                    ),
                );
            };
            let ty = &f.db_ty;
            let msg = format!(
                "soft_delete column `{col}` of {rust_name} must be Option<…>: NULL means live"
            );
            const_asserts_early.push(quote! { assert!(<#ty as ::rooq::PgType>::NULLABLE, #msg); });
            quote!(::core::option::Option::Some(#col))
        }
        None => quote!(::core::option::Option::None),
    };
    let queue = match &feat.queue {
        Some(q) => {
            let (lease, max, base, max_b) =
                (&q.lease, q.max_attempts, &q.backoff_base, &q.backoff_max);
            let notify = opt_str(&q.notify);
            for c in ["run_at", "attempts", "locked_until", "last_error"] {
                if fields.iter().any(|f| f.column == c) {
                    return err(
                        me.span(),
                        format!("queue(…) adds the column `{c}` itself; remove the field"),
                    );
                }
            }
            quote!(::core::option::Option::Some(::rooq::QueueMeta { lease: #lease, max_attempts: #max,
                backoff_base: #base, backoff_max: #max_b, notify: #notify }))
        }
        None => quote!(::core::option::Option::None),
    };
    let retention = match &feat.retention {
        Some((keep, by)) => {
            let by = field_column(by)?;
            quote!(::core::option::Option::Some(::rooq::RetentionMeta { keep: #keep, by: #by }))
        }
        None => quote!(::core::option::Option::None),
    };
    let emit_changes = match &feat.emit_changes {
        Some(ec) => {
            let topic = &ec.topic;
            let via = ec.via_trigger;
            let logical = ec.via_logical;
            let mut include = Vec::new();
            for f in &ec.include_pii {
                let Some(fd) = fields.iter().find(|x| *x.ident == *f) else {
                    return err(f.span(), format!("{rust_name} has no field `{f}`"));
                };
                if !fd.redacted() {
                    return err(f.span(), format!("`{f}` isn't pii or encrypted; include_pii lists only those"));
                }
                include.push(fd.column.clone());
            }
            if pk_columns.is_empty() {
                return err(me.span(), "emit_changes(…) needs a primary key (the event key)");
            }
            quote!(::core::option::Option::Some(::rooq::EmitChangesMeta { topic: #topic, via_trigger: #via, via_logical: #logical, include_pii: &[#(#include),*] }))
        }
        None => quote!(::core::option::Option::None),
    };
    let publications = &feat.publications;
    let warm = feat.warm;
    let lock_timeout = opt_str(&feat.lock_timeout);
    let read_from = opt_str(&feat.read_from);
    let tenant_column_tokens = opt_str(&tenant_column);
    let entity_erase = opt_str(&feat.erase);
    let replica_identity = opt_str(&feat.replica_identity);
    // Foreign tables have no constraints or indexes in PostgreSQL.
    let foreign_table = match &ea.foreign_table {
        Some((server, opts)) => {
            if !ea.indexes.is_empty()
                || !ea.uniques.is_empty()
                || !ea.checks.is_empty()
                || !ea.foreign_keys.is_empty()
                || fields.iter().any(|f| {
                    f.attrs.index.is_some()
                        || f.attrs.unique.is_some()
                        || f.attrs.reference.is_some()
                        || !f.attrs.checks.is_empty()
                        || f.attrs.identity.is_some()
                })
            {
                return err(
                    me.span(),
                    "foreign tables can't have indexes, unique or check constraints, foreign keys or identity columns",
                );
            }
            let (ok, ov): (Vec<&String>, Vec<&String>) = opts.iter().map(|(k, v)| (k, v)).unzip();
            quote!(::core::option::Option::Some(::rooq::ForeignTableMeta { server: #server, options: &[#((#ok, #ov)),*] }))
        }
        None => quote!(::core::option::Option::None),
    };
    // Column traits.
    let mut implements_items = Vec::new();
    for p in &ea.implements {
        let name = p.segments.last().map(|s| s.ident.to_string()).unwrap_or_default();
        let find = |col: &str| -> syn::Result<TokenStream> {
            fields
                .iter()
                .find(|f| f.column == col)
                .map(|f| f.access())
                .ok_or_else(|| syn::Error::new_spanned(p, format!("implements({name}) needs a `{col}` field on {rust_name}")))
        };
        let builtin = p.leading_colon.is_none() && p.segments.len() == 1
            || p.segments.first().is_some_and(|s| s.ident == "rooq");
        let item = match name.as_str() {
            "SoftDelete" if builtin => {
                let col = feat
                    .soft_delete
                    .as_ref()
                    .map(|sd| sd.column.clone())
                    .unwrap_or_else(|| "deleted_at".into());
                let id = find(&col)?;
                quote! {
                    impl ::rooq::SoftDelete for #table_type {
                        fn deleted_at_column(&self) -> ::rooq::Column<::core::option::Option<::rooq::__private::DateTime<::rooq::__private::Utc>>> { self.#id }
                    }
                }
            }
            "Timestamps" if builtin => {
                let (c, u) = (find("created_at")?, find("updated_at")?);
                quote! {
                    impl ::rooq::Timestamps for #table_type {
                        fn created_at_column(&self) -> ::rooq::Column<::rooq::__private::DateTime<::rooq::__private::Utc>> { self.#c }
                        fn updated_at_column(&self) -> ::rooq::Column<::rooq::__private::DateTime<::rooq::__private::Utc>> { self.#u }
                    }
                }
            }
            "Versioned" if builtin => {
                let v = fields
                    .iter()
                    .find(|f| f.attrs.version && !f.attrs.version_timestamp)
                    .map(|f| f.access())
                    .ok_or_else(|| syn::Error::new_spanned(p, format!("implements(Versioned) needs a #[rooq(version)] field on {rust_name}")))?;
                quote! {
                    impl ::rooq::Versioned for #table_type {
                        fn version_column(&self) -> ::rooq::Column<i64> { self.#v }
                    }
                }
            }
            _ => quote!(impl #p for #table_type {}),
        };
        implements_items.push(item);
    }
    let (layout_packed, relaxed, global, readonly_hidden) = (
        feat.layout_packed,
        feat.relaxed,
        feat.global,
        feat.readonly_hidden,
    );

    let mut grant_tokens = Vec::new();
    for f in &fields {
        for (privilege, role) in &f.attrs.grants {
            let col = &f.column;
            grant_tokens.push(
                quote!(::rooq::GrantMeta { privilege: #privilege, role: #role, columns: &[#col] }),
            );
        }
    }

    // ---- columns -----------------------------------------------------------------
    let mut column_metas = Vec::new();
    let mut const_asserts = std::mem::take(&mut const_asserts_early);
    for f in &fields {
        let ty = &f.db_ty;
        let a = &f.attrs;
        let (name, field_name) = (&f.column, f.ident.to_string());
        let refines: Vec<TokenStream> = a
            .refine
            .iter()
            .map(|r| match r {
                Refine::Len(n) => quote!(.refine(::rooq::Refinement::Len(#n))),
                Refine::CharLen(n) => quote!(.refine(::rooq::Refinement::CharLen(#n))),
                Refine::Numeric(p, None) => quote!(.refine(::rooq::Refinement::Numeric(#p, ::core::option::Option::None))),
                Refine::Numeric(p, Some(s)) => quote!(.refine(::rooq::Refinement::Numeric(#p, ::core::option::Option::Some(#s)))),
                Refine::Precision(p) => quote!(.refine(::rooq::Refinement::Precision(#p))),
                Refine::Bits(n, v) => quote!(.refine(::rooq::Refinement::Bits(#n, #v))),
                Refine::Dims(n) => quote!(.refine(::rooq::Refinement::Dims(#n))),
                Refine::Fields(f) => quote!(.refine(::rooq::Refinement::Fields(#f))),
                Refine::ArrayDims(n) => quote!(.refine(::rooq::Refinement::ArrayDims(#n))),
            })
            .collect();
        let base_ty = match (&a.sql_type, &a.json) {
            (Some(s), _) => quote!(::rooq::SqlType::new(#s)),
            (None, Some(j)) => {
                let t = if j.binary { "jsonb" } else { "json" };
                quote!(::rooq::SqlType::new(#t))
            }
            (None, None) => quote!(<#ty as ::rooq::PgType>::sql_type()),
        };
        let json_meta = match &a.json {
            Some(j) => {
                let binary = j.binary;
                let require = opt_str(&j.require);
                let shape_check = j.shape_check.clone().unwrap_or_else(|| "none".into());
                let (depth, update_paths, json_schema) = (j.depth, j.update_paths, j.json_schema);
                if !binary && (shape_check != "none" || json_schema) {
                    min_pg = min_pg.max(16);
                }
                quote!(::core::option::Option::Some(::rooq::JsonColumnMeta {
                    binary: #binary, require: #require, shape_check: #shape_check, depth: #depth,
                    shape: <#ty as ::rooq::json::JsonType>::shape, update_paths: #update_paths,
                    json_schema: #json_schema,
                }))
            }
            None => quote!(::core::option::Option::None),
        };
        let custom = match &a.sql_type {
            Some(_) => quote!(::core::option::Option::None),
            None => quote!(<#ty as ::rooq::PgType>::custom_type()),
        };
        let nullable_in_db = a.nullable_in_db;
        let (nn_not_valid, nn_no_inherit) = (a.not_null_not_valid, a.not_null_no_inherit);
        if nn_not_valid || nn_no_inherit {
            min_pg = min_pg.max(18);
        }
        if nn_no_inherit && !nn_not_valid {
            let msg = format!(
                "not_null(no_inherit) on `{name}` of {rust_name} needs a non-Option type (or not_valid for a staged rollout)"
            );
            const_asserts.push(quote! { assert!(!<#ty as ::rooq::PgType>::NULLABLE, #msg); });
        }
        let identity = match &a.identity {
            Some(i) => {
                let (always, cycle) = (i.always, i.cycle);
                let (start, inc, min, max, cache) = (
                    opt_i64(i.start),
                    opt_i64(i.increment),
                    opt_i64(i.min_value),
                    opt_i64(i.max_value),
                    opt_i64(i.cache),
                );
                const_asserts.push(quote! { ::rooq::__private::assert_identity::<#ty>(); });
                let seq = opt_str(&i.sequence_name);
                quote!(::core::option::Option::Some(::rooq::IdentityMeta { always: #always, start: #start,
                    increment: #inc, min_value: #min, max_value: #max, cache: #cache, cycle: #cycle,
                    sequence_name: #seq }))
            }
            None => quote!(::core::option::Option::None),
        };
        let generated = match &a.generated {
            Some(expr) => {
                let stored = a.stored.unwrap_or(true);
                if !stored {
                    min_pg = min_pg.max(18);
                    let msg = format!(
                        "virtual generated column `{name}` of {rust_name} must have a built-in type; use `stored`"
                    );
                    const_asserts
                        .push(quote! { assert!(<#ty as ::rooq::PgType>::BUILT_IN, #msg); });
                }
                quote!(::core::option::Option::Some(::rooq::GeneratedMeta { expr: #expr, stored: #stored }))
            }
            None => quote!(::core::option::Option::None),
        };
        if a.collate.is_some()
            || a.refine
                .iter()
                .any(|r| matches!(r, Refine::Len(_) | Refine::CharLen(_)))
        {
            let msg = format!("`collate`, `len` and `char_len` on `{name}` need a text-like type");
            const_asserts.push(quote! { assert!(<#ty as ::rooq::PgType>::COLLATABLE, #msg); });
        }
        let (default, collate, comment, renamed, backfill, nn_name) = (
            opt_str(&a.default),
            opt_str(&a.collate),
            opt_str(&a.comment),
            opt_str(&a.renamed_from),
            opt_str(&a.backfill),
            opt_str(&a.not_null_name),
        );
        let version = a.version;
        let storage = opt_str(&a.storage.as_ref().map(|s| s.to_ascii_uppercase()));
        let compression = opt_str(&a.compression);
        let statistics = match a.statistics {
            Some(n) => {
                if f.is_virtual() {
                    return err(
                        f.ident.span(),
                        "`statistics` isn't allowed on virtual generated columns (PostgreSQL rejects SET STATISTICS on them)",
                    );
                }
                quote!(::core::option::Option::Some(#n))
            }
            None => quote!(::core::option::Option::None),
        };
        let (okeys, ovals): (Vec<&String>, Vec<&String>) =
            a.options.iter().map(|(k, v)| (k, v)).unzip();
        let (pii, skewed) = (a.features.pii, a.features.skewed);
        if a.features.pii_erase.is_some() && !pii {
            return err(f.ident.span(), "pii(erase = …) needs pii");
        }
        if a.features.erase.is_some() && a.reference.is_none() {
            return err(f.ident.span(), "erase = \"delete\" | \"anonymize\" | \"keep\" goes on a foreign-key field (references = …)");
        }
        let erase = opt_str(&a.features.pii_erase);
        let erase_relation = opt_str(&a.features.erase);
        let (encrypted, encryption_key, per_subject) = match &f.codec {
            Codec::Encrypt { key, per_subject, .. } => {
                let ps = match per_subject {
                    Some((entity, _)) => {
                        let entity = resolve_self(entity, me);
                        quote!(::core::option::Option::Some({ fn __s() -> &'static ::rooq::EntityMeta { <#entity as ::rooq::Entity>::META } __s }))
                    }
                    None => quote!(::core::option::Option::None),
                };
                (true, quote!(::core::option::Option::Some(#key)), ps)
            }
            _ => (false, quote!(::core::option::Option::None), quote!(::core::option::Option::None)),
        };
        let blind_index = opt_str(&f.bidx.map(|b| fields[b].column.clone()));
        let embedded = match f.embed {
            Some(e) => {
                let (o, i) = (e.outer.to_string(), e.inner.to_string());
                quote!(::core::option::Option::Some((#o, #i)))
            }
            None => quote!(::core::option::Option::None),
        };
        let version_timestamp = a.version_timestamp;
        let (fdw_keys, fdw_vals): (Vec<&String>, Vec<&String>) =
            a.fdw_options.iter().map(|(k, v)| (k, v)).unzip();
        if !a.fdw_options.is_empty() && ea.foreign_table.is_none() {
            return err(f.ident.span(), "fdw_options(…) needs foreign_table(…) on the entity");
        }
        let (sl_providers, sl_labels): (Vec<&String>, Vec<&String>) =
            a.security_labels.iter().map(|(p, l)| (p, l)).unzip();
        let using = opt_str(&a.using);
        let key_allocation = match a.key_allocation.as_deref() {
            Some("batched") => quote!(::core::option::Option::Some(::rooq::KeyAllocation::Batched)),
            Some("pooled") => quote!(::core::option::Option::Some(::rooq::KeyAllocation::Pooled)),
            Some(_) => quote!(::core::option::Option::Some(::rooq::KeyAllocation::ClientGenerated)),
            None => quote!(::core::option::Option::None),
        };
        let numbered = match &a.numbered {
            Some(n) => {
                let within = n
                    .within
                    .iter()
                    .map(&field_column)
                    .collect::<syn::Result<Vec<_>>>()?;
                // `within` must be the leading part of the key, the numbered field the next one.
                let ok = pk_columns.len() > within.len()
                    && pk_columns[..within.len()] == within[..]
                    && pk_columns[within.len()] == f.column;
                if !ok {
                    return err(
                        n.span,
                        format!(
                            "numbered(within = …) must name the leading part of the primary key, followed by `{}`",
                            f.column
                        ),
                    );
                }
                let counter = match &n.counter {
                    Some(c) => {
                        let parts: Vec<&str> = c.split('.').collect();
                        let (sch, tbl, col) = match parts.as_slice() {
                            [t, c] => ("public", *t, *c),
                            [s, t, c] => (*s, *t, *c),
                            _ => return err(n.span, "counter = \"table.column\" or \"schema.table.column\""),
                        };
                        quote!(::core::option::Option::Some((#sch, #tbl, #col)))
                    }
                    None => quote!(::core::option::Option::None),
                };
                quote!(::core::option::Option::Some(::rooq::NumberedMeta { within: &[#(#within),*], counter: #counter }))
            }
            None => quote!(::core::option::Option::None),
        };
        column_metas.push(quote! {
            ::rooq::ColumnMeta {
                name: #name,
                field: #field_name,
                sql_type: { fn __ty() -> ::rooq::SqlType { #base_ty #(#refines)* } __ty },
                custom_type: { fn __ct() -> ::core::option::Option<::rooq::CustomTypeMeta> { #custom } __ct },
                nullable: (<#ty as ::rooq::PgType>::NULLABLE || #nullable_in_db) && !#nn_not_valid,
                default: #default,
                identity: #identity,
                generated: #generated,
                collate: #collate,
                comment: #comment,
                renamed_from: #renamed,
                version: #version,
                backfill: #backfill,
                not_null_name: #nn_name,
                not_null_not_valid: #nn_not_valid,
                not_null_no_inherit: #nn_no_inherit,
                storage: #storage,
                compression: #compression,
                statistics: #statistics,
                options: &[#((#okeys, #ovals)),*],
                pii: #pii,
                skewed: #skewed,
                version_timestamp: #version_timestamp,
                security_labels: &[#((#sl_providers, #sl_labels)),*],
                using: #using,
                numbered: #numbered,
                key_allocation: #key_allocation,
                json: #json_meta,
                fdw_options: &[#((#fdw_keys, #fdw_vals)),*],
                encrypted: #encrypted,
                encryption_key: #encryption_key,
                per_subject: #per_subject,
                blind_index: #blind_index,
                erase: #erase,
                erase_relation: #erase_relation,
                embedded: #embedded,
                ..::rooq::ColumnMeta::DEFAULT
            }
        });
    }
    for f in &pk_fields {
        let ty = &f.db_ty;
        let msg = format!(
            "primary key column `{}` of {rust_name} can't be Option<…>: PostgreSQL forbids NULL in a primary key",
            f.column
        );
        const_asserts.push(quote! { assert!(!<#ty as ::rooq::PgType>::NULLABLE, #msg); });
    }

    // ---- key -----------------------------------------------------------------------
    let key_ident = format_ident!("{}Key", me);
    // `embedded_id`: the user's `EntityKey` struct is the key.
    let embedded_key = fields.iter().find_map(|f| f.embed.filter(|e| e.id));
    if let Some(e) = embedded_key {
        if pk_fields.iter().any(|f| f.embed.is_none_or(|x| x.outer != e.outer)) {
            return err(e.outer.span(), "with embedded_id, the embedded key is the whole primary key");
        }
    }
    let (key_ty, key_body, key_item) = match pk_fields.as_slice() {
        [] => (quote!(()), quote!(), quote!()),
        _ if embedded_key.is_some() => {
            let e = embedded_key.expect("checked");
            let (o, t) = (&e.outer, &e.outer_ty);
            (quote!(#t), quote!(::core::clone::Clone::clone(&self.#o)), quote!())
        }
        [f] => {
            let (acc, ty) = (f.access(), f.ty);
            (
                quote!(#ty),
                quote!(::core::clone::Clone::clone(&self.#acc)),
                quote!(),
            )
        }
        many => {
            let ids: Vec<&Ident> = many.iter().map(|f| f.ident).collect();
            let accs: Vec<TokenStream> = many.iter().map(|f| f.access()).collect();
            let tys: Vec<&Type> = many.iter().map(|f| f.ty).collect();
            let idx: Vec<syn::Index> = (0..many.len()).map(syn::Index::from).collect();
            let doc = format!("Primary key of [`{rust_name}`] (generated, like JPA's `@IdClass`).");
            (
                quote!(#key_ident),
                quote!(#key_ident { #(#ids: ::core::clone::Clone::clone(&self.#accs)),* }),
                quote! {
                    #[doc = #doc]
                    #[derive(Debug, Clone, PartialEq)]
                    #vis struct #key_ident { #(pub #ids: #tys),* }
                    impl ::core::convert::From<(#(#tys,)*)> for #key_ident {
                        fn from(t: (#(#tys,)*)) -> Self { #key_ident { #(#ids: t.#idx),* } }
                    }
                    impl ::rooq::KeyValue for #key_ident {
                        fn key_values(&self) -> ::std::vec::Vec<&(dyn ::rooq::__private::ToSql + ::core::marker::Sync)> {
                            ::std::vec![#(&self.#ids),*]
                        }
                        fn key_binds(&self) -> ::std::vec::Vec<::rooq::__private::Bind> {
                            ::std::vec![#(::rooq::__private::Arc::new(::core::clone::Clone::clone(&self.#ids)) as ::rooq::__private::Bind),*]
                        }
                        type Parts = (#(#tys,)*);
                        fn into_parts(self) -> (#(#tys,)*) { (#(self.#ids,)*) }
                    }
                },
            )
        }
    };

    // ---- relations ---------------------------------------------------------------
    let owner = Owner {
        me,
        vis,
        table: &table,
        schema: &schema,
        columns: fields
            .iter()
            .enumerate()
            .map(|(index, f)| ColumnInfo {
                ident: f.ident,
                access: f.access(),
                ty: f.ty,
                column: f.column.clone(),
                index,
                attrs: &f.attrs,
                unique: f.attrs.unique.is_some()
                    || ea
                        .uniques
                        .iter()
                        .any(|u| u.columns.len() == 1 && u.columns[0] == *f.ident)
                    || (pk_columns.len() == 1 && pk_columns[0] == f.column),
                insertable: f.writable(),
            })
            .collect(),
        pk: pk_columns
            .iter()
            .map(|c| {
                fields
                    .iter()
                    .position(|f| &f.column == c)
                    .expect("pk field")
            })
            .collect(),
        entity_fks: ea
            .foreign_keys
            .iter()
            .map(|fk| {
                Ok((
                    fk.columns
                        .iter()
                        .map(&field_column)
                        .collect::<syn::Result<Vec<_>>>()?,
                    fk.target.clone(),
                ))
            })
            .collect::<syn::Result<_>>()?,
    };
    let mut rel = RelOut::default();
    for (ident, ty, def) in &rel_fields {
        relations::generate(&owner, ident, ty, def, &mut rel)?;
    }
    let field_aliases = relations::field_aliases(me, vis, &owner.columns);
    let RelOut {
        items: rel_items,
        table_methods,
        record_methods,
        new_methods,
        from_row_inits,
        carry,
        eager,
        join_tables,
        relation_refs,
        asserts: rel_asserts,
        builder_to_one,
        builder_links,
    } = rel;
    let carry_fn = if carry.is_empty() {
        quote!()
    } else {
        quote! {
            fn carry_relations(old: &mut Self, new: &mut Self) { #(#carry)* }
        }
    };
    let eager_fn = if eager.is_empty() {
        quote!()
    } else {
        quote! {
            fn __eager_loads() -> ::std::vec::Vec<::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send + ::std::marker::Sync>> {
                ::std::vec![#(::rooq::__private::erase_load::<Self>(#eager as ::std::sync::Arc<dyn ::rooq::Load<Self>>)),*]
            }
        }
    };
    let lock_item = if pk_columns.is_empty() || is_view {
        quote!()
    } else {
        quote! {
            impl #me {
                /// A transaction-scoped advisory lock on one key of this entity:
                /// `tx.lock(&Self::lock(id))`.
                pub fn lock(key: impl ::core::fmt::Display) -> ::rooq::EntityLock {
                    ::rooq::EntityLock::new(<#me as ::rooq::Entity>::META, key)
                }
            }
        }
    };
    let registered_assert = if ea.link_table {
        quote!()
    } else {
        quote!(::rooq::__private::assert_registered::<#me>();)
    };

    // ---- generated names -----------------------------------------------------------
    let const_ident_name = ea
        .const_name
        .clone()
        .unwrap_or_else(|| format_ident!("{}", me.to_string().to_shouty_snake_case()));
    let record = format_ident!("{}Record", me);
    let new_ident = format_ident!("New{}", me);
    let patch_ident = format_ident!("{}Patch", me);

    // ---- struct fields: plain columns, and embeddables grouped under their field -------------
    enum Group<'g> {
        Plain(usize),
        Embed {
            outer: &'g Ident,
            outer_ty: &'g Type,
            cols: Vec<usize>,
        },
    }
    let mut groups: Vec<Group> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        if f.is_bidx() {
            continue;
        }
        match f.embed {
            Some(e) => match groups.last_mut() {
                Some(Group::Embed { outer, cols, .. }) if **outer == e.outer => cols.push(i),
                _ => groups.push(Group::Embed {
                    outer: &e.outer,
                    outer_ty: &e.outer_ty,
                    cols: vec![i],
                }),
            },
            None => groups.push(Group::Plain(i)),
        }
    }

    // ---- table type ------------------------------------------------------------------
    let col_tys: Vec<&Type> = fields.iter().filter(|f| !f.is_bidx()).map(|f| f.ty).collect();
    let table_col_ty = |f: &Field| -> TokenStream {
        match &f.codec {
            Codec::Encrypt { .. } if f.bidx.is_some() => quote!(::rooq::crypto::SearchableColumn),
            Codec::Encrypt { .. } => quote!(::rooq::crypto::EncryptedColumn),
            _ => {
                let t = &f.db_ty;
                quote!(::rooq::Column<<N as ::rooq::Nullability>::Apply<#t>>)
            }
        }
    };
    let table_col_init = |f: &Field| -> TokenStream {
        let name = &f.column;
        match (&f.codec, f.bidx) {
            (Codec::Encrypt { .. }, Some(b)) => {
                let key = match &fields[b].codec {
                    Codec::Bidx { key, .. } => key.clone(),
                    _ => String::new(),
                };
                let b = &fields[b].column;
                quote!(::rooq::crypto::SearchableColumn::new(source, #b, #key))
            }
            (Codec::Encrypt { .. }, None) => quote!(::rooq::crypto::EncryptedColumn::new()),
            _ => quote!(::rooq::Column::new(source, #name)),
        }
    };
    let mut table_fields: Vec<TokenStream> = Vec::new();
    let mut table_inits: Vec<TokenStream> = Vec::new();
    let mut embed_items: Vec<TokenStream> = Vec::new();
    for g in &groups {
        match g {
            Group::Plain(i) => {
                let f = &fields[*i];
                let (id, ty, init) = (f.ident, table_col_ty(f), table_col_init(f));
                let doc = format!("Column `{table}.{}`.", f.column);
                table_fields.push(quote!(#[doc = #doc] pub #id: #ty));
                table_inits.push(quote!(#id: #init));
            }
            Group::Embed { outer, cols, .. } => {
                let sid = format_ident!("{}{}Columns", me, outer.to_string().to_upper_camel_case());
                let inners: Vec<&Ident> = cols.iter().map(|i| &fields[*i].embed.expect("embedded").inner).collect();
                let tys: Vec<TokenStream> = cols.iter().map(|i| table_col_ty(&fields[*i])).collect();
                let inits: Vec<TokenStream> = cols.iter().map(|i| table_col_init(&fields[*i])).collect();
                let docs: Vec<String> = cols.iter().map(|i| format!("Column `{table}.{}`.", fields[*i].column)).collect();
                let doc = format!("The columns of `{rust_name}.{outer}` (an embeddable).");
                embed_items.push(quote! {
                    #[doc = #doc]
                    #vis struct #sid<N: ::rooq::Nullability = ::rooq::NotNull> {
                        #( #[doc = #docs] pub #inners: #tys, )*
                        #[doc(hidden)]
                        pub __n: ::core::marker::PhantomData<N>,
                    }
                    impl<N: ::rooq::Nullability> ::core::clone::Clone for #sid<N> {
                        fn clone(&self) -> Self { *self }
                    }
                    impl<N: ::rooq::Nullability> ::core::marker::Copy for #sid<N> {}
                });
                let doc = format!("The columns of the embedded `{outer}`.");
                table_fields.push(quote!(#[doc = #doc] pub #outer: #sid<N>));
                table_inits.push(quote!(#outer: #sid { #(#inners: #inits,)* __n: ::core::marker::PhantomData }));
            }
        }
    }
    let table_doc = format!(
        "Typed table for [`{rust_name}`] (`{schema}.{table}`). `N` makes every column nullable when the table is reached through an optional path."
    );
    let const_doc = format!("The `{schema}.{table}` table.");

    // ---- entity impl -------------------------------------------------------------------
    let comment = opt_str(&if ea.link_table {
        None
    } else {
        ea.comment.clone()
    });
    let renamed_from = opt_str(&ea.renamed_from);
    let external = ea.external;
    // Decoding: converters, decryption, `jsonb(upgrade = f)`.
    let decoder = |i: usize, f: &Field| -> TokenStream {
        match &f.codec {
            Codec::Convert(conv) => quote!(::rooq::__private::get_converted::<#conv>(row, start + #i)?),
            Codec::Encrypt { key, .. } => {
                let ty = f.ty;
                quote!(::rooq::crypto::get_decrypted::<#ty>(row, start + #i, #key)?)
            }
            _ => match f.attrs.json.as_ref().and_then(|j| j.upgrade.as_ref()) {
                Some(up) => quote!(::rooq::json::get_upgraded(row, start + #i, #up)?),
                None => quote!(::rooq::__private::get(row, start + #i)?),
            },
        }
    };
    let row_inits: Vec<TokenStream> = groups
        .iter()
        .map(|g| match g {
            Group::Plain(i) => {
                let (id, dec) = (fields[*i].ident, decoder(*i, &fields[*i]));
                quote!(#id: #dec)
            }
            Group::Embed { outer, outer_ty, cols } => {
                let parts = cols.iter().map(|i| {
                    let inner = &fields[*i].embed.expect("embedded").inner;
                    let dec = decoder(*i, &fields[*i]);
                    quote!(#inner: #dec)
                });
                quote!(#outer: #outer_ty { #(#parts),* })
            }
        })
        .collect();
    // Binds: by reference into the row, or computed through `EncodeColumn`.
    let value_arms: Vec<TokenStream> = fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if f.computed() {
                quote!(#i => ::rooq::__private::by_row::<#me, #i>(self))
            } else {
                let a = f.access();
                quote!(#i => &self.#a)
            }
        })
        .collect();
    let bind_arms: Vec<TokenStream> = fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if f.computed() {
                quote!(#i => ::rooq::__private::Arc::new(::rooq::__private::Deferred::new(
                    <#me as ::rooq::__private::EncodeColumn<#i>>::encode(self))))
            } else {
                let a = f.access();
                quote!(#i => ::rooq::__private::Arc::new(::core::clone::Clone::clone(&self.#a)))
            }
        })
        .collect();
    // `jsonb(update = "paths")`: serialised values for path-level updates.
    let json_path_cols: Vec<(usize, TokenStream)> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.attrs.json.as_ref().is_some_and(|j| j.update_paths))
        .map(|(i, f)| (i, f.access()))
        .collect();
    let column_json_fn = if json_path_cols.is_empty() {
        quote!()
    } else {
        let (idx, ids): (Vec<usize>, Vec<TokenStream>) = json_path_cols.iter().cloned().unzip();
        quote! {
            fn column_json(&self, idx: usize) -> ::core::option::Option<::rooq::JsonValue> {
                match idx {
                    #(#idx => ::core::option::Option::Some(::rooq::json::to_json(&self.#ids)),)*
                    _ => ::core::option::Option::None,
                }
            }
        }
    };
    let skipped_init = skipped
        .iter()
        .map(|s| quote!(#s: ::core::default::Default::default()));

    // ---- NewX / XPatch / XRecord ---------------------------------------------------------
    let updatable_col = |i: usize| -> bool {
        let f = &fields[i];
        let i = match &f.codec {
            Codec::Bidx { source, .. } => *source,
            _ => i,
        };
        let f = &fields[i];
        f.writable() && !pk_columns.contains(&f.column) && !f.attrs.version
    };
    let mut new_fields: Vec<TokenStream> = Vec::new();
    // `NewX::new(required…)` and the chainable setters for the other fields.
    let mut new_required: Vec<(&Ident, TokenStream)> = Vec::new();
    let mut new_inits: Vec<TokenStream> = Vec::new();
    let mut new_setters: Vec<TokenStream> = Vec::new();
    // The non-required fields of `NewX`: (field, field type, initial value).
    let mut new_others: Vec<(&Ident, TokenStream, TokenStream)> = Vec::new();
    let mut patch_fields: Vec<TokenStream> = Vec::new();
    let mut debug_new: Vec<TokenStream> = Vec::new();
    let mut debug_patch: Vec<TokenStream> = Vec::new();
    let mut debug_row: Vec<TokenStream> = Vec::new();
    for g in &groups {
        let (id, ty, cols): (&Ident, TokenStream, Vec<usize>) = match g {
            Group::Plain(i) => (fields[*i].ident, {
                let t = fields[*i].ty;
                quote!(#t)
            }, vec![*i]),
            Group::Embed { outer, outer_ty, cols } => (outer, quote!(#outer_ty), cols.clone()),
        };
        let name = id.to_string();
        let redact = cols.iter().any(|i| fields[*i].redacted());
        let shown = |v: TokenStream| if redact { quote!(&"[redacted]") } else { v };
        let dr = shown(quote!(&self.#id));
        debug_row.push(quote!(.field(#name, #dr)));
        if cols.iter().all(|i| fields[*i].writable()) {
            let defaulted = matches!(g, Group::Plain(i) if fields[*i].defaulted());
            new_fields.push(if defaulted {
                quote!(pub #id: ::rooq::Defaultable<#ty>)
            } else {
                quote!(pub #id: #ty)
            });
            let optional = match g {
                Group::Plain(i) => is_option(fields[*i].ty),
                Group::Embed { outer_ty, .. } => is_option(outer_ty),
            };
            let column = match g {
                Group::Plain(i) => fields[*i].column.clone(),
                Group::Embed { outer, .. } => outer.to_string(),
            };
            if defaulted || optional {
                let (init, assign, doc) = if defaulted {
                    (
                        quote!(::rooq::Defaultable::Default),
                        quote!(::rooq::Defaultable::Value(value.into())),
                        format!("Sets `{column}` instead of its database default."),
                    )
                } else {
                    (
                        quote!(::core::option::Option::None),
                        quote!(value.into()),
                        format!("Sets `{column}` (NULL unless set)."),
                    )
                };
                new_inits.push(quote!(#id: #init));
                let field_ty = if defaulted { quote!(::rooq::Defaultable<#ty>) } else { quote!(#ty) };
                new_others.push((id, field_ty, init.clone()));
                new_setters.push(quote! {
                    #[doc = #doc]
                    #[must_use]
                    pub fn #id(mut self, value: impl ::core::convert::Into<#ty>) -> Self {
                        self.#id = #assign;
                        self
                    }
                });
            } else {
                new_inits.push(quote!(#id: #id.into()));
                new_required.push((id, ty.clone()));
            }
            debug_new.push(quote!(.field(#name, #dr)));
        }
        if cols.iter().all(|i| updatable_col(*i)) {
            patch_fields.push(quote!(pub #id: ::core::option::Option<#ty>));
            debug_patch.push(quote!(.field(#name, #dr)));
        }
    }
    // The value of column `j` inside `NewX` / `XPatch` (for computed binds).
    let patch_has = |j: usize| -> bool {
        let f = &fields[j];
        match f.embed {
            Some(e) => groups.iter().any(|g| matches!(g, Group::Embed { outer, cols, .. } if **outer == e.outer && cols.iter().all(|c| updatable_col(*c)))),
            None => updatable_col(j),
        }
    };
    let patch_value = |j: usize| -> TokenStream {
        let f = &fields[j];
        let missing = format!("`{}` isn't set in the patch", f.column);
        match f.embed {
            Some(e) => {
                let (o, i) = (&e.outer, &e.inner);
                quote!(&self.#o.as_ref().ok_or(#missing)?.#i)
            }
            None => {
                let id = f.ident;
                quote!(self.#id.as_ref().ok_or(#missing)?)
            }
        }
    };
    let patch_present = |j: usize| -> TokenStream {
        let f = &fields[j];
        let id = f.embed.map(|e| &e.outer).unwrap_or(f.ident);
        quote!(self.#id.is_some())
    };
    let row_value = |j: usize| -> TokenStream {
        let a = fields[j].access();
        quote!(&self.#a)
    };
    let encode_body = |i: usize, val: &dyn Fn(usize) -> TokenStream, has: &dyn Fn(usize) -> bool| -> TokenStream {
        match &fields[i].codec {
            Codec::Convert(conv) => {
                let v = val(i);
                quote!(<#conv as ::rooq::Converter>::to_db(#v))
            }
            Codec::Encrypt { key, subject, .. } => {
                let v = val(i);
                let subj = match subject {
                    Some(j) if has(*j) => {
                        let sv = val(*j);
                        quote!(::core::option::Option::Some(::rooq::crypto::subject_key(#sv)?.as_str()))
                    }
                    Some(_) => {
                        return quote!(::core::result::Result::Err(
                            "per-subject encrypted fields are written through records or NewX, not patches".into()));
                    }
                    None => quote!(::core::option::Option::None),
                };
                quote!(::rooq::crypto::Plaintext::encrypt(#v, #key, #subj))
            }
            Codec::Bidx { key, source } => {
                let v = val(*source);
                quote!(::rooq::crypto::Plaintext::blind_index(#v, #key))
            }
            Codec::Plain => unreachable!("plain columns are bound by reference"),
        }
    };
    let new_ident_tmp = format_ident!("New{}", me);
    let patch_ident_tmp = format_ident!("{}Patch", me);
    let mut encode_impls: Vec<TokenStream> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        if !f.computed() {
            continue;
        }
        let db = &f.db_ty;
        let body = encode_body(i, &row_value, &|_| true);
        encode_impls.push(quote! {
            impl ::rooq::__private::EncodeColumn<#i> for #me {
                type Db = #db;
                fn encode(&self) -> ::core::result::Result<#db, ::rooq::BoxError> { #body }
            }
        });
        if f.writable() {
            let body = encode_body(i, &row_value, &|_| true);
            encode_impls.push(quote! {
                impl ::rooq::__private::EncodeColumn<#i> for #new_ident_tmp {
                    type Db = #db;
                    fn encode(&self) -> ::core::result::Result<#db, ::rooq::BoxError> { #body }
                }
            });
        }
        if updatable_col(i) {
            let body = encode_body(i, &patch_value, &patch_has);
            encode_impls.push(quote! {
                impl ::rooq::__private::EncodeColumn<#i> for #patch_ident_tmp {
                    type Db = #db;
                    fn encode(&self) -> ::core::result::Result<#db, ::rooq::BoxError> { #body }
                }
            });
        }
    }
    let insertable: Vec<(usize, &Field)> = fields.iter().enumerate().filter(|(_, f)| f.writable()).collect();
    let new_values: Vec<TokenStream> = insertable
        .iter()
        .map(|(i, f)| {
            if f.computed() {
                quote!(::core::option::Option::Some(::rooq::__private::by_row::<#new_ident_tmp, #i>(self) as &(dyn ::rooq::__private::ToSql + ::core::marker::Sync)))
            } else if f.defaulted() {
                let id = f.ident;
                quote!(self.#id.as_bind())
            } else {
                let a = f.access();
                quote!(::core::option::Option::Some(&self.#a as &(dyn ::rooq::__private::ToSql + ::core::marker::Sync)))
            }
        })
        .collect();
    let insert_cols: Vec<&String> = insertable.iter().map(|(_, f)| &f.column).collect();

    let patch_changes: Vec<TokenStream> = (0..fields.len())
        .filter(|i| updatable_col(*i))
        .map(|i| {
            let f = &fields[i];
            let col = &f.column;
            if f.computed() {
                let src = match &f.codec {
                    Codec::Bidx { source, .. } => *source,
                    _ => i,
                };
                let present = patch_present(src);
                quote! {
                    if #present {
                        out.push((#col, ::rooq::__private::by_row::<#patch_ident_tmp, #i>(self) as &(dyn ::rooq::__private::ToSql + ::core::marker::Sync)));
                    }
                }
            } else {
                match f.embed {
                    Some(e) => {
                        let (o, inner) = (&e.outer, &e.inner);
                        quote! {
                            if let ::core::option::Option::Some(v) = &self.#o {
                                out.push((#col, &v.#inner as &(dyn ::rooq::__private::ToSql + ::core::marker::Sync)));
                            }
                        }
                    }
                    None => {
                        let id = f.ident;
                        quote! {
                            if let ::core::option::Option::Some(v) = &self.#id {
                                out.push((#col, v as &(dyn ::rooq::__private::ToSql + ::core::marker::Sync)));
                            }
                        }
                    }
                }
            }
        })
        .collect();
    let mut setters: Vec<TokenStream> = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        if f.is_bidx() || !updatable_col(i) {
            continue;
        }
        let ty = f.ty;
        let acc = f.access();
        let setter = format_ident!("set_{}", f.ident);
        let doc = format!("Sets `{}`; `store()` writes it.", f.column);
        let mark_bidx = f.bidx.map(|b| quote!(self.0.mark(#b);));
        let snapshot = if f.attrs.json.as_ref().is_some_and(|j| j.update_paths) {
            quote!(self.0.snapshot_json(#i);)
        } else {
            quote!()
        };
        let update = if f.attrs.json.is_some() {
            let updater = format_ident!("update_{}", f.ident);
            let doc = format!(
                "Changes the `{}` document in place and marks it changed.",
                f.column
            );
            quote! {
                #[doc = #doc]
                pub fn #updater(&mut self, f: impl ::core::ops::FnOnce(&mut #ty)) -> &mut Self {
                    #snapshot
                    f(&mut self.0.row_mut().#acc);
                    self.0.mark(#i);
                    self
                }
            }
        } else {
            quote!()
        };
        setters.push(quote! {
            #[doc = #doc]
            pub fn #setter(&mut self, value: impl ::core::convert::Into<#ty>) -> &mut Self {
                #snapshot
                self.0.row_mut().#acc = value.into();
                self.0.mark(#i);
                #mark_bidx
                self
            }
            #update
        });
    }
    // `set_total(Money)` for an embedded field: every column changes.
    for g in &groups {
        let Group::Embed { outer, outer_ty, cols } = g else { continue };
        if !cols.iter().all(|i| updatable_col(*i)) {
            continue;
        }
        let setter = format_ident!("set_{}", outer);
        let marks = cols.iter().map(|i| {
            let b = fields[*i].bidx.map(|b| quote!(self.0.mark(#b);));
            quote!(self.0.mark(#i); #b)
        });
        let doc = format!("Sets every column of the embedded `{outer}`.");
        setters.push(quote! {
            #[doc = #doc]
            pub fn #setter(&mut self, value: #outer_ty) -> &mut Self {
                self.0.row_mut().#outer = value;
                #(#marks)*
                self
            }
        });
    }

    let key_consts_tokens = {
        let mut seen = HashSet::new();
        key_consts
            .into_iter()
            .filter(|(c, _)| seen.insert(c.clone()))
            .map(|(c, n)| {
                let id = format_ident!("{}", c);
                let doc = format!(
                    "Name of constraint `{n}`, for matching violations (`err.constraint()`)."
                );
                quote!(#[doc = #doc] pub const #id: &'static str = #n;)
            })
            .collect::<Vec<_>>()
    };

    let record_doc =
        format!("Updatable record of [`{rust_name}`]: change tracking and `store()`.");
    let new_doc = format!(
        "Insert shape of [`{rust_name}`]: `Defaultable` fields may be left to the column default."
    );
    let patch_doc = format!("Partial update of [`{rust_name}`]: fields set to `Some` are written.");

    let (new_name, patch_name) = (new_ident.to_string(), patch_ident.to_string());
    let new_req_ids: Vec<&Ident> = new_required.iter().map(|(id, _)| *id).collect();
    let new_req_tys: Vec<&TokenStream> = new_required.iter().map(|(_, ty)| ty).collect();
    let new_ctor_doc = if new_required.is_empty() {
        format!("A `{new_name}` with every column at its default or NULL; set the others with the chainable setters.")
    } else {
        let names: Vec<String> = new_required.iter().map(|(id, _)| format!("`{id}`")).collect();
        format!(
            "A `{new_name}` from its required columns ({}), with the other columns at their default or NULL; set them with the chainable setters.",
            names.join(", ")
        )
    };
    let builder_ident = format_ident!("{}Builder", me);
    let builder_name = builder_ident.to_string();
    let builder_params: Vec<Ident> = (0..new_required.len()).map(|k| format_ident!("__S{}", k)).collect();
    let other_ids: Vec<&Ident> = new_others.iter().map(|(id, _, _)| *id).collect();
    let other_tys: Vec<&TokenStream> = new_others.iter().map(|(_, ty, _)| ty).collect();
    let other_inits: Vec<&TokenStream> = new_others.iter().map(|(_, _, init)| init).collect();
    let required_list = if new_required.is_empty() {
        "none".to_string()
    } else {
        new_required.iter().map(|(id, _)| format!("`{id}`")).collect::<Vec<_>>().join(", ")
    };
    let builder_fn_doc = format!(
        "Starts a new `{rust_name}` row. Set the required columns ({required_list}) and any others by name, then `save(&ctx)` inserts it, or `build()` returns the [`{new_name}`]."
    );
    let builder_doc = format!(
        "Builder for a new `{rust_name}` row, from [`{rust_name}::builder`]. Required columns: {required_list}. Each type parameter is [`Unset`](::rooq::builder::Unset) until its column is set; `build()` and `save()` exist once all of them are [`Set`](::rooq::builder::Set), so a missing column is a compile error."
    );
    let builder_build_doc = format!("The [`{new_name}`] for `insert_new`, `insert_all` or upserts.");
    let link_ids: Vec<&Ident> = builder_links.iter().map(|(f, _)| f).collect();
    let link_items: Vec<&Type> = builder_links.iter().map(|(_, t)| t).collect();
    let builder_req_setters: Vec<TokenStream> = new_required
        .iter()
        .enumerate()
        .map(|(k, (id, ty))| {
            let out_params: Vec<TokenStream> = builder_params
                .iter()
                .enumerate()
                .map(|(j, p)| if j == k { quote!(::rooq::builder::Set<#ty>) } else { quote!(#p) })
                .collect();
            let moves: Vec<TokenStream> = new_required
                .iter()
                .enumerate()
                .map(|(j, (rid, _))| {
                    if j == k {
                        quote!(#rid: ::rooq::builder::Set(value.into()))
                    } else {
                        quote!(#rid: self.#rid)
                    }
                })
                .collect();
            let doc = format!("Sets `{id}` (required).");
            quote! {
                #[doc = #doc]
                #[must_use]
                pub fn #id(self, value: impl ::core::convert::Into<#ty>) -> #builder_ident<#(#out_params),*> {
                    #builder_ident {
                        #(#moves,)*
                        #(#other_ids: self.#other_ids,)*
                        #(#link_ids: self.#link_ids,)*
                    }
                }
            }
        })
        .collect();
    // `.author(r)`: a to-one relation fills its FK fields; a required one
    // becomes `Set`.
    let mut builder_rel_setters: Vec<TokenStream> = Vec::new();
    for (field, item, cols) in &builder_to_one {
        let parts: Vec<Ident> = (0..cols.len()).map(|i| format_ident!("__p{}", i)).collect();
        let part_of = |id: &Ident| cols.iter().position(|c| c == id).map(|i| &parts[i]);
        let known = cols.iter().all(|c| {
            new_required.iter().any(|(r, _)| *r == c) || other_ids.iter().any(|o| *o == c)
        });
        if !known {
            continue;
        }
        let out_params: Vec<TokenStream> = new_required
            .iter()
            .zip(&builder_params)
            .map(|((rid, ty), p)| match part_of(rid) {
                Some(_) => quote!(::rooq::builder::Set<#ty>),
                None => quote!(#p),
            })
            .collect();
        let moves: Vec<TokenStream> = new_required
            .iter()
            .map(|(rid, _)| match part_of(rid) {
                Some(p) => quote!(#rid: ::rooq::builder::Set(::rooq::__private::FromKey::from_key(#p))),
                None => quote!(#rid: self.#rid),
            })
            .collect();
        let others: Vec<TokenStream> = other_ids
            .iter()
            .filter_map(|o| part_of(o).map(|p| quote!(b.#o = ::rooq::__private::FromKey::from_key(#p);)))
            .collect();
        let names: Vec<String> = cols.iter().map(|c| format!("`{c}`")).collect();
        let doc = format!("Points `{field}` at `r` (sets {}).", names.join(", "));
        builder_rel_setters.push(quote! {
            #[doc = #doc]
            #[must_use]
            pub fn #field(self, r: impl ::core::convert::Into<::rooq::Ref<#item>>) -> #builder_ident<#(#out_params),*> {
                let (#(#parts,)*) = ::rooq::KeyValue::into_parts(::rooq::Ref::<#item>::into_key(r.into()));
                #[allow(unused_mut)]
                let mut b = #builder_ident {
                    #(#moves,)*
                    #(#other_ids: self.#other_ids,)*
                    #(#link_ids: self.#link_ids,)*
                };
                #(#others)*
                b
            }
        });
    }
    // `.genres([…])`: existing rows to link once the row is inserted.
    for (field, item) in &builder_links {
        let doc = format!("Links these rows through `{field}` when the row is saved (adds to earlier calls).");
        builder_rel_setters.push(quote! {
            #[doc = #doc]
            #[must_use]
            pub fn #field<R: ::core::convert::Into<::rooq::Ref<#item>>>(mut self, targets: impl ::core::iter::IntoIterator<Item = R>) -> Self {
                self.#field.extend(targets.into_iter().map(::core::convert::Into::into));
                self
            }
        });
    }
    let builder_save = if builder_links.is_empty() {
        quote! {
            /// Inserts the row and returns it as a record, with the key and
            /// every database default read back.
            pub async fn save(self, ctx: &::rooq::DslContext) -> ::rooq::Result<#record> {
                ctx.insert_new(self.build()).await
            }
        }
    } else {
        let vars: Vec<Ident> = link_ids.iter().map(|f| format_ident!("__links_{}", f)).collect();
        quote! {
            /// Inserts the row and returns it as a record, with the key and
            /// every database default read back; rows given to the
            /// collection setters are linked in the same transaction.
            pub async fn save(mut self, ctx: &::rooq::DslContext) -> ::rooq::Result<#record> {
                #( let #vars = ::core::mem::take(&mut self.#link_ids); )*
                let new = self.build();
                if true #( && #vars.is_empty() )* {
                    return ctx.insert_new(new).await;
                }
                ctx.insert(new) #( .link(#me::#link_ids, #vars) )* .returning_record().await
            }
        }
    };

    let new_default = if new_required.is_empty() {
        quote! {
            impl ::core::default::Default for #new_ident {
                fn default() -> Self { Self::new() }
            }
        }
    } else {
        quote!()
    };
    // `#[rooq(debug)]`: a `Debug` that prints `[redacted]` for pii and encrypted fields.
    let entity_debug = if ea.debug {
        quote! {
            impl ::core::fmt::Debug for #me {
                fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.debug_struct(#rust_name) #(#debug_row)* .finish_non_exhaustive()
                }
            }
        }
    } else {
        quote!()
    };
    let view_check = match (&ea.view_query, col_tys.as_slice()) {
        (Some(q), [single]) => quote! {
            const _: fn() = || { let _: ::core::marker::PhantomData<#single> = ::rooq::__private::view_row(#q); };
        },
        (Some(q), tys) => quote! {
            const _: fn() = || { let _: ::core::marker::PhantomData<(#(#tys,)*)> = ::rooq::__private::view_row(#q); };
        },
        (None, _) => quote!(),
    };

    Ok(quote! {
        #[doc = #table_doc]
        #vis struct #table_type<N: ::rooq::Nullability = ::rooq::NotNull> {
            __source: ::rooq::TableSource,
            #(#table_fields,)*
        }

        #(#embed_items)*

        impl<N: ::rooq::Nullability> ::core::clone::Clone for #table_type<N> {
            fn clone(&self) -> Self { *self }
        }
        impl<N: ::rooq::Nullability> ::core::marker::Copy for #table_type<N> {}

        impl<N: ::rooq::Nullability> #table_type<N> {
            #[doc(hidden)]
            pub const fn __with_source(source: ::rooq::TableSource) -> Self {
                #table_type { __source: source, #(#table_inits,)* }
            }
            #(#paths)*
            #(#table_methods)*
            #sys_period_method
        }

        impl<N: ::rooq::Nullability> ::rooq::Table for #table_type<N> {
            type Entity = #me;
            fn source(&self) -> ::rooq::TableSource { self.__source }
            fn with_source(source: ::rooq::TableSource) -> Self { Self::__with_source(source) }
        }

        #[doc = #const_doc]
        #vis const #const_ident_name: #table_type = #table_type::__with_source(::rooq::TableSource::new(#schema, #table));

        #key_item

        #lock_item

        #(#implements_items)*

        impl ::rooq::Entity for #me {
            type TableOf<N: ::rooq::Nullability> = #table_type<N>;
            type Record = #record;
            type Key = #key_ty;
            type New = #new_ident;
            type Patch = #patch_ident;
            #[allow(clippy::needless_update)]
            const META: &'static ::rooq::EntityMeta = &::rooq::EntityMeta {
                rust_name: #rust_name,
                schema: #schema,
                table: #table,
                comment: #comment,
                columns: &[#(#column_metas),*],
                constraints: &[#(#constraints),*],
                indexes: &[#(#index_tokens),*],
                renamed_from: #renamed_from,
                external: #external,
                join_tables: &[#(#join_tables),*],
                relations: &[#(#relation_refs),*],
                statistics: &[#(#stat_tokens),*],
                partition_by: #partition_by,
                partitions: &[#(#partition_tokens),*],
                rls: #rls,
                rls_force: #rls_force,
                policies: &[#(#policy_tokens),*],
                unlogged: #unlogged,
                storage_params: &[#((#sp_keys, #sp_vals)),*],
                grants: &[#(#grant_tokens),*],
                view: #view_meta,
                layout_packed: #layout_packed,
                relaxed_durability: #relaxed,
                managed_partitions: #managed_partitions,
                queue: #queue,
                tenant_column: #tenant_column_tokens,
                global: #global,
                history: #history,
                soft_delete: #soft_delete,
                erase: #entity_erase,
                retention: #retention,
                readonly_hidden: #readonly_hidden,
                replica_identity: #replica_identity,
                foreign_table: #foreign_table,
                soft_delete_cascade: &[#(#soft_delete_cascade),*],
                archive: #archive,
                emit_changes: #emit_changes,
                publications: &[#(#publications),*],
                warm: #warm,
                lock_timeout: #lock_timeout,
                read_from: #read_from,
                require_partition_key: #require_partition_key,
                ..::rooq::EntityMeta::DEFAULT
            };
            const MIN_PG_VERSION: u32 = #min_pg;
            fn from_row(row: &::rooq::__private::Row, start: usize) -> ::rooq::Result<Self> {
                ::core::result::Result::Ok(#me {
                    #(#row_inits,)*
                    #(#skipped_init,)*
                    #(#from_row_inits,)*
                })
            }
            fn column_value(&self, idx: usize) -> &(dyn ::rooq::__private::ToSql + ::core::marker::Sync) {
                match idx {
                    #(#value_arms,)*
                    _ => panic!("{}: column index {} out of range", #rust_name, idx),
                }
            }
            fn key(&self) -> #key_ty { #key_body }
            fn column_bind(&self, idx: usize) -> ::rooq::__private::Bind {
                match idx {
                    #(#bind_arms,)*
                    _ => panic!("{}: column index {} out of range", #rust_name, idx),
                }
            }
            #carry_fn
            #eager_fn

            fn __record(state: ::std::boxed::Box<dyn ::std::any::Any + ::std::marker::Send>) -> Self::Record {
                ::rooq::__private::record_from::<Self, #record>(state)
            }
            #column_json_fn
        }

        impl #me {
            /// A typed reference to the row with this key (no query).
            pub fn reference(key: impl ::core::convert::Into<#key_ty>) -> ::rooq::Ref<#me> {
                ::rooq::Ref::new(key)
            }
        }

        impl ::rooq::RecordOf for #record {
            type Entity = #me;
            fn state(&self) -> &::rooq::RecordState<#me> { &self.0 }
            fn state_mut(&mut self) -> &mut ::rooq::RecordState<#me> { &mut self.0 }
        }

        impl ::core::convert::From<&#record> for ::rooq::Ref<#me> {
            fn from(r: &#record) -> Self { ::rooq::Ref::from(r.0.row()) }
        }

        impl #new_ident {
            #(#new_methods)*

            #[doc = #new_ctor_doc]
            #[allow(clippy::too_many_arguments)]
            pub fn new(#(#new_req_ids: impl ::core::convert::Into<#new_req_tys>),*) -> Self {
                #new_ident { #(#new_inits,)* }
            }

            #(#new_setters)*

            /// Inserts the row and returns it as a record, with the key and
            /// every database default read back. The same as
            /// `ctx.insert_new(new)`.
            pub async fn save(self, ctx: &::rooq::DslContext) -> ::rooq::Result<#record> {
                ctx.insert_new(self).await
            }
        }

        #new_default

        #(#field_aliases)*
        #(#rel_items)*

        impl #me {
            #(#key_consts_tokens)*

            #[doc = #builder_fn_doc]
            pub fn builder() -> #builder_ident {
                #builder_ident {
                    #(#new_req_ids: ::rooq::builder::Unset,)*
                    #(#other_ids: #other_inits,)*
                    #(#link_ids: ::std::vec::Vec::new(),)*
                }
            }
        }

        #[doc = #builder_doc]
        #[allow(non_camel_case_types)]
        #vis struct #builder_ident<#(#builder_params = ::rooq::builder::Unset),*> {
            #(#new_req_ids: #builder_params,)*
            #(#other_ids: #other_tys,)*
            #(#link_ids: ::std::vec::Vec<::rooq::Ref<#link_items>>,)*
        }

        #[allow(non_camel_case_types)]
        impl<#(#builder_params),*> ::core::fmt::Debug for #builder_ident<#(#builder_params),*> {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                // No values: they may be personal data.
                f.debug_struct(#builder_name).finish_non_exhaustive()
            }
        }

        #[allow(non_camel_case_types)]
        impl<#(#builder_params),*> #builder_ident<#(#builder_params),*> {
            #(#builder_req_setters)*
            #(#new_setters)*
            #(#builder_rel_setters)*
        }

        impl #builder_ident<#(::rooq::builder::Set<#new_req_tys>),*> {
            #[doc = #builder_build_doc]
            pub fn build(self) -> #new_ident {
                #new_ident {
                    #(#new_req_ids: self.#new_req_ids.0,)*
                    #(#other_ids: self.#other_ids,)*
                }
            }

            #builder_save
        }

        #[doc = #new_doc]
        #vis struct #new_ident { #(#new_fields,)* }

        impl ::core::fmt::Debug for #new_ident {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(#new_name) #(#debug_new)* .finish()
            }
        }

        #(#encode_impls)*

        #entity_debug

        impl ::rooq::NewRow for #new_ident {
            type Entity = #me;
            fn insert_columns() -> &'static [&'static str] { &[#(#insert_cols),*] }
            fn values(&self) -> ::std::vec::Vec<::core::option::Option<&(dyn ::rooq::__private::ToSql + ::core::marker::Sync)>> {
                ::std::vec![#(#new_values),*]
            }
        }

        #[doc = #patch_doc]
        #[derive(Default)]
        #vis struct #patch_ident { #(#patch_fields,)* }

        impl ::core::fmt::Debug for #patch_ident {
            fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                f.debug_struct(#patch_name) #(#debug_patch)* .finish()
            }
        }

        impl ::rooq::PatchRow for #patch_ident {
            type Entity = #me;
            fn changes(&self) -> ::std::vec::Vec<(&'static str, &(dyn ::rooq::__private::ToSql + ::core::marker::Sync))> {
                #[allow(unused_mut)]
                let mut out = ::std::vec::Vec::new();
                #(#patch_changes)*
                out
            }
        }

        #[doc = #record_doc]
        #vis struct #record(::rooq::RecordState<#me>);

        impl ::core::convert::From<::rooq::RecordState<#me>> for #record {
            fn from(state: ::rooq::RecordState<#me>) -> Self { #record(state) }
        }
        impl ::core::convert::From<#record> for #me {
            fn from(r: #record) -> Self { r.0.into_row() }
        }
        impl ::core::ops::Deref for #record {
            type Target = #me;
            fn deref(&self) -> &#me { self.0.row() }
        }

        impl #record {
            #(#setters)*
            #(#record_methods)*

            /// Writes the changed columns (with optimistic locking if the entity has a version column).
            pub async fn store(&mut self) -> ::rooq::Result<u64> { self.0.store().await }
            /// Writes the changed columns; the same as [`store`](Self::store).
            /// Returns 1, or 0 when nothing changed (no statement is sent).
            pub async fn save(&mut self) -> ::rooq::Result<u64> { self.0.store().await }
            /// Deletes the row (marks it deleted on `soft_delete` entities).
            pub async fn delete(&mut self) -> ::rooq::Result<u64> { self.0.delete().await }
            /// A real `DELETE`, also on `soft_delete` entities.
            pub async fn hard_delete(&mut self) -> ::rooq::Result<u64> { self.0.hard_delete().await }
            /// Restores a soft-deleted (or archived) row, with what its cascade deleted.
            pub async fn restore(&mut self) -> ::rooq::Result<u64> { self.0.restore().await }
            /// Reloads the row, discarding pending changes.
            pub async fn refresh(&mut self) -> ::rooq::Result<()> { self.0.refresh().await }
            /// Columns changed since the record was loaded or stored.
            pub fn changed_columns(&self) -> ::std::vec::Vec<&'static str> { self.0.changed_columns() }
            pub fn is_changed(&self, column: &str) -> bool { self.0.is_changed(column) }
            pub fn row(&self) -> &#me { self.0.row() }
            pub fn into_row(self) -> #me { self.0.into_row() }
            pub fn state(&self) -> &::rooq::RecordState<#me> { &self.0 }
        }

        #(#inverse_paths)*

        #view_check

        const _: () = {
            #registered_assert
            #(#fk_asserts)*
            #(#rel_asserts)*
            #(#const_asserts)*
        };
    })
}

trait SpanOf {
    fn span(&self) -> Span;
}
impl SpanOf for syn::Generics {
    fn span(&self) -> Span {
        self.params
            .first()
            .map(syn::spanned::Spanned::span)
            .unwrap_or_else(Span::call_site)
    }
}
