//! `#[derive(PgEnum)]`.

use heck::{ToKebabCase, ToLowerCamelCase, ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, LitStr};

fn rename(style: &str, name: &str, span: proc_macro2::Span) -> syn::Result<String> {
    Ok(match style {
        "snake_case" => name.to_snake_case(),
        "lowercase" => name.to_lowercase(),
        "UPPERCASE" => name.to_uppercase(),
        "SCREAMING_SNAKE_CASE" => name.to_shouty_snake_case(),
        "kebab-case" => name.to_kebab_case(),
        "camelCase" => name.to_lower_camel_case(),
        "PascalCase" => name.to_upper_camel_case(),
        "none" => name.to_string(),
        _ => {
            return Err(syn::Error::new(
                span,
                "expected snake_case, lowercase, UPPERCASE, SCREAMING_SNAKE_CASE, kebab-case, camelCase, PascalCase or none",
            ));
        }
    })
}

pub fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new(
            me.span(),
            "#[derive(PgEnum)] needs an enum with unit variants",
        ));
    };
    let mut name = me.to_string().to_snake_case();
    let mut schema = "public".to_string();
    let mut rename_all = "snake_case".to_string();
    let mut rename_all_span = me.span();
    let mut renamed_from: Option<String> = None;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                name = meta.value()?.parse::<LitStr>()?.value();
            } else if meta.path.is_ident("schema") {
                schema = meta.value()?.parse::<LitStr>()?.value();
            } else if meta.path.is_ident("rename_all") {
                let lit = meta.value()?.parse::<LitStr>()?;
                rename_all_span = lit.span();
                rename_all = lit.value();
            } else if meta.path.is_ident("renamed_from") {
                renamed_from = Some(meta.value()?.parse::<LitStr>()?.value());
            } else {
                return Err(meta.error(
                    "unknown PgEnum attribute (expected name, schema, rename_all, renamed_from)",
                ));
            }
            Ok(())
        })?;
    }

    let mut variants = Vec::new();
    let mut labels = Vec::new();
    let mut old_labels = Vec::new();
    let mut new_labels = Vec::new();
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                v,
                "PgEnum variants can't carry data",
            ));
        }
        let mut label = rename(&rename_all, &v.ident.to_string(), rename_all_span)?;
        let mut old: Option<String> = None;
        for attr in v.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    label = meta.value()?.parse::<LitStr>()?.value();
                } else if meta.path.is_ident("renamed_from") {
                    old = Some(meta.value()?.parse::<LitStr>()?.value());
                } else {
                    return Err(
                        meta.error("unknown variant attribute (expected rename, renamed_from)")
                    );
                }
                Ok(())
            })?;
        }
        if let Some(old) = old {
            old_labels.push(old);
            new_labels.push(label.clone());
        }
        if labels.contains(&label) {
            return Err(syn::Error::new_spanned(
                v,
                format!("duplicate enum label '{label}'"),
            ));
        }
        variants.push(&v.ident);
        labels.push(label);
    }
    let qualified = format!("{schema}.{name}");
    let renamed_from = match renamed_from {
        Some(s) => quote!(::core::option::Option::Some(#s)),
        None => quote!(::core::option::Option::None),
    };
    let unknown = format!("unknown {name} value: {{}}");

    Ok(quote! {
        impl ::rooq::__private::ToSql for #me {
            fn to_sql(
                &self,
                _ty: &::rooq::__private::Type,
                out: &mut ::rooq::__private::BytesMut,
            ) -> ::core::result::Result<::rooq::__private::IsNull, ::std::boxed::Box<dyn ::std::error::Error + ::core::marker::Sync + ::core::marker::Send>> {
                let label: &str = match self { #(#me::#variants => #labels,)* };
                out.extend_from_slice(label.as_bytes());
                ::core::result::Result::Ok(::rooq::__private::IsNull::No)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name
            }
            ::rooq::__private::to_sql_checked!();
        }

        impl<'a> ::rooq::__private::FromSql<'a> for #me {
            fn from_sql(
                _ty: &::rooq::__private::Type,
                raw: &'a [u8],
            ) -> ::core::result::Result<Self, ::std::boxed::Box<dyn ::std::error::Error + ::core::marker::Sync + ::core::marker::Send>> {
                match ::core::str::from_utf8(raw)? {
                    #(#labels => ::core::result::Result::Ok(#me::#variants),)*
                    other => ::core::result::Result::Err(::std::format!(#unknown, other).into()),
                }
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name
            }
        }

        impl ::rooq::PgType for #me {
            type Base = #me;
            type FkKey = Self;
            fn from_fk_key(k: Self) -> Self {
                k
            }
            type Nullable = ::core::option::Option<#me>;
            type PathNullability<N: ::rooq::Nullability> = N;
            const BUILT_IN: bool = false;
            fn sql_type() -> ::rooq::SqlType { ::rooq::SqlType::new(#qualified) }
            fn custom_type() -> ::core::option::Option<::rooq::CustomTypeMeta> {
                ::core::option::Option::Some(::rooq::CustomTypeMeta {
                    schema: #schema,
                    name: #name,
                    kind: ::rooq::CustomTypeKind::Enum {
                        labels: &[#(#labels),*],
                        renamed_labels: &[#((#old_labels, #new_labels)),*],
                        renamed_from: #renamed_from,
                    },
                    deps: ::rooq::__private::no_deps,
                })
            }
        }

        impl ::rooq::ArrayElement for #me {}
        ::rooq::impl_value_expr!(#me);
        ::rooq::impl_key_value!(#me);
    })
}
