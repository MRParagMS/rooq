//! `rooq::schema! { … }`.

use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, Ident, LitInt, LitStr, Path, Token, Type, Visibility, bracketed};

/// `(entity, column fields, row filter)` of a publication.
type PublicationTable = (Path, Vec<Ident>, Option<LitStr>);

/// `name(option = value, flag, …)`: one collation or sequence.
struct NamedOptions {
    name: Ident,
    options: Vec<(Ident, Option<syn::Lit>)>,
}

impl Parse for NamedOptions {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        let mut options = Vec::new();
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            while !content.is_empty() {
                let k: Ident = content.parse()?;
                let v = if content.peek(Token![=]) {
                    content.parse::<Token![=]>()?;
                    let neg = content.peek(Token![-]);
                    if neg {
                        content.parse::<Token![-]>()?;
                    }
                    let lit: syn::Lit = content.parse()?;
                    Some(match (neg, lit) {
                        (true, syn::Lit::Int(i)) => syn::Lit::Int(LitInt::new(&format!("-{}", i.base10_digits()), i.span())),
                        (true, other) => return Err(syn::Error::new(other.span(), "only integers can be negative")),
                        (false, l) => l,
                    })
                } else {
                    None
                };
                options.push((k, v));
                if !content.is_empty() {
                    content.parse::<Token![,]>()?;
                }
            }
        }
        Ok(NamedOptions { name, options })
    }
}

/// `Event in events_2026 for "VALUES FROM (…) TO (…)"`.
struct PartitionDecl {
    entity: Path,
    name: Ident,
    bound: LitStr,
}

impl Parse for PartitionDecl {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let entity: Path = input.parse()?;
        input.parse::<Token![in]>()?;
        let name: Ident = input.parse()?;
        input.parse::<Token![for]>()?;
        let bound: LitStr = input.parse()?;
        Ok(PartitionDecl { entity, name, bound })
    }
}

fn opt_lit_str(o: &NamedOptions, key: &str) -> syn::Result<Option<String>> {
    match o.options.iter().find(|(k, _)| k == key) {
        None => Ok(None),
        Some((_, Some(syn::Lit::Str(s)))) => Ok(Some(s.value())),
        Some((k, _)) => Err(syn::Error::new(k.span(), format!("{key} = \"…\" expected"))),
    }
}

fn opt_lit_int(o: &NamedOptions, key: &str) -> syn::Result<Option<i64>> {
    match o.options.iter().find(|(k, _)| k == key) {
        None => Ok(None),
        Some((_, Some(syn::Lit::Int(i)))) => Ok(Some(i.base10_parse()?)),
        Some((k, _)) => Err(syn::Error::new(k.span(), format!("{key} = <integer> expected"))),
    }
}

fn opt_bool(o: &NamedOptions, key: &str) -> syn::Result<Option<bool>> {
    match o.options.iter().find(|(k, _)| k == key) {
        None => Ok(None),
        Some((_, None)) => Ok(Some(true)),
        Some((_, Some(syn::Lit::Bool(b)))) => Ok(Some(b.value)),
        Some((k, _)) => Err(syn::Error::new(k.span(), format!("{key} or {key} = true/false expected"))),
    }
}

fn check_keys(o: &NamedOptions, allowed: &[&str], what: &str) -> syn::Result<()> {
    for (k, _) in &o.options {
        if !allowed.contains(&k.to_string().as_str()) {
            return Err(syn::Error::new(
                k.span(),
                format!("unknown {what} option `{k}` (expected {})", allowed.join(", ")),
            ));
        }
    }
    Ok(())
}

pub struct SchemaInput {
    attrs: Vec<Attribute>,
    vis: Visibility,
    name: Ident,
    pg_version: Option<(u32, proc_macro2::Span)>,
    schemas: Vec<LitStr>,
    extensions: Vec<LitStr>,
    types: Vec<Path>,
    entities: Vec<Path>,
    raw_sql: Vec<Expr>,
    tenancy: Option<(LitStr, Type, LitStr)>,
    /// `tenancy = schema_per_tenant(template = "…", prefix = "…")`.
    tenant_schemas: Option<(LitStr, LitStr)>,
    /// `tenancy = database_per_tenant`.
    database_per_tenant: bool,
    roles: Vec<(Ident, LitStr)>,
    outbox: bool,
    idempotency: bool,
    subject_keys: bool,
    /// `(name, [(entity, fields, row filter)])`.
    publications: Vec<(LitStr, Vec<PublicationTable>)>,
    collations: Vec<NamedOptions>,
    sequences: Vec<NamedOptions>,
    views: Vec<Path>,
    partitions: Vec<PartitionDecl>,
}

fn list<T: Parse>(input: ParseStream) -> syn::Result<Vec<T>> {
    let content;
    bracketed!(content in input);
    Ok(Punctuated::<T, Token![,]>::parse_terminated(&content)?
        .into_iter()
        .collect())
}

impl Parse for SchemaInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let vis: Visibility = input.parse()?;
        input.parse::<Token![struct]>()?;
        let name: Ident = input.parse()?;
        input.parse::<Token![;]>()?;
        let mut out = SchemaInput {
            attrs,
            vis,
            name,
            pg_version: None,
            schemas: Vec::new(),
            extensions: Vec::new(),
            types: Vec::new(),
            entities: Vec::new(),
            raw_sql: Vec::new(),
            tenancy: None,
            tenant_schemas: None,
            database_per_tenant: false,
            roles: Vec::new(),
            outbox: false,
            idempotency: false,
            subject_keys: false,
            publications: Vec::new(),
            collations: Vec::new(),
            sequences: Vec::new(),
            views: Vec::new(),
            partitions: Vec::new(),
        };
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            if input.peek(Token![=]) {
                input.parse::<Token![=]>()?;
            } else if !input.peek(syn::token::Brace) {
                return Err(input.error(format!("expected `=` after `{key}`")));
            }
            match key.to_string().as_str() {
                "tenancy" => {
                    let model: Ident = input.parse()?;
                    if model == "database_per_tenant" {
                        out.database_per_tenant = true;
                        if input.peek(syn::token::Paren) {
                            let content;
                            syn::parenthesized!(content in input);
                            if !content.is_empty() {
                                return Err(content.error("database_per_tenant takes no options"));
                            }
                        }
                        if !input.is_empty() {
                            input.parse::<Token![;]>()?;
                        }
                        continue;
                    }
                    if model == "schema_per_tenant" {
                        let content;
                        syn::parenthesized!(content in input);
                        let (mut template, mut prefix) = (None, None);
                        while !content.is_empty() {
                            let k: Ident = content.parse()?;
                            content.parse::<Token![=]>()?;
                            match k.to_string().as_str() {
                                "template" => template = Some(content.parse::<LitStr>()?),
                                "prefix" => prefix = Some(content.parse::<LitStr>()?),
                                other => {
                                    return Err(syn::Error::new(
                                        k.span(),
                                        format!("unknown schema_per_tenant option `{other}` (template, prefix)"),
                                    ));
                                }
                            }
                            if !content.is_empty() {
                                content.parse::<Token![,]>()?;
                            }
                        }
                        let template = template
                            .unwrap_or_else(|| LitStr::new("tenant_template", model.span()));
                        let prefix = prefix.unwrap_or_else(|| LitStr::new("tenant_", model.span()));
                        let ok = |s: &str| {
                            !s.is_empty()
                                && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                        };
                        if !ok(&template.value()) || !ok(&prefix.value()) {
                            return Err(syn::Error::new(
                                model.span(),
                                "schema_per_tenant: template and prefix must be lower-case identifiers",
                            ));
                        }
                        out.tenant_schemas = Some((template, prefix));
                        if !input.is_empty() {
                            input.parse::<Token![;]>()?;
                        }
                        continue;
                    }
                    if model != "shared" {
                        return Err(syn::Error::new(
                            model.span(),
                            "expected shared(…), schema_per_tenant(…) or database_per_tenant",
                        ));
                    }
                    let content;
                    syn::parenthesized!(content in input);
                    let (mut column, mut ty, mut setting) = (None, None, None);
                    while !content.is_empty() {
                        let k: Ident = content.parse()?;
                        content.parse::<Token![=]>()?;
                        match k.to_string().as_str() {
                            "column" => column = Some(content.parse::<LitStr>()?),
                            "ty" => ty = Some(content.parse::<Type>()?),
                            "setting" => setting = Some(content.parse::<LitStr>()?),
                            other => {
                                return Err(syn::Error::new(
                                    k.span(),
                                    format!(
                                        "unknown tenancy option `{other}` (column, ty, setting)"
                                    ),
                                ));
                            }
                        }
                        if !content.is_empty() {
                            content.parse::<Token![,]>()?;
                        }
                    }
                    let column = column.unwrap_or_else(|| LitStr::new("tenant_id", key.span()));
                    let setting =
                        setting.unwrap_or_else(|| LitStr::new("app.tenant_id", key.span()));
                    let ty = ty.ok_or_else(|| {
                        syn::Error::new(key.span(), "tenancy = shared(…) needs `ty = <Rust type>`")
                    })?;
                    out.tenancy = Some((column, ty, setting));
                }
                "roles" => {
                    let content;
                    syn::braced!(content in input);
                    while !content.is_empty() {
                        let k: Ident = content.parse()?;
                        if !["owner", "runtime", "readonly"].contains(&k.to_string().as_str()) {
                            return Err(syn::Error::new(
                                k.span(),
                                "expected owner, runtime or readonly",
                            ));
                        }
                        content.parse::<Token![=]>()?;
                        out.roles.push((k, content.parse()?));
                        if !content.is_empty() {
                            content.parse::<Token![,]>()?;
                        }
                    }
                }
                "outbox" => out.outbox = input.parse::<syn::LitBool>()?.value,
                "idempotency" => out.idempotency = input.parse::<syn::LitBool>()?.value,
                "subject_keys" => out.subject_keys = input.parse::<syn::LitBool>()?.value,
                "publications" => {
                    let content;
                    syn::braced!(content in input);
                    while !content.is_empty() {
                        let pname: Ident = content.parse()?;
                        content.parse::<Token![=]>()?;
                        let body;
                        syn::braced!(body in content);
                        let mut ents: Vec<Path> = Vec::new();
                        let mut cols: Vec<(Path, Vec<Ident>)> = Vec::new();
                        let mut filters: Vec<(Path, LitStr)> = Vec::new();
                        while !body.is_empty() {
                            let k: Ident = body.parse()?;
                            match k.to_string().as_str() {
                                "entities" => {
                                    body.parse::<Token![=]>()?;
                                    ents = list(&body)?;
                                }
                                "columns" | "where_" => {
                                    let target;
                                    syn::parenthesized!(target in body);
                                    let e: Path = target.parse()?;
                                    body.parse::<Token![=]>()?;
                                    if k == "columns" {
                                        cols.push((e, list(&body)?));
                                    } else {
                                        filters.push((e, body.parse()?));
                                    }
                                }
                                other => {
                                    return Err(syn::Error::new(
                                        k.span(),
                                        format!(
                                            "unknown publication key `{other}` (entities, columns(E), where_(E))"
                                        ),
                                    ));
                                }
                            }
                            if !body.is_empty() {
                                body.parse::<Token![,]>()?;
                            }
                        }
                        let key_of = |p: &Path| quote!(#p).to_string();
                        for p in cols
                            .iter()
                            .map(|(p, _)| p)
                            .chain(filters.iter().map(|(p, _)| p))
                        {
                            if !ents.iter().any(|e| key_of(e) == key_of(p)) {
                                return Err(syn::Error::new_spanned(
                                    p,
                                    "not listed in this publication's entities",
                                ));
                            }
                        }
                        let tables = ents
                            .into_iter()
                            .map(|e| {
                                let c = cols
                                    .iter()
                                    .find(|(p, _)| key_of(p) == key_of(&e))
                                    .map(|(_, c)| c.clone())
                                    .unwrap_or_default();
                                let f = filters
                                    .iter()
                                    .find(|(p, _)| key_of(p) == key_of(&e))
                                    .map(|(_, f)| f.clone());
                                (e, c, f)
                            })
                            .collect();
                        out.publications
                            .push((LitStr::new(&pname.to_string(), pname.span()), tables));
                        if !content.is_empty() {
                            content.parse::<Token![,]>()?;
                        }
                    }
                }
                "pg_version" => {
                    let lit: LitInt = input.parse()?;
                    let v: u32 = lit.base10_parse()?;
                    if !(14..=19).contains(&v) {
                        return Err(syn::Error::new(
                            lit.span(),
                            "Rooq supports pg_version 14 to 19",
                        ));
                    }
                    out.pg_version = Some((v, lit.span()));
                }
                "schemas" => out.schemas = list(input)?,
                "extensions" => out.extensions = list(input)?,
                "types" => out.types = list(input)?,
                "entities" => out.entities = list(input)?,
                "raw_sql" => out.raw_sql = list(input)?,
                "collations" => out.collations = list(input)?,
                "sequences" => out.sequences = list(input)?,
                "views" => out.views = list(input)?,
                "partitions" => out.partitions = list(input)?,
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown schema! key `{other}` (expected pg_version, schemas, extensions, collations, types, entities, views, sequences, partitions, raw_sql, tenancy, roles, publications, outbox, idempotency, subject_keys)"
                        ),
                    ));
                }
            }
            if input.peek(Token![;])
                || !matches!(key.to_string().as_str(), "roles" | "publications")
            {
                input.parse::<Token![;]>()?;
            }
        }
        Ok(out)
    }
}

pub fn expand(input: SchemaInput) -> syn::Result<TokenStream> {
    let SchemaInput {
        attrs,
        vis,
        name,
        pg_version,
        schemas,
        extensions,
        types,
        entities,
        raw_sql,
        tenancy,
        tenant_schemas,
        database_per_tenant,
        roles,
        outbox,
        idempotency,
        subject_keys,
        publications,
        collations,
        sequences,
        views,
        partitions,
    } = input;
    let mut collation_calls = Vec::new();
    for c in &collations {
        check_keys(c, &["provider", "locale", "deterministic", "schema"], "collation")?;
        let name = c.name.to_string();
        let provider = opt_lit_str(c, "provider")?.unwrap_or_else(|| "icu".into());
        if !["icu", "libc", "builtin"].contains(&provider.as_str()) {
            return Err(syn::Error::new(c.name.span(), "provider is icu, libc or builtin"));
        }
        let locale = opt_lit_str(c, "locale")?
            .ok_or_else(|| syn::Error::new(c.name.span(), "a collation needs locale = \"…\""))?;
        let det = opt_bool(c, "deterministic")?.unwrap_or(true);
        let schema = opt_lit_str(c, "schema")?.unwrap_or_else(|| "public".into());
        collation_calls.push(quote!(b.collation(#schema, #name, #provider, #locale, #det);));
    }
    let mut sequence_calls = Vec::new();
    for sq in &sequences {
        check_keys(sq, &["start", "increment", "min", "max", "cycle", "cache", "schema"], "sequence")?;
        let name = sq.name.to_string();
        let schema = opt_lit_str(sq, "schema")?.unwrap_or_else(|| "public".into());
        let increment = opt_lit_int(sq, "increment")?.unwrap_or(1);
        if increment == 0 {
            return Err(syn::Error::new(sq.name.span(), "increment can't be 0"));
        }
        let some = |v: Option<i64>| match v {
            Some(v) => quote!(::core::option::Option::Some(#v)),
            None => quote!(::core::option::Option::None),
        };
        let (start, min, max) = (
            some(opt_lit_int(sq, "start")?),
            some(opt_lit_int(sq, "min")?),
            some(opt_lit_int(sq, "max")?),
        );
        let cycle = opt_bool(sq, "cycle")?.unwrap_or(false);
        let cache = opt_lit_int(sq, "cache")?.unwrap_or(1);
        if cache < 1 {
            return Err(syn::Error::new(sq.name.span(), "cache is at least 1"));
        }
        sequence_calls.push(quote! {
            b.sequence({
                let mut s = ::rooq::schema::Sequence::new(#schema, #name);
                s.start = #start; s.increment = #increment; s.min = #min; s.max = #max;
                s.cycle = #cycle; s.cache = #cache;
                s
            });
        });
    }
    let partition_calls = partitions.iter().map(|p| {
        let (e, name, bound) = (&p.entity, p.name.to_string(), &p.bound);
        quote!(b.partition(<#e as ::rooq::Entity>::META, #name, #bound);)
    });
    // Views are registered like entities.
    let all_entities: Vec<&Path> = entities.iter().chain(views.iter()).collect();
    let tenancy_call = match &tenancy {
        Some((col, ty, setting)) => quote! {
            b.tenancy(#col, &::std::string::ToString::to_string(&<#ty as ::rooq::PgType>::sql_type()), #setting);
        },
        None => quote!(),
    };
    let tenant_setting = match &tenancy {
        Some((_, _, setting)) => quote!(::core::option::Option::Some(#setting)),
        None => quote!(::core::option::Option::None),
    };
    let tenant_schemas_const = match &tenant_schemas {
        Some((t, p)) => quote!(::core::option::Option::Some((#t, #p))),
        None => quote!(::core::option::Option::None),
    };
    let tenant_schema_call = match &tenant_schemas {
        Some((t, _)) => quote!(b.schema(#t);),
        None => quote!(),
    };
    let role = |which: &str| match roles.iter().find(|(k, _)| k == which) {
        Some((_, v)) => quote!(::core::option::Option::Some(#v)),
        None => quote!(::core::option::Option::None),
    };
    let (owner, runtime, readonly) = (role("owner"), role("runtime"), role("readonly"));
    let roles_call = if roles.is_empty() {
        quote!()
    } else {
        quote!(b.roles(#owner, #runtime, #readonly);)
    };
    let outbox_call = if outbox {
        quote!(b.outbox();)
    } else {
        quote!()
    };
    let subject_keys_call = if subject_keys {
        quote!(b.subject_keys();)
    } else {
        quote!()
    };
    let idempotency_call = if idempotency {
        quote!(b.idempotency();)
    } else {
        quote!()
    };
    let mut pub_calls = Vec::new();
    for (pname, tables) in &publications {
        pub_calls.push(quote!(b.publication(#pname);));
        for (e, cols, filter) in tables {
            let cols: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
            let filter = match filter {
                Some(f) => quote!(::core::option::Option::Some(#f)),
                None => quote!(::core::option::Option::None),
            };
            pub_calls.push(quote!(b.publication_table(#pname, <#e as ::rooq::Entity>::META, &[#(#cols),*], #filter);));
        }
    }
    let pg = pg_version
        .map(|(v, _)| v)
        .ok_or_else(|| syn::Error::new(name.span(), "schema! needs `pg_version = N;`"))?;
    let version_checks = all_entities.iter().map(|e| {
        let ename = quote!(#e).to_string().replace(' ', "");
        let msg = format!(
            "{ename} uses PostgreSQL features newer than {name}'s pg_version = {pg} (see Entity::MIN_PG_VERSION)"
        );
        quote! { assert!(<#e as ::rooq::Entity>::MIN_PG_VERSION <= #pg, #msg); }
    });
    Ok(quote! {
        #(#attrs)*
        #vis struct #name;

        impl ::rooq::SchemaDef for #name {
            const PG_VERSION: u32 = #pg;
            const TENANT_SETTING: ::core::option::Option<&'static str> = #tenant_setting;
            const RUNTIME_ROLE: ::core::option::Option<&'static str> = #runtime;
            const TENANT_SCHEMAS: ::core::option::Option<(&'static str, &'static str)> = #tenant_schemas_const;
            const DATABASE_PER_TENANT: bool = #database_per_tenant;
            fn model() -> ::rooq::schema::SchemaModel {
                let mut b = ::rooq::schema::ModelBuilder::new(#pg);
                #(b.schema(#schemas);)*
                #(b.extension(#extensions);)*
                #(#collation_calls)*
                #(b.custom_type(<#types as ::rooq::PgType>::custom_type());)*
                #tenancy_call
                #tenant_schema_call
                #roles_call
                #outbox_call
                #idempotency_call
                #subject_keys_call
                #(b.entity(<#entities as ::rooq::Entity>::META);)*
                #(b.view_entity(<#views as ::rooq::Entity>::META);)*
                #(#sequence_calls)*
                #(#partition_calls)*
                #(#pub_calls)*
                #(b.raw_sql(#raw_sql);)*
                b.build()
            }
            fn entities() -> ::std::vec::Vec<&'static ::rooq::EntityMeta> {
                ::std::vec![#(<#all_entities as ::rooq::Entity>::META),*]
            }
        }

        #(impl ::rooq::Registered for #all_entities {
            fn schema_entities() -> ::std::vec::Vec<&'static ::rooq::EntityMeta> {
                <#name as ::rooq::SchemaDef>::entities()
            }
        })*

        const _: () = { #(#version_checks)* };
    })
}
