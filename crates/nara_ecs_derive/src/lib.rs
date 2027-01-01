use bevy_ecs_macro_logic::component::{DeriveComponent, StorageAttribute, StorageTy};
use bevy_macro_utils::{
    derive_label,
    fq_std::{FQSend, FQSync},
};
use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::{
    Attribute, DeriveInput, Error, Ident, LitStr, Path, Result, parse_macro_input, parse_quote,
};

mod upstream;

#[proc_macro_derive(Bundle, attributes(bundle, nara_ecs))]
pub fn derive_bundle(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    ecs_path(&input.attrs)
        .and_then(|ecs| upstream::bundle::derive_bundle(input, &ecs))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

#[proc_macro_derive(SystemParam, attributes(system_param, nara_ecs))]
pub fn derive_system_param(input: TokenStream) -> TokenStream {
    let tokens = input.clone();
    let input = parse_macro_input!(input as DeriveInput);
    let ecs = match ecs_path(&input.attrs) {
        Ok(ecs) => ecs,
        Err(error) => return error.into_compile_error().into(),
    };
    upstream::system_param::derive_system_param(tokens, input, &ecs)
        .unwrap_or_else(|error| error.into_compile_error().into())
}

#[proc_macro_derive(
    Component,
    attributes(
        component,
        require,
        relationship,
        relationship_target,
        entities,
        nara_ecs
    )
)]
pub fn derive_component(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_component(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_component(mut input: DeriveInput) -> Result<TokenStream2> {
    let component = DeriveComponent::parse(&input, StorageAttribute::Allowed)?;
    let ecs = ecs_path(&input.attrs)?;
    component_impl(component, &mut input, &ecs, StorageTy::Table)
}

fn component_impl(
    component: DeriveComponent,
    input: &mut DeriveInput,
    ecs: &Path,
    storage: StorageTy,
) -> Result<TokenStream2> {
    let implementation = component.impl_component(input, ecs, storage)?;
    // Bevy's clone specialization and required-component constructors use trait methods.
    Ok(quote! {
        const _: () = {
            use ::core::{convert::Into as _, default::Default as _};
            #implementation
        };
    })
}

#[proc_macro_derive(Resource, attributes(component, require, nara_ecs))]
pub fn derive_resource(input: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(input as DeriveInput);
    expand_resource(&mut input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand_resource(input: &mut DeriveInput) -> Result<TokenStream2> {
    let ecs = ecs_path(&input.attrs)?;
    let mut component = DeriveComponent::parse(input, StorageAttribute::Disallowed)?;
    if component.summary_tick {
        return Err(Error::new_spanned(
            &input.ident,
            "Resource uses sparse-set storage and cannot enable summary_tick",
        ));
    }
    let name = &input.ident;
    let (_, type_generics, _) = input.generics.split_for_impl();
    component.additional_requires.push(quote! {
        let resource_component_id = if let ::core::option::Option::Some(id) =
            required_components.components_registrator().component_id::<#name #type_generics>()
        {
            id
        } else {
            required_components.components_registrator().register_component::<#name #type_generics>()
        };
        required_components.register_required::<#ecs::resource::IsResource>(move || {
            #ecs::resource::IsResource::new(resource_component_id)
        });
    });
    let component_impl = component_impl(component, input, &ecs, StorageTy::SparseSet)?;
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #component_impl
        impl #impl_generics #ecs::resource::Resource for #name #type_generics #where_clause {}
    })
}

#[proc_macro_derive(Event, attributes(event, nara_ecs))]
pub fn derive_event(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    ecs_path(&input.attrs)
        .and_then(|ecs| upstream::event::derive_event(input, &ecs))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

#[proc_macro_derive(EntityEvent, attributes(entity_event, event_target, nara_ecs))]
pub fn derive_entity_event(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    ecs_path(&input.attrs)
        .and_then(|ecs| upstream::event::derive_entity_event(input, &ecs))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

#[proc_macro_derive(Message, attributes(nara_ecs))]
pub fn derive_message(input: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(input as DeriveInput);
    let ecs = match ecs_path(&input.attrs) {
        Ok(ecs) => ecs,
        Err(error) => return error.into_compile_error().into(),
    };
    input
        .generics
        .make_where_clause()
        .predicates
        .push(parse_quote!(Self: #FQSend + #FQSync + 'static));
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    quote! {
        impl #impl_generics #ecs::message::Message for #name #type_generics #where_clause {}
    }
    .into()
}

#[proc_macro_derive(ScheduleLabel, attributes(nara_ecs))]
pub fn derive_schedule_label(input: TokenStream) -> TokenStream {
    derive_ecs_label(input, "ScheduleLabel")
}

#[proc_macro_derive(SystemSet, attributes(nara_ecs))]
pub fn derive_system_set(input: TokenStream) -> TokenStream {
    derive_ecs_label(input, "SystemSet")
}

fn derive_ecs_label(input: TokenStream, trait_name: &str) -> TokenStream {
    let parsed = parse_macro_input!(input as DeriveInput);
    let mut path = match ecs_path(&parsed.attrs) {
        Ok(path) => path,
        Err(error) => return error.into_compile_error().into(),
    };
    path.segments.push(parse_quote!(schedule));
    path.segments
        .push(Ident::new(trait_name, Span::call_site()).into());
    derive_label(parsed, trait_name, &path)
}

fn check_flag(meta: &syn::meta::ParseNestedMeta<'_>, duplicate: bool) -> Result<()> {
    let path = &meta.path;
    if duplicate {
        return Err(meta.error(format!("duplicate flag {}", quote!(#path))));
    }
    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
        return Err(meta.error(format!("{} is a flag without arguments", quote!(#path))));
    }
    Ok(())
}

fn ecs_path(attrs: &[Attribute]) -> Result<Path> {
    let mut facade = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("nara_ecs")) {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("crate") {
                return Err(meta.error("expected `crate = \"path\"`"));
            }
            if facade.is_some() {
                return Err(meta.error("duplicate ECS crate path"));
            }
            let value = meta.value()?;
            facade = Some(if value.peek(LitStr) {
                value.parse::<LitStr>()?.parse_with(Path::parse_mod_style)?
            } else {
                value.call(Path::parse_mod_style)?
            });
            Ok(())
        })?;
    }
    let facade = match facade {
        Some(path) => path,
        None => facade_path()?,
    };
    Ok(parse_quote!(#facade::bevy_ecs))
}

fn facade_path() -> Result<Path> {
    // Cargo manifest discovery can see inactive optional and dev dependencies.
    for package in ["nara", "nara_ecs"] {
        let Ok(found) = crate_name(package) else {
            continue;
        };
        let root = dependency_root(
            package,
            found,
            std::env::var("CARGO_CRATE_NAME").as_deref().ok(),
        )?;
        return Ok(if package == "nara" {
            parse_quote!(#root::ecs)
        } else {
            root
        });
    }

    Err(Error::new(
        Span::call_site(),
        "nara ECS derives require a direct nara or nara_ecs dependency",
    ))
}

fn dependency_root(package: &str, found: FoundCrate, current: Option<&str>) -> Result<Path> {
    let dependency = match found {
        // Rustdoc inherits CARGO_CRATE_NAME but compiles examples in a separate crate.
        // The nara_ecs self-alias resolves in both that crate and the library.
        FoundCrate::Itself if package != "nara_ecs" && current == Some(package) => {
            return Ok(parse_quote!(crate));
        }
        FoundCrate::Itself => crate_ident(package)?,
        FoundCrate::Name(name) => crate_ident(&name)?,
    };
    Ok(parse_quote!(::#dependency))
}

fn crate_ident(name: &str) -> Result<Ident> {
    use syn::{ext::IdentExt, parse::Parser};

    // syn 2 also accepts the Rust 2024 keyword gen as an ordinary identifier.
    if let Ok(ident) = syn::parse_str::<Ident>(name)
        && name != "gen"
        && ident == name
    {
        return Ok(ident);
    }
    if !matches!(name, "self" | "super" | "crate" | "Self" | "_")
        && Ident::parse_any
            .parse_str(name)
            .is_ok_and(|ident| ident == name)
    {
        return Ok(Ident::new_raw(name, Span::call_site()));
    }
    Err(Error::new(
        Span::call_site(),
        format!("invalid dependency name {name:?}"),
    ))
}

#[cfg(test)]
mod tests {
    use crate::upstream::{bundle, event};
    use syn::parse_quote;

    #[test]
    fn invalid_bundle_attributes_keep_actionable_diagnostics() {
        let path = parse_quote!(::renamed_ecs);
        let container = parse_quote! {
            #[bundle(unknown)]
            struct Invalid;
        };
        assert_eq!(
            bundle::derive_bundle(container, &path)
                .unwrap_err()
                .to_string(),
            "Invalid bundle container attribute. Allowed attributes: `ignore_from_components`"
        );
        let field = parse_quote! {
            struct Invalid {
                #[bundle(unknown)]
                value: u32,
            }
        };
        assert_eq!(
            bundle::derive_bundle(field, &path).unwrap_err().to_string(),
            "Invalid bundle attribute. Use `ignore`"
        );
    }

    #[test]
    fn entity_events_reject_multiple_explicit_targets() {
        let path = parse_quote!(::renamed_ecs);
        for input in [
            parse_quote!(
                struct Named {
                    #[event_target]
                    entity: Entity,
                    #[event_target]
                    recipient: Entity,
                }
            ),
            parse_quote!(
                struct Tuple(#[event_target] Entity, #[event_target] Entity);
            ),
            parse_quote!(
                struct Repeated(
                    #[event_target]
                    #[event_target]
                    Entity,
                );
            ),
        ] {
            assert_eq!(
                event::derive_entity_event(input, &path)
                    .unwrap_err()
                    .to_string(),
                "duplicate #[event_target] attribute"
            );
        }
    }

    #[test]
    fn sparse_resources_reject_summary_ticks_but_table_components_allow_them() {
        let mut input = parse_quote! {
            #[nara_ecs(crate = "engine")] #[component(summary_tick)] struct Tick;
        };
        assert!(
            super::expand_resource(&mut input)
                .unwrap_err()
                .to_string()
                .contains("summary_tick")
        );
        assert!(
            super::expand_component(input)
                .unwrap()
                .to_string()
                .contains("HAS_SUMMARY_TICK")
        );
    }

    #[test]
    fn overrides_accept_only_quoted_or_unquoted_module_paths() {
        use quote::quote;
        for path in [quote!("::r#type::ecs"), quote!(::r#type::ecs)] {
            let ecs = super::ecs_path(&[parse_quote!(#[nara_ecs(crate = #path)])]).unwrap();
            assert_eq!(quote!(#ecs).to_string(), ":: r#type :: ecs :: bevy_ecs");
        }
        for path in [
            quote!("ecs<u32>"),
            quote!(ecs<u32>),
            quote!(""),
            quote!("::"),
            quote!(ecs::),
            quote!("a b"),
        ] {
            assert!(super::ecs_path(&[parse_quote!(#[nara_ecs(crate = #path)])]).is_err());
        }
    }

    #[test]
    fn bundle_flags_require_bare_unique_paths() {
        for input in [
            parse_quote!(
                #[bundle(ignore_from_components = true)]
                struct Bad;
            ),
            parse_quote!(
                #[bundle(ignore_from_components())]
                struct Bad;
            ),
            parse_quote!(
                #[bundle(ignore_from_components, ignore_from_components)]
                struct Bad;
            ),
            parse_quote!(
                struct Bad(#[bundle(ignore = true)] T);
            ),
            parse_quote!(
                struct Bad(#[bundle(ignore())] T);
            ),
            parse_quote!(
                struct Bad(
                    #[bundle(ignore)]
                    #[bundle(ignore)]
                    T,
                );
            ),
        ] {
            let err = bundle::derive_bundle(input, &parse_quote!(engine)).unwrap_err();
            assert!(err.to_string().contains("ignore"), "{err}");
        }
    }

    #[test]
    fn event_target_and_auto_propagate_are_path_only() {
        for input in [
            parse_quote!(
                struct Hit(#[event_target()] Entity);
            ),
            parse_quote!(
                struct Hit(#[event_target = true] Entity);
            ),
            parse_quote!(
                #[entity_event(auto_propagate = true)]
                struct Hit(Entity);
            ),
            parse_quote!(
                #[entity_event(auto_propagate())]
                struct Hit(Entity);
            ),
            parse_quote!(
                #[entity_event(auto_propagate, auto_propagate)]
                struct Hit(Entity);
            ),
        ] {
            let err = event::derive_entity_event(input, &parse_quote!(engine)).unwrap_err();
            assert!(
                err.to_string().contains("event_target")
                    || err.to_string().contains("auto_propagate"),
                "{err}"
            );
        }
    }

    #[test]
    fn itself_uses_crate_only_for_the_library_target() {
        use proc_macro_crate::FoundCrate;
        use quote::quote;
        for (package, current, expected) in [
            ("nara", Some("nara"), "crate"),
            ("nara", Some("integration"), ":: nara"),
            ("nara_ecs", Some("nara_ecs"), ":: nara_ecs"),
            ("nara_ecs", Some("integration"), ":: nara_ecs"),
            ("nara_ecs", None, ":: nara_ecs"),
        ] {
            let root = super::dependency_root(package, FoundCrate::Itself, current).unwrap();
            assert_eq!(quote!(#root).to_string(), expected);
        }
    }

    #[test]
    fn cargo_dependency_names_are_single_safe_identifiers() {
        for (name, expected) in [
            ("renderer", "renderer"),
            ("type", "r#type"),
            ("match", "r#match"),
            ("gen", "r#gen"),
        ] {
            assert_eq!(super::crate_ident(name).unwrap().to_string(), expected);
        }
        for name in [
            "self",
            "super",
            "crate",
            "Self",
            "_",
            "",
            "bad-name",
            "1st",
            "two names",
            "type ",
        ] {
            assert!(super::crate_ident(name).is_err(), "{name}");
        }
    }
}
