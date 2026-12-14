//! `#[derive(JsonFields)]`: the shape of a typed JSON document,
//! its typed paths (`COLUMN.fields().weight_g()`), and the `jsonb` column mapping.
//!
//! `serde` attributes are read so paths and shape checks use the keys `serde`
//! writes: `rename_all`, `rename`, `alias`, `default`, `flatten`, `skip`, and
//! `tag` on enums.

use heck::{
    ToKebabCase, ToLowerCamelCase, ToShoutyKebabCase, ToShoutySnakeCase, ToSnakeCase,
    ToUpperCamelCase,
};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Attribute, Data, DeriveInput, Fields, LitStr};

#[derive(Default)]
struct SerdeAttrs {
    rename_all: Option<String>,
    rename: Option<String>,
    aliases: Vec<String>,
    default: bool,
    flatten: bool,
    skip: bool,
    tag: Option<String>,
}

fn serde_attrs(attrs: &[Attribute]) -> syn::Result<SerdeAttrs> {
    let mut out = SerdeAttrs::default();
    for attr in attrs.iter().filter(|a| a.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            match key.as_str() {
                "rename_all" => {
                    if meta.input.peek(syn::Token![=]) {
                        out.rename_all = Some(meta.value()?.parse::<LitStr>()?.value());
                    } else {
                        meta.parse_nested_meta(|inner| {
                            let v = inner.value()?.parse::<LitStr>()?.value();
                            if inner.path.is_ident("serialize") {
                                out.rename_all = Some(v);
                            }
                            Ok(())
                        })?;
                    }
                }
                "rename" => {
                    if meta.input.peek(syn::Token![=]) {
                        out.rename = Some(meta.value()?.parse::<LitStr>()?.value());
                    } else {
                        meta.parse_nested_meta(|inner| {
                            let v = inner.value()?.parse::<LitStr>()?.value();
                            if inner.path.is_ident("serialize") {
                                out.rename = Some(v);
                            }
                            Ok(())
                        })?;
                    }
                }
                "alias" => out.aliases.push(meta.value()?.parse::<LitStr>()?.value()),
                "default" => {
                    out.default = true;
                    if meta.input.peek(syn::Token![=]) {
                        let _: LitStr = meta.value()?.parse()?;
                    }
                }
                "flatten" => out.flatten = true,
                "skip" | "skip_serializing" | "skip_deserializing" => out.skip = true,
                "tag" => out.tag = Some(meta.value()?.parse::<LitStr>()?.value()),
                _ => {
                    // Other serde options don't change the shape; consume their value.
                    if meta.input.peek(syn::Token![=]) {
                        let _: syn::Expr = meta.value()?.parse()?;
                    } else if meta.input.peek(syn::token::Paren) {
                        meta.parse_nested_meta(|inner| {
                            if inner.input.peek(syn::Token![=]) {
                                let _: syn::Expr = inner.value()?.parse()?;
                            }
                            Ok(())
                        })?;
                    }
                }
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn apply_case(name: &str, rule: Option<&str>, variant: bool) -> String {
    match rule {
        None => name.to_string(),
        Some("camelCase") => name.to_lower_camel_case(),
        Some("PascalCase") => name.to_upper_camel_case(),
        Some("snake_case") => name.to_snake_case(),
        Some("kebab-case") => name.to_kebab_case(),
        Some("SCREAMING_SNAKE_CASE") => name.to_shouty_snake_case(),
        Some("SCREAMING-KEBAB-CASE") => name.to_shouty_kebab_case(),
        Some("lowercase") => {
            if variant {
                name.to_ascii_lowercase()
            } else {
                name.replace('_', "").to_ascii_lowercase()
            }
        }
        Some("UPPERCASE") => name.to_ascii_uppercase(),
        Some(_) => name.to_string(),
    }
}

pub fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let vis = &input.vis;
    let rust_name = name.to_string();
    let container = serde_attrs(&input.attrs)?;
    let paths_ident = format_ident!("{}JsonPaths", name);
    let (impl_g, ty_g, where_g) = input.generics.split_for_impl();
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "#[derive(JsonFields)] doesn't support generic types",
        ));
    }

    let (shape_fields, tag, path_methods) = match &input.data {
        Data::Struct(s) => {
            let Fields::Named(named) = &s.fields else {
                return Err(syn::Error::new_spanned(
                    name,
                    "#[derive(JsonFields)] needs a struct with named fields",
                ));
            };
            let mut metas = Vec::new();
            let mut methods = Vec::new();
            for f in &named.named {
                let id = f.ident.as_ref().expect("named field");
                let sa = serde_attrs(&f.attrs)?;
                if sa.skip {
                    continue;
                }
                let ty = &f.ty;
                let rust = id.to_string();
                let key = sa
                    .rename
                    .clone()
                    .unwrap_or_else(|| apply_case(&rust, container.rename_all.as_deref(), false));
                let aliases = &sa.aliases;
                let has_default = sa.default;
                let flatten = sa.flatten;
                let key_lit = if flatten { String::new() } else { key.clone() };
                metas.push(quote! {
                    ::rooq::json::JsonFieldMeta {
                        rust: #rust,
                        key: #key_lit,
                        aliases: &[#(#aliases),*],
                        kind: <#ty as ::rooq::json::JsonType>::KIND,
                        cast: <#ty as ::rooq::json::JsonType>::CAST,
                        nullable: <#ty as ::rooq::json::JsonType>::NULLABLE,
                        required: !<#ty as ::rooq::json::JsonType>::NULLABLE && !#has_default && !#flatten,
                        nested: <#ty as ::rooq::json::JsonType>::shape,
                        flatten: #flatten,
                    }
                });
                let doc = format!("The `{key}` key (typed path).");
                if flatten {
                    let doc = "The flattened remainder: the dynamic API over the whole document.";
                    methods.push(quote! {
                        #[doc = #doc]
                        pub fn #id(&self) -> ::rooq::Field<::core::option::Option<::rooq::JsonValue>> {
                            self.0.json()
                        }
                    });
                } else {
                    methods.push(quote! {
                        #[doc = #doc]
                        pub fn #id(&self) -> <#ty as ::rooq::json::JsonType>::Path {
                            <#ty as ::rooq::json::JsonType>::path(self.0.child(#key))
                        }
                    });
                }
            }
            (metas, quote!(::core::option::Option::None), methods)
        }
        Data::Enum(e) => {
            let Some(tag) = &container.tag else {
                return Err(syn::Error::new_spanned(
                    name,
                    "#[derive(JsonFields)] on an enum needs #[serde(tag = \"…\")] (internally tagged)",
                ));
            };
            let mut tags = Vec::new();
            let mut methods = Vec::new();
            for v in &e.variants {
                let sa = serde_attrs(&v.attrs)?;
                if sa.skip {
                    continue;
                }
                let t = sa.rename.clone().unwrap_or_else(|| {
                    apply_case(&v.ident.to_string(), container.rename_all.as_deref(), true)
                });
                let is = format_ident!("is_{}", v.ident.to_string().to_snake_case());
                let doc = format!("`{tag} = '{t}'`: the document is a `{}`.", v.ident);
                methods.push(quote! {
                    #[doc = #doc]
                    pub fn #is(&self) -> ::rooq::Condition {
                        ::rooq::json::tag_condition(&self.0, #tag, #t)
                    }
                });
                tags.push(t);
            }
            let doc = format!("The `{tag}` key.");
            methods.push(quote! {
                #[doc = #doc]
                pub fn tag(&self) -> ::rooq::Field<::core::option::Option<::std::string::String>> {
                    self.0.child(#tag).text()
                }
            });
            (
                Vec::new(),
                quote!(::core::option::Option::Some((#tag, &[#(#tags),*]))),
                methods,
            )
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "#[derive(JsonFields)] needs a struct or an internally tagged enum",
            ));
        }
    };

    let paths_doc = format!("Typed JSON paths of [`{rust_name}`] (`COLUMN.fields()`).");
    Ok(quote! {
        #[doc = #paths_doc]
        #[derive(Clone)]
        #vis struct #paths_ident(::rooq::json::JsonNode);

        impl #paths_ident {
            #(#path_methods)*

            /// The node itself as a dynamic `jsonb` value.
            pub fn json(&self) -> ::rooq::Field<::core::option::Option<::rooq::JsonValue>> {
                self.0.json()
            }

            /// The key of this object exists in its parent.
            pub fn exists(&self) -> ::rooq::Condition {
                self.0.exists()
            }
        }

        impl #impl_g ::rooq::json::JsonType for #name #ty_g #where_g {
            const KIND: ::rooq::json::JsonKind = ::rooq::json::JsonKind::Object;
            type Path = #paths_ident;
            fn path(node: ::rooq::json::JsonNode) -> #paths_ident {
                #paths_ident(node)
            }
            fn shape() -> ::core::option::Option<&'static ::rooq::json::JsonShape> {
                ::core::option::Option::Some(<Self as ::rooq::json::JsonFields>::json_shape())
            }
        }

        impl #impl_g ::rooq::json::JsonFields for #name #ty_g #where_g {
            fn json_shape() -> &'static ::rooq::json::JsonShape {
                static SHAPE: ::rooq::json::JsonShape = ::rooq::json::JsonShape {
                    rust_name: #rust_name,
                    fields: &[#(#shape_fields),*],
                    tag: #tag,
                };
                &SHAPE
            }
        }

        impl #impl_g ::rooq::__private::ToSql for #name #ty_g #where_g {
            fn to_sql(
                &self,
                ty: &::rooq::__private::Type,
                out: &mut ::rooq::__private::BytesMut,
            ) -> ::core::result::Result<::rooq::__private::IsNull, ::std::boxed::Box<dyn ::std::error::Error + ::core::marker::Sync + ::core::marker::Send>> {
                ::rooq::__private::ToSql::to_sql(&::rooq::Json(self), ty, out)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                <::rooq::Json<::rooq::JsonValue> as ::rooq::__private::ToSql>::accepts(ty)
            }
            ::rooq::__private::to_sql_checked!();
        }

        impl<'__a> ::rooq::__private::FromSql<'__a> for #name {
            fn from_sql(
                ty: &::rooq::__private::Type,
                raw: &'__a [u8],
            ) -> ::core::result::Result<Self, ::std::boxed::Box<dyn ::std::error::Error + ::core::marker::Sync + ::core::marker::Send>> {
                <::rooq::Json<#name> as ::rooq::__private::FromSql>::from_sql(ty, raw).map(|j| j.0)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                <::rooq::Json<::rooq::JsonValue> as ::rooq::__private::FromSql>::accepts(ty)
            }
        }

        impl ::rooq::PgType for #name {
            type Base = #name;
            type FkKey = Self;
            fn from_fk_key(k: Self) -> Self {
                k
            }
            type Nullable = ::core::option::Option<#name>;
            type PathNullability<N: ::rooq::Nullability> = N;
            fn sql_type() -> ::rooq::SqlType {
                ::rooq::SqlType::new("jsonb")
            }
        }

        ::rooq::impl_value_expr!(#name);
    })
}
