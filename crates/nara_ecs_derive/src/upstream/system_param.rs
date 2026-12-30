// Adapted from bevy_ecs_macros 0.20.0, crates/bevy_ecs/macros/src/lib.rs.
// Upstream commit: b3bdd75becaffe9a16677cf5bae5bd6d198f052b.
// Licensed under MIT OR Apache-2.0; see ../../upstream/bevy-0.20.0/.
// Keep runtime, macro helpers and this extraction synchronized; see that directory's README.

use bevy_macro_utils::{ensure_no_collision, fq_std::FQResult, get_struct_fields};
use proc_macro::TokenStream;
use proc_macro2::Ident;
use quote::{ToTokens, format_ident, quote};
use syn::{DeriveInput, GenericParam, parse_quote};

/// Every lifecycle method and the builder use the same ordered tuple tree.
fn ordered_tuple(mut fields: Vec<proc_macro2::TokenStream>) -> proc_macro2::TokenStream {
    const LIMIT: usize = 16;
    while fields.len() > LIMIT {
        fields = fields
            .chunks(LIMIT)
            .map(|chunk| quote!((#(#chunk,)*)))
            .collect();
    }
    quote!((#(#fields,)*))
}

/// The state outlives any particular fetch. Bounds on a fetched lifetime must
/// therefore hold for every fetch, including the static state projection.
fn state_generics(generics: &syn::Generics, input: &TokenStream) -> syn::Result<syn::Generics> {
    let fetch: Vec<_> = generics
        .lifetimes()
        .map(|param| {
            let id = &param.lifetime.ident;
            (
                id,
                ensure_no_collision(format_ident!("__nara_fetch_{id}"), input.clone()),
            )
        })
        .collect();
    let mut state = generics.clone();
    state.params = state
        .params
        .into_iter()
        .filter(|g| !matches!(g, GenericParam::Lifetime(_)))
        .collect();
    let mut predicates = state
        .where_clause
        .take()
        .map(|w| w.predicates)
        .unwrap_or_default();
    for param in state.type_params_mut() {
        let ident = &param.ident;
        for bound in std::mem::take(&mut param.bounds) {
            predicates.push(parse_quote!(#ident: #bound));
        }
        param.colon_token = None;
    }
    for mut predicate in predicates {
        match &mut predicate {
            syn::WherePredicate::Lifetime(p) => {
                if p.lifetime.ident != "static"
                    && p.bounds.iter().any(|bound| bound.ident != p.lifetime.ident)
                {
                    return Err(syn::Error::new_spanned(
                        p,
                        "SystemParam fetch lifetimes are independent",
                    ));
                }
                continue;
            }
            syn::WherePredicate::Type(p) => {
                for bound in &mut p.bounds {
                    if let syn::TypeParamBound::Lifetime(lt) = bound
                        && (lt.ident == "s" || lt.ident == "w")
                    {
                        *lt = parse_quote!('static);
                    }
                }
                // Bind trait arguments independently of the builder and read-only
                // impl lifetimes, which are themselves named 'w and 's.
                let mut used = std::collections::BTreeSet::new();
                let tokens = rebind_fetch(p.to_token_stream(), &fetch, &mut used);
                if !used.is_empty() {
                    predicate = syn::parse2(tokens)?;
                    if let syn::WherePredicate::Type(rebound) = &mut predicate {
                        let binder = rebound.lifetimes.get_or_insert_default();
                        binder.lifetimes.extend(used.into_iter().map(|id| {
                            let lt = syn::Lifetime::new(&format!("'{id}"), id.span());
                            GenericParam::Lifetime(syn::LifetimeParam::new(lt))
                        }));
                    }
                }
            }
            _ => {}
        }
        state.make_where_clause().predicates.push(predicate);
    }
    Ok(state)
}

/// Replace only lifetime tokens, including those in parenthesized trait arguments.
fn rebind_fetch(
    tokens: proc_macro2::TokenStream,
    names: &[(&Ident, Ident)],
    used: &mut std::collections::BTreeSet<Ident>,
) -> proc_macro2::TokenStream {
    use proc_macro2::{Group, TokenTree};
    let mut apostrophe = false;
    tokens
        .into_iter()
        .map(|token| {
            let lifetime = apostrophe;
            apostrophe = matches!(&token, TokenTree::Punct(p) if p.as_char() == '\'');
            match token {
                TokenTree::Ident(id) if lifetime => {
                    let Some((_, fresh)) = names.iter().find(|(old, _)| **old == id) else {
                        return TokenTree::Ident(id);
                    };
                    used.insert(fresh.clone());
                    TokenTree::Ident(fresh.clone())
                }
                TokenTree::Group(group) => {
                    let mut rewritten =
                        Group::new(group.delimiter(), rebind_fetch(group.stream(), names, used));
                    rewritten.set_span(group.span());
                    TokenTree::Group(rewritten)
                }
                other => other,
            }
        })
        .collect()
}

pub(crate) fn derive_system_param(
    token_stream: TokenStream,
    ast: DeriveInput,
    path: &syn::Path,
) -> syn::Result<TokenStream> {
    let fields = get_struct_fields(&ast.data, "derive(SystemParam)")?;

    let field_locals = (0..fields.len())
        .map(|i| format_ident!("__nara_field{i}", span = proc_macro2::Span::mixed_site()))
        .collect::<Vec<_>>();
    let field_members = fields.members().collect::<Vec<_>>();
    let field_types = fields.iter().map(|f| &f.ty).collect::<Vec<_>>();

    let field_validation_names = fields.members().map(|m| format!("::{}", quote! { #m }));
    let mut field_validation_messages = Vec::with_capacity(fields.len());
    for attr in fields
        .iter()
        .map(|f| f.attrs.iter().find(|a| a.path().is_ident("system_param")))
    {
        let mut field_validation_message = None;
        if let Some(attr) = attr {
            attr.parse_nested_meta(|nested| {
                if nested.path.is_ident("validation_message") {
                    field_validation_message = Some(nested.value()?.parse()?);
                    Ok(())
                } else {
                    Err(nested.error("Unsupported attribute"))
                }
            })?;
        }
        field_validation_messages
            .push(field_validation_message.unwrap_or_else(|| quote! { err.message }));
    }

    let generics = ast.generics;

    // Emit an error if there's any unrecognized lifetime names.
    let w = format_ident!("w");
    let s = format_ident!("s");
    for lt in generics.lifetimes() {
        if let Some(bound) = lt
            .bounds
            .iter()
            .find(|bound| bound.ident != lt.lifetime.ident)
        {
            return Err(syn::Error::new_spanned(
                bound,
                "SystemParam fetch lifetimes are independent",
            ));
        }
        let ident = &lt.lifetime.ident;
        if ident != &w && ident != &s {
            return Err(syn::Error::new_spanned(
                lt,
                r#"invalid lifetime name: expected `'w` or `'s`
 'w -- refers to data stored in the World.
 's -- refers to data stored in the SystemParam's state.'"#,
            ));
        }
    }

    let (_, ty_generics, _) = generics.split_for_impl();
    let state = state_generics(&generics, &token_stream)?;
    let (state_impl, state_types, state_where) = state.split_for_impl();
    let state_args: Vec<_> = state
        .params
        .iter()
        .map(|p| match p {
            GenericParam::Type(t) => &t.ident,
            GenericParam::Const(c) => &c.ident,
            GenericParam::Lifetime(_) => unreachable!(),
        })
        .collect();
    let mut alias = state.clone();
    alias.params.insert(0, parse_quote!('s));
    alias.params.insert(0, parse_quote!('w));
    let (alias_params, _, _) = alias.split_for_impl();
    let shadowed_lifetimes: Vec<_> = generics.lifetimes().map(|_| quote!('_)).collect();
    let tuple_types = ordered_tuple(field_types.iter().map(ToTokens::to_token_stream).collect());
    let tuple_patterns =
        ordered_tuple(field_locals.iter().map(ToTokens::to_token_stream).collect());
    // Create a where clause for the `ReadOnlySystemParam` impl.
    // Ensure that each field implements `ReadOnlySystemParam`.
    let mut read_only_generics = state.clone();
    let read_only_where_clause = read_only_generics.make_where_clause();
    for field_type in &field_types {
        read_only_where_clause
            .predicates
            .push(syn::parse_quote!(#field_type: #path::system::ReadOnlySystemParam));
    }

    let fields_alias =
        ensure_no_collision(format_ident!("__StructFieldsAlias"), token_stream.clone());

    let struct_name = &ast.ident;
    let state_struct_visibility = &ast.vis;
    let state_struct_name =
        ensure_no_collision(format_ident!("__NaraFetchState"), token_stream.clone());

    let mut builder_name = None;
    for meta in ast
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("system_param"))
    {
        meta.parse_nested_meta(|nested| {
            if nested.path.is_ident("builder") {
                builder_name = Some(format_ident!("{struct_name}Builder"));
                Ok(())
            } else {
                Err(nested.error("Unsupported attribute"))
            }
        })?;
    }

    let builder = builder_name.map(|builder_name| {
        let builder_type_parameters: Vec<Ident> = (0..fields.len())
            .map(|index| ensure_no_collision(format_ident!("__NaraBuilder{index}"), token_stream.clone()))
            .collect();
        let builder_doc_comment = format!("A SystemParamBuilder for a [`{struct_name}`].");
        let body = match fields {
            syn::Fields::Named(_) => quote!({ #(#field_members: #builder_type_parameters,)* }),
            syn::Fields::Unnamed(_) => quote!((#(#builder_type_parameters,)*);),
            syn::Fields::Unit => quote!(;),
        };
        let builder_struct = quote! {
            #[doc = #builder_doc_comment]
            struct #builder_name<#(#builder_type_parameters,)*> #body
        };
        let mut builder_generics = state.clone();
        for lifetime in generics.lifetimes() {
            builder_generics.params.insert(0,GenericParam::Lifetime(lifetime.clone()));
        }
        for (param, ty) in builder_type_parameters.iter().zip(&field_types) {
            builder_generics.params.push(parse_quote!(
                #param: #path::system::SystemParamBuilder<#ty>
            ));
        }
        let (builder_params, _, where_clause) = builder_generics.split_for_impl();
        let generic_struct = quote!(#struct_name #ty_generics);
        let builder_impl = quote! {
            // SAFETY: This delegates to the `SystemParamBuilder` for tuples.
            unsafe impl #builder_params #path::system::SystemParamBuilder<#generic_struct> for #builder_name<#(#builder_type_parameters,)*>
                #where_clause
            {
                fn build(self, world: &mut #path::world::World) -> <#generic_struct as #path::system::SystemParam>::State {
                    let #builder_name { #(#field_members: #field_locals,)* } = self;
                    #state_struct_name {
                        state: #path::system::SystemParamBuilder::build(#tuple_patterns, world)
                    }
                }
            }
        };
        (builder_struct, builder_impl)
    });
    let (builder_struct, builder_impl) = builder.unzip();

    Ok(TokenStream::from(quote! {
        // We define the FetchState struct in an anonymous scope to avoid polluting the user namespace.
        // The struct can still be accessed via SystemParam::State, e.g. MessageReaderState can be accessed via
        // <MessageReader<'static, 'static, T> as SystemParam>::State
        const _: () = {
            // Allows rebinding the lifetimes of each field type.
            type #fields_alias #alias_params = #tuple_types;

            #[doc(hidden)]
            #state_struct_visibility struct #state_struct_name #state_impl #state_where {
                state: <#fields_alias::<'static, 'static, #(#state_args,)*> as #path::system::SystemParam>::State,
            }

            unsafe impl #state_impl #path::system::SystemParam for
                #struct_name <#(#shadowed_lifetimes,)* #(#state_args,)*> #state_where
            {
                type State = #state_struct_name #state_types;
                type Item<'w, 's> = #struct_name #ty_generics;

                fn init_state(world: &mut #path::world::World) -> Self::State {
                    #state_struct_name {
                        state: <#fields_alias::<'_, '_, #(#state_args,)*> as #path::system::SystemParam>::init_state(world),
                    }
                }

                fn init_access(
                    state: &Self::State,
                    system_meta: &mut #path::system::SystemMeta,
                    system_access: &mut #path::system::SystemAccess,
                    world: &mut #path::world::World
                ) {
                    <#fields_alias::<'_, '_, #(#state_args,)*> as #path::system::SystemParam>::init_access(&state.state, system_meta, system_access, world);
                }

                fn apply(state: &mut Self::State, system_meta: &#path::system::SystemMeta, world: &mut #path::world::World) {
                    <#fields_alias::<'_, '_, #(#state_args,)*> as #path::system::SystemParam>::apply(&mut state.state, system_meta, world);
                }

                fn queue(state: &mut Self::State, system_meta: &#path::system::SystemMeta, world: #path::world::DeferredWorld) {
                    <#fields_alias::<'_, '_, #(#state_args,)*> as #path::system::SystemParam>::queue(&mut state.state, system_meta, world);
                }

                #[inline]
                unsafe fn get_param<'w, 's>(
                    state: &'s mut Self::State,
                    system_meta: &#path::system::SystemMeta,
                    world: #path::world::unsafe_world_cell::UnsafeWorldCell<'w>,
                    change_tick: #path::change_detection::Tick,
                ) -> #FQResult<Self::Item<'w, 's>, #path::system::SystemParamValidationError> {
                    let #tuple_patterns = &mut state.state;
                    #(
                        let #field_locals = unsafe {
                            <#field_types as #path::system::SystemParam>::get_param(#field_locals, system_meta, world, change_tick)
                        }.map_err(|err| #path::system::SystemParamValidationError::new::<Self>(err.skipped, #field_validation_messages, #field_validation_names))?;
                    )*
                    #FQResult::Ok(#struct_name {
                        #(#field_members: #field_locals,)*
                    })
                }
            }

            // Safety: Each field is `ReadOnlySystemParam`, so this can only read from the `World`
            unsafe impl #alias_params #path::system::ReadOnlySystemParam for #struct_name #ty_generics #read_only_where_clause {}

            #builder_impl
        };

        #builder_struct
    }))
}
