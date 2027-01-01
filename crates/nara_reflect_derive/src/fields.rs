use super::*;

pub(super) fn field_accessors(
    fields: &[PersistentField],
    has_validator: bool,
    support: &TokenStream2,
) -> TokenStream2 {
    if fields.is_empty() {
        return TokenStream2::new();
    }
    let readers = fields.iter().map(|field| {
        let ident = &field.ident;
        let id = &field.id;
        quote!(#id => #support::read_persistent_field(&self.#ident, &relative))
    });
    let writers = fields.iter().enumerate().map(|(index, field)| {
        let ident = &field.ident;
        let id = &field.id;
        quote!(#id => #support::update_schema_field(
            &mut self.#ident, &relative, value, &<Self as #support::Schema>::cached_type_schema()?.fields()[#index],
        ))
    });
    let preparers = fields.iter().enumerate().map(|(index, field)| {
        let ident = &field.ident;
        let id = &field.id;
        quote!(#id => {
            let update = <Self as #support::Schema>::prepare_native_field(
                &self.#ident, &relative, value, &schema.fields()[#index], staged,
            )?;
            ::core::result::Result::Ok(update.map(|update| {
                ::std::boxed::Box::new(move |component: &mut Self| update(&mut component.#ident)) as _
            }))
        })
    });
    let set_and_prepare = if has_validator {
        quote! {
            fn set_field(&mut self, path: &#support::ComponentFieldPath, value: #support::ComponentValue)
                -> ::core::result::Result<(), #support::ComponentCodecError>
            {
                let schema = <Self as #support::Schema>::cached_type_schema()?;
                let mut staged = ::core::option::Option::None;
                if let ::core::option::Option::Some(write) =
                    <Self as #support::Schema>::prepare_field_write(self, path, value, &schema, &mut staged)?
                {
                    write(self);
                }
                ::core::result::Result::Ok(())
            }

            fn prepare_field_write_unvalidated(
                &self,
                path: &#support::ComponentFieldPath,
                value: #support::ComponentValue,
                schema: &#support::TypeSchema,
                staged: &mut ::core::option::Option<#support::ComponentValue>,
            ) -> ::core::result::Result<
                ::core::option::Option<::std::boxed::Box<dyn ::core::ops::FnOnce(&mut Self)>>,
                #support::ComponentCodecError,
            > {
                if staged.is_none() {
                    *staged = ::core::option::Option::Some(
                        <Self as #support::Schema>::encode_component(self)?,
                    );
                }
                let (field, relative) = #support::split_field_path(path)?;
                match field {
                    #(#preparers,)*
                    _ => ::core::result::Result::Err(#support::ComponentCodecError::missing_field(field)),
                }
            }

            fn prepare_field_write(
                &self,
                path: &#support::ComponentFieldPath,
                value: #support::ComponentValue,
                schema: &#support::TypeSchema,
                staged: &mut ::core::option::Option<#support::ComponentValue>,
            ) -> ::core::result::Result<
                ::core::option::Option<::std::boxed::Box<dyn ::core::ops::FnOnce(&mut Self)>>,
                #support::ComponentCodecError,
            > {
                let previous = ::core::clone::Clone::clone(&*staged);
                match <Self as #support::Schema>::prepare_field_write_unvalidated(
                    self, path, value, schema, staged,
                ) {
                    ::core::result::Result::Ok(write) => {
                        if let ::core::option::Option::Some(candidate) = staged.as_ref()
                            && let ::core::result::Result::Err(error) =
                                #support::validate_component_value(schema, candidate)
                        {
                            *staged = previous;
                            return ::core::result::Result::Err(error);
                        }
                        ::core::result::Result::Ok(write)
                    }
                    ::core::result::Result::Err(error) => {
                        *staged = previous;
                        ::core::result::Result::Err(error)
                    }
                }
            }
        }
    } else {
        quote! {
            fn set_field(&mut self, path: &#support::ComponentFieldPath, value: #support::ComponentValue)
                -> ::core::result::Result<(), #support::ComponentCodecError>
            {
                let (field, relative) = #support::split_field_path(path)?;
                match field {
                    #(#writers,)*
                    _ => ::core::result::Result::Err(#support::ComponentCodecError::missing_field(field)),
                }
            }

            fn prepare_field_write(
                &self,
                path: &#support::ComponentFieldPath,
                value: #support::ComponentValue,
                schema: &#support::TypeSchema,
                staged: &mut ::core::option::Option<#support::ComponentValue>,
            ) -> ::core::result::Result<
                ::core::option::Option<::std::boxed::Box<dyn ::core::ops::FnOnce(&mut Self)>>,
                #support::ComponentCodecError,
            > {
                let (field, relative) = #support::split_field_path(path)?;
                match field {
                    #(#preparers,)*
                    _ => ::core::result::Result::Err(#support::ComponentCodecError::missing_field(field)),
                }
            }
        }
    };
    quote! {
        const NATIVE_TRANSACTION_FIELDS: ::core::primitive::bool = true;

        fn get_field(&self, path: &#support::ComponentFieldPath)
            -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError>
        {
            if path.is_empty() {
                return <Self as #support::Schema>::encode_component(self);
            }
            let (field, relative) = #support::split_field_path(path)?;
            match field {
                #(#readers,)*
                _ => ::core::result::Result::Err(#support::ComponentCodecError::missing_field(field)),
            }
        }

        #set_and_prepare
    }
}

pub(super) fn finite_literal_checks(name: &Ident, fields: &[PersistentField]) -> TokenStream2 {
    let mut checks = TokenStream2::new();
    for field in fields {
        if let Some(initial) = &field.initial {
            checks.extend(finite_literal_check(
                name,
                &field.ident,
                initial,
                "authoring initial float must be finite for its field type",
            ));
        }
        if let Some(range) = &field.range {
            for (_, value) in [range.min.as_ref(), range.max.as_ref()]
                .into_iter()
                .flatten()
            {
                checks.extend(finite_literal_check(
                    name,
                    &field.ident,
                    value,
                    "range bounds must be finite for their field type",
                ));
            }
        }
    }
    checks
}

fn finite_literal_check(name: &Ident, field: &Ident, value: &Expr, message: &str) -> TokenStream2 {
    if !matches!(initial_scalar_literal(value), Ok(literal) if is_float_literal(literal)) {
        return TokenStream2::new();
    }
    // The unselected field access preserves its actual Rust type, including aliases and Self.
    // An item-level constant is evaluated by cargo check even when no schema is constructed.
    quote_spanned! {value.span()=>
        const _: () = {
            let value = match ::core::option::Option::<&#name>::None {
                ::core::option::Option::Some(component) => component.#field,
                ::core::option::Option::None => #value,
            };
            ::core::assert!(value.is_finite(), #message);
        };
    }
}

pub(super) fn asset_demand_checks(
    name: &Ident,
    fields: &[PersistentField],
    support: &TokenStream2,
) -> TokenStream2 {
    let mut checks = TokenStream2::new();
    for field in fields {
        let Some((_, span)) = field.asset_demand else {
            continue;
        };
        let ty = &field.ty;
        // The local impl preserves Self in associated field types without inspecting type names.
        // Forcing its constant from an item-level constant checks even unused schema providers.
        checks.extend(quote_spanned! {span=>
            const _: () = {
                trait __NaraAssetDemandCheck {
                    const VALID: ();
                }
                impl __NaraAssetDemandCheck for #name {
                    const VALID: () = ::core::assert!(
                        <#ty as #support::SchemaValue>::HAS_ASSET_REFERENCES,
                        "asset_demand requires at least one AssetRef leaf in the field type"
                    );
                }
                <#name as __NaraAssetDemandCheck>::VALID
            };
        });
    }
    checks
}

pub(super) fn field_schema(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
    let ty = &field.ty;
    let shape_fn = field_shape_fn(field, support);
    let id = &field.id;
    let primary_alias = &field.aliases[0];
    let aliases = &field.aliases[1..];
    let capabilities = field
        .capabilities
        .iter()
        .map(|capability| capability.tokens(support));
    let metadata = field.metadata.tokens(support);
    let hint = if field.metadata.color_srgb.is_some() {
        quote!(::core::option::Option::Some(#support::ComponentFieldEditorHint::LinearRgba))
    } else {
        quote!(<#ty as #support::SchemaValue>::EDITOR_HINT)
    };
    quote! {
        #support::FieldDescriptor {
            id: #id,
            alias: #primary_alias,
            aliases: &[#(#aliases),*],
            capabilities: &[#(#capabilities),*],
            hint: #hint,
            shape: #shape_fn,
            metadata: |field| ::core::result::Result::Ok(field #metadata),
        }
    }
}

pub(super) fn field_shape_fn(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
    let ty = &field.ty;
    if field.asset_demand.is_none() && field.range.is_none() {
        return quote!(<#ty as #support::SchemaValue>::value_shape);
    }
    if field.range.is_none()
        && let Some((demand, span)) = field.asset_demand
    {
        let demand = demand.tokens(support);
        return quote_spanned! {span=>
            || <#ty as #support::SchemaValue>::value_shape()?
                .with_asset_reference_demand(#demand)
                .map_err(|error| #support::ComponentCodecError::Message(::std::string::ToString::to_string(&error)))
        };
    }
    let shape = field_shape(field, support);
    quote!(|| ::core::result::Result::Ok(#shape))
}

pub(super) fn field_shape(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
    let ty = &field.ty;
    let shape = quote!(<#ty as #support::SchemaValue>::value_shape()?);
    let shape = match field.asset_demand {
        Some((demand, span)) => {
            let demand = demand.tokens(support);
            quote_spanned! {span=>
                #shape.with_asset_reference_demand(#demand)
                    .map_err(|error| #support::ComponentCodecError::Message(::std::string::ToString::to_string(&error)))?
            }
        }
        None => shape,
    };
    let interval = field.range.as_ref().map(|range| {
        let bound_tokens = |bound: &Option<(bool, Expr)>| match bound {
            None => quote!(::core::option::Option::None),
            Some((inclusive, value)) => {
                let variant = if *inclusive {
                    format_ident!("Included")
                } else {
                    format_ident!("Excluded")
                };
                quote!(::core::option::Option::Some(#support::ComponentNumericBound::#variant({
                    let bound: #ty = #value;
                    bound
                })))
            }
        };
        let min = bound_tokens(&range.min);
        let max = bound_tokens(&range.max);
        quote! { .with_numeric_interval(
            <#ty as #support::PersistentNumericField>::numeric_interval(#min, #max)?
        ) }
    });
    quote!((#shape) #interval)
}

pub(super) fn field_default(
    field: &PersistentField,
    support: &TokenStream2,
    fallback: Option<TokenStream2>,
) -> TokenStream2 {
    let ty = &field.ty;
    match &field.metadata.default {
        Some(default) => {
            let value = metadata::rust_default(default.as_deref(), ty);
            quote!(::core::option::Option::Some(#support::encode_persistent_field(&#value)?))
        }
        None => match fallback {
            Some(value) => {
                quote!(::core::option::Option::Some(#support::encode_persistent_field(&#value)?))
            }
            None => quote!(<#ty as #support::SchemaValue>::default_value()),
        },
    }
}
