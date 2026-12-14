//! `#[derive(AdvisoryLock)]` and `#[derive(DomainEvent)]`.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{DeriveInput, LitStr};

use crate::attrs::{lit_str, path_name};

pub fn derive_advisory_lock(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let mut key: Option<LitStr> = None;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
        attr.parse_nested_meta(|meta| match path_name(&meta).as_str() {
            "key" => {
                key = Some(lit_str(&meta)?);
                Ok(())
            }
            k => Err(meta.error(format!(
                "unknown AdvisoryLock attribute `{k}` (expected key)"
            ))),
        })?;
    }
    let (ig, tg, wc) = input.generics.split_for_impl();
    let body = match key {
        Some(k) => quote!(::std::string::ToString::to_string(#k)),
        None => {
            let name = me.to_string();
            quote!(::std::format!("{}::{}", ::core::module_path!(), #name))
        }
    };
    Ok(quote! {
        impl #ig ::rooq::AdvisoryLock for #me #tg #wc {
            fn lock_key(&self) -> ::std::string::String { #body }
        }
    })
}

pub fn derive_domain_event(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let (mut topic, mut key): (Option<LitStr>, Option<syn::Ident>) = (None, None);
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
        attr.parse_nested_meta(|meta| {
            match path_name(&meta).as_str() {
                "topic" => topic = Some(lit_str(&meta)?),
                "key" => key = Some(lit_str(&meta)?.parse()?),
                k => {
                    return Err(meta.error(format!(
                        "unknown DomainEvent attribute `{k}` (expected topic, key)"
                    )));
                }
            }
            Ok(())
        })?;
    }
    let topic = topic.ok_or_else(|| {
        syn::Error::new(
            me.span(),
            "#[derive(DomainEvent)] needs #[rooq(topic = \"…\")]",
        )
    })?;
    let key_fn = key.map(|k| {
        quote! {
            fn event_key(&self) -> ::core::option::Option<::std::string::String> {
                ::core::option::Option::Some(::std::string::ToString::to_string(&self.#k))
            }
        }
    });
    let (ig, tg, wc) = input.generics.split_for_impl();
    Ok(quote! {
        impl #ig ::rooq::DomainEvent for #me #tg #wc {
            const TOPIC: &'static str = #topic;
            #key_fn
        }
    })
}
