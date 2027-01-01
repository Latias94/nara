//! Derives typed Fret bindings without linking the UI runtime into the macro crate.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as Tokens};
use quote::quote;
use syn::{
    Data, DeriveInput, Error, Fields, Ident, LitStr, Result, ext::IdentExt, parse_macro_input,
    parse_quote_spanned, spanned::Spanned,
};

/// Exposes the fields of a named struct as readable and writable UI paths.
/// Use `#[ui(skip)]` to omit a field or `#[ui(rename = "name")]` to change its path segment.
/// Nested bindable structs expose dotted paths to their leaves.
#[proc_macro_derive(UiBindable, attributes(ui))]
pub fn derive_ui_bindable(input: TokenStream) -> TokenStream {
    expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand(input: DeriveInput) -> Result<Tokens> {
    if let Some(attr) = input.attrs.iter().find(|attr| attr.path().is_ident("ui")) {
        return Err(Error::new_spanned(
            attr,
            "UiBindable only accepts #[ui(...)] on fields",
        ));
    }
    let ident = input.ident;
    let Data::Struct(data) = input.data else {
        return Err(Error::new(
            ident.span(),
            "UiBindable requires a named struct",
        ));
    };
    let fields = match data.fields {
        Fields::Named(fields) => fields,
        Fields::Unnamed(fields) => {
            return Err(Error::new_spanned(
                fields,
                "UiBindable requires named fields",
            ));
        }
        Fields::Unit => return Err(Error::new(ident.span(), "UiBindable requires named fields")),
    };
    expand_fields(ident, input.generics, fields, binding_path)
}

fn expand_fields(
    ident: Ident,
    mut generics: syn::Generics,
    fields: syn::FieldsNamed,
    resolve: impl FnOnce(Span) -> Result<Tokens>,
) -> Result<Tokens> {
    let mut names = Vec::new();
    let mut members = Vec::new();
    let mut types = Vec::new();
    let mut seen = BTreeMap::new();
    for field in fields.named {
        let member = field.ident.expect("named field");
        let mut skip = false;
        let mut rename = None;
        for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("ui")) {
            if let syn::Meta::List(list) = &attr.meta
                && list.tokens.is_empty()
            {
                return Err(Error::new_spanned(attr, "expected skip or rename"));
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") && !skip {
                    skip = true;
                } else if meta.path.is_ident("rename") && rename.is_none() {
                    rename = Some(meta.value()?.parse::<LitStr>()?);
                } else {
                    return Err(meta.error("expected a single `skip` or `rename = \"name\"`"));
                }
                Ok(())
            })?;
        }
        if skip {
            if let Some(rename) = rename {
                return Err(Error::new(
                    rename.span(),
                    "a skipped field cannot be renamed",
                ));
            }
            continue;
        }
        let name =
            rename.unwrap_or_else(|| LitStr::new(&member.unraw().to_string(), member.span()));
        let segment = name.value();
        if segment.is_empty()
            || segment.contains('.')
            || segment
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(Error::new(
                name.span(),
                "expected one nonempty UI path segment",
            ));
        }
        if let Some(first) = seen.insert(segment, name.span()) {
            let mut error = Error::new(name.span(), "duplicate UI field name");
            error.combine(Error::new(first, "first declared here"));
            return Err(error);
        }
        names.push(name);
        members.push(member);
        types.push(field.ty);
    }

    let binding = resolve(ident.span())?;
    for ty in &types {
        generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(ty.span()=> #ty: #binding::UiField));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let [fields, field, value, name, child] = [
        "__nara_fields",
        "__nara_field",
        "__nara_value",
        "__nara_name",
        "__nara_child",
    ]
    .map(|local| Ident::new(local, Span::mixed_site()));
    if names.is_empty() {
        return Ok(quote! {
            impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
                fn ui_field(&self, _: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                    ::core::option::Option::None
                }
            }
        });
    }
    Ok(quote! {
        impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
            const FIELDS: &'static [&'static ::core::primitive::str] = &[#(#names),*];

            fn ui_fields() -> ::std::vec::Vec<::std::borrow::Cow<'static, ::core::primitive::str>> {
                let mut #fields = ::std::vec::Vec::with_capacity(<Self as #binding::UiBindable>::FIELDS.len());
                #(<#types as #binding::UiField>::collect_paths(#names, &mut #fields);)*
                #fields
            }

            fn ui_field(&self, #field: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                let (#name, #child) = <Self as #binding::UiField>::split_path(#field)?;
                match #name {
                    #(#names => #binding::UiField::read(&self.#members, #child),)*
                    _ => ::core::option::Option::None,
                }
            }

            fn set_ui_field(&mut self, #field: &::core::primitive::str, #value: &#binding::UiValue) -> ::core::primitive::bool {
                let ::core::option::Option::Some((#name, #child)) = <Self as #binding::UiField>::split_path(#field) else {
                    return false;
                };
                match #name {
                    #(#names => #binding::UiField::write(&mut self.#members, #child, #value),)*
                    _ => false,
                }
            }
        }
    })
}

fn dependency_ident(name: &str, span: Span) -> Result<Ident> {
    use syn::{ext::IdentExt, parse::Parser};

    // syn 2 also accepts the Rust 2024 keyword gen as an ordinary identifier.
    if let Ok(mut ident) = syn::parse_str::<Ident>(name)
        && name != "gen"
        && !name.starts_with("r#")
        && ident == name
    {
        ident.set_span(span);
        return Ok(ident);
    }
    if !matches!(name, "self" | "super" | "crate" | "Self" | "_")
        && !name.starts_with("r#")
        && Ident::parse_any
            .parse_str(name)
            .is_ok_and(|ident| ident == name)
    {
        return Ok(Ident::new_raw(name, span));
    }
    Err(Error::new(
        span,
        format!("invalid UI dependency name {name:?}"),
    ))
}

fn binding_path(span: Span) -> Result<Tokens> {
    for package in ["nara_ui", "nara"] {
        let name = match crate_name(package) {
            Ok(FoundCrate::Itself) => package.to_owned(),
            Ok(FoundCrate::Name(name)) => name,
            Err(_) => continue,
        };
        let name = dependency_ident(&name, span)?;
        return Ok(if package == "nara" {
            quote!(::#name::ui::binding)
        } else {
            quote!(::#name::binding)
        });
    }
    Err(Error::new(span, "UiBindable requires nara_ui or nara"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_controls_in_renamed_fields() {
        for name in ["a\0b", "a\x1fb", "a\x7fb"] {
            let input = syn::parse_quote!(
                struct Hud {
                    #[ui(rename = #name)]
                    field: i32,
                }
            );
            assert_eq!(
                expand(input).unwrap_err().to_string(),
                "expected one nonempty UI path segment"
            );
        }
    }

    #[test]
    fn rejects_container_attributes_before_resolving_the_runtime() {
        for input in [
            syn::parse_quote!(
                #[ui(skip)]
                struct Hud {
                    score: i32,
                }
            ),
            syn::parse_quote!(
                #[ui(rename = "stats")]
                struct Hud {
                    score: i32,
                }
            ),
        ] {
            assert_eq!(
                expand(input).unwrap_err().to_string(),
                "UiBindable only accepts #[ui(...)] on fields"
            );
        }
    }

    #[test]
    fn malformed_declarations_report_the_field_before_dependency_lookup() {
        for (input, message) in [
            (
                syn::parse_quote!(
                    struct Hud(u8);
                ),
                "requires named fields",
            ),
            (
                syn::parse_quote!(
                    struct Hud;
                ),
                "requires named fields",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui()]
                        value: u8,
                    }
                ),
                "expected skip or rename",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui(rename = "a.b")]
                        field: u8,
                    }
                ),
                "path segment",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        r#type: u8,
                        #[ui(rename = "type")]
                        other: u8,
                    }
                ),
                "duplicate UI field name",
            ),
        ] {
            assert!(expand(input).unwrap_err().to_string().contains(message));
        }
    }

    #[test]
    fn generic_bounds_only_cover_exposed_types_and_preserve_the_where_clause() {
        let generics: syn::DeriveInput = syn::parse_quote!(
            struct Hud<T, U>
            where
                T: Copy,
            {
                r#type: T,
                #[ui(skip)]
                hidden: U,
            }
        );
        let Data::Struct(data) = generics.data else {
            unreachable!()
        };
        let Fields::Named(fields) = data.fields else {
            unreachable!()
        };
        let tokens = expand_fields(generics.ident, generics.generics, fields, |span| {
            let name = dependency_ident("type", span)?;
            Ok(quote!(::#name::binding))
        })
        .unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        assert_eq!(
            implementation
                .generics
                .where_clause
                .unwrap()
                .predicates
                .len(),
            2
        );
        let syn::ImplItem::Const(fields) = &implementation.items[0] else {
            unreachable!()
        };
        let expr = &fields.expr;
        assert_eq!(quote!(#expr).to_string(), quote!(&["type"]).to_string());
    }
}
