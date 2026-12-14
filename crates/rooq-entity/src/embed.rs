//! `#[derive(Embeddable)]`, `#[derive(EntityKey)]` and the expansion of
//! entities with `embed` / `embedded_id` fields.
//!
//! A derive can't see the fields of another type, so an embeddable emits a
//! `macro_rules!` under its own name (macros live in their own namespace, so
//! `use model::Money;` imports both). An entity with embedded fields expands
//! to a call of that macro, which passes the field list to
//! `__embed_step!`; once every embeddable has answered,
//! `__entity_resolved!` generates the entity with the fields known. Field
//! types are named through `<Money as EmbedField<K>>::Ty`, so they resolve in
//! the embeddable's module.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{Attribute, Data, DataStruct, DeriveInput, Fields, Ident, Path, Token, Type, braced, bracketed, parenthesized};

use crate::attrs::{lit_str, parse_field_attrs};

/// The fields an embeddable passes back: `#[rooq(…)]` attributes and name.
pub struct Payload(pub Vec<(Vec<Attribute>, Ident)>);

impl Parse for Payload {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut out = Vec::new();
        while !input.is_empty() {
            let attrs = input.call(Attribute::parse_outer)?;
            let id: Ident = input.parse()?;
            input.parse::<Token![,]>()?;
            out.push((attrs, id));
        }
        Ok(Payload(out))
    }
}

pub fn derive_embeddable(input: DeriveInput, key: bool) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let what = if key { "EntityKey" } else { "Embeddable" };
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(&input.generics, format!("generic {what} types are not supported")));
    }
    let named = match &input.data {
        Data::Struct(DataStruct { fields: Fields::Named(n), .. }) => &n.named,
        _ => return Err(syn::Error::new(me.span(), format!("#[derive({what})] needs a struct with named fields"))),
    };
    let mut crate_path: Option<syn::LitStr> = None;
    for a in input.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("crate") {
                crate_path = Some(lit_str(&m)?);
                Ok(())
            } else {
                Err(m.error(format!("#[derive({what})] takes only crate = \"…\" at struct level")))
            }
        })?;
    }
    let mut impls = Vec::new();
    let mut payload = Vec::new();
    let mut names = Vec::new();
    let mut ids = Vec::new();
    let mut tys = Vec::new();
    for (k, f) in named.iter().enumerate() {
        let id = f.ident.clone().expect("named field");
        let ty = &f.ty;
        let a = parse_field_attrs(&f.attrs)?;
        let bad = [
            (a.primary_key, "primary_key (use #[derive(EntityKey)] and embedded_id)"),
            (a.identity.is_some(), "identity"),
            (a.generated.is_some(), "generated"),
            (a.default.is_some(), "default"),
            (a.version, "version / timestamp"),
            (a.relation.is_some(), "relations"),
            (a.embed.is_some(), "nested embed"),
            (a.numbered.is_some(), "numbered"),
            (a.skip, "skip"),
            (a.key_allocation.is_some(), "key_allocation"),
        ];
        if let Some((_, what_attr)) = bad.iter().find(|(b, _)| *b) {
            return Err(syn::Error::new(
                a.span.unwrap_or_else(|| id.span()),
                format!("`{what_attr}` isn't allowed on a field of an embeddable"),
            ));
        }
        impls.push(quote! {
            impl ::rooq::__private::EmbedField<#k> for #me { type Ty = #ty; }
        });
        let rooq_attrs: Vec<&Attribute> = f.attrs.iter().filter(|a| a.path().is_ident("rooq")).collect();
        payload.push(quote!(#(#rooq_attrs)* #id,));
        names.push(id.to_string());
        ids.push(id);
        tys.push(ty.clone());
    }
    let mac = format_ident!("__rooq_embed_{}", me);
    let key_impl = if key {
        let idx: Vec<syn::Index> = (0..ids.len()).map(syn::Index::from).collect();
        quote! {
            impl ::rooq::KeyValue for #me {
                fn key_values(&self) -> ::std::vec::Vec<&(dyn ::rooq::__private::ToSql + ::core::marker::Sync)> {
                    ::std::vec![#(&self.#ids),*]
                }
                fn key_binds(&self) -> ::std::vec::Vec<::rooq::__private::Bind> {
                    ::std::vec![#(::rooq::__private::Arc::new(::core::clone::Clone::clone(&self.#ids)) as ::rooq::__private::Bind),*]
                }
                type Parts = (#(#tys,)*);
                fn into_parts(self) -> (#(#tys,)*) { (#(self.#ids,)*) }
            }
            impl ::core::convert::From<(#(#tys,)*)> for #me {
                fn from(t: (#(#tys,)*)) -> Self { #me { #(#ids: t.#idx),* } }
            }
        }
    } else {
        quote!()
    };
    let out = quote! {
        #(#impls)*
        impl ::rooq::Embeddable for #me {
            const FIELDS: &'static [&'static str] = &[#(#names),*];
        }
        #key_impl
        #[doc(hidden)]
        #[allow(non_snake_case, unused_macros)]
        macro_rules! #mac {
            ($($rest:tt)*) => { ::rooq::__private::embed_step! { { #(#payload)* } $($rest)* } };
        }
        #[doc(hidden)]
        #[allow(unused_imports)]
        pub(crate) use #mac as #me;
    };
    Ok(match crate_path {
        Some(p) => crate::entity::rewrite_crate_lit(out, &p)?,
        None => out,
    })
}

/// `{ field: f; rest: [(g Path)…]; done: [(h { payload })…]; item: { … } }`.
struct State {
    field: Ident,
    rest: Vec<(Ident, Path)>,
    done: Vec<(Ident, TokenStream)>,
    item: TokenStream,
}

fn kw(input: ParseStream, name: &str) -> syn::Result<()> {
    let id: Ident = input.parse()?;
    if id != name {
        return Err(syn::Error::new(id.span(), format!("expected `{name}`")));
    }
    input.parse::<Token![:]>()?;
    Ok(())
}

fn parse_done(input: ParseStream) -> syn::Result<Vec<(Ident, TokenStream)>> {
    let list;
    bracketed!(list in input);
    let mut done = Vec::new();
    while !list.is_empty() {
        let entry;
        parenthesized!(entry in list);
        let id: Ident = entry.parse()?;
        let body;
        braced!(body in entry);
        done.push((id, body.parse()?));
    }
    Ok(done)
}

impl Parse for State {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let body;
        braced!(body in input);
        kw(&body, "field")?;
        let field: Ident = body.parse()?;
        body.parse::<Token![;]>()?;
        kw(&body, "rest")?;
        let list;
        bracketed!(list in body);
        let mut rest = Vec::new();
        while !list.is_empty() {
            let entry;
            parenthesized!(entry in list);
            rest.push((entry.parse()?, entry.parse()?));
        }
        body.parse::<Token![;]>()?;
        kw(&body, "done")?;
        let done = parse_done(&body)?;
        body.parse::<Token![;]>()?;
        kw(&body, "item")?;
        let item;
        braced!(item in body);
        Ok(State { field, rest, done, item: item.parse()? })
    }
}

fn render_done(done: &[(Ident, TokenStream)]) -> TokenStream {
    let entries = done.iter().map(|(id, body)| quote!((#id { #body })));
    quote!([#(#entries)*])
}

/// The first call of the chain, from `#[derive(Entity)]`.
pub fn chain_start(embeds: &[(Ident, Path)], item: &DeriveInput) -> TokenStream {
    let ((field, path), rest) = embeds.split_first().expect("at least one embed");
    let rest = rest.iter().map(|(f, p)| quote!((#f #p)));
    quote! {
        #path! { @rooq_embed { field: #field; rest: [#(#rest)*]; done: []; item: { #item } } }
    }
}

/// `__embed_step! { { payload } @rooq_embed { state } }`.
pub fn embed_step(input: TokenStream) -> syn::Result<TokenStream> {
    let parser = |input: ParseStream| -> syn::Result<(TokenStream, State)> {
        let payload;
        braced!(payload in input);
        let payload: TokenStream = payload.parse()?;
        input.parse::<Token![@]>()?;
        let tag: Ident = input.parse()?;
        if tag != "rooq_embed" {
            return Err(syn::Error::new(tag.span(), "expected @rooq_embed: this macro is called by #[derive(Entity)]"));
        }
        Ok((payload, input.parse()?))
    };
    let (payload, mut st) = syn::parse::Parser::parse2(parser, input)?;
    st.done.push((st.field.clone(), payload));
    let done = render_done(&st.done);
    let item = &st.item;
    let item_input: DeriveInput = syn::parse2(item.clone())?;
    let out = if st.rest.is_empty() {
        quote!(::rooq::__private::entity_resolved! { #done { #item } })
    } else {
        let (field, path) = st.rest.remove(0);
        let rest = st.rest.iter().map(|(f, p)| quote!((#f #p)));
        quote! {
            #path! { @rooq_embed { field: #field; rest: [#(#rest)*]; done: #done; item: { #item } } }
        }
    };
    crate::entity::apply_crate_path(&item_input, out)
}

/// `__entity_resolved! { [(field { payload })…] { item } }`.
pub fn entity_resolved(input: TokenStream) -> syn::Result<TokenStream> {
    let parser = |input: ParseStream| -> syn::Result<(Vec<(Ident, TokenStream)>, TokenStream)> {
        let done = parse_done(input)?;
        let item;
        braced!(item in input);
        Ok((done, item.parse()?))
    };
    let (done, item) = syn::parse::Parser::parse2(parser, input)?;
    let item: DeriveInput = syn::parse2(item)?;
    let mut map = Vec::new();
    for (id, body) in done {
        let Payload(fields) = syn::parse2(body)?;
        map.push((id, fields));
    }
    crate::entity::derive_resolved(item, map)
}

/// The embed fields of an entity, in order: (field, type path).
pub fn embed_fields(input: &DeriveInput) -> syn::Result<Vec<(Ident, Path)>> {
    let Data::Struct(DataStruct { fields: Fields::Named(n), .. }) = &input.data else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for f in &n.named {
        let a = parse_field_attrs(&f.attrs)?;
        if let Some(e) = &a.embed {
            let path = match &f.ty {
                Type::Path(p) if p.qself.is_none() && p.path.segments.iter().all(|s| s.arguments.is_none()) => {
                    p.path.clone()
                }
                _ => {
                    return Err(syn::Error::new(
                        e.span,
                        "an embedded field's type must be a plain path to a #[derive(Embeddable)] or #[derive(EntityKey)] struct (no Option or generics)",
                    ));
                }
            };
            out.push((f.ident.clone().expect("named"), path));
        }
    }
    Ok(out)
}
