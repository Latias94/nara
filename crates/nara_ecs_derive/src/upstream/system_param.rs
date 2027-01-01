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
    for predicate in predicates {
        match predicate {
            syn::WherePredicate::Lifetime(p) => {
                if p.lifetime.ident != "static"
                    && p.bounds.iter().any(|bound| bound.ident != p.lifetime.ident)
                {
                    return Err(syn::Error::new_spanned(
                        p,
                        "SystemParam fetch lifetimes are independent",
                    ));
                }
            }
            syn::WherePredicate::Type(p) => {
                // A trait bound may already quantify its own arguments. Split siblings
                // before hoisting that binder so it cannot capture another bound.
                for bound in &p.bounds {
                    let mut single = single_bound(&p, bound);
                    let mut visitor = FetchLifetimes {
                        names: &fetch,
                        used: Default::default(),
                        shadowed: Vec::new(),
                    };
                    visitor.enter_binder(single.lifetimes.as_ref());
                    visitor.ty(&mut single.bounded_ty);
                    for bound in &mut single.bounds {
                        visitor.bound(bound);
                    }
                    for id in visitor.used {
                        let lt = syn::Lifetime::new(&format!("'{id}"), id.span());
                        single
                            .lifetimes
                            .get_or_insert_default()
                            .lifetimes
                            .push(GenericParam::Lifetime(syn::LifetimeParam::new(lt)));
                    }
                    state
                        .make_where_clause()
                        .predicates
                        .push(syn::WherePredicate::Type(single));
                }
            }
            other => state.make_where_clause().predicates.push(other),
        }
    }
    Ok(state)
}

fn single_bound(predicate: &syn::PredicateType, bound: &syn::TypeParamBound) -> syn::PredicateType {
    let mut single = predicate.clone();
    let mut bound = bound.clone();
    if let syn::TypeParamBound::Trait(trait_bound) = &mut bound
        && let Some(inner) = &trait_bound.lifetimes
    {
        let outer = single.lifetimes.get_or_insert_default();
        let overlaps = inner.lifetimes.iter().any(|param| {
            matches!(param, GenericParam::Lifetime(a) if outer.lifetimes.iter().any(|other| {
                matches!(other, GenericParam::Lifetime(b) if a.lifetime == b.lifetime)
            }))
        });
        if !overlaps {
            outer.lifetimes.extend(inner.lifetimes.iter().cloned());
            trait_bound.lifetimes = None;
        }
    }
    single.bounds = std::iter::once(bound).collect();
    single
}

struct FetchLifetimes<'a> {
    names: &'a [(&'a Ident, Ident)],
    shadowed: Vec<Ident>,
    used: std::collections::BTreeSet<Ident>,
}

// This crate enables syn's read-only visitor. Walk only mutable type nodes here,
// keeping expressions, labels, attributes and macro arguments opaque.
impl FetchLifetimes<'_> {
    fn enter_binder(&mut self, binder: Option<&syn::BoundLifetimes>) {
        if let Some(binder) = binder {
            for param in &binder.lifetimes {
                if let GenericParam::Lifetime(p) = param {
                    self.shadowed.push(p.lifetime.ident.clone());
                }
            }
        }
    }
    fn lifetime(&mut self, lt: &mut syn::Lifetime) {
        if self.shadowed.contains(&lt.ident) {
            return;
        }
        if let Some((_, fresh)) = self.names.iter().find(|(old, _)| **old == lt.ident) {
            self.used.insert(fresh.clone());
            lt.ident = fresh.clone();
        }
    }
    fn bound(&mut self, bound: &mut syn::TypeParamBound) {
        match bound {
            syn::TypeParamBound::Lifetime(lt) => self.lifetime(lt),
            syn::TypeParamBound::PreciseCapture(capture) => {
                for param in &mut capture.params {
                    if let syn::CapturedParam::Lifetime(lt) = param {
                        self.lifetime(lt);
                    }
                }
            }
            syn::TypeParamBound::Trait(b) => {
                let scope = self.shadowed.len();
                self.enter_binder(b.lifetimes.as_ref());
                self.path(&mut b.path);
                self.shadowed.truncate(scope);
            }
            _ => {}
        }
    }
    fn output(&mut self, output: &mut syn::ReturnType) {
        if let syn::ReturnType::Type(_, ty) = output {
            self.ty(ty);
        }
    }
    fn arguments(&mut self, arguments: &mut syn::AngleBracketedGenericArguments) {
        use syn::GenericArgument as Arg;
        for argument in &mut arguments.args {
            match argument {
                Arg::Lifetime(lt) => self.lifetime(lt),
                Arg::Type(ty) => self.ty(ty),
                Arg::AssocType(a) => {
                    if let Some(g) = &mut a.generics {
                        self.arguments(g);
                    }
                    self.ty(&mut a.ty);
                }
                Arg::Constraint(c) => {
                    if let Some(g) = &mut c.generics {
                        self.arguments(g);
                    }
                    for bound in &mut c.bounds {
                        self.bound(bound);
                    }
                }
                _ => {}
            }
        }
    }
    fn path(&mut self, path: &mut syn::Path) {
        for segment in &mut path.segments {
            match &mut segment.arguments {
                syn::PathArguments::AngleBracketed(a) => self.arguments(a),
                syn::PathArguments::Parenthesized(p) => {
                    for input in &mut p.inputs {
                        self.ty(input);
                    }
                    self.output(&mut p.output);
                }
                syn::PathArguments::None => {}
            }
        }
    }
    fn ty(&mut self, ty: &mut syn::Type) {
        use syn::Type::*;
        match ty {
            Reference(r) => {
                if let Some(lt) = &mut r.lifetime {
                    self.lifetime(lt);
                }
                self.ty(&mut r.elem);
            }
            Path(p) => {
                if let Some(q) = &mut p.qself {
                    self.ty(&mut q.ty);
                }
                self.path(&mut p.path);
            }
            Group(g) => self.ty(&mut g.elem),
            Paren(p) => self.ty(&mut p.elem),
            Ptr(p) => self.ty(&mut p.elem),
            Array(a) => self.ty(&mut a.elem),
            Slice(s) => self.ty(&mut s.elem),
            Tuple(t) => {
                for ty in &mut t.elems {
                    self.ty(ty);
                }
            }
            BareFn(f) => {
                let scope = self.shadowed.len();
                self.enter_binder(f.lifetimes.as_ref());
                for input in &mut f.inputs {
                    self.ty(&mut input.ty);
                }
                self.output(&mut f.output);
                self.shadowed.truncate(scope);
            }
            TraitObject(t) => {
                for bound in &mut t.bounds {
                    self.bound(bound);
                }
            }
            ImplTrait(t) => {
                for bound in &mut t.bounds {
                    self.bound(bound);
                }
            }
            _ => {}
        }
    }
}

fn validation_message(attrs: &[syn::Attribute]) -> syn::Result<syn::Expr> {
    let mut message = None;
    for attr in attrs.iter().filter(|a| a.path().is_ident("system_param")) {
        attr.parse_nested_meta(|nested| {
            if !nested.path.is_ident("validation_message") {
                return Err(nested.error("Unsupported attribute, expected validation_message"));
            }
            if message.is_some() {
                return Err(nested.error("duplicate validation_message"));
            }
            message = Some(nested.value()?.parse::<syn::Expr>()?);
            Ok(())
        })?;
    }
    Ok(message.unwrap_or_else(|| parse_quote!(err.message)))
}

fn has_builder(attrs: &[syn::Attribute]) -> syn::Result<bool> {
    let mut builder = false;
    for attr in attrs.iter().filter(|a| a.path().is_ident("system_param")) {
        attr.parse_nested_meta(|nested| {
            if !nested.path.is_ident("builder") {
                return Err(nested.error("Unsupported attribute, expected builder"));
            }
            crate::check_flag(&nested, builder)?;
            builder = true;
            Ok(())
        })?;
    }
    Ok(builder)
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
    let field_validation_messages = fields
        .iter()
        .map(|field| validation_message(&field.attrs))
        .collect::<syn::Result<Vec<_>>>()?;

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

    let builder_name = has_builder(&ast.attrs)?.then(|| format_ident!("{}Builder", struct_name));
    let builder = builder_name.map(|builder_name| {
        let builder_type_parameters: Vec<Ident> = (0..fields.len())
            .map(|index| ensure_no_collision(format_ident!("__NaraBuilder{index}"), token_stream.clone()))
            .collect();
        let builder_doc_comment = format!("A SystemParamBuilder for a [`{struct_name}`].");
        let visibility = fields.iter().map(|field| &field.vis);
        let body = match fields {
            syn::Fields::Named(_) => quote!({ #(#visibility #field_members: #builder_type_parameters,)* }),
            syn::Fields::Unnamed(_) => quote!((#(#visibility #builder_type_parameters,)*);),
            syn::Fields::Unit => quote!(;),
        };
        let builder_struct = quote! {
            #[doc = #builder_doc_comment]
            #state_struct_visibility struct #builder_name<#(#builder_type_parameters,)*> #body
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
        let builder_alias = ensure_no_collision(format_ident!("__NaraParamBuilder"), token_stream.clone());
        let builder_impl = quote! {
            type #builder_alias<#(#builder_type_parameters,)*> = #builder_name<#(#builder_type_parameters,)*>;
            // SAFETY: This delegates to the `SystemParamBuilder` for tuples.
            unsafe impl #builder_params #path::system::SystemParamBuilder<#generic_struct> for #builder_alias<#(#builder_type_parameters,)*>
                #where_clause
            {
                fn build(self, world: &mut #path::world::World) -> <#generic_struct as #path::system::SystemParam>::State {
                    let Self { #(#field_members: #field_locals,)* } = self;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_message_is_one_expression_across_all_attributes() {
        let message: syn::Attribute =
            parse_quote!(#[system_param(validation_message = concat!("a", "b"),)]);
        let unknown: syn::Attribute = parse_quote!(#[system_param(bogus = 1)]);
        let trailing: syn::Attribute =
            parse_quote!(#[system_param(validation_message = "bad", bogus = 1)]);
        let duplicate: syn::Attribute =
            parse_quote!(#[system_param(validation_message = "a", validation_message = "b")]);
        let expr = validation_message(std::slice::from_ref(&message)).unwrap();
        assert!(matches!(expr, syn::Expr::Macro(_)));
        for (attrs, diagnostic) in [
            (vec![message.clone(), unknown], "Unsupported"),
            (vec![trailing], "Unsupported"),
            (vec![duplicate], "duplicate"),
            (vec![message.clone(), message], "duplicate"),
        ] {
            let err = validation_message(&attrs).err().unwrap();
            assert!(err.to_string().contains(diagnostic), "{err}");
        }
    }

    #[test]
    fn builder_requires_one_bare_flag() {
        for attrs in [
            vec![parse_quote!(#[system_param(builder = true)])],
            vec![parse_quote!(#[system_param(builder())])],
            vec![parse_quote!(#[system_param(builder, builder)])],
            vec![
                parse_quote!(#[system_param(builder)]),
                parse_quote!(#[system_param(builder)]),
            ],
        ] {
            assert!(
                has_builder(&attrs)
                    .unwrap_err()
                    .to_string()
                    .contains("builder")
            );
        }
    }

    #[test]
    fn nested_binders_only_hoist_disjoint_names() {
        let syn::WherePredicate::Type(predicate) =
            parse_quote!(for<'a> T: for<'a> A<'a> + for<'b> B<'a, 'b>)
        else {
            unreachable!()
        };
        for (bound, count) in predicate.bounds.iter().zip([1, 2]) {
            let single = single_bound(&predicate, bound);
            let binder = single.lifetimes.unwrap();
            assert_eq!(binder.lifetimes.len(), count);
            let syn::TypeParamBound::Trait(inner) = &single.bounds[0] else {
                unreachable!()
            };
            assert_eq!(inner.lifetimes.is_some(), count == 1);
        }
    }

    #[test]
    fn precise_capture_rewrites_only_unshadowed_fetch_lifetimes() {
        let mut bound = parse_quote!(use<'w, 's, T>);
        let names = [
            (&format_ident!("w"), format_ident!("fetch_w")),
            (&format_ident!("s"), format_ident!("fetch_s")),
        ];
        let mut visitor = FetchLifetimes {
            names: &names,
            shadowed: vec![format_ident!("s")],
            used: Default::default(),
        };
        visitor.bound(&mut bound);
        assert_eq!(
            quote!(#bound).to_string(),
            quote!(use<'fetch_w, 's, T>).to_string()
        );
        assert_eq!(visitor.used.len(), 1);
    }
}
