use super::*;

pub(super) fn expand_schema(input: DeriveInput) -> Result<TokenStream2> {
    require_concrete(&input.generics, "Schema")?;
    let args = parse_component_args(&input.attrs)?;
    if matches!(input.data, Data::Enum(_)) || args.transparent.is_some() || args.bitmask.is_some() {
        if let Some(validator) = args.validator {
            return Err(Error::new_spanned(
                validator,
                "validate requires a named component struct",
            ));
        }
        return values::expand_root_component(input, args);
    }
    let (fields, is_unit) = match input.data {
        Data::Struct(data) => match data.fields {
            Fields::Named(fields) => (fields.named, false),
            Fields::Unit => (Default::default(), true),
            other => {
                return Err(Error::new_spanned(
                    other,
                    "Schema requires a struct with named fields or a unit struct",
                ));
            }
        },
        Data::Enum(_) | Data::Union(_) => {
            return Err(Error::new(
                input.ident.span(),
                "Schema can only be derived for component structs",
            ));
        }
    };

    let (component_id, version_value) =
        component_identity(args.id, args.version, input.ident.span())?;
    let component_capabilities = args
        .component_capabilities
        .as_deref()
        .unwrap_or(Capability::DEFAULT);
    let default_field_capabilities = args
        .field_capabilities
        .as_deref()
        .unwrap_or(component_capabilities);

    let mut persistent_fields = Vec::with_capacity(fields.len());
    let mut field_ids = BTreeMap::new();
    for field in fields {
        let persistent = parse_field(
            field,
            false,
            Some((default_field_capabilities, component_capabilities)),
        )?;
        if persistent.metadata.skip.is_some() {
            persistent_fields.push(persistent);
            continue;
        }
        if let Some(previous_span) = field_ids.insert(persistent.id.value(), persistent.id.span()) {
            let mut error = Error::new(persistent.id.span(), "duplicate persistent field ID");
            error.combine(Error::new(previous_span, "first declared here"));
            return Err(error);
        }
        persistent_fields.push(persistent);
    }

    for field in &persistent_fields {
        if field.metadata.skip.is_some() {
            continue;
        }
        match (args.authoring_initial, &field.initial) {
            (Some(_), None) if args.use_default.is_none() => {
                return Err(Error::new(
                    field.ident.span(),
                    "authoring_initial requires an explicit `initial` literal on every field",
                ));
            }
            (None, Some(initial)) => {
                return Err(Error::new_spanned(
                    initial,
                    "field `initial` requires component `authoring_initial`",
                ));
            }
            _ => {}
        }
    }

    let mut tombstones = BTreeSet::new();
    for tombstone in &args.tombstones {
        if !tombstones.insert(tombstone.value()) {
            return Err(Error::new(tombstone.span(), "duplicate field tombstone"));
        }
        if field_ids.contains_key(&tombstone.value()) {
            return Err(Error::new(
                tombstone.span(),
                "field tombstone cannot reactivate an active field ID",
            ));
        }
    }

    let support = support_path(args.crate_path, input.ident.span())?;
    let name = input.ident;
    let (skipped, persistent_fields): (Vec<_>, Vec<_>) = persistent_fields
        .into_iter()
        .partition(|field| field.metadata.skip.is_some());
    let finite_literal_checks = finite_literal_checks(&name, &persistent_fields);
    let asset_demand_checks = asset_demand_checks(&name, &persistent_fields, &support);
    let (primary_alias, aliases) = args.aliases.split_first().map_or_else(
        || (LitStr::new(&name.unraw().to_string(), name.span()), &[][..]),
        |(first, rest)| (first.clone(), rest),
    );

    let group = args.group.map(|group| quote!(.with_group(#group)));
    let attributes = args.attributes.tokens(&support);
    let component_capability_tokens = component_capabilities
        .iter()
        .map(|capability| capability.tokens(&support));
    let tombstone_values = args.tombstones.iter();
    let use_default = args.use_default.is_some()
        && persistent_fields
            .iter()
            .any(|field| field.metadata.default.is_none());
    let component_defaults = use_default
        .then(|| quote!(let schema_defaults = <Self as ::core::default::Default>::default();));
    let field_schemas = persistent_fields
        .iter()
        .map(|field| field_schema(field, &support));
    let field_defaults = persistent_fields.iter().enumerate().map(|(index, field)| {
        let ident = &field.ident;
        let default = field_default(
            field,
            &support,
            use_default.then(|| quote!(schema_defaults.#ident)),
        );
        quote!(#index => #default)
    });
    let authoring_initial = if args.authoring_initial.is_some() {
        let from_default = persistent_fields
            .iter()
            .any(|field| field.initial.is_none());
        let values = persistent_fields.iter().map(|field| {
            let id = &field.id;
            let ty = &field.ty;
            let Some(initial) = &field.initial else {
                let ident = &field.ident;
                return quote!((#id, #support::encode_persistent_field(&initial_default.#ident)?));
            };
            let value = match initial {
                Expr::Lit(literal) if matches!(literal.lit, Lit::Str(_)) => {
                    quote!(<::std::string::String as ::core::convert::From<_>>::from(#initial))
                }
                _ => quote!(#initial),
            };
            quote_spanned!(initial.span()=> (#id, {
                let initial_value: #ty = #value;
                #support::encode_persistent_field(&initial_value)?
            }))
        });
        let value = if persistent_fields.is_empty() {
            quote!(#support::ComponentValue::map(::core::iter::empty::<(
                &'static ::core::primitive::str, #support::ComponentValue,
            )>()))
        } else {
            quote!(#support::ComponentValue::map([#(#values),*]))
        };
        let defaults = from_default
            .then(|| quote!(let initial_default = <Self as ::core::default::Default>::default();));
        quote!(.with_authoring_initial_value({ #defaults #value }))
    } else {
        TokenStream2::new()
    };
    let field_encoders = persistent_fields.iter().map(|field| {
        let ident = &field.ident;
        let id = &field.id;
        quote!((#id, &self.#ident))
    });
    let field_decoders = persistent_fields.iter().enumerate().map(|(index, field)| {
        let ident = &field.ident;
        let ty = &field.ty;
        quote!(#ident: #support::decode_persistent_field::<#ty>(value, &schema.fields()[#index])?)
    });
    let skipped_decoders = skipped
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let ty = &field.ty;
            let value = metadata::rust_default(
                field.metadata.default.as_ref().and_then(|d| d.as_deref()),
                ty,
            );
            quote!(#ident: #value)
        })
        .collect::<Vec<_>>();
    let component_decoder = if is_unit {
        quote!(Self)
    } else {
        quote!(Self { #(#field_decoders,)* #(#skipped_decoders,)* })
    };
    if is_unit && let Some(validator) = &args.validator {
        return Err(Error::new_spanned(
            validator,
            "validate requires a named component struct",
        ));
    }
    let component = Ident::new("__nara_reflect_component", Span::mixed_site());
    let validate_encode = args
        .validator
        .as_ref()
        .map(|validate| quote!(#validate(self)?;));
    let validate_decode = args
        .validator
        .as_ref()
        .map(|validate| quote!(#validate(&#component)?;));
    let validator = args.validator.as_ref().map(|validator| {
        quote! {
            .with_value_validator(|schema, value| {
                let #component = #component_decoder;
                #validator(&#component)
            })
        }
    });
    let field_access = field_accessors(&persistent_fields, args.validator.is_some(), &support);
    let schema_cache = schema_cache(&support);
    let postcard = postcard_methods(
        &persistent_fields,
        &skipped_decoders,
        &component,
        is_unit,
        args.validator.as_ref(),
        &support,
    );

    let build_fields = quote! {
        #support::component_fields(
            schema, &[#(#field_schemas),*], &|index| {
                ::core::result::Result::Ok(match index {
                    #(#field_defaults,)*
                    _ => ::core::option::Option::None,
                })
            },
        )
    };
    let finish_schema = if authoring_initial.is_empty() && validator.is_none() {
        build_fields
    } else {
        quote!(::core::result::Result::Ok(#build_fields? #authoring_initial #validator))
    };

    Ok(quote! {
        #finite_literal_checks
        #asset_demand_checks

        impl #support::Schema for #name {
            const COMPONENT_ID: &'static ::core::primitive::str = #component_id;

            fn type_schema() -> ::core::result::Result<#support::TypeSchema, #support::ComponentCodecError> {
                #component_defaults
                let schema = #support::component_schema(
                    <Self as #support::Schema>::COMPONENT_ID, #version_value,
                    #primary_alias, &[#(#aliases),*], &[#(#component_capability_tokens),*],
                    &[#(#tombstone_values),*],
                )? #group #attributes;
                #finish_schema
            }

            #schema_cache

            fn decode_component(
                value: #support::ComponentValueRef<'_>,
            ) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                let schema = <Self as #support::Schema>::cached_type_schema()?;
                #support::validate_component_structure(&schema, value)?;
                let #component = #component_decoder;
                #validate_decode
                ::core::result::Result::Ok(#component)
            }

            fn encode_component(
                &self,
            ) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = #support::encode_fields(&[#(#field_encoders),*])?;
                #support::validate_component_structure(
                    ::core::convert::AsRef::as_ref(&<Self as #support::Schema>::cached_type_schema()?),
                    &value,
                )?;
                #validate_encode
                ::core::result::Result::Ok(value)
            }

            #field_access
            #postcard
        }
    })
}

pub(super) fn schema_cache(support: &TokenStream2) -> TokenStream2 {
    quote! {
        fn cached_type_schema() -> ::core::result::Result<
            ::std::borrow::Cow<'static, #support::TypeSchema>,
            #support::ComponentCodecError,
        > {
            static CACHE: ::std::sync::OnceLock<#support::TypeSchema> = ::std::sync::OnceLock::new();
            #support::cached_schema(&CACHE, <Self as #support::Schema>::type_schema)
        }
    }
}
