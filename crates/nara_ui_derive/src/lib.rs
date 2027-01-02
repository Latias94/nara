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
/// Use `#[ui(skip)]` to omit a field, `#[ui(rename = "name")]` to change its path segment,
/// or `#[ui(record)]` to project a nested bindable struct as a single `UiValue::Object` path.
/// Nested bindable structs expose dotted paths to their leaves by default.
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

fn has_maybe_sized(generics: &syn::Generics, types: &[syn::Type]) -> bool {
    let maybe_in_bounds = |bounds: &syn::punctuated::Punctuated<syn::TypeParamBound, _>| {
        bounds.iter().any(|bound| {
            matches!(
                bound,
                syn::TypeParamBound::Trait(trait_bound)
                    if matches!(trait_bound.modifier, syn::TraitBoundModifier::Maybe(_))
            )
        })
    };
    if generics
        .type_params()
        .any(|param| maybe_in_bounds(&param.bounds))
    {
        return true;
    }
    if let Some(where_clause) = &generics.where_clause
        && where_clause.predicates.iter().any(|predicate| {
            matches!(
                predicate,
                syn::WherePredicate::Type(predicate) if maybe_in_bounds(&predicate.bounds)
            )
        })
    {
        return true;
    }
    types
        .iter()
        .any(|ty| matches!(ty, syn::Type::Slice(_) | syn::Type::TraitObject(_)))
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
    let mut records = Vec::new();
    let mut seen = BTreeMap::new();
    let mut has_skipped = false;
    for field in fields.named {
        let member = field.ident.expect("named field");
        let mut skip = false;
        let mut rename = None;
        let mut record_span = None;
        for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("ui")) {
            if let syn::Meta::List(list) = &attr.meta
                && list.tokens.is_empty()
            {
                return Err(Error::new_spanned(attr, "expected skip, rename, or record"));
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") && !skip {
                    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                        return Err(meta.error("expected `skip` without arguments"));
                    }
                    skip = true;
                } else if meta.path.is_ident("rename") && rename.is_none() {
                    rename = Some(meta.value()?.parse::<LitStr>()?);
                } else if meta.path.is_ident("record") && record_span.is_none() {
                    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                        return Err(meta.error("expected `record` without arguments"));
                    }
                    record_span = Some(meta.path.span());
                } else {
                    return Err(
                        meta.error("expected a single `skip`, `rename = \"name\"`, or `record`")
                    );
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
            if let Some(span) = record_span {
                return Err(Error::new(
                    span,
                    "a skipped field cannot be marked as a record",
                ));
            }
            has_skipped = true;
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
        records.push(record_span.is_some());
    }

    let binding = resolve(ident.span())?;
    let can_construct = !has_skipped && !has_maybe_sized(&generics, &types);
    for ty in &types {
        generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(ty.span()=> #ty: #binding::UiField));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let [fields, field, value, name, child, map, key, entry] = [
        "__nara_fields",
        "__nara_field",
        "__nara_value",
        "__nara_name",
        "__nara_child",
        "__nara_map",
        "__nara_key",
        "__nara_entry",
    ]
    .map(|local| Ident::new(local, Span::mixed_site()));
    if names.is_empty() {
        let from_ui_value = can_construct.then(|| {
            quote! {
                fn from_ui_value(#value: &#binding::UiValue) -> ::core::option::Option<Self>
                where
                    Self: ::core::marker::Sized,
                {
                    #binding::UiValue::as_object(#value)
                        .is_some_and(|#map| #map.is_empty())
                        .then_some(Self {})
                }
            }
        });
        return Ok(quote! {
            impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
                fn ui_field(&self, _: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                    ::core::option::Option::None
                }

                fn to_ui_value(&self) -> ::core::option::Option<#binding::UiValue> {
                    ::core::option::Option::Some(#binding::UiValue::empty_object())
                }

                fn can_apply_ui_value(&self, #value: &#binding::UiValue) -> ::core::primitive::bool {
                    #binding::UiValue::as_object(#value).is_some_and(|#map| #map.is_empty())
                }

                fn apply_ui_value(&mut self, #value: &#binding::UiValue) -> ::core::primitive::bool {
                    <Self as #binding::UiBindable>::can_apply_ui_value(self, #value)
                }

                #from_ui_value
            }
        });
    }

    let collect_stmts: Vec<_> = names
        .iter()
        .zip(&types)
        .zip(&records)
        .map(|((field_name, ty), &is_record)| {
            if is_record {
                quote! {
                    #fields.push(::std::borrow::Cow::Borrowed(#field_name));
                }
            } else {
                quote! {
                    <#ty as #binding::UiField>::collect_paths(#field_name, &mut #fields);
                }
            }
        })
        .collect();
    let read_arms: Vec<_> = names
        .iter()
        .zip(&members)
        .zip(&records)
        .map(|((field_name, member), &is_record)| {
            if is_record {
                quote! {
                    #field_name => #binding::UiField::read_record(&self.#member, #child),
                }
            } else {
                quote! {
                    #field_name => #binding::UiField::read(&self.#member, #child),
                }
            }
        })
        .collect();
    let write_arms: Vec<_> = names
        .iter()
        .zip(&members)
        .zip(&records)
        .map(|((field_name, member), &is_record)| {
            if is_record {
                quote! {
                    #field_name => #binding::UiField::write_record(&mut self.#member, #child, #value),
                }
            } else {
                quote! {
                    #field_name => #binding::UiField::write(&mut self.#member, #child, #value),
                }
            }
        })
        .collect();
    let from_ui_value = can_construct.then(|| {
        quote! {
            fn from_ui_value(#value: &#binding::UiValue) -> ::core::option::Option<Self>
            where
                Self: ::core::marker::Sized,
            {
                let #map = #binding::UiValue::as_object(#value)?;
                if !#map.keys().all(|#key| ::core::matches!(
                    ::core::convert::AsRef::<::core::primitive::str>::as_ref(#key),
                    #(#names)|*
                )) {
                    return ::core::option::Option::None;
                }
                ::core::option::Option::Some(Self {
                    #(
                        #members: match #map.get(#names) {
                            ::core::option::Option::Some(#entry) => {
                                <#types as #binding::UiField>::from_ui_value(#entry)?
                            }
                            ::core::option::Option::None => {
                                <#types as #binding::UiField>::from_missing_ui_value()?
                            }
                        },
                    )*
                })
            }
        }
    });

    Ok(quote! {
        impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
            const FIELDS: &'static [&'static ::core::primitive::str] = &[#(#names),*];

            fn ui_fields() -> ::std::vec::Vec<::std::borrow::Cow<'static, ::core::primitive::str>> {
                let mut #fields = ::std::vec::Vec::with_capacity(<Self as #binding::UiBindable>::FIELDS.len());
                #(#collect_stmts)*
                #fields
            }

            fn ui_field(&self, #field: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                let (#name, #child) = <Self as #binding::UiField>::split_path(#field)?;
                match #name {
                    #(#read_arms)*
                    _ => ::core::option::Option::None,
                }
            }

            fn set_ui_field(&mut self, #field: &::core::primitive::str, #value: &#binding::UiValue) -> ::core::primitive::bool {
                let ::core::option::Option::Some((#name, #child)) = <Self as #binding::UiField>::split_path(#field) else {
                    return false;
                };
                match #name {
                    #(#write_arms)*
                    _ => false,
                }
            }

            fn to_ui_value(&self) -> ::core::option::Option<#binding::UiValue> {
                ::core::option::Option::Some(#binding::build_ui_object([
                    #((#names, #binding::UiField::to_ui_value(&self.#members)?),)*
                ]))
            }

            fn can_apply_ui_value(&self, #value: &#binding::UiValue) -> ::core::primitive::bool {
                let ::core::option::Option::Some(#map) = #binding::UiValue::as_object(#value) else {
                    return false;
                };
                if !#map.keys().all(|#key| ::core::matches!(
                    ::core::convert::AsRef::<::core::primitive::str>::as_ref(#key),
                    #(#names)|*
                )) {
                    return false;
                }
                #(
                    match #map.get(#names) {
                        ::core::option::Option::Some(#entry) => {
                            if !#binding::UiField::can_apply_ui_value(&self.#members, #entry) {
                                return false;
                            }
                        }
                        ::core::option::Option::None => {
                            if !<#types as #binding::UiField>::accepts_missing_ui_value() {
                                return false;
                            }
                        }
                    }
                )*
                true
            }

            fn apply_ui_value(&mut self, #value: &#binding::UiValue) -> ::core::primitive::bool {
                if !<Self as #binding::UiBindable>::can_apply_ui_value(self, #value) {
                    return false;
                }
                let ::core::option::Option::Some(#map) = #binding::UiValue::as_object(#value) else {
                    return false;
                };
                #(
                    match #map.get(#names) {
                        ::core::option::Option::Some(#entry) => {
                            if !#binding::UiField::apply_ui_value(&mut self.#members, #entry) {
                                return false;
                            }
                        }
                        ::core::option::Option::None => {
                            if !#binding::UiField::apply_missing_ui_value(&mut self.#members) {
                                return false;
                            }
                        }
                    }
                )*
                true
            }

            #from_ui_value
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
                "expected skip, rename, or record",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui(skip, record)]
                        value: u8,
                    }
                ),
                "cannot be marked as a record",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui(record, skip)]
                        value: u8,
                    }
                ),
                "cannot be marked as a record",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui(record, record)]
                        value: u8,
                    }
                ),
                "expected a single",
            ),
            (
                syn::parse_quote!(
                    struct Hud {
                        #[ui(record = "hero")]
                        value: u8,
                    }
                ),
                "expected `record` without arguments",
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
    fn record_attribute_combines_with_rename_and_projects_single_path() {
        let input: syn::DeriveInput = syn::parse_quote!(
            struct BattleHud {
                #[ui(record, rename = "hero")]
                active_hero: HeroRecord,
                #[ui(record)]
                target: HeroRecord,
                regular: HeroRecord,
            }
        );
        let Data::Struct(data) = input.data else {
            unreachable!()
        };
        let Fields::Named(fields) = data.fields else {
            unreachable!()
        };
        let tokens = expand_fields(input.ident, input.generics, fields, |span| {
            let name = dependency_ident("nara_ui", span)?;
            Ok(quote!(::#name::binding))
        })
        .unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let text = quote!(#implementation).to_string();
        assert!(text.contains("read_record"));
        assert!(text.contains("write_record"));
        assert!(text.contains("Cow :: Borrowed (\"hero\")"));
        assert!(text.contains("Cow :: Borrowed (\"target\")"));
        assert!(text.contains("collect_paths (\"regular\""));
        assert!(text.contains("fn from_ui_value"));
    }

    #[test]
    fn skipped_fields_omit_from_ui_value_while_keeping_whole_value_methods() {
        let input: syn::DeriveInput = syn::parse_quote!(
            struct CachedRow {
                id: String,
                #[ui(skip)]
                hash: u64,
            }
        );
        let Data::Struct(data) = input.data else {
            unreachable!()
        };
        let Fields::Named(fields) = data.fields else {
            unreachable!()
        };
        let tokens = expand_fields(input.ident, input.generics, fields, |span| {
            let name = dependency_ident("nara_ui", span)?;
            Ok(quote!(::#name::binding))
        })
        .unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let text = quote!(#implementation).to_string();
        assert!(text.contains("fn to_ui_value"));
        assert!(text.contains("fn can_apply_ui_value"));
        assert!(text.contains("fn apply_ui_value"));
        assert!(!text.contains("fn from_ui_value"));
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
