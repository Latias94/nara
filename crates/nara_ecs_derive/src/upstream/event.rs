// Adapted from bevy_ecs_macros 0.20.1, crates/bevy_ecs/macros/src/event.rs.
// Upstream commit: a0577b5c6a7b208719dd761c5c6a7a539e472a97.
// Licensed under MIT OR Apache-2.0; see ../../upstream/bevy-0.20.0/.

use bevy_macro_utils::fq_std::{FQInto, FQSend, FQSync};
use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{
    Data, DataStruct, DeriveInput, Fields, Generics, Index, Lifetime, Member, Path, Result, Token,
    Type, ext::IdentExt, parse_quote, spanned::Spanned,
};

const EVENT: &str = "event";
const ENTITY_EVENT: &str = "entity_event";
const PROPAGATE: &str = "propagate";
const AUTO_PROPAGATE: &str = "auto_propagate";
const TRIGGER: &str = "trigger";
const EVENT_TARGET: &str = "event_target";

pub(crate) fn derive_event(mut ast: DeriveInput, bevy_ecs_path: &Path) -> Result<TokenStream> {
    ast.generics
        .make_where_clause()
        .predicates
        .push(parse_quote! { Self: #FQSend + #FQSync + 'static });

    let mut processed_attrs = Vec::new();
    let mut trigger: Option<Type> = None;

    for attr in ast.attrs.iter().filter(|attr| attr.path().is_ident(EVENT)) {
        attr.parse_nested_meta(|meta| match meta.path.get_ident() {
            Some(ident) if processed_attrs.iter().any(|i| ident == i) => {
                Err(meta.error(format!("duplicate attribute: {ident}")))
            }
            Some(ident) if ident == TRIGGER => {
                trigger = Some(meta.value()?.parse()?);
                processed_attrs.push(TRIGGER);
                Ok(())
            }
            Some(ident) => Err(meta.error(format!("unsupported attribute: {ident}"))),
            None => Err(meta.error("expected identifier")),
        })?;
    }

    let trigger = if let Some(trigger) = trigger {
        quote! {#trigger}
    } else {
        quote! {#bevy_ecs_path::event::GlobalTrigger}
    };

    let struct_name = &ast.ident;
    let lifetime = trigger_lifetime(&ast.generics);
    let (impl_generics, type_generics, where_clause) = &ast.generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics #bevy_ecs_path::event::Event for #struct_name #type_generics #where_clause {
            type Trigger<#lifetime> = #trigger;
        }
    })
}

pub(crate) fn derive_entity_event(
    mut ast: DeriveInput,
    bevy_ecs_path: &Path,
) -> Result<TokenStream> {
    ast.generics
        .make_where_clause()
        .predicates
        .push(parse_quote! { Self: #FQSend + #FQSync + 'static });

    let mut auto_propagate = false;
    let mut propagate = false;
    let mut traversal: Option<Type> = None;
    let mut trigger: Option<Type> = None;

    let mut processed_attrs = Vec::new();

    for attr in ast
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident(ENTITY_EVENT))
    {
        attr.parse_nested_meta(|meta| match meta.path.get_ident() {
            Some(ident) if processed_attrs.iter().any(|i| ident == i) => {
                Err(meta.error(format!("duplicate attribute: {ident}")))
            }
            Some(ident) if ident == AUTO_PROPAGATE => {
                crate::check_flag(&meta, auto_propagate)?;
                propagate = true;
                auto_propagate = true;
                processed_attrs.push(AUTO_PROPAGATE);
                Ok(())
            }
            Some(ident) if ident == PROPAGATE => {
                propagate = true;
                if meta.input.peek(Token![=]) {
                    traversal = Some(meta.value()?.parse()?);
                }
                processed_attrs.push(PROPAGATE);
                Ok(())
            }
            Some(ident) if ident == TRIGGER => {
                trigger = Some(meta.value()?.parse()?);
                processed_attrs.push(TRIGGER);
                Ok(())
            }
            Some(ident) => Err(meta.error(format!("unsupported attribute: {ident}"))),
            None => Err(meta.error("expected identifier")),
        })?;
    }

    if trigger.is_some() && propagate {
        return Err(syn::Error::new(
            ast.span(),
            "Cannot define both #[entity_event(trigger)] and #[entity_event(propagate)]",
        ));
    }

    let entity_field = get_event_target_field(&ast)?;

    let struct_name = &ast.ident;
    let lifetime = trigger_lifetime(&ast.generics);
    let (impl_generics, type_generics, where_clause) = &ast.generics.split_for_impl();

    let trigger = if let Some(trigger) = trigger {
        quote! {#trigger}
    } else if propagate {
        let traversal = traversal
            .unwrap_or_else(|| parse_quote! { &'static #bevy_ecs_path::hierarchy::ChildOf});
        quote! {#bevy_ecs_path::event::PropagateEntityTrigger<#auto_propagate, Self, #traversal>}
    } else {
        quote! {#bevy_ecs_path::event::EntityTrigger}
    };

    let set_entity_event_target_impl = if propagate {
        quote! {
            impl #impl_generics #bevy_ecs_path::event::SetEntityEventTarget for #struct_name #type_generics #where_clause {
                fn set_event_target(&mut self, entity: #bevy_ecs_path::entity::Entity) {
                    self.#entity_field = #FQInto::into(entity);
                }
            }
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        impl #impl_generics #bevy_ecs_path::event::Event for #struct_name #type_generics #where_clause {
            type Trigger<#lifetime> = #trigger;
        }

        impl #impl_generics #bevy_ecs_path::event::EntityEvent for #struct_name #type_generics #where_clause {
            fn event_target(&self) -> #bevy_ecs_path::entity::Entity {
                #bevy_ecs_path::entity::ContainsEntity::entity(&self.#entity_field)
            }
        }

        #set_entity_event_target_impl
    })
}

fn trigger_lifetime(generics: &Generics) -> Lifetime {
    // A custom trigger can refer to 'a when the event does not already bind that name.
    let used = |name: &str| {
        generics
            .lifetimes()
            .any(|param| param.lifetime.ident == name)
    };
    if !used("a") {
        return Lifetime::new("'a", Span::call_site());
    }
    let mut name = String::from("__nara_event_trigger");
    while used(&name) {
        name.push('_');
    }
    Lifetime::new(&format!("'{name}"), Span::call_site())
}

/// Chooses the explicit target, with a default for named `entity` and newtype fields.
fn get_event_target_field(ast: &DeriveInput) -> Result<Member> {
    let Data::Struct(DataStruct { fields, .. }) = &ast.data else {
        return Err(syn::Error::new(
            ast.span(),
            "EntityEvent can only be derived for structs.",
        ));
    };
    let mut target = None;
    for (index, field) in fields.iter().enumerate() {
        for attr in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident(EVENT_TARGET))
        {
            attr.meta.require_path_only().map_err(|err| {
                syn::Error::new(err.span(), "event_target is a flag without arguments")
            })?;
            if target.is_some() {
                return Err(syn::Error::new(
                    attr.span(),
                    "duplicate #[event_target] attribute",
                ));
            }
            target = Some(match &field.ident {
                Some(ident) => Member::Named(ident.clone()),
                None => Member::Unnamed(Index::from(index)),
            });
        }
    }
    if let Some(target) = target {
        return Ok(target);
    }
    match fields {
        Fields::Named(fields) => fields.named.iter()
            .filter_map(|field| field.ident.as_ref())
            .find(|&ident| ident.unraw() == "entity")
            .map(|ident| Member::Named(ident.clone()))
            .ok_or_else(|| syn::Error::new(
                fields.span(),
                "EntityEvent derive expected a field named 'entity' or a field annotated with #[event_target]."
            )),
        Fields::Unnamed(fields) if fields.unnamed.len() == 1 => Ok(Member::Unnamed(Index::from(0))),
        Fields::Unnamed(fields) => Err(syn::Error::new(
                fields.span(),
                "EntityEvent derive expected unnamed structs with one field or with a field annotated with #[event_target].",
        )),
        Fields::Unit => Err(syn::Error::new(
            fields.span(),
            "EntityEvent derive does not work on unit structs. Your type must have a field to store the `Entity` target, such as `Attack(Entity)` or `Attack { entity: Entity }`.",
        )),
    }
}
