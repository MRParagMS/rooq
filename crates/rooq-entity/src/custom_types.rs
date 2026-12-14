//! `#[derive(PgComposite)]`, `#[derive(PgDomain)]`, `#[derive(PgRange)]`.

use heck::ToSnakeCase;
use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Data, DataStruct, DeriveInput, Fields, LitStr, Type};

const BOX_ERR: &str =
    "::std::boxed::Box<dyn ::std::error::Error + ::core::marker::Sync + ::core::marker::Send>";

fn box_err() -> TokenStream {
    BOX_ERR.parse().unwrap()
}

struct TypeAttrs {
    name: String,
    schema: String,
    base: Option<String>,
    not_null: bool,
    default: Option<String>,
    collate: Option<String>,
    checks: Vec<String>,
    subtype: Option<String>,
    multirange: Option<String>,
}

fn parse_type_attrs(input: &DeriveInput, allowed: &[&str]) -> syn::Result<TypeAttrs> {
    let mut out = TypeAttrs {
        name: input.ident.to_string().to_snake_case(),
        schema: "public".into(),
        base: None,
        not_null: false,
        default: None,
        collate: None,
        checks: Vec::new(),
        subtype: None,
        multirange: None,
    };
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
        attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            if !allowed.contains(&key.as_str()) {
                return Err(meta.error(format!(
                    "unknown attribute (expected {})",
                    allowed.join(", ")
                )));
            }
            let s = || -> syn::Result<String> { Ok(meta.value()?.parse::<LitStr>()?.value()) };
            match key.as_str() {
                "name" => out.name = s()?,
                "schema" => out.schema = s()?,
                "base" => out.base = Some(s()?),
                "not_null" => out.not_null = true,
                "default" => out.default = Some(s()?),
                "collate" => out.collate = Some(s()?),
                "check" => out.checks.push(s()?),
                "subtype" => out.subtype = Some(s()?),
                "multirange" => out.multirange = Some(s()?),
                _ => unreachable!(),
            }
            Ok(())
        })?;
    }
    Ok(out)
}

fn opt(v: &Option<String>) -> TokenStream {
    match v {
        Some(s) => quote!(::core::option::Option::Some(#s)),
        None => quote!(::core::option::Option::None),
    }
}

/// The single field of a tuple newtype.
fn newtype_field(input: &DeriveInput, what: &str) -> syn::Result<Type> {
    match &input.data {
        Data::Struct(DataStruct {
            fields: Fields::Unnamed(f),
            ..
        }) if f.unnamed.len() == 1 => Ok(f.unnamed[0].ty.clone()),
        _ => Err(syn::Error::new(
            input.ident.span(),
            format!("#[derive({what})] needs a newtype struct: `struct X(pub Inner);`"),
        )),
    }
}

fn common(
    me: &syn::Ident,
    qualified: &str,
    custom: TokenStream,
    extra_consts: TokenStream,
) -> TokenStream {
    quote! {
        impl ::rooq::PgType for #me {
            type Base = #me;
            type FkKey = Self;
            fn from_fk_key(k: Self) -> Self {
                k
            }
            type Nullable = ::core::option::Option<#me>;
            type PathNullability<N: ::rooq::Nullability> = N;
            const BUILT_IN: bool = false;
            #extra_consts
            fn sql_type() -> ::rooq::SqlType { ::rooq::SqlType::new(#qualified) }
            fn custom_type() -> ::core::option::Option<::rooq::CustomTypeMeta> {
                ::core::option::Option::Some(#custom)
            }
        }
        impl ::rooq::ArrayElement for #me {}
        ::rooq::impl_value_expr!(#me);
    }
}

pub fn derive_composite(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let a = parse_type_attrs(&input, &["name", "schema"])?;
    let Data::Struct(DataStruct {
        fields: Fields::Named(named),
        ..
    }) = &input.data
    else {
        return Err(syn::Error::new(
            me.span(),
            "#[derive(PgComposite)] needs a struct with named fields",
        ));
    };
    let mut idents = Vec::new();
    let mut names = Vec::new();
    let mut tys = Vec::new();
    let mut sql_overrides = Vec::new();
    for f in &named.named {
        let ident = f.ident.clone().expect("named");
        let mut name = ident.to_string();
        let mut sql_type: Option<String> = None;
        for attr in f.attrs.iter().filter(|a| a.path().is_ident("rooq")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    name = meta.value()?.parse::<LitStr>()?.value();
                } else if meta.path.is_ident("sql_type") {
                    sql_type = Some(meta.value()?.parse::<LitStr>()?.value());
                } else {
                    return Err(meta.error("unknown attribute (expected rename, sql_type)"));
                }
                Ok(())
            })?;
        }
        idents.push(ident);
        names.push(name);
        tys.push(f.ty.clone());
        sql_overrides.push(sql_type);
    }
    if names.is_empty() {
        return Err(syn::Error::new(
            me.span(),
            "a composite type needs at least one field",
        ));
    }
    let (schema, name) = (&a.schema, &a.name);
    let qualified = format!("{schema}.{name}");
    let attr_types = tys.iter().zip(&sql_overrides).map(|(ty, o)| match o {
        Some(s) => quote!(::rooq::SqlType::new(#s)),
        None => quote!(<#ty as ::rooq::PgType>::sql_type()),
    });
    let err = box_err();
    let unknown = format!("{name} has an attribute `{{}}` the struct doesn't map");
    let custom = quote! {
        ::rooq::CustomTypeMeta {
            schema: #schema,
            name: #name,
            kind: ::rooq::CustomTypeKind::Composite {
                attributes: || ::std::vec![#((#names, #attr_types)),*],
            },
            deps: || {
                let mut v = ::std::vec::Vec::new();
                #(v.extend(<#tys as ::rooq::PgType>::custom_type());)*
                v
            },
        }
    };
    let pg = common(me, &qualified, custom, quote!());
    Ok(quote! {
        impl ::rooq::__private::ToSql for #me {
            fn to_sql(&self, ty: &::rooq::__private::Type, out: &mut ::rooq::__private::BytesMut)
                -> ::core::result::Result<::rooq::__private::IsNull, #err>
            {
                let fields = ::rooq::__private::composite_fields(ty).ok_or("not a composite type")?;
                out.extend_from_slice(&(fields.len() as i32).to_be_bytes());
                for f in fields {
                    match f.name() {
                        #(#names => ::rooq::__private::composite_put(fields, #names, &self.#idents, out)?,)*
                        other => return ::core::result::Result::Err(::std::format!(#unknown, other).into()),
                    }
                }
                ::core::result::Result::Ok(::rooq::__private::IsNull::No)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name && ::rooq::__private::composite_fields(ty).is_some()
            }
            ::rooq::__private::to_sql_checked!();
        }

        impl<'a> ::rooq::__private::FromSql<'a> for #me {
            fn from_sql(ty: &::rooq::__private::Type, raw: &'a [u8]) -> ::core::result::Result<Self, #err> {
                let fields = ::rooq::__private::composite_fields(ty).ok_or("not a composite type")?;
                let values = ::rooq::__private::composite_values(raw)?;
                ::core::result::Result::Ok(#me {
                    #(#idents: ::rooq::__private::composite_get(fields, &values, #names)?,)*
                })
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name && ::rooq::__private::composite_fields(ty).is_some()
            }
        }

        #pg
    })
}

pub fn derive_domain(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let a = parse_type_attrs(
        &input,
        &[
            "name", "schema", "base", "not_null", "default", "collate", "check",
        ],
    )?;
    let inner = newtype_field(&input, "PgDomain")?;
    let (schema, name) = (&a.schema, &a.name);
    let qualified = format!("{schema}.{name}");
    let base = match &a.base {
        Some(b) => quote!(::rooq::SqlType::new(#b)),
        None => quote!(<#inner as ::rooq::PgType>::sql_type()),
    };
    // PostgreSQL's names: name_check, name_check1, …
    let check_names: Vec<String> = (0..a.checks.len())
        .map(|i| {
            if i == 0 {
                format!("{name}_check")
            } else {
                format!("{name}_check{i}")
            }
        })
        .collect();
    let checks = &a.checks;
    let (not_null, default, collate) = (a.not_null, opt(&a.default), opt(&a.collate));
    let err = box_err();
    let custom = quote! {
        ::rooq::CustomTypeMeta {
            schema: #schema,
            name: #name,
            kind: ::rooq::CustomTypeKind::Domain {
                base: || #base,
                not_null: #not_null,
                default: #default,
                collate: #collate,
                checks: &[#((#check_names, #checks)),*],
            },
            deps: || ::std::iter::Iterator::collect(<#inner as ::rooq::PgType>::custom_type().into_iter()),
        }
    };
    let pg = common(
        me,
        &qualified,
        custom,
        quote!(const COLLATABLE: bool = <#inner as ::rooq::PgType>::COLLATABLE;),
    );
    Ok(quote! {
        impl ::rooq::__private::ToSql for #me {
            fn to_sql(&self, ty: &::rooq::__private::Type, out: &mut ::rooq::__private::BytesMut)
                -> ::core::result::Result<::rooq::__private::IsNull, #err>
            {
                ::rooq::__private::ToSql::to_sql(&self.0, ::rooq::__private::domain_base(ty), out)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name || <#inner as ::rooq::__private::ToSql>::accepts(::rooq::__private::domain_base(ty))
            }
            ::rooq::__private::to_sql_checked!();
        }

        impl<'a> ::rooq::__private::FromSql<'a> for #me {
            fn from_sql(ty: &::rooq::__private::Type, raw: &'a [u8]) -> ::core::result::Result<Self, #err> {
                ::core::result::Result::Ok(#me(<#inner as ::rooq::__private::FromSql>::from_sql(::rooq::__private::domain_base(ty), raw)?))
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name || <#inner as ::rooq::__private::FromSql>::accepts(::rooq::__private::domain_base(ty))
            }
        }

        #pg
        ::rooq::impl_key_value!(#me);
    })
}

pub fn derive_range(input: DeriveInput) -> syn::Result<TokenStream> {
    let me = &input.ident;
    let a = parse_type_attrs(&input, &["name", "schema", "subtype", "multirange"])?;
    let inner = newtype_field(&input, "PgRange")?;
    let Some(subtype) = &a.subtype else {
        return Err(syn::Error::new(
            Span::call_site(),
            "#[derive(PgRange)] needs #[rooq(subtype = \"…\")], e.g. \"float8\"",
        ));
    };
    let (schema, name) = (&a.schema, &a.name);
    let qualified = format!("{schema}.{name}");
    let multirange = opt(&a.multirange);
    let err = box_err();
    let custom = quote! {
        ::rooq::CustomTypeMeta {
            schema: #schema,
            name: #name,
            kind: ::rooq::CustomTypeKind::Range { subtype: #subtype, multirange: #multirange },
            deps: ::rooq::__private::no_deps,
        }
    };
    let pg = common(me, &qualified, custom, quote!());
    Ok(quote! {
        impl ::rooq::__private::ToSql for #me {
            fn to_sql(&self, ty: &::rooq::__private::Type, out: &mut ::rooq::__private::BytesMut)
                -> ::core::result::Result<::rooq::__private::IsNull, #err>
            {
                ::rooq::__private::ToSql::to_sql(&self.0, ty, out)
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name && <#inner as ::rooq::__private::ToSql>::accepts(ty)
            }
            ::rooq::__private::to_sql_checked!();
        }

        impl<'a> ::rooq::__private::FromSql<'a> for #me {
            fn from_sql(ty: &::rooq::__private::Type, raw: &'a [u8]) -> ::core::result::Result<Self, #err> {
                ::core::result::Result::Ok(#me(<#inner as ::rooq::__private::FromSql>::from_sql(ty, raw)?))
            }
            fn accepts(ty: &::rooq::__private::Type) -> bool {
                ty.name() == #name && <#inner as ::rooq::__private::FromSql>::accepts(ty)
            }
        }

        impl ::rooq::RangeType for #me {}
        #pg
    })
}
