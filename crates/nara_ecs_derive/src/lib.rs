use bevy_ecs_macro_logic::component::{DeriveComponent, StorageAttribute, StorageTy};
use bevy_macro_utils::derive_label;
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
    component.impl_component(&mut input, &ecs, StorageTy::Table)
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
    let component_impl = component.impl_component(input, &ecs, StorageTy::SparseSet)?;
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
    let input = parse_macro_input!(input as DeriveInput);
    let ecs = match ecs_path(&input.attrs) {
        Ok(ecs) => ecs,
        Err(error) => return error.into_compile_error().into(),
    };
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
            facade = Some(meta.value()?.parse::<LitStr>()?.parse::<Path>()?);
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
        let name = match crate_name(package) {
            Ok(FoundCrate::Itself) => package.to_owned(),
            Ok(FoundCrate::Name(name)) => name,
            Err(_) => continue,
        };
        let dependency = Ident::new(&name, Span::call_site());
        return Ok(if package == "nara" {
            parse_quote!(::#dependency::ecs)
        } else {
            parse_quote!(::#dependency)
        });
    }

    Err(Error::new(
        Span::call_site(),
        "nara ECS derives require a direct nara or nara_ecs dependency",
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
}
