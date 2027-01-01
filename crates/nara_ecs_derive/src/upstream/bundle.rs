// Adapted from bevy_ecs_macros 0.20.0, crates/bevy_ecs/macros/src/lib.rs.
// Upstream commit: b3bdd75becaffe9a16677cf5bae5bd6d198f052b.
// Licensed under MIT OR Apache-2.0; see ../../upstream/bevy-0.20.0/.
// Keep runtime, macro helpers and this extraction synchronized; see that directory's README.

use bevy_macro_utils::{
    fq_std::{FQDefault, FQIterator, FQOption},
    get_struct_fields,
};
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, format_ident, quote};
use syn::{DeriveInput, GenericParam, ext::IdentExt, visit::Visit};

#[derive(Default)]
struct Reserved(std::collections::BTreeSet<String>);
impl<'ast> Visit<'ast> for Reserved {
    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        self.0.insert(ident.unraw().to_string());
    }
}
impl Reserved {
    fn fresh(&self, stem: &str) -> syn::Ident {
        let mut name = stem.to_owned();
        while self.0.contains(&name) {
            name.push('X');
        }
        format_ident!("{name}")
    }
}

const BUNDLE_ATTRIBUTE_NAME: &str = "bundle";
const BUNDLE_ATTRIBUTE_IGNORE_NAME: &str = "ignore";
const BUNDLE_ATTRIBUTE_NO_FROM_COMPONENTS: &str = "ignore_from_components";

pub(crate) fn derive_bundle(ast: DeriveInput, ecs_path: &syn::Path) -> syn::Result<TokenStream2> {
    let mut ignore_from_components = false;
    for attr in ast
        .attrs
        .iter()
        .filter(|a| a.path().is_ident(BUNDLE_ATTRIBUTE_NAME))
    {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident(BUNDLE_ATTRIBUTE_NO_FROM_COMPONENTS) {
                return Err(meta.error(format!("Invalid bundle container attribute. Allowed attributes: `{BUNDLE_ATTRIBUTE_NO_FROM_COMPONENTS}`")));
            }
            crate::check_flag(&meta, ignore_from_components)?;
            ignore_from_components = true;
            Ok(())
        })?;
    }

    let fields = get_struct_fields(&ast.data, "derive(Bundle)")?;
    let mut active_field_types = Vec::new();
    let mut active_field_members = Vec::new();
    let mut active_field_locals = Vec::new();
    let mut inactive_field_members = Vec::new();
    for (field, member) in fields.iter().zip(fields.members()) {
        let mut ignore = false;
        for attr in field
            .attrs
            .iter()
            .filter(|a| a.path().is_ident(BUNDLE_ATTRIBUTE_NAME))
        {
            attr.parse_nested_meta(|meta| {
                if !meta.path.is_ident(BUNDLE_ATTRIBUTE_IGNORE_NAME) {
                    return Err(meta.error(format!(
                        "Invalid bundle attribute. Use `{BUNDLE_ATTRIBUTE_IGNORE_NAME}`"
                    )));
                }
                crate::check_flag(&meta, ignore)?;
                ignore = true;
                Ok(())
            })?;
        }
        if ignore {
            inactive_field_members.push(member);
        } else {
            active_field_types.push(&field.ty);
            active_field_members.push(member);
            active_field_locals.push(format_ident!(
                "field_{}",
                active_field_locals.len(),
                span = proc_macro2::Span::mixed_site()
            ));
        }
    }
    let mut reserved = Reserved::default();
    reserved.visit_derive_input(&ast);
    let context = reserved.fresh("__T");
    let callback = reserved.fresh("__F");
    let chain_ids = |method: syn::Ident| {
        active_field_types.iter().fold(quote!(::core::iter::empty()), |ids, ty| {
            quote!(#FQIterator::chain(#ids, <#ty as #ecs_path::bundle::Bundle>::#method(components)))
        })
    };
    let component_ids = chain_ids(format_ident!("component_ids"));
    let get_component_ids = chain_ids(format_ident!("get_component_ids"));
    let generics = ast.generics;
    // RPIT precise capture must include const and lifetime parameters as well as types.
    let generics_capture = generics.params.iter().map(|param| match param {
        GenericParam::Lifetime(param) => param.lifetime.to_token_stream(),
        GenericParam::Type(param) => param.ident.to_token_stream(),
        GenericParam::Const(param) => param.ident.to_token_stream(),
    });
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let struct_name = &ast.ident;

    let bundle_impl = quote! {
        // SAFETY:
        // - ComponentId is returned in field-definition-order. [get_components] uses field-definition-order
        // - `Bundle::get_components` is exactly once for each member. Rely's on the Component -> Bundle implementation to properly pass
        //   the correct `StorageType` into the callback.
        unsafe impl #impl_generics #ecs_path::bundle::Bundle for #struct_name #ty_generics #where_clause {
            fn component_ids(
                components: &mut #ecs_path::component::ComponentsRegistrator,
            ) -> impl #FQIterator<Item = #ecs_path::component::ComponentId> + use<#(#generics_capture,)*> {
                #component_ids
            }

            fn get_component_ids(
                components: &#ecs_path::component::Components,
            ) -> impl #FQIterator<Item = #FQOption<#ecs_path::component::ComponentId>> {
                #get_component_ids
            }
        }
    };

    let effects = super::ordered_tuple::<15>(
        active_field_types
            .iter()
            .map(|ty| quote!(<#ty as #ecs_path::bundle::DynamicBundle>::Effect))
            .collect(),
    );
    let dynamic_bundle_impl = quote! {
        impl #impl_generics #ecs_path::bundle::DynamicBundle for #struct_name #ty_generics #where_clause {
            type Effect = #effects;
            #[allow(unused_variables)]
            #[allow(non_snake_case, reason = "deconstruct_moving_ptr uses #active_field_locals as a local binding name")]
            #[inline]
            unsafe fn get_components(
                ptr: #ecs_path::ptr::MovingPtr<'_, Self>,
                func: &mut impl ::core::ops::FnMut(#ecs_path::component::StorageType, #ecs_path::ptr::OwningPtr<'_>)
            ) {
                use #ecs_path::__macro_exports::DebugCheckedUnwrap;

                #ecs_path::ptr::deconstruct_moving_ptr!({
                    let #struct_name { #(#active_field_members: #active_field_locals,)* #(#inactive_field_members: _,)* } = ptr;
                });
                #(
                    <#active_field_types as #ecs_path::bundle::DynamicBundle>::get_components(
                        #active_field_locals,
                        func
                    );
                )*
            }

            #[allow(unused_variables)]
            #[inline]
            unsafe fn apply_effect(
                ptr: #ecs_path::ptr::MovingPtr<'_, ::core::mem::MaybeUninit<Self>>,
                func: &mut #ecs_path::world::EntityWorldMut<'_>,
            ) {
                #ecs_path::ptr::deconstruct_moving_ptr!({
                    let MaybeUninit::<#struct_name> { #(#active_field_members: #active_field_locals,)* #(#inactive_field_members: _,)* } = ptr;
                });
                // SAFETY: get_components projected these same fields in declaration order.
                // Ignored fields were already dropped and must remain uninitialized here.
                #(
                    unsafe { <#active_field_types as #ecs_path::bundle::DynamicBundle>::apply_effect(#active_field_locals, func); }
                )*
            }
        }
    };

    let fqdefault = FQDefault.into_token_stream();
    let from_components_impl = (!ignore_from_components).then(|| quote! {
        // SAFETY:
        // - ComponentId is returned in field-definition-order. [from_components] uses field-definition-order
        unsafe impl #impl_generics #ecs_path::bundle::BundleFromComponents for #struct_name #ty_generics #where_clause {
            #[allow(unused_variables, non_snake_case)]
            unsafe fn from_components<#context, #callback>(ctx: &mut #context, func: &mut #callback) -> Self
            where
                #callback: ::core::ops::FnMut(&mut #context) -> #ecs_path::ptr::OwningPtr<'_>
            {
                Self {
                    #(#active_field_members: <#active_field_types as #ecs_path::bundle::BundleFromComponents>::from_components(ctx, &mut *func),)*
                    #(#inactive_field_members: #fqdefault::default(),)*
                }
            }
        }
    });
    Ok(quote! {
        #bundle_impl
        #from_components_impl
        #dynamic_bundle_impl
    })
}
