//! Derives typed Fret bindings without linking the UI runtime into the macro crate.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as Tokens};
use quote::quote;
use syn::{
    Data, DeriveInput, Error, Fields, Ident, LitStr, Result, ext::IdentExt, parse_macro_input,
    parse_quote_spanned, spanned::Spanned, visit::Visit,
};

/// Exposes the fields of a named struct as readable and writable UI paths.
/// Use `#[ui(skip)]` to omit a field, `#[ui(rename = "name")]` to change its path segment,
/// or `#[ui(record)]` to project a nested bindable struct as a single `UiValue::Object` path.
/// Nested bindable structs expose dotted paths to their leaves by default.
#[proc_macro_derive(UiBindable, attributes(ui))]
pub fn derive_ui_bindable(input: TokenStream) -> TokenStream {
    expand_bindable(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Derives by-value construction from a `UiValue::Object` for named structs without `#[ui(skip)]`.
///
/// Honors `#[ui(rename = "name")]` and accepts `#[ui(record)]` so a struct can derive both
/// `UiBindable` and `UiFromValue` with identical field names.
#[proc_macro_derive(UiFromValue, attributes(ui))]
pub fn derive_ui_from_value(input: TokenStream) -> TokenStream {
    expand_from_value(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

struct ParsedField {
    name: LitStr,
    member: Ident,
    ty: syn::Type,
    is_record: bool,
}

struct ParsedStruct {
    ident: Ident,
    generics: syn::Generics,
    fields: Vec<ParsedField>,
    first_skip_span: Option<Span>,
}

fn parse_struct(input: DeriveInput, derive_name: &str) -> Result<ParsedStruct> {
    if let Some(attr) = input.attrs.iter().find(|attr| attr.path().is_ident("ui")) {
        return Err(Error::new_spanned(
            attr,
            format!("{derive_name} only accepts #[ui(...)] on fields"),
        ));
    }
    let ident = input.ident;
    let Data::Struct(data) = input.data else {
        return Err(Error::new(
            ident.span(),
            format!("{derive_name} requires a named struct"),
        ));
    };
    let named_fields = match data.fields {
        Fields::Named(fields) => fields,
        Fields::Unnamed(fields) => {
            return Err(Error::new_spanned(
                fields,
                format!("{derive_name} requires named fields"),
            ));
        }
        Fields::Unit => {
            return Err(Error::new(
                ident.span(),
                format!("{derive_name} requires named fields"),
            ));
        }
    };

    let mut fields = Vec::new();
    let mut seen = BTreeMap::new();
    let mut first_skip_span = None;
    for field in named_fields.named {
        let member = field.ident.expect("named field");
        let mut skip_span = None;
        let mut rename = None;
        let mut record_span = None;
        for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("ui")) {
            if let syn::Meta::List(list) = &attr.meta
                && list.tokens.is_empty()
            {
                return Err(Error::new_spanned(attr, "expected skip, rename, or record"));
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") && skip_span.is_none() {
                    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                        return Err(meta.error("expected `skip` without arguments"));
                    }
                    skip_span = Some(meta.path.span());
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
        if let Some(span) = skip_span {
            if let Some(rename) = rename {
                return Err(Error::new(
                    rename.span(),
                    "a skipped field cannot be renamed",
                ));
            }
            if let Some(record_span) = record_span {
                return Err(Error::new(
                    record_span,
                    "a skipped field cannot be marked as a record",
                ));
            }
            first_skip_span.get_or_insert(span);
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
        fields.push(ParsedField {
            name,
            member,
            ty: field.ty,
            is_record: record_span.is_some(),
        });
    }

    Ok(ParsedStruct {
        ident,
        generics: input.generics,
        fields,
        first_skip_span,
    })
}

struct GenericTypeFinder<'a> {
    type_params: &'a HashSet<&'a Ident>,
    self_ident: &'a Ident,
    uses_type_param: bool,
    uses_self: bool,
}

impl<'ast> Visit<'ast> for GenericTypeFinder<'_> {
    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if node.qself.is_none()
            && node.path.leading_colon.is_none()
            && let Some(first) = node.path.segments.first()
        {
            if self.type_params.contains(&first.ident) {
                self.uses_type_param = true;
            }
            let is_self_path = match node.path.segments.len() {
                1 => &first.ident == self.self_ident || first.ident == "Self",
                2 => first.ident == "self" && &node.path.segments[1].ident == self.self_ident,
                _ => false,
            };
            if is_self_path {
                self.uses_self = true;
            }
        }
        syn::visit::visit_type_path(self, node);
    }
}

fn type_needs_bound(ty: &syn::Type, type_params: &HashSet<&Ident>, self_ident: &Ident) -> bool {
    if type_params.is_empty() {
        return false;
    }
    let mut finder = GenericTypeFinder {
        type_params,
        self_ident,
        uses_type_param: false,
        uses_self: false,
    };
    finder.visit_type(ty);
    finder.uses_type_param && !finder.uses_self
}

fn bounded_field_types(
    generics: &syn::Generics,
    ident: &Ident,
    fields: &[ParsedField],
) -> Vec<syn::Type> {
    let type_params: HashSet<&Ident> = generics.type_params().map(|param| &param.ident).collect();
    fields
        .iter()
        .filter(|field| type_needs_bound(&field.ty, &type_params, ident))
        .map(|field| field.ty.clone())
        .collect()
}

fn reserved_generic_names(generics: &syn::Generics) -> HashSet<String> {
    generics
        .params
        .iter()
        .filter_map(|param| match param {
            syn::GenericParam::Const(param) => Some(param.ident.unraw().to_string()),
            syn::GenericParam::Type(param) => Some(param.ident.unraw().to_string()),
            syn::GenericParam::Lifetime(_) => None,
        })
        .collect()
}

fn fresh_local(base: &str, reserved: &mut HashSet<String>) -> Ident {
    let mut candidate = base.to_owned();
    while !reserved.insert(candidate.clone()) {
        candidate.push('_');
    }
    Ident::new(&candidate, Span::mixed_site())
}

fn expand_bindable(input: DeriveInput) -> Result<Tokens> {
    let parsed = parse_struct(input, "UiBindable")?;
    expand_bindable_parsed(parsed, binding_path)
}

fn expand_from_value(input: DeriveInput) -> Result<Tokens> {
    let parsed = parse_struct(input, "UiFromValue")?;
    expand_from_value_parsed(parsed, binding_path)
}

fn expand_bindable_parsed(
    mut parsed: ParsedStruct,
    resolve: impl FnOnce(Span) -> Result<Tokens>,
) -> Result<Tokens> {
    let binding = resolve(parsed.ident.span())?;
    for ty in bounded_field_types(&parsed.generics, &parsed.ident, &parsed.fields) {
        parsed
            .generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(ty.span()=> #ty: #binding::UiField));
    }
    let ident = &parsed.ident;
    let (impl_generics, ty_generics, where_clause) = parsed.generics.split_for_impl();
    let mut reserved = reserved_generic_names(&parsed.generics);
    let fields_local = fresh_local("__nara_fields", &mut reserved);
    let field_local = fresh_local("__nara_field", &mut reserved);
    let value_local = fresh_local("__nara_value", &mut reserved);
    let name_local = fresh_local("__nara_name", &mut reserved);
    let child_local = fresh_local("__nara_child", &mut reserved);
    let map_local = fresh_local("__nara_map", &mut reserved);
    let key_local = fresh_local("__nara_key", &mut reserved);
    let entry_local = fresh_local("__nara_entry", &mut reserved);
    let rollback_local = fresh_local("__nara_rollback", &mut reserved);
    let ok_local = fresh_local("__nara_ok", &mut reserved);

    if parsed.fields.is_empty() {
        return Ok(quote! {
            impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
                fn ui_field(&self, _: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                    ::core::option::Option::None
                }

                fn to_ui_value(&self) -> ::core::option::Option<#binding::UiValue> {
                    ::core::option::Option::Some(#binding::UiValue::empty_object())
                }

                fn can_apply_ui_value(&self, #value_local: &#binding::UiValue) -> ::core::primitive::bool {
                    #binding::UiValue::as_object(#value_local).is_some_and(|#map_local| #map_local.is_empty())
                }

                fn apply_ui_value(&mut self, #value_local: &#binding::UiValue) -> ::core::primitive::bool {
                    <Self as #binding::UiBindable>::can_apply_ui_value(self, #value_local)
                }
            }
        });
    }

    let names: Vec<&LitStr> = parsed.fields.iter().map(|field| &field.name).collect();
    let members: Vec<&Ident> = parsed.fields.iter().map(|field| &field.member).collect();
    let types: Vec<&syn::Type> = parsed.fields.iter().map(|field| &field.ty).collect();

    let collect_stmts: Vec<_> = parsed
        .fields
        .iter()
        .map(|field| {
            let field_name = &field.name;
            let ty = &field.ty;
            if field.is_record {
                quote! {
                    #fields_local.push(::std::borrow::Cow::Borrowed(#field_name));
                }
            } else {
                quote! {
                    <#ty as #binding::UiField>::collect_paths(#field_name, &mut #fields_local);
                }
            }
        })
        .collect();
    let read_arms: Vec<_> = parsed
        .fields
        .iter()
        .map(|field| {
            let field_name = &field.name;
            let member = &field.member;
            if field.is_record {
                quote! {
                    #field_name => #binding::UiField::read_record(&self.#member, #child_local),
                }
            } else {
                quote! {
                    #field_name => #binding::UiField::read(&self.#member, #child_local),
                }
            }
        })
        .collect();
    let write_arms: Vec<_> = parsed
        .fields
        .iter()
        .map(|field| {
            let field_name = &field.name;
            let member = &field.member;
            if field.is_record {
                quote! {
                    #field_name => #binding::UiField::write_record(&mut self.#member, #child_local, #value_local),
                }
            } else {
                quote! {
                    #field_name => #binding::UiField::write(&mut self.#member, #child_local, #value_local),
                }
            }
        })
        .collect();

    let apply_body = if parsed.fields.len() == 1 {
        let field_name = names[0];
        let member = members[0];
        quote! {
            match #map_local.get(#field_name) {
                ::core::option::Option::Some(#entry_local) => {
                    #binding::UiField::apply_ui_value(&mut self.#member, #entry_local)
                }
                ::core::option::Option::None => {
                    #binding::UiField::apply_missing_ui_value(&mut self.#member)
                }
            }
        }
    } else {
        let field_count = parsed.fields.len();
        let indices: Vec<usize> = (0..field_count).collect();
        let rev_indices: Vec<usize> = (0..field_count).rev().collect();
        let rev_members: Vec<&Ident> = members.iter().rev().copied().collect();
        quote! {
            let mut #rollback_local =
                [const { ::core::option::Option::<#binding::UiValue>::None }; #field_count];
            let mut #ok_local = true;
            #(
                if #ok_local {
                    #rollback_local[#indices] = #binding::UiField::to_ui_value(&self.#members);
                    #ok_local = match #map_local.get(#names) {
                        ::core::option::Option::Some(#entry_local) => {
                            #binding::UiField::apply_ui_value(&mut self.#members, #entry_local)
                        }
                        ::core::option::Option::None => {
                            #binding::UiField::apply_missing_ui_value(&mut self.#members)
                        }
                    };
                }
            )*
            if !#ok_local {
                #(
                    if let ::core::option::Option::Some(#entry_local) =
                        #rollback_local[#rev_indices].take()
                    {
                        let _ = #binding::UiField::apply_ui_value(
                            &mut self.#rev_members,
                            &#entry_local,
                        );
                    }
                )*
                return false;
            }
            true
        }
    };

    Ok(quote! {
        impl #impl_generics #binding::UiBindable for #ident #ty_generics #where_clause {
            const FIELDS: &'static [&'static ::core::primitive::str] = &[#(#names),*];

            fn ui_fields() -> ::std::vec::Vec<::std::borrow::Cow<'static, ::core::primitive::str>> {
                let mut #fields_local = ::std::vec::Vec::with_capacity(<Self as #binding::UiBindable>::FIELDS.len());
                #(#collect_stmts)*
                #fields_local
            }

            fn ui_field(&self, #field_local: &::core::primitive::str) -> ::core::option::Option<#binding::UiValue> {
                let (#name_local, #child_local) = <Self as #binding::UiField>::split_path(#field_local)?;
                match #name_local {
                    #(#read_arms)*
                    _ => ::core::option::Option::None,
                }
            }

            fn set_ui_field(&mut self, #field_local: &::core::primitive::str, #value_local: &#binding::UiValue) -> ::core::primitive::bool {
                let ::core::option::Option::Some((#name_local, #child_local)) = <Self as #binding::UiField>::split_path(#field_local) else {
                    return false;
                };
                match #name_local {
                    #(#write_arms)*
                    _ => false,
                }
            }

            fn to_ui_value(&self) -> ::core::option::Option<#binding::UiValue> {
                ::core::option::Option::Some(#binding::build_ui_object([
                    #((#names, #binding::UiField::to_ui_value(&self.#members)?),)*
                ]))
            }

            fn can_apply_ui_value(&self, #value_local: &#binding::UiValue) -> ::core::primitive::bool {
                let ::core::option::Option::Some(#map_local) = #binding::UiValue::as_object(#value_local) else {
                    return false;
                };
                if !#map_local.keys().all(|#key_local| ::core::matches!(
                    ::core::convert::AsRef::<::core::primitive::str>::as_ref(#key_local),
                    #(#names)|*
                )) {
                    return false;
                }
                #(
                    match #map_local.get(#names) {
                        ::core::option::Option::Some(#entry_local) => {
                            if !#binding::UiField::can_apply_ui_value(&self.#members, #entry_local) {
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

            fn apply_ui_value(&mut self, #value_local: &#binding::UiValue) -> ::core::primitive::bool {
                if !<Self as #binding::UiBindable>::can_apply_ui_value(self, #value_local) {
                    return false;
                }
                let ::core::option::Option::Some(#map_local) = #binding::UiValue::as_object(#value_local) else {
                    return false;
                };
                #apply_body
            }
        }
    })
}

fn expand_from_value_parsed(
    mut parsed: ParsedStruct,
    resolve: impl FnOnce(Span) -> Result<Tokens>,
) -> Result<Tokens> {
    if let Some(span) = parsed.first_skip_span {
        return Err(Error::new(
            span,
            "UiFromValue cannot construct structs with #[ui(skip)] fields",
        ));
    }
    let binding = resolve(parsed.ident.span())?;
    for ty in bounded_field_types(&parsed.generics, &parsed.ident, &parsed.fields) {
        parsed
            .generics
            .make_where_clause()
            .predicates
            .push(parse_quote_spanned!(ty.span()=> #ty: #binding::UiFromValue));
    }
    let ident = &parsed.ident;
    let (impl_generics, ty_generics, where_clause) = parsed.generics.split_for_impl();
    let mut reserved = reserved_generic_names(&parsed.generics);
    let value_local = fresh_local("__nara_value", &mut reserved);
    let map_local = fresh_local("__nara_map", &mut reserved);
    let key_local = fresh_local("__nara_key", &mut reserved);
    let entry_local = fresh_local("__nara_entry", &mut reserved);

    if parsed.fields.is_empty() {
        return Ok(quote! {
            impl #impl_generics #binding::UiFromValue for #ident #ty_generics #where_clause {
                fn from_ui_value(#value_local: &#binding::UiValue) -> ::core::option::Option<Self> {
                    #binding::UiValue::as_object(#value_local)
                        .is_some_and(|#map_local| #map_local.is_empty())
                        .then_some(Self {})
                }
            }
        });
    }

    let names: Vec<&LitStr> = parsed.fields.iter().map(|field| &field.name).collect();
    let members: Vec<&Ident> = parsed.fields.iter().map(|field| &field.member).collect();
    let types: Vec<&syn::Type> = parsed.fields.iter().map(|field| &field.ty).collect();

    Ok(quote! {
        impl #impl_generics #binding::UiFromValue for #ident #ty_generics #where_clause {
            fn from_ui_value(#value_local: &#binding::UiValue) -> ::core::option::Option<Self> {
                let #map_local = #binding::UiValue::as_object(#value_local)?;
                if !#map_local.keys().all(|#key_local| ::core::matches!(
                    ::core::convert::AsRef::<::core::primitive::str>::as_ref(#key_local),
                    #(#names)|*
                )) {
                    return ::core::option::Option::None;
                }
                ::core::option::Option::Some(Self {
                    #(
                        #members: match #map_local.get(#names) {
                            ::core::option::Option::Some(#entry_local) => {
                                <#types as #binding::UiFromValue>::from_ui_value(#entry_local)?
                            }
                            ::core::option::Option::None => {
                                <#types as #binding::UiFromValue>::from_missing_ui_value()?
                            }
                        },
                    )*
                })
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

    fn test_binding_path(span: Span) -> Result<Tokens> {
        let name = dependency_ident("nara_ui", span)?;
        Ok(quote!(::#name::binding))
    }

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
                expand_bindable(input).unwrap_err().to_string(),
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
                expand_bindable(input).unwrap_err().to_string(),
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
            assert!(
                expand_bindable(input)
                    .unwrap_err()
                    .to_string()
                    .contains(message)
            );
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
        let parsed = parse_struct(input.clone(), "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, test_binding_path).unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let text = quote!(#implementation).to_string();
        assert!(text.contains("read_record"));
        assert!(text.contains("write_record"));
        assert!(text.contains("Cow :: Borrowed (\"hero\")"));
        assert!(text.contains("Cow :: Borrowed (\"target\")"));
        assert!(text.contains("collect_paths (\"regular\""));
        assert!(!text.contains("fn from_ui_value"));

        let from_parsed = parse_struct(input, "UiFromValue").unwrap();
        let from_tokens = expand_from_value_parsed(from_parsed, test_binding_path).unwrap();
        let from_impl: syn::ItemImpl = syn::parse2(from_tokens).unwrap();
        let from_text = quote!(#from_impl).to_string();
        assert!(from_text.contains("UiFromValue"));
        assert!(from_text.contains("fn from_ui_value"));
        assert!(from_text.contains("\"hero\""));
    }

    #[test]
    fn ui_bindable_keeps_whole_value_methods_and_ui_from_value_rejects_skip() {
        let input: syn::DeriveInput = syn::parse_quote!(
            struct CachedRow {
                id: String,
                #[ui(skip)]
                hash: u64,
            }
        );
        let parsed = parse_struct(input.clone(), "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, test_binding_path).unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let text = quote!(#implementation).to_string();
        assert!(text.contains("fn to_ui_value"));
        assert!(text.contains("fn can_apply_ui_value"));
        assert!(text.contains("fn apply_ui_value"));
        assert!(!text.contains("fn from_ui_value"));

        let err = expand_from_value(input).unwrap_err();
        assert_eq!(
            err.to_string(),
            "UiFromValue cannot construct structs with #[ui(skip)] fields"
        );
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
        let parsed = parse_struct(generics, "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, |span| {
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

    #[test]
    fn recursive_and_concrete_fields_omit_cyclic_where_bounds() {
        let concrete_recursive: syn::DeriveInput = syn::parse_quote!(
            struct TreeNode {
                label: String,
                children: Vec<TreeNode>,
            }
        );
        let parsed = parse_struct(concrete_recursive, "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, test_binding_path).unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        assert!(implementation.generics.where_clause.is_none());

        let generic_recursive: syn::DeriveInput = syn::parse_quote!(
            struct GenericTree<T> {
                value: T,
                children: Vec<GenericTree<T>>,
            }
        );
        let parsed = parse_struct(generic_recursive, "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, test_binding_path).unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let predicates = implementation.generics.where_clause.unwrap().predicates;
        assert_eq!(predicates.len(), 1);
        assert_eq!(
            quote!(#predicates).to_string(),
            quote!(T: ::nara_ui::binding::UiField).to_string()
        );
    }

    #[test]
    fn const_generic_names_do_not_shadow_generated_local_bindings() {
        let input: syn::DeriveInput = syn::parse_quote!(
            struct ConstShadow<const __nara_entry: usize, const __nara_map: usize> {
                values: [u8; __nara_entry],
                counts: [i32; __nara_map],
            }
        );
        let parsed = parse_struct(input.clone(), "UiBindable").unwrap();
        let tokens = expand_bindable_parsed(parsed, test_binding_path).unwrap();
        let implementation: syn::ItemImpl = syn::parse2(tokens).unwrap();
        let text = quote!(#implementation).to_string();
        assert!(text.contains("__nara_entry_"));
        assert!(text.contains("__nara_map_"));

        let from_parsed = parse_struct(input, "UiFromValue").unwrap();
        let from_tokens = expand_from_value_parsed(from_parsed, test_binding_path).unwrap();
        let from_impl: syn::ItemImpl = syn::parse2(from_tokens).unwrap();
        let from_text = quote!(#from_impl).to_string();
        assert!(from_text.contains("__nara_entry_"));
        assert!(from_text.contains("__nara_map_"));
    }
}
