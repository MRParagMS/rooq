//! Relation fields: `#[rooq(many_to_one | one_to_one | one_to_many |
//! many_to_many | element_collection)]` on `Rel<…>` fields.

use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::{GenericArgument, Ident, LitInt, LitStr, Path, PathArguments, Type};

use crate::attrs::FieldAttrs;

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct JoinTableDef {
    pub name: Option<String>,
    pub schema: Option<String>,
    pub join_column: Option<String>,
    pub inverse_join_column: Option<String>,
    /// `join_columns(org_id = "user_org_id", id = "user_id")`: owner key field → column.
    pub join_columns: Vec<(Ident, String)>,
    pub inverse_join_columns: Vec<(Ident, String)>,
    /// `shared(tenant_id)`: columns both keys contain, stored once.
    pub shared: Vec<String>,
    pub given: bool,
}

pub struct ThroughDef {
    pub junction: Path,
    pub from: Option<Ident>,
    pub to: Option<Ident>,
}

pub struct ExtraColumn {
    pub name: String,
    pub ty: Type,
    pub default: Option<String>,
}

pub enum RelKindDef {
    ManyToOne {
        join_columns: Vec<Ident>,
    },
    OneToOne {
        join_columns: Vec<Ident>,
        mapped_by: Option<Path>,
    },
    OneToMany {
        mapped_by: Option<Path>,
        join_table: Option<JoinTableDef>,
        order_column: Option<String>,
        orphan_removal: bool,
    },
    ManyToMany(Box<ManyToManyDef>),
    Elements(Box<ElementsDef>),
}

#[derive(Default)]
pub struct ManyToManyDef {
    pub join_table: JoinTableDef,
    pub mapped_by: Option<Path>,
    pub through: Option<ThroughDef>,
    pub ordered: Option<String>,
    pub columns: Vec<ExtraColumn>,
    pub no_reverse_index: bool,
    pub no_self_link: bool,
    pub on_delete: Option<String>,
    pub inverse_on_delete: Option<String>,
    pub deferrable: bool,
}

#[derive(Default)]
pub struct ElementsDef {
    pub table: Option<String>,
    pub schema: Option<String>,
    pub join_column: Option<String>,
    pub column: Option<String>,
    pub ordered: Option<String>,
    pub map_key: Option<(Option<String>, Option<u32>)>,
    pub len: Option<u32>,
}

pub struct RelDef {
    pub kind: RelKindDef,
    pub span: Span,
    pub fetch_always: bool,
    pub order_by: Option<String>,
    /// `strategy = "batch" | "subquery" | "join_aggregate"`.
    pub strategy: Option<String>,
    /// `map_key = Target::field` (many_to_many into a `BTreeMap`).
    pub map_key: Option<Path>,
}

fn lit_str(meta: &ParseNestedMeta) -> syn::Result<String> {
    Ok(meta.value()?.parse::<LitStr>()?.value())
}

fn key(meta: &ParseNestedMeta) -> String {
    meta.path
        .get_ident()
        .map(|i| i.to_string())
        .unwrap_or_default()
}

fn idents(meta: &ParseNestedMeta) -> syn::Result<Vec<Ident>> {
    let mut out = Vec::new();
    meta.parse_nested_meta(|inner| {
        out.push(
            inner
                .path
                .get_ident()
                .cloned()
                .ok_or_else(|| inner.error("expected a field name"))?,
        );
        Ok(())
    })?;
    Ok(out)
}

fn column_map(meta: &ParseNestedMeta) -> syn::Result<Vec<(Ident, String)>> {
    let mut out = Vec::new();
    meta.parse_nested_meta(|inner| {
        let id = inner
            .path
            .get_ident()
            .cloned()
            .ok_or_else(|| inner.error("expected `field = \"column\"`"))?;
        out.push((id, lit_str(&inner)?));
        Ok(())
    })?;
    Ok(out)
}

fn action(meta: &ParseNestedMeta) -> syn::Result<String> {
    let lit = meta.value()?.parse::<LitStr>()?;
    let v = lit.value().to_ascii_lowercase();
    match v.as_str() {
        "no action" | "restrict" | "cascade" | "set null" | "set default" => Ok(v),
        _ => Err(syn::Error::new(
            lit.span(),
            "expected \"no action\", \"restrict\", \"cascade\", \"set null\" or \"set default\"",
        )),
    }
}

fn parse_join_table(meta: &ParseNestedMeta) -> syn::Result<JoinTableDef> {
    let mut jt = JoinTableDef {
        given: true,
        ..Default::default()
    };
    meta.parse_nested_meta(|inner| {
        match key(&inner).as_str() {
            "name" => jt.name = Some(lit_str(&inner)?),
            "schema" => jt.schema = Some(lit_str(&inner)?),
            "join_column" => jt.join_column = Some(lit_str(&inner)?),
            "inverse_join_column" => jt.inverse_join_column = Some(lit_str(&inner)?),
            "join_columns" => jt.join_columns = column_map(&inner)?,
            "inverse_join_columns" => jt.inverse_join_columns = column_map(&inner)?,
            "shared" => {
                jt.shared = idents(&inner)?.iter().map(|i| i.to_string()).collect();
                if jt.shared.is_empty() {
                    return Err(inner.error("shared(…) names at least one column"));
                }
            }
            k => return Err(inner.error(format!("unknown join_table option `{k}`"))),
        }
        Ok(())
    })?;
    Ok(jt)
}

fn parse_fetch(meta: &ParseNestedMeta) -> syn::Result<bool> {
    let lit = meta.value()?.parse::<LitStr>()?;
    match lit.value().as_str() {
        "always" => Ok(true),
        "explicit" => Ok(false),
        _ => Err(syn::Error::new(
            lit.span(),
            "expected \"always\" or \"explicit\"",
        )),
    }
}

fn parse_strategy(meta: &ParseNestedMeta) -> syn::Result<String> {
    let lit = meta.value()?.parse::<LitStr>()?;
    match lit.value().as_str() {
        s @ ("batch" | "auto" | "subquery" | "join_aggregate") => Ok(s.to_string()),
        _ => Err(syn::Error::new(
            lit.span(),
            "expected \"batch\", \"subquery\" or \"join_aggregate\"",
        )),
    }
}

/// `ordered(column = "position")`
fn parse_ordered(meta: &ParseNestedMeta) -> syn::Result<String> {
    let mut col = None;
    meta.parse_nested_meta(|inner| {
        if inner.path.is_ident("column") {
            col = Some(lit_str(&inner)?);
            Ok(())
        } else {
            Err(inner.error("expected column = \"…\""))
        }
    })?;
    col.ok_or_else(|| meta.error("ordered(…) needs column = \"…\""))
}

/// Parses one relation attribute (`key` is its name).
pub fn parse(meta: &ParseNestedMeta, key_name: &str) -> syn::Result<RelDef> {
    let span = meta.path.span();
    let mut fetch_always = false;
    let mut order_by = None;
    let mut strategy = None;
    let mut map_key: Option<Path> = None;
    let has_list = meta.input.peek(syn::token::Paren);
    let kind = match key_name {
        "many_to_one" | "one_to_one" => {
            let mut join_columns = Vec::new();
            let mut mapped_by = None;
            if has_list {
                meta.parse_nested_meta(|inner| {
                    match key(&inner).as_str() {
                        "join_column" => join_columns = vec![inner.value()?.parse::<Ident>()?],
                        "join_columns" => join_columns = idents(&inner)?,
                        "mapped_by" if key_name == "one_to_one" => {
                            mapped_by = Some(inner.value()?.parse::<Path>()?)
                        }
                        "fetch" => fetch_always = parse_fetch(&inner)?,
                        "strategy" => strategy = Some(parse_strategy(&inner)?),
                        "optional" => {}
                        k => return Err(inner.error(format!("unknown {key_name} option `{k}`"))),
                    }
                    Ok(())
                })?;
            }
            if key_name == "many_to_one" {
                RelKindDef::ManyToOne { join_columns }
            } else {
                if mapped_by.is_some() && !join_columns.is_empty() {
                    return Err(meta.error("one_to_one takes join_column or mapped_by, not both"));
                }
                RelKindDef::OneToOne {
                    join_columns,
                    mapped_by,
                }
            }
        }
        "one_to_many" => {
            let (mut mapped_by, mut join_table, mut order_column, mut orphan_removal) =
                (None, None, None, false);
            meta.parse_nested_meta(|inner| {
                match key(&inner).as_str() {
                    "mapped_by" => mapped_by = Some(inner.value()?.parse::<Path>()?),
                    "join_table" => join_table = Some(parse_join_table(&inner)?),
                    "order_by" => order_by = Some(lit_str(&inner)?),
                    "order_column" => order_column = Some(lit_str(&inner)?),
                    "orphan_removal" => orphan_removal = true,
                    "fetch" => fetch_always = parse_fetch(&inner)?,
                    "strategy" => strategy = Some(parse_strategy(&inner)?),
                    k => return Err(inner.error(format!("unknown one_to_many option `{k}`"))),
                }
                Ok(())
            })?;
            if mapped_by.is_some() == join_table.is_some() {
                return Err(
                    meta.error("one_to_many needs mapped_by = Child::fk_field or join_table(…)")
                );
            }
            if join_table.is_some() && (orphan_removal || order_column.is_some()) {
                return Err(meta
                    .error("orphan_removal and order_column apply to one_to_many(mapped_by = …)"));
            }
            RelKindDef::OneToMany {
                mapped_by,
                join_table,
                order_column,
                orphan_removal,
            }
        }
        "many_to_many" => {
            let mut d = ManyToManyDef::default();
            if has_list {
                meta.parse_nested_meta(|inner| {
                    match key(&inner).as_str() {
                        "join_table" => d.join_table = parse_join_table(&inner)?,
                        "mapped_by" => d.mapped_by = Some(inner.value()?.parse::<Path>()?),
                        "through" => {
                            if inner.input.peek(syn::Token![=]) {
                                d.through = Some(ThroughDef { junction: inner.value()?.parse()?, from: None, to: None });
                            } else {
                                let content;
                                syn::parenthesized!(content in inner.input);
                                let junction: Path = content.parse()?;
                                let (mut from, mut to) = (None, None);
                                while content.peek(syn::Token![,]) {
                                    let _: syn::Token![,] = content.parse()?;
                                    if content.is_empty() {
                                        break;
                                    }
                                    let k: Ident = content.parse()?;
                                    let _: syn::Token![=] = content.parse()?;
                                    let v: Ident = content.parse()?;
                                    match k.to_string().as_str() {
                                        "from" => from = Some(v),
                                        "to" => to = Some(v),
                                        _ => return Err(syn::Error::new(k.span(), "expected `from` or `to`")),
                                    }
                                }
                                d.through = Some(ThroughDef { junction, from, to });
                            }
                        }
                        "order_by" => order_by = Some(lit_str(&inner)?),
                        "ordered" => d.ordered = Some(parse_ordered(&inner)?),
                        "column" => {
                            let (mut name, mut ty, mut default) = (None, None, None);
                            inner.parse_nested_meta(|c| {
                                match key(&c).as_str() {
                                    "name" => name = Some(lit_str(&c)?),
                                    "ty" => ty = Some(c.value()?.parse::<Type>()?),
                                    "default" => default = Some(lit_str(&c)?),
                                    k => return Err(c.error(format!("unknown column option `{k}`"))),
                                }
                                Ok(())
                            })?;
                            let name = name.ok_or_else(|| inner.error("column(…) needs name = \"…\""))?;
                            let ty = ty.ok_or_else(|| inner.error("column(…) needs ty = Type"))?;
                            if default.is_none() {
                                return Err(inner.error("extra join-table columns are filled by the database and need default = \"…\"; columns your code writes need `through`"));
                            }
                            d.columns.push(ExtraColumn { name, ty, default });
                        }
                        "no_reverse_index" => d.no_reverse_index = true,
                        "no_self_link" => d.no_self_link = true,
                        "on_delete" => d.on_delete = Some(action(&inner)?),
                        "inverse_on_delete" => d.inverse_on_delete = Some(action(&inner)?),
                        "deferrable" => d.deferrable = true,
                        "fetch" => fetch_always = parse_fetch(&inner)?,
                        "strategy" => strategy = Some(parse_strategy(&inner)?),
                        "map_key" => map_key = Some(inner.value()?.parse::<Path>()?),
                        k => return Err(inner.error(format!("unknown many_to_many option `{k}`"))),
                    }
                    Ok(())
                })?;
            }
            let exclusive = [
                d.mapped_by.is_some(),
                d.through.is_some(),
                d.join_table.given,
            ]
            .iter()
            .filter(|b| **b)
            .count();
            if exclusive > 1 {
                if d.mapped_by.is_some() && d.join_table.given {
                    return Err(meta.error("only the owning side declares the join table: remove join_table(…) or mapped_by"));
                }
                return Err(
                    meta.error("many_to_many takes one of join_table(…), mapped_by or through")
                );
            }
            RelKindDef::ManyToMany(Box::new(d))
        }
        "element_collection" => {
            let mut d = ElementsDef::default();
            if has_list {
                meta.parse_nested_meta(|inner| {
                    match key(&inner).as_str() {
                        "table" => d.table = Some(lit_str(&inner)?),
                        "schema" => d.schema = Some(lit_str(&inner)?),
                        "join_column" => d.join_column = Some(lit_str(&inner)?),
                        "column" => d.column = Some(lit_str(&inner)?),
                        "ordered" => d.ordered = Some(parse_ordered(&inner)?),
                        "len" => d.len = Some(inner.value()?.parse::<LitInt>()?.base10_parse()?),
                        "map_key" => {
                            let (mut col, mut len) = (None, None);
                            if inner.input.peek(syn::token::Paren) {
                                inner.parse_nested_meta(|c| {
                                    match key(&c).as_str() {
                                        "column" => col = Some(lit_str(&c)?),
                                        "len" => {
                                            len =
                                                Some(c.value()?.parse::<LitInt>()?.base10_parse()?)
                                        }
                                        k => {
                                            return Err(
                                                c.error(format!("unknown map_key option `{k}`"))
                                            );
                                        }
                                    }
                                    Ok(())
                                })?;
                            }
                            d.map_key = Some((col, len));
                        }
                        "fetch" => fetch_always = parse_fetch(&inner)?,
                        k => {
                            return Err(
                                inner.error(format!("unknown element_collection option `{k}`"))
                            );
                        }
                    }
                    Ok(())
                })?;
            }
            RelKindDef::Elements(Box::new(d))
        }
        _ => unreachable!(),
    };
    if map_key.is_some() {
        if let RelKindDef::ManyToMany(d) = &kind {
            if d.mapped_by.is_some() {
                return Err(meta.error("map_key goes on the owning side; the mapped_by side is Rel<Vec<…>>"));
            }
        }
    }
    Ok(RelDef {
        kind,
        span,
        fetch_always,
        order_by,
        strategy,
        map_key,
    })
}

// ---------------------------------------------------------------------------
// Rel<T> shapes
// ---------------------------------------------------------------------------

fn generic_args(ty: &Type, name: &str) -> Option<Vec<Type>> {
    let Type::Path(p) = ty else { return None };
    let last = p.path.segments.last()?;
    if last.ident != name {
        return None;
    }
    let PathArguments::AngleBracketed(a) = &last.arguments else {
        return None;
    };
    Some(
        a.args
            .iter()
            .filter_map(|g| {
                if let GenericArgument::Type(t) = g {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .collect(),
    )
}

/// `Rel<X>` → `X`.
pub fn rel_inner(ty: &Type) -> Option<Type> {
    generic_args(ty, "Rel").and_then(|mut v| if v.len() == 1 { v.pop() } else { None })
}

#[allow(clippy::large_enum_variant)]
pub enum Card {
    One(Type),
    Optional(Type),
    Many(Type),
    Map(Type, Type),
}

pub fn cardinality(inner: &Type) -> Card {
    if let Some(mut v) = generic_args(inner, "Option") {
        if v.len() == 1 {
            return Card::Optional(v.remove(0));
        }
    }
    if let Some(mut v) = generic_args(inner, "Vec") {
        if v.len() == 1 {
            return Card::Many(v.remove(0));
        }
    }
    if let Some(mut v) = generic_args(inner, "BTreeMap") {
        if v.len() == 2 {
            let val = v.remove(1);
            return Card::Map(v.remove(0), val);
        }
    }
    Card::One(inner.clone())
}

fn last_ident(ty: &Type) -> Option<Ident> {
    match ty {
        Type::Path(p) => p.path.segments.last().map(|s| s.ident.clone()),
        _ => None,
    }
}

fn type_path(ty: &Type) -> Option<Path> {
    match ty {
        Type::Path(p) if p.qself.is_none() => Some(p.path.clone()),
        _ => None,
    }
}

/// `crate::m::Author` → `crate::m::AuthorTable`.
fn table_type_of(path: &Path) -> Path {
    let mut p = path.clone();
    if let Some(last) = p.segments.last_mut() {
        last.ident = format_ident!("{}Table", last.ident);
        last.arguments = PathArguments::None;
    }
    p
}

/// `crate::m::Role` → `crate::m::__rooq_Role_field` (column type aliases).
fn field_alias(path: &Path, field: &Ident) -> Path {
    let mut p = path.clone();
    if let Some(last) = p.segments.last_mut() {
        last.ident = format_ident!("__rooq_{}_{}", last.ident, field);
        last.arguments = PathArguments::None;
    }
    p
}

/// `mapped_by = Book::author_id` → (`Book`, `author_id`).
fn split_mapped_by(p: &Path) -> syn::Result<(Path, Ident)> {
    if p.segments.len() < 2 {
        return Err(syn::Error::new(p.span(), "expected Entity::field"));
    }
    let mut prefix = p.clone();
    let last = prefix.segments.pop().expect("segment").into_value().ident;
    // Remove the trailing `::` left by `pop`.
    let segs: syn::punctuated::Punctuated<syn::PathSegment, syn::Token![::]> =
        prefix.segments.into_iter().collect();
    prefix.segments = segs;
    Ok((prefix, last))
}

// ---------------------------------------------------------------------------
// Code generation
// ---------------------------------------------------------------------------

/// What the entity derive knows about one column field.
pub struct ColumnInfo<'a> {
    pub ident: &'a Ident,
    /// The value's path in the row and in `NewX` (`total.amount` for embedded columns).
    pub access: TokenStream,
    pub ty: &'a Type,
    pub column: String,
    pub index: usize,
    pub attrs: &'a FieldAttrs,
    /// Covered by a single-column unique constraint or the (single) primary key.
    pub unique: bool,
    /// Whether the field is part of `NewX`.
    pub insertable: bool,
}

pub struct Owner<'a> {
    pub me: &'a Ident,
    pub vis: &'a syn::Visibility,
    pub table: &'a str,
    pub schema: &'a str,
    pub columns: Vec<ColumnInfo<'a>>,
    pub pk: Vec<usize>,
    /// Entity-level FKs: (columns, target).
    pub entity_fks: Vec<(Vec<String>, Path)>,
}

#[derive(Default)]
pub struct RelOut {
    pub items: Vec<TokenStream>,
    pub table_methods: Vec<TokenStream>,
    pub record_methods: Vec<TokenStream>,
    pub new_methods: Vec<TokenStream>,
    pub from_row_inits: Vec<TokenStream>,
    pub carry: Vec<TokenStream>,
    pub eager: Vec<TokenStream>,
    pub join_tables: Vec<TokenStream>,
    pub relation_refs: Vec<TokenStream>,
    pub asserts: Vec<TokenStream>,
    /// To-one relations the builder can set: (relation field, target entity,
    /// FK fields), when every FK field is a plain `NewX` field.
    pub builder_to_one: Vec<(Ident, Type, Vec<Ident>)>,
    /// Collection relations `ctx.insert(…).link(…)` accepts: (relation
    /// field, target entity).
    pub builder_links: Vec<(Ident, Type)>,
}

fn err<T>(span: Span, msg: impl std::fmt::Display) -> syn::Result<T> {
    Err(syn::Error::new(span, msg))
}

fn opt_str(v: &Option<String>) -> TokenStream {
    match v {
        Some(s) => quote!(::core::option::Option::Some(#s)),
        None => quote!(::core::option::Option::None),
    }
}

fn is_self(ty: &Type, me: &Ident) -> bool {
    last_ident(ty).is_some_and(|i| i == *me || i == "Self")
}

/// Resolves `Self` to the entity.
fn resolve(ty: &Type, me: &Ident) -> Type {
    if last_ident(ty).is_some_and(|i| i == "Self") {
        syn::parse_quote!(#me)
    } else {
        ty.clone()
    }
}

pub fn generate(
    owner: &Owner,
    field: &Ident,
    field_ty: &Type,
    def: &RelDef,
    out: &mut RelOut,
) -> syn::Result<()> {
    let me = owner.me;
    let span = def.span;
    let Some(inner) = rel_inner(field_ty) else {
        return err(field_ty.span(), "relation fields have type Rel<…>");
    };
    let card = cardinality(&inner);
    let rel_name = format!("{me}::{field}");
    let static_ident = format_ident!(
        "__ROOQ_REL_{}_{}",
        me.to_string().to_shouty_snake_case(),
        field.to_string().to_shouty_snake_case()
    );
    let owner_fn =
        quote!({ fn __o() -> &'static ::rooq::EntityMeta { <#me as ::rooq::Entity>::META } __o });
    let order_by = opt_str(&def.order_by);
    let strategy = match def.strategy.as_deref() {
        Some("batch") => quote!(::rooq::LoadStrategy::Batch),
        Some("subquery") => quote!(::rooq::LoadStrategy::Subquery),
        Some("join_aggregate") => quote!(::rooq::LoadStrategy::JoinAggregate),
        _ => quote!(::rooq::LoadStrategy::Auto),
    };
    if def.strategy.is_some() && matches!(def.kind, RelKindDef::Elements(_)) {
        return err(def.span, "element collections load in one statement; `strategy` doesn't apply");
    }
    let map_key = match (&def.map_key, &card) {
        (Some(mk), Card::Map(k, t)) => {
            let item = resolve(t, me);
            let key_field = &mk.segments.last().expect("path").ident;
            let ty_path = {
                let mut p = mk.clone();
                p.segments.pop();
                p.segments.pop_punct();
                p
            };
            if ty_path.segments.is_empty() {
                return err(mk.span(), "map_key is `Target::field`");
            }
            out.asserts.push(quote! {
                let _: fn(&#ty_path) -> &#item = |e| e;
                let _: fn(&#item) -> #k = |e| ::core::clone::Clone::clone(&e.#key_field);
            });
            quote!(::core::option::Option::Some({
                fn __k(e: &dyn ::core::any::Any) -> ::std::boxed::Box<dyn ::core::any::Any + ::core::marker::Send> {
                    let e = e.downcast_ref::<#item>().expect("map_key: target type");
                    ::std::boxed::Box::new(::core::clone::Clone::clone(&e.#key_field))
                }
                __k as ::rooq::MapKeyFn
            }))
        }
        (Some(mk), _) => return err(mk.span(), "map_key needs a Rel<BTreeMap<K, Target>> field"),
        (None, _) => quote!(::core::option::Option::None),
    };
    let load = quote!(strategy: #strategy, map_key: #map_key,);
    let target_fn: TokenStream;
    let kind: TokenStream;
    let mut is_element = false;
    let mut handle: Option<TokenStream> = None;
    // The target of a link collection (many-to-many or one-to-many).
    let mut link_item: Option<Type> = None;

    out.from_row_inits
        .push(quote!(#field: ::rooq::Rel::not_loaded(#rel_name)));
    out.carry
        .push(quote!(new.#field = ::core::mem::take(&mut old.#field);));

    let item_of = |card: &Card| -> syn::Result<Type> {
        match card {
            Card::One(t) | Card::Optional(t) | Card::Many(t) => Ok(resolve(t, me)),
            Card::Map(_, t) if def.map_key.is_some() => Ok(resolve(t, me)),
            Card::Map(..) => err(
                field_ty.span(),
                "Rel<BTreeMap<…>> needs element_collection, or many_to_many(…, map_key = Target::field)",
            ),
        }
    };

    match &def.kind {
        RelKindDef::ManyToOne { join_columns }
        | RelKindDef::OneToOne {
            join_columns,
            mapped_by: None,
        } => {
            let one_to_one = matches!(def.kind, RelKindDef::OneToOne { .. });
            if matches!(card, Card::Many(_)) {
                return err(
                    field_ty.span(),
                    "a to-one relation is Rel<Entity> or Rel<Option<Entity>>; use one_to_many for Rel<Vec<…>>",
                );
            }
            let item = item_of(&card)?;
            let item_ident = last_ident(&item).expect("entity type");
            let join: Vec<&ColumnInfo> = if join_columns.is_empty() {
                let guess = format_ident!("{}_id", field);
                match owner.columns.iter().find(|c| *c.ident == guess) {
                    Some(c) => vec![c],
                    None => {
                        return err(
                            span,
                            format!(
                                "name the FK field: {}(join_column = …)",
                                if one_to_one {
                                    "one_to_one"
                                } else {
                                    "many_to_one"
                                }
                            ),
                        );
                    }
                }
            } else {
                join_columns
                    .iter()
                    .map(|j| {
                        owner.columns.iter().find(|c| c.ident == j).ok_or_else(|| {
                            syn::Error::new(j.span(), format!("no field `{j}` on {me}"))
                        })
                    })
                    .collect::<syn::Result<_>>()?
            };
            // The join columns must be a foreign key to the target.
            let names: Vec<String> = join.iter().map(|c| c.column.clone()).collect();
            let fk_ok = if join.len() == 1 {
                join[0].attrs.reference.as_ref().is_some_and(|r| {
                    r.target.segments.last().is_some_and(|s| {
                        s.ident == item_ident || (s.ident == "Self" && item_ident == *me)
                    })
                })
            } else {
                false
            } || owner.entity_fks.iter().any(|(cols, t)| {
                *cols == names
                    && t.segments
                        .last()
                        .is_some_and(|s| s.ident == item_ident || s.ident == "Self")
            });
            if !fk_ok {
                return err(
                    span,
                    format!(
                        "join column(s) {} must be a foreign key to {item_ident} (`references = {item_ident}` or foreign_key(…))",
                        names.join(", ")
                    ),
                );
            }
            if one_to_one && !(join.len() == 1 && join[0].unique) {
                return err(
                    span,
                    "one_to_one(join_column = …) needs a unique or primary-key column; a non-unique join column is many-to-one",
                );
            }
            let refs: Vec<String> = if join.len() == 1 {
                join[0]
                    .attrs
                    .reference
                    .as_ref()
                    .and_then(|r| r.ref_column.clone())
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            kind = quote!(::rooq::RelKind::ToOne { fk_columns: &[#(#names),*], ref_columns: &[#(#refs),*] });
            target_fn = quote!({ fn __t() -> &'static ::rooq::EntityMeta { <#item as ::rooq::Entity>::META } __t });
            let first_ty = join[0].ty;
            let msg = format!(
                "Rel cardinality of `{field}` must match the join column `{}`: Rel<Option<{item_ident}>> for a nullable FK, Rel<{item_ident}> for NOT NULL",
                join[0].column
            );
            out.asserts.push(quote! { assert!(::rooq::__private::rel_optional::<#inner>() == <#first_ty as ::rooq::PgType>::NULLABLE, #msg); });
            // A path named after the relation, unless the FK column already
            // gives one (composite FKs and renamed relations have none).
            let path_name = field.to_string();
            if !column_path_exists(owner, &path_name) {
                let nn = quote!(<#first_ty as ::rooq::PgType>::PathNullability<N>);
                out.table_methods.push(quote! {
                    /// To-one path for the relation (implicit join).
                    pub fn #field(&self) -> <#item as ::rooq::Entity>::TableOf<#nn> {
                        ::rooq::dsl::to_one_path_via::<#item, #nn>(
                            self.__source, #path_name, #me::#field.meta(),
                            <#first_ty as ::rooq::PgType>::NULLABLE,
                        )
                    }
                });
            }

            // Relation setters on the record and on NewX.
            let set = format_ident!("set_{}", field);
            let parts: Vec<Ident> = (0..join.len()).map(|i| format_ident!("__p{}", i)).collect();
            let assigns_rec: Vec<TokenStream> = join
                .iter()
                .zip(&parts)
                .map(|(c, p)| {
                    let (id, idx) = (&c.access, c.index);
                    quote! { self.0.row_mut().#id = ::rooq::__private::FromKey::from_key(#p); self.0.mark(#idx); }
                })
                .collect();
            let doc = format!(
                "Points `{field}` at `r` (sets {}); a loaded `{field}` is reset.",
                names.join(", ")
            );
            out.record_methods.push(quote! {
                #[doc = #doc]
                pub fn #set(&mut self, r: impl ::core::convert::Into<::rooq::Ref<#item>>) -> &mut Self {
                    let (#(#parts,)*) = ::rooq::KeyValue::into_parts(::rooq::Ref::<#item>::into_key(r.into()));
                    #(#assigns_rec)*
                    self.0.row_mut().#field.reset();
                    self
                }
            });
            if matches!(card, Card::Optional(_)) {
                let clear = format_ident!("clear_{}", field);
                let nulls: Vec<TokenStream> = join
                    .iter()
                    .map(|c| {
                        let (id, idx) = (&c.access, c.index);
                        quote! { self.0.row_mut().#id = ::core::option::Option::None; self.0.mark(#idx); }
                    })
                    .collect();
                out.record_methods.push(quote! {
                    /// Clears the reference (sets the FK to NULL).
                    pub fn #clear(&mut self) -> &mut Self {
                        #(#nulls)*
                        self.0.row_mut().#field.reset();
                        self
                    }
                });
            }
            if join.iter().all(|c| c.insertable) {
                if join.iter().all(|c| c.access.to_string() == c.ident.to_string()) {
                    out.builder_to_one.push((
                        field.clone(),
                        item.clone(),
                        join.iter().map(|c| c.ident.clone()).collect(),
                    ));
                }
                let assigns_new: Vec<TokenStream> = join
                    .iter()
                    .zip(&parts)
                    .map(|(c, p)| {
                        let id = &c.access;
                        quote! { self.#id = ::rooq::__private::FromKey::from_key(#p); }
                    })
                    .collect();
                out.new_methods.push(quote! {
                    #[doc = #doc]
                    pub fn #field(mut self, r: impl ::core::convert::Into<::rooq::Ref<#item>>) -> Self {
                        let (#(#parts,)*) = ::rooq::KeyValue::into_parts(::rooq::Ref::<#item>::into_key(r.into()));
                        #(#assigns_new)*
                        self
                    }
                });
            }
            out.items.push(relation_const(
                owner,
                field,
                &static_ident,
                &inner,
                quote!(::rooq::RelationRef),
                owner_fn,
                target_fn,
                kind,
                order_by,
                &rel_name,
                false,
                load.clone(),
            ));
            out.relation_refs.push(quote!(&#static_ident));
            if def.fetch_always {
                out.eager.push(quote!(::std::sync::Arc::new(#me::#field)));
            }
            return Ok(());
        }
        RelKindDef::OneToOne {
            mapped_by: Some(mb),
            ..
        } => {
            let Card::Optional(t) = &card else {
                return err(
                    field_ty.span(),
                    "the inverse side of a one-to-one is always Rel<Option<…>>: PostgreSQL can't require every row to have one",
                );
            };
            let item = resolve(t, me);
            let (prefix, fk_field) = split_mapped_by(mb)?;
            let fk_name = fk_field.to_string();
            kind = quote!(::rooq::RelKind::ToMany { child_fields: &[#fk_name], parent_columns: &[], orphan_removal: false, order_column: ::core::option::Option::None });
            target_fn = quote!({ fn __t() -> &'static ::rooq::EntityMeta { <#item as ::rooq::Entity>::META } __t });
            out.asserts.push(quote! { ::rooq::__private::assert_mapped_by::<#prefix, #me, _>(|c: &#prefix| &c.#fk_field); });
            let path_name = field.to_string();
            out.table_methods.push(quote! {
                /// To-one path to the inverse side (nullable).
                pub fn #field(&self) -> <#item as ::rooq::Entity>::TableOf<::rooq::Nullable> {
                    ::rooq::dsl::to_one_path_rel::<#item, ::rooq::Nullable>(self.__source, #path_name, #me::#field.meta())
                }
            });
        }
        RelKindDef::OneToMany {
            mapped_by: Some(mb),
            order_column,
            orphan_removal,
            ..
        } => {
            let Card::Many(t) = &card else {
                return err(field_ty.span(), "one_to_many fields are Rel<Vec<…>>");
            };
            let item = resolve(t, me);
            let (prefix, fk_field) = split_mapped_by(mb)?;
            let fk_name = fk_field.to_string();
            let oc = opt_str(order_column);
            kind = quote!(::rooq::RelKind::ToMany { child_fields: &[#fk_name], parent_columns: &[], orphan_removal: #orphan_removal, order_column: #oc });
            let item_path = type_path(&item).expect("entity path");
            let child_table = table_type_of(&item_path);
            many_path(owner, field, quote!(#child_table), out);
            target_fn = quote!({ fn __t() -> &'static ::rooq::EntityMeta { <#item as ::rooq::Entity>::META } __t });
            out.asserts.push(quote! { ::rooq::__private::assert_mapped_by::<#prefix, #me, _>(|c: &#prefix| &c.#fk_field); });
            if !orphan_removal {
                let msg = format!(
                    "removing a child needs SET NULL: enable `orphan_removal` on `{field}` or make `{fk_name}` an Option"
                );
                out.asserts.push(quote! { assert!(::rooq::__private::field_nullable::<#prefix, _>(|c: &#prefix| &c.#fk_field), #msg); });
            }
            handle = Some(quote!(::rooq::LinkHandle<'_, #item>));
            link_item = Some(item.clone());
        }
        RelKindDef::OneToMany {
            join_table: Some(jt),
            ..
        } => {
            let Card::Many(t) = &card else {
                return err(field_ty.span(), "one_to_many fields are Rel<Vec<…>>");
            };
            let item = resolve(t, me);
            let d = ManyToManyDef {
                join_table: JoinTableDef {
                    given: jt.given,
                    name: jt.name.clone(),
                    schema: jt.schema.clone(),
                    join_column: jt.join_column.clone(),
                    inverse_join_column: jt.inverse_join_column.clone(),
                    join_columns: jt.join_columns.clone(),
                    inverse_join_columns: jt.inverse_join_columns.clone(),
                    shared: jt.shared.clone(),
                },
                ..Default::default()
            };
            let (k, t_fn) = managed_join(owner, field, &item, &d, true, out)?;
            kind = k;
            target_fn = t_fn;
            handle = Some(quote!(::rooq::LinkHandle<'_, #item>));
            link_item = Some(item.clone());
            join_path(owner, field, &item, out);
        }
        RelKindDef::OneToMany { .. } => unreachable!("validated while parsing"),
        RelKindDef::ManyToMany(d) => {
            let item = match &card {
                Card::Many(t) => resolve(t, me),
                Card::Map(_, t) if def.map_key.is_some() => resolve(t, me),
                _ => {
                    return err(
                        field_ty.span(),
                        "many_to_many fields are Rel<Vec<…>> (or Rel<BTreeMap<K, …>> with map_key)",
                    );
                }
            };
            target_fn = quote!({ fn __t() -> &'static ::rooq::EntityMeta { <#item as ::rooq::Entity>::META } __t });
            if let Some(mb) = &d.mapped_by {
                let (prefix, rel) = split_mapped_by(mb)?;
                kind = quote!(::rooq::RelKind::Inverse(#prefix::#rel.meta()));
                out.items.push(quote! {
                    // `mapped_by` must mirror the owner: `User::roles: Rel<Vec<Role>>` ↔ `Role::users: Rel<Vec<User>>`.
                    const _: ::rooq::RelationRef<#prefix, ::std::vec::Vec<#me>> = #prefix::#rel;
                });
            } else if let Some(th) = &d.through {
                let junction = &th.junction;
                let from = opt_str(&th.from.as_ref().map(|i| i.to_string()));
                let to = opt_str(&th.to.as_ref().map(|i| i.to_string()));
                kind = quote!(::rooq::RelKind::Through {
                    junction: { fn __j() -> &'static ::rooq::EntityMeta { <#junction as ::rooq::Entity>::META } __j },
                    from_field: #from, to_field: #to });
                if let Some(f) = &th.from {
                    out.asserts.push(quote! { ::rooq::__private::assert_mapped_by::<#junction, #me, _>(|c: &#junction| &c.#f); });
                }
                if let Some(f) = &th.to {
                    out.asserts.push(quote! { ::rooq::__private::assert_mapped_by::<#junction, #item, _>(|c: &#junction| &c.#f); });
                }
            } else {
                let (k, _) = managed_join(owner, field, &item, d, false, out)?;
                kind = k;
            }
            handle = Some(quote!(::rooq::LinkHandle<'_, #item>));
            link_item = Some(item.clone());
            join_path(owner, field, &item, out);
        }
        RelKindDef::Elements(d) => {
            is_element = true;
            let (k, t_fn, h) = elements(owner, field, &card, d, out)?;
            kind = k;
            target_fn = t_fn;
            handle = Some(h);
        }
    }

    if let Some(item) = link_item {
        out.builder_links.push((field.clone(), item));
    }
    if let Some(h) = handle {
        let doc =
            format!("Changes to `{field}`, written by the next `store()` (only the difference).");
        let ctor = if is_element {
            quote!(<#h>::new)
        } else {
            quote!(::rooq::LinkHandle::new)
        };
        out.record_methods.push(quote! {
            #[doc = #doc]
            pub fn #field(&mut self) -> #h {
                #ctor(self.0.links_mut(#me::#field.meta()))
            }
        });
    }
    let ref_ty = if is_element {
        quote!(::rooq::ElementRef)
    } else {
        quote!(::rooq::RelationRef)
    };
    out.items.push(relation_const(
        owner,
        field,
        &static_ident,
        &inner,
        ref_ty,
        owner_fn,
        target_fn,
        kind,
        order_by,
        &rel_name,
        is_element,
        load,
    ));
    out.relation_refs.push(quote!(&#static_ident));
    if def.fetch_always {
        out.eager.push(quote!(::std::sync::Arc::new(#me::#field)));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn relation_const(
    owner: &Owner,
    field: &Ident,
    static_ident: &Ident,
    inner: &Type,
    ref_ty: TokenStream,
    owner_fn: TokenStream,
    target_fn: TokenStream,
    kind: TokenStream,
    order_by: TokenStream,
    rel_name: &str,
    _element: bool,
    load: TokenStream,
) -> TokenStream {
    let (me, vis) = (owner.me, owner.vis);
    let doc = format!(
        "Relation constant for `{field}` (for `.load(…)`, link operations and `mapped_by`)."
    );
    quote! {
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        static #static_ident: ::rooq::RelationMeta = ::rooq::RelationMeta {
            name: #rel_name,
            owner: #owner_fn,
            target: #target_fn,
            kind: #kind,
            order_by: #order_by,
            #load
        };
        impl #me {
            #[doc = #doc]
            #[allow(non_upper_case_globals)]
            #vis const #field: #ref_ty<#me, #inner> = #ref_ty::new(&#static_ident, |p: &mut #me| &mut p.#field, |p: &#me| &p.#field);
        }
    }
}

/// Whether a column's `references` already generates a to-one path named
/// `name` (`author_id` → `author()`): relation paths then keep that one.
fn column_path_exists(owner: &Owner, name: &str) -> bool {
    owner.columns.iter().any(|c| {
        c.attrs.reference.as_ref().is_some_and(|r| {
            r.path.clone().unwrap_or_else(|| {
                c.column
                    .strip_suffix("_id")
                    .unwrap_or(&c.column)
                    .to_string()
            }) == name
        })
    })
}

/// `AUTHOR.books()`: a to-many path for `one_to_many(mapped_by = …)` or an
/// element collection; a semi-join or an implicit `LEFT JOIN`.
fn many_path(owner: &Owner, field: &Ident, target_table: TokenStream, out: &mut RelOut) {
    let me = owner.me;
    let name = field.to_string();
    if column_path_exists(owner, &name) {
        return;
    }
    out.table_methods.push(quote! {
        /// To-many path: `exists`/`none` for semi-joins, or use it as a table
        /// for an implicit `LEFT JOIN` (one row per child).
        pub fn #field(&self) -> ::rooq::ManyPath<#target_table> {
            ::rooq::ManyPath::from_rel(self.__source, #name, #me::#field.meta())
        }
    });
}

/// `USERS.roles()`: a to-many path through the join table.
fn join_path(owner: &Owner, field: &Ident, item: &Type, out: &mut RelOut) {
    let me = owner.me;
    if column_path_exists(owner, &field.to_string()) {
        return;
    }
    let item_path = type_path(item).expect("entity path");
    let target_table = table_type_of(&item_path);
    let name = field.to_string();
    out.table_methods.push(quote! {
        /// To-many path through the join table: `exists`/`none` for semi-joins,
        /// or use it as a table for an implicit `LEFT JOIN` of the target.
        pub fn #field(&self) -> ::rooq::JoinPath<#target_table> {
            ::rooq::JoinPath::new(self.__source, #name, #me::#field.meta())
        }
    });
}

/// Generates the hidden entity for a managed join table and returns the
/// relation kind and target function.
fn managed_join(
    owner: &Owner,
    field: &Ident,
    item: &Type,
    d: &ManyToManyDef,
    unique_far: bool,
    out: &mut RelOut,
) -> syn::Result<(TokenStream, TokenStream)> {
    let me = owner.me;
    let jt = &d.join_table;
    let span = field.span();
    let self_ref = is_self(item, me);
    if self_ref && jt.join_column.is_none() && jt.join_columns.is_empty() {
        return err(
            span,
            "a self-referential join table needs explicit names: join_table(join_column = \"…\", inverse_join_column = \"…\"); the defaults would both be the same column",
        );
    }
    if owner.pk.is_empty() {
        return err(span, format!("{me} needs a primary key for a join table"));
    }
    let table = jt
        .name
        .clone()
        .unwrap_or_else(|| format!("{}_{}", owner.table, field));
    let schema = jt
        .schema
        .clone()
        .unwrap_or_else(|| owner.schema.to_string());
    let owner_snake = me.to_string().to_snake_case();
    let item_ident = last_ident(item).expect("entity");
    let item_path = type_path(item).expect("entity path");
    let target_snake = item_ident.to_string().to_snake_case();

    // Near side: one column per owner key field.
    let mut near: Vec<(Ident, String, TokenStream)> = Vec::new();
    for &i in &owner.pk {
        let c = &owner.columns[i];
        let col = if let Some((_, n)) = jt.join_columns.iter().find(|(f, _)| f == c.ident) {
            n.clone()
        } else if jt.shared.contains(&c.column) {
            c.column.clone()
        } else if owner.pk.len() == 1 {
            jt.join_column
                .clone()
                .unwrap_or_else(|| format!("{owner_snake}_{}", c.column))
        } else {
            format!("{owner_snake}_{}", c.column)
        };
        let ty = c.ty;
        near.push((format_ident!("{}", col), col, quote!(#ty)));
    }
    // Far side: the target key.
    let mut far: Vec<(Ident, String, TokenStream)> = Vec::new();
    if jt.inverse_join_columns.is_empty() {
        let col = jt
            .inverse_join_column
            .clone()
            .unwrap_or_else(|| format!("{target_snake}_id"));
        far.push((
            format_ident!("{}", col),
            col,
            quote!(<#item as ::rooq::Entity>::Key),
        ));
    } else {
        for (f, col) in &jt.inverse_join_columns {
            let alias = field_alias(&item_path, f);
            far.push((format_ident!("{}", col), col.clone(), quote!(#alias)));
        }
    }
    if !jt.shared.is_empty() && jt.inverse_join_columns.is_empty() {
        return err(
            span,
            "shared(…) joins composite keys: list the target's key with inverse_join_columns(field = \"column\", …), naming the shared column the same on both sides",
        );
    }
    for sc in &jt.shared {
        let in_near = near.iter().any(|(_, n, _)| n == sc);
        let in_far = far.iter().any(|(_, f, _)| f == sc);
        if !(in_near && in_far) {
            return err(
                span,
                format!("shared({sc}): `{sc}` must be a join-table column of both the owner's key and the target's key"),
            );
        }
    }
    if near
        .iter()
        .any(|(_, n, _)| !jt.shared.contains(n) && far.iter().any(|(_, f, _)| f == n))
    {
        return err(
            span,
            "join table columns collide; name them with join_column / inverse_join_column, or declare the column shared(…)",
        );
    }

    let struct_ident = format_ident!("{}Row", table.to_upper_camel_case());
    let table_type = format_ident!("{}Link", table.to_upper_camel_case());
    let const_name = table.to_shouty_snake_case();
    let tt_str = table_type.to_string();
    let near_ids: Vec<&Ident> = near.iter().map(|(i, _, _)| i).collect();
    let far_ids: Vec<&Ident> = far.iter().map(|(i, _, _)| i).collect();
    let near_cols: Vec<&String> = near.iter().map(|(_, c, _)| c).collect();
    let far_cols: Vec<&String> = far.iter().map(|(_, c, _)| c).collect();
    let pos_ident = d.ordered.as_ref().map(|p| format_ident!("{}", p));
    // Shared columns appear once: in the near key position.
    let far_only: Vec<&Ident> = far
        .iter()
        .filter(|(_, c, _)| !jt.shared.contains(c))
        .map(|(i, _, _)| i)
        .collect();
    let pk_ids: Vec<&Ident> = match &pos_ident {
        Some(p) => near_ids.iter().copied().chain(std::iter::once(p)).collect(),
        None => near_ids.iter().copied().chain(far_only.iter().copied()).collect(),
    };
    let on_delete = d.on_delete.clone().unwrap_or_else(|| "cascade".into());
    let inv_on_delete = d
        .inverse_on_delete
        .clone()
        .unwrap_or_else(|| "cascade".into());
    let deferrable = if d.deferrable {
        quote!(, deferrable, initially_deferred)
    } else {
        quote!()
    };
    let mut attrs = vec![
        quote!(#[rooq(table = #table, schema = #schema, link_table, const_name = #const_name, table_type = #tt_str)]),
        quote!(#[rooq(primary_key(#(#pk_ids),*))]),
        quote!(#[rooq(foreign_key(columns(#(#near_ids),*), references = #me, on_delete = #on_delete #deferrable))]),
        quote!(#[rooq(foreign_key(columns(#(#far_ids),*), references = #item, on_delete = #inv_on_delete #deferrable))]),
    ];
    if !d.no_reverse_index && pos_ident.is_none() && !unique_far {
        attrs.push(quote!(#[rooq(index(columns(#(#far_ids),*)))]));
    }
    if pos_ident.is_some() && !d.no_reverse_index {
        attrs.push(quote!(#[rooq(index(columns(#(#far_ids),*)))]));
    }
    if unique_far {
        attrs.push(quote!(#[rooq(unique(columns(#(#far_ids),*)))]));
    }
    if d.no_self_link {
        let a = near_cols
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let b = far_cols
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if near.len() == 1 {
            format!("{a} <> {b}")
        } else {
            format!("({a}) <> ({b})")
        };
        let name = format!("{table}_no_self_link");
        attrs.push(quote!(#[rooq(check(name = #name, sql = #sql))]));
    }
    // A tenant_scoped owner's join table is tenant-scoped too: it gets
    // the tenant column (unless a key already has it), RLS and composite FKs.
    let tenant = owner.columns.iter().find(|c| c.attrs.features.tenant);
    let tenant_in_key = tenant.is_some_and(|tc| {
        near.iter().chain(far.iter()).any(|(_, c, _)| *c == tc.column)
    });
    if tenant.is_some() {
        attrs.push(quote!(#[rooq(tenant_scoped)]));
    }
    let tenant_field: Vec<TokenStream> = match tenant {
        Some(tc) if !tenant_in_key => {
            let id = format_ident!("{}", tc.column);
            let ty = tc.ty;
            vec![quote!(#[rooq(tenant)] pub #id: #ty)]
        }
        _ => Vec::new(),
    };
    let tenant_col = tenant.filter(|_| tenant_in_key).map(|tc| tc.column.clone());
    let near_fields = near.iter().map(|(i, c, t)| {
        if tenant_col.as_deref() == Some(c.as_str()) {
            quote!(#[rooq(tenant)] pub #i: #t)
        } else {
            quote!(pub #i: #t)
        }
    });
    let far_fields = far
        .iter()
        .filter(|(_, c, _)| !jt.shared.contains(c))
        .map(|(i, c, t)| {
            let near_has = near.iter().any(|(_, n, _)| n == c);
            if tenant_col.as_deref() == Some(c.as_str()) && !near_has {
                quote!(#[rooq(tenant)] pub #i: #t)
            } else {
                quote!(pub #i: #t)
            }
        });
    let pos_field = pos_ident.iter().map(|p| quote!(pub #p: i32));
    let extra_fields = d.columns.iter().map(|c| {
        let id = format_ident!("{}", c.name);
        let ty = &c.ty;
        let def = c.default.clone().unwrap_or_default();
        quote!(#[rooq(default = #def)] pub #id: #ty)
    });
    let vis = owner.vis;
    let doc =
        format!("Row of the join table `{schema}.{table}`, managed by `{me}::{field}`.");
    out.items.push(quote! {
        #[doc = #doc]
        #[derive(::rooq::Entity, Debug, Clone)]
        #(#attrs)*
        #vis struct #struct_ident {
            #(#tenant_field,)*
            #(#near_fields,)*
            #(#far_fields,)*
            #(#pos_field,)*
            #(#extra_fields,)*
        }
    });
    let jfn = quote!({ fn __j() -> &'static ::rooq::EntityMeta { <#struct_ident as ::rooq::Entity>::META } __j });
    out.join_tables.push(jfn.clone());
    let pos = opt_str(&d.ordered);
    // `USERS.roles_link()`: a direct path to the join table.
    let link_fn = format_ident!("{}_link", field);
    let link_name = format!("{field}_link");
    let owner_pk: Vec<&String> = owner.pk.iter().map(|&i| &owner.columns[i].column).collect();
    out.table_methods.push(quote! {
        /// Direct to-many path to the join table rows.
        pub fn #link_fn(&self) -> ::rooq::ManyPath<#table_type> {
            ::rooq::ManyPath::new(::rooq::Table::source(self), #link_name, &[#(#near_cols),*], &[#(#owner_pk),*])
        }
    });
    let target_fn =
        quote!({ fn __t() -> &'static ::rooq::EntityMeta { <#item as ::rooq::Entity>::META } __t });
    Ok((
        quote!(::rooq::RelKind::Join { table: #jfn, near: &[#(#near_cols),*], far: &[#(#far_cols),*], position: #pos }),
        target_fn,
    ))
}

/// Element collections: a hidden entity for the collection table.
fn elements(
    owner: &Owner,
    field: &Ident,
    card: &Card,
    d: &ElementsDef,
    out: &mut RelOut,
) -> syn::Result<(TokenStream, TokenStream, TokenStream)> {
    let me = owner.me;
    let span = field.span();
    if owner.pk.is_empty() {
        return err(
            span,
            format!("{me} needs a primary key for an element collection"),
        );
    }
    let (key_ty, value_ty) = match card {
        Card::Many(v) => (None, v.clone()),
        Card::Map(k, v) => (Some(k.clone()), v.clone()),
        _ => {
            return err(
                span,
                "element collections are Rel<Vec<V>> or Rel<BTreeMap<K, V>>",
            );
        }
    };
    if key_ty.is_some() != d.map_key.is_some() {
        return err(
            span,
            "Rel<BTreeMap<…>> element collections need map_key(…), and map_key needs a BTreeMap",
        );
    }
    if key_ty.is_some() && d.ordered.is_some() {
        return err(
            span,
            "a map collection is keyed; `ordered` applies to Rel<Vec<…>>",
        );
    }
    let table = d
        .table
        .clone()
        .unwrap_or_else(|| format!("{}_{}", owner.table, field));
    let schema = d.schema.clone().unwrap_or_else(|| owner.schema.to_string());
    let owner_snake = me.to_string().to_snake_case();
    let mut owner_cols: Vec<(Ident, String, &Type)> = Vec::new();
    for &i in &owner.pk {
        let c = &owner.columns[i];
        let col = if owner.pk.len() == 1 {
            d.join_column
                .clone()
                .unwrap_or_else(|| format!("{owner_snake}_{}", c.column))
        } else {
            format!("{owner_snake}_{}", c.column)
        };
        owner_cols.push((format_ident!("{}", col), col, c.ty));
    }
    let value_col = d.column.clone().unwrap_or_else(|| field.to_string());
    let value_ident = format_ident!("{}", value_col);
    let key_col = d
        .map_key
        .as_ref()
        .map(|(c, _)| c.clone().unwrap_or_else(|| "key".into()));
    let key_ident = key_col.as_ref().map(|c| format_ident!("{}", c));
    let pos_ident = d.ordered.as_ref().map(|p| format_ident!("{}", p));
    let owner_ids: Vec<&Ident> = owner_cols.iter().map(|(i, _, _)| i).collect();
    let pk_ids: Vec<&Ident> = owner_ids
        .iter()
        .copied()
        .chain(pos_ident.iter().chain(key_ident.iter()))
        .chain(if pos_ident.is_none() && key_ident.is_none() {
            Some(&value_ident)
        } else {
            None
        })
        .collect();
    let struct_ident = format_ident!("{}Row", table.to_upper_camel_case());
    let const_name = table.to_shouty_snake_case();
    let tt = format!("{}Table", table.to_upper_camel_case());
    let owner_fields = owner_cols.iter().map(|(i, _, t)| quote!(pub #i: #t));
    let pos_field = pos_ident.iter().map(|p| quote!(pub #p: i32));
    let key_field = key_ident.iter().map(|k| {
        let kt = key_ty.as_ref().expect("map key type");
        match d.map_key.as_ref().and_then(|(_, l)| *l) {
            Some(n) => quote!(#[rooq(len = #n)] pub #k: #kt),
            None => quote!(pub #k: #kt),
        }
    });
    let value_field = match d.len {
        Some(n) => quote!(#[rooq(len = #n)] pub #value_ident: #value_ty),
        None => quote!(pub #value_ident: #value_ty),
    };
    let vis = owner.vis;
    let doc = format!(
        "Row of the element collection table `{schema}.{table}`, managed by `{me}::{field}`."
    );
    out.items.push(quote! {
        #[doc = #doc]
        #[derive(::rooq::Entity, Debug, Clone)]
        #[rooq(table = #table, schema = #schema, link_table, const_name = #const_name, table_type = #tt)]
        #[rooq(primary_key(#(#pk_ids),*))]
        #[rooq(foreign_key(columns(#(#owner_ids),*), references = #me, on_delete = "cascade"))]
        #vis struct #struct_ident {
            #(#owner_fields,)*
            #(#pos_field,)*
            #(#key_field,)*
            #value_field,
        }
    });
    let jfn = quote!({ fn __j() -> &'static ::rooq::EntityMeta { <#struct_ident as ::rooq::Entity>::META } __j });
    out.join_tables.push(jfn.clone());
    let tt_ident = format_ident!("{}", tt);
    many_path(owner, field, quote!(#tt_ident), out);
    let ocols: Vec<&String> = owner_cols.iter().map(|(_, c, _)| c).collect();
    let kc = opt_str(&key_col);
    let pos = opt_str(&d.ordered);
    let kind = quote!(::rooq::RelKind::Elements { owner_columns: &[#(#ocols),*], value_column: #value_col, key_column: #kc, position: #pos });
    let handle = match &key_ty {
        Some(k) => quote!(::rooq::MapHandle<'_, #k, #value_ty>),
        None => quote!(::rooq::ElementHandle<'_, #value_ty>),
    };
    Ok((kind, jfn, handle))
}

/// `#[doc(hidden)] pub type __rooq_Role_id = i64;` for every column field, so
/// other entities' macros can name a column's type.
pub fn field_aliases(me: &Ident, vis: &syn::Visibility, cols: &[ColumnInfo]) -> Vec<TokenStream> {
    cols.iter()
        .map(|c| {
            let alias = format_ident!("__rooq_{}_{}", me, c.ident);
            let ty = c.ty;
            quote! {
                #[doc(hidden)]
                #[allow(non_camel_case_types)]
                #vis type #alias = #ty;
            }
        })
        .collect()
}
