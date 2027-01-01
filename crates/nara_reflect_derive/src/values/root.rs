use super::*;

pub(crate) fn expand_root_component(
    input: DeriveInput,
    args: ComponentArgs,
) -> Result<TokenStream2> {
    let name = input.ident;
    let (id, version_value) = component_identity(args.id, args.version, name.span())?;
    let support = support_path(args.crate_path, name.span())?;
    if let Some(span) = args.authoring_initial
        && args.use_default.is_none()
    {
        return Err(Error::new(
            span,
            "authoring_initial requires a named-field component",
        ));
    }
    if let Some(span) = args.transparent
        && (args.bitmask.is_some() || matches!(input.data, Data::Enum(_)))
    {
        return Err(Error::new(
            span,
            "transparent requires an unannotated single-field tuple struct",
        ));
    }
    let capabilities = args
        .component_capabilities
        .as_deref()
        .unwrap_or(Capability::DEFAULT);
    let field_capabilities = args.field_capabilities.as_deref().unwrap_or(capabilities);
    let capabilities = capabilities
        .iter()
        .map(|capability| capability.tokens(&support));
    let field_capabilities = field_capabilities
        .iter()
        .map(|capability| capability.tokens(&support));
    let mut tombstones = BTreeSet::new();
    for tombstone in &args.tombstones {
        if !tombstones.insert(tombstone.value()) {
            return Err(Error::new(tombstone.span(), "duplicate field tombstone"));
        }
        if tombstone.value() == "value" {
            return Err(Error::new(
                tombstone.span(),
                "field tombstone cannot reactivate an active field ID",
            ));
        }
    }
    let tombstones = args.tombstones.iter();
    let (primary_alias, aliases) = args.aliases.split_first().map_or_else(
        || (LitStr::new(&name.unraw().to_string(), name.span()), &[][..]),
        |(first, rest)| (first.clone(), rest),
    );

    let group = args.group.map(|group| quote!(.with_group(#group)));
    let attributes = args.attributes.tokens(&support);
    let (implementation, codec, receiver, wrap) = if args.transparent.is_some() {
        let field = newtype_field(input.data, "transparent", name.span())?;
        let ty = field.ty;
        (
            TokenStream2::new(),
            quote!(#ty),
            quote!(&self.0),
            quote!(Self(value)),
        )
    } else {
        let implementation = value_impl(&name, input.data, args.bitmask, &support)?;
        (implementation, quote!(Self), quote!(self), quote!(value))
    };
    let (receiver_mut, lift_write) = if args.transparent.is_some() {
        (
            quote!(&mut self.0),
            quote!(update.map(
                |update| ::std::boxed::Box::new(move |component: &mut Self| update(
                    &mut component.0
                )) as _
            )),
        )
    } else {
        (quote!(self), quote!(update))
    };
    let default = if args.use_default.is_some() {
        let borrow = if args.transparent.is_some() {
            quote!(&default.0)
        } else {
            quote!(&default)
        };
        quote! {
            let default = <Self as ::core::default::Default>::default();
            let default_value = #support::encode_persistent_field(#borrow)?;
            let field = field.with_default_value(::core::clone::Clone::clone(&default_value));
        }
    } else {
        TokenStream2::new()
    };
    let authoring_initial = args
        .authoring_initial
        .map(|_| quote!(.with_authoring_initial_value(default_value)));
    let schema_cache = schema_cache(&support);
    let defaults = postcard_defaults(&support);
    Ok(quote! {
        #implementation

        impl #support::Schema for #name {
            const COMPONENT_ID: &'static ::core::primitive::str = #id;

            fn type_schema() -> ::core::result::Result<#support::TypeSchema, #support::ComponentCodecError> {
                let field = #support::ComponentFieldSchema::required(
                    #support::ComponentFieldId::new("value"),
                    "value",
                    #support::ComponentFieldPath::empty(),
                    <#codec as #support::SchemaValue>::value_shape()?,
                )
                .with_capabilities([#(#field_capabilities),*])
                .with_reference_capabilities()
                .with_editor_hint(<#codec as #support::SchemaValue>::EDITOR_HINT);
                #default
                ::core::result::Result::Ok(#support::component_schema(
                    <Self as #support::Schema>::COMPONENT_ID, #version_value,
                    #primary_alias, &[#(#aliases),*], &[#(#capabilities),*], &[#(#tombstones),*],
                )? #group #attributes .with_fields([field])
                #authoring_initial)
            }

            #schema_cache

            fn decode_component(
                input: #support::ComponentValueRef<'_>,
            ) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                #support::validate_component_value(
                    ::core::convert::AsRef::as_ref(&<Self as #support::Schema>::cached_type_schema()?), input,
                )?;
                let value = <#codec as #support::SchemaValue>::decode(input, "value")?;
                ::core::result::Result::Ok(#wrap)
            }

            fn encode_component(&self) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = #support::encode_persistent_field(#receiver)?;
                #support::validate_component_value(
                    ::core::convert::AsRef::as_ref(&<Self as #support::Schema>::cached_type_schema()?), &value,
                )?;
                ::core::result::Result::Ok(value)
            }

            fn get_field(&self, path: &#support::ComponentFieldPath)
                -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError>
            {
                #support::read_persistent_field(#receiver, path)
            }

            fn set_field(&mut self, path: &#support::ComponentFieldPath, value: #support::ComponentValue)
                -> ::core::result::Result<(), #support::ComponentCodecError>
            {
                let schema = <Self as #support::Schema>::cached_type_schema()?;
                #support::update_schema_field(#receiver_mut, path, value, &schema.fields()[0])
            }

            const NATIVE_TRANSACTION_FIELDS: ::core::primitive::bool = true;

            fn prepare_field_write(
                &self,
                path: &#support::ComponentFieldPath,
                value: #support::ComponentValue,
                schema: &#support::TypeSchema,
                staged: &mut ::core::option::Option<#support::ComponentValue>,
            ) -> ::core::result::Result<
                ::core::option::Option<#support::PreparedValueWrite<Self>>,
                #support::ComponentCodecError,
            > {
                let update = <Self as #support::Schema>::prepare_native_field(
                    #receiver, path, value, &schema.fields()[0], staged,
                )?;
                ::core::result::Result::Ok(#lift_write)
            }

            #support::__schema_postcard_methods! {
                #defaults
                fn encode_postcard_with_limits(&self, limits: #support::PostcardLimits) -> ::core::result::Result<::std::vec::Vec<::core::primitive::u8>, #support::ComponentCodecError> {
                    let mut bytes = ::std::vec::Vec::new();
                    let mut budget = #support::PostcardElementBudget::with_limit(limits.max_elements);
                    #support::write_postcard_field_with_budget(&mut bytes, #receiver, "<root>", &mut budget)?;
                    ::core::result::Result::Ok(bytes)
                }

                fn decode_postcard_with_limits(mut bytes: &[::core::primitive::u8], limits: #support::PostcardLimits) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                    let mut budget = #support::PostcardElementBudget::with_limit(limits.max_elements);
                    let value: #codec = #support::read_postcard_field_with_budget(&mut bytes, "<root>", &mut budget)?;
                    #support::finish_postcard(bytes)?;
                    ::core::result::Result::Ok(#wrap)
                }

                fn visit_postcard_references(
                    &self,
                    visit: &mut dyn ::core::ops::FnMut(#support::PostcardReference),
                ) -> ::core::result::Result<(), #support::ComponentCodecError> {
                    #support::visit_postcard_field_references(#receiver, visit)
                }
            }
        }
    })
}
