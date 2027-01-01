#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, ExprRange, Field, Fields, Ident, Lit, LitInt,
    LitStr, Path, Result, Token, Type, ext::IdentExt, parse_macro_input, spanned::Spanned,
};

mod metadata;
mod values;

use metadata::{Attributes, FieldMetadata};

/// Derives a native component schema and its codecs.
///
/// A component declares `#[schema(id = "game.Health", version = 1)]`. Fields use their
/// Rust names unless given a stable `id`. `#[schema(default)]` on the type uses its Rust
/// `Default` for omitted fields. Field defaults can override it individually.
/// Add extension metadata to the type or a field with `#[schema(attr("editor.group" = "Combat"))]`.
/// A named component can use `#[schema(validate = Self::validate)]` to check its decoded
/// fields together. The function takes `&Self` and returns `Result<(), ComponentCodecError>`.
#[proc_macro_derive(Schema, attributes(schema))]
pub fn derive_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_schema(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Derives the schema and codecs for a value that does not need to be an ECS component.
#[proc_macro_derive(SchemaValue, attributes(schema))]
pub fn derive_schema_value(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    values::expand_value(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Capability {
    Scene,
    Inspect,
    Edit,
    AssetRef,
    EntityRef,
}

impl Capability {
    fn parse(ident: &Ident) -> Result<Self> {
        match ident.to_string().as_str() {
            "scene" => Ok(Self::Scene),
            "inspect" => Ok(Self::Inspect),
            "edit" => Ok(Self::Edit),
            "asset_ref" => Ok(Self::AssetRef),
            "entity_ref" => Ok(Self::EntityRef),
            _ => Err(Error::new(
                ident.span(),
                "unsupported canonical-v1 component capability",
            )),
        }
    }

    fn tokens(self, support: &TokenStream2) -> TokenStream2 {
        let variant = match self {
            Self::Scene => format_ident!("Scene"),
            Self::Inspect => format_ident!("Inspect"),
            Self::Edit => format_ident!("Edit"),
            Self::AssetRef => format_ident!("AssetRef"),
            Self::EntityRef => format_ident!("EntityRef"),
        };
        quote!(#support::ComponentCapability::#variant)
    }

    fn is_component_capability(self) -> bool {
        matches!(self, Self::Scene | Self::Inspect | Self::Edit)
    }
}

#[derive(Default)]
struct ComponentArgs {
    id: Option<LitStr>,
    version: Option<LitInt>,
    aliases: Vec<LitStr>,
    component_capabilities: Option<Vec<Capability>>,
    field_capabilities: Option<Vec<Capability>>,
    tombstones: Vec<LitStr>,
    crate_path: Option<Path>,
    authoring_initial: Option<Span>,
    group: Option<LitStr>,
    use_default: Option<Span>,
    attributes: Attributes,
    transparent: Option<Span>,
    bitmask: Option<values::Bitmask>,
    validator: Option<Path>,
}

#[derive(Default)]
struct FieldArgs {
    id: Option<LitStr>,
    aliases: Vec<LitStr>,
    capabilities: Option<Vec<Capability>>,
    initial: Option<Expr>,
    range: Option<NumericRange>,
    asset_demand: Option<(AssetDemand, Span)>,
    metadata: FieldMetadata,
}

struct PersistentField {
    ident: Ident,
    ty: Type,
    id: LitStr,
    aliases: Vec<LitStr>,
    capabilities: Vec<Capability>,
    initial: Option<Expr>,
    range: Option<NumericRange>,
    asset_demand: Option<(AssetDemand, Span)>,
    metadata: FieldMetadata,
}

#[derive(Clone, Copy)]
enum AssetDemand {
    Immediate,
    Deferred,
}

impl AssetDemand {
    fn parse(ident: &Ident) -> Result<Self> {
        match ident.to_string().as_str() {
            "immediate" => Ok(Self::Immediate),
            "deferred" => Ok(Self::Deferred),
            _ => Err(Error::new(
                ident.span(),
                "asset_demand must be `immediate` or `deferred`",
            )),
        }
    }

    fn tokens(self, support: &TokenStream2) -> TokenStream2 {
        let variant = match self {
            Self::Immediate => format_ident!("Immediate"),
            Self::Deferred => format_ident!("Deferred"),
        };
        quote!(#support::AssetReferenceDemand::#variant)
    }
}

#[derive(Default)]
struct NumericRange {
    min: Option<(bool, Expr)>,
    max: Option<(bool, Expr)>,
}

fn expand_schema(input: DeriveInput) -> Result<TokenStream2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            input.generics,
            "Schema supports only non-generic structs",
        ));
    }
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

    let component_id = require(args.id, input.ident.span(), "missing component `id`")?;
    let version = require(
        args.version,
        input.ident.span(),
        "missing component `version`",
    )?;
    let version_value = version.base10_parse::<u32>()?;
    if version_value == 0 {
        return Err(Error::new(
            version.span(),
            "component version must be non-zero",
        ));
    }
    let component_capabilities = args
        .component_capabilities
        .unwrap_or_else(|| vec![Capability::Scene, Capability::Inspect, Capability::Edit]);
    let default_field_capabilities = args
        .field_capabilities
        .unwrap_or_else(|| component_capabilities.clone());
    validate_component_capabilities(&component_capabilities, input.ident.span())?;
    validate_field_subset(
        &default_field_capabilities,
        &component_capabilities,
        input.ident.span(),
    )?;

    let mut persistent_fields = Vec::with_capacity(fields.len());
    let mut field_ids = BTreeMap::new();
    for field in fields {
        let persistent = parse_field(
            field,
            false,
            Some((&default_field_capabilities, &component_capabilities)),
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

    let support = support_path(args.crate_path)?;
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
            let value = metadata::rust_default(field.metadata.default.as_ref(), ty);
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
    let validate_encode = args
        .validator
        .as_ref()
        .map(|validate| quote!(#validate(self)?;));
    let validate_decode = args
        .validator
        .as_ref()
        .map(|validate| quote!(#validate(&component)?;));
    let validator = args.validator.as_ref().map(|validator| {
        quote! {
            .with_value_validator(|schema, value| {
                let component = #component_decoder;
                #validator(&component)
            })
        }
    });
    let field_access = field_accessors(&persistent_fields, args.validator.is_some(), &support);
    let schema_cache = schema_cache(&support);
    let postcard = postcard_methods(
        &persistent_fields,
        &skipped_decoders,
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
                let component = #component_decoder;
                #validate_decode
                ::core::result::Result::Ok(component)
            }

            fn encode_component(
                &self,
            ) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = #support::encode_fields(&[#(#field_encoders),*])?;
                #support::validate_component_structure(
                    &*<Self as #support::Schema>::cached_type_schema()?, &value,
                )?;
                #validate_encode
                ::core::result::Result::Ok(value)
            }

            #field_access
            #postcard
        }
    })
}

fn schema_cache(support: &TokenStream2) -> TokenStream2 {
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

fn field_accessors(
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
                let previous = staged.clone();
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

fn postcard_defaults(support: &TokenStream2) -> TokenStream2 {
    quote! {
        fn encode_postcard(&self) -> ::core::result::Result<::std::vec::Vec<::core::primitive::u8>, #support::ComponentCodecError> {
            <Self as #support::Schema>::encode_postcard_with_limits(self, <#support::PostcardLimits as ::core::default::Default>::default())
        }
        fn decode_postcard(bytes: &[::core::primitive::u8]) -> ::core::result::Result<Self, #support::ComponentCodecError> {
            <Self as #support::Schema>::decode_postcard_with_limits(bytes, <#support::PostcardLimits as ::core::default::Default>::default())
        }
    }
}

fn postcard_methods(
    fields: &[PersistentField],
    skipped_decoders: &[TokenStream2],
    is_unit: bool,
    validator: Option<&Path>,
    support: &TokenStream2,
) -> TokenStream2 {
    let writes = fields.iter().map(|field| {
        let ident = &field.ident;
        let id = &field.id;
        quote!((#id, &self.#ident))
    });
    let reads = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let id = &field.id;
        quote!(#ident: #support::read_postcard_field_with_budget::<#ty>(&mut bytes, #id, &mut budget)?)
    });
    let references = fields.iter().map(|field| {
        let ident = &field.ident;
        match field.asset_demand {
            Some((demand, _)) => {
                let demand = demand.tokens(support);
                quote!(#support::visit_postcard_field_references_with_demand(
                    &self.#ident,
                    ::core::option::Option::Some(#demand),
                    _visit,
                )?;)
            }
            None => quote!(#support::visit_postcard_field_references(&self.#ident, _visit)?;),
        }
    });
    let constructed = if is_unit {
        quote!(Self)
    } else {
        quote!(Self { #(#reads,)* #(#skipped_decoders,)* })
    };
    let write_checks = postcard_checks(fields, |ident| quote!(self.#ident), support);
    let read_checks = postcard_checks(fields, |ident| quote!(component.#ident), support);
    let validate_write = validator.map(|validate| quote!(#validate(self)?;));
    let validate_read = validator.map(|validate| quote!(#validate(&component)?;));
    let mutable = (!fields.is_empty()).then(|| quote!(mut));
    let defaults = postcard_defaults(support);
    let budget = (!fields.is_empty())
        .then(|| quote!(let mut budget = #support::PostcardElementBudget::with_limit(_limits.max_elements);));
    quote! {
        #support::__schema_postcard_methods! {
            #defaults
            fn encode_postcard_with_limits(&self, _limits: #support::PostcardLimits) -> ::core::result::Result<::std::vec::Vec<::core::primitive::u8>, #support::ComponentCodecError> {
                #write_checks
                #validate_write
                #support::encode_postcard_fields(&[#(#writes),*], _limits)
            }

            fn decode_postcard_with_limits(#mutable bytes: &[::core::primitive::u8], _limits: #support::PostcardLimits) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                #budget
                let component = #constructed;
                #support::finish_postcard(bytes)?;
                #read_checks
                #validate_read
                ::core::result::Result::Ok(component)
            }

            fn visit_postcard_references(
                &self,
                _visit: &mut dyn ::core::ops::FnMut(#support::PostcardReference),
            ) -> ::core::result::Result<(), #support::ComponentCodecError> {
                #(#references)*
                ::core::result::Result::Ok(())
            }
        }
    }
}

fn postcard_checks(
    fields: &[PersistentField],
    access: impl Fn(&Ident) -> TokenStream2,
    support: &TokenStream2,
) -> TokenStream2 {
    let checks = fields.iter().map(|field| {
        let id = &field.id;
        let value = access(&field.ident);
        let ty = &field.ty;
        let choices = field.metadata.choices.as_ref().map(|choices| quote! {
            #support::check_postcard_choice(&#value, #id, &[#(#choices),*])?;
        });
        let range = field.range.as_ref().map(|range| {
            let min = range.min.as_ref().map(|(inclusive, bound)| {
                let compare = if *inclusive { quote!(>=) } else { quote!(>) };
                quote! {
                    let minimum: #ty = #bound;
                    if !(#value #compare minimum) {
                        return ::core::result::Result::Err(#support::ComponentCodecError::invalid_field(#id, "value in schema range"));
                    }
                }
            });
            let max = range.max.as_ref().map(|(inclusive, bound)| {
                let compare = if *inclusive { quote!(<=) } else { quote!(<) };
                quote! {
                    let maximum: #ty = #bound;
                    if !(#value #compare maximum) {
                        return ::core::result::Result::Err(#support::ComponentCodecError::invalid_field(#id, "value in schema range"));
                    }
                }
            });
            quote!({ #min #max })
        });
        quote!(#choices #range)
    });
    quote!(#(#checks)*)
}

fn parse_component_args(attributes: &[Attribute]) -> Result<ComponentArgs> {
    let mut args = ComponentArgs::default();
    for attribute in attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            if meta.path.is_ident("id") {
                set_once(&mut args.id, meta.value()?.parse()?, meta.path.span(), "id")
            } else if meta.path.is_ident("version") {
                set_once(
                    &mut args.version,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "version",
                )
            } else if meta.path.is_ident("alias") {
                args.aliases.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("validate") {
                set_once(
                    &mut args.validator,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "validate",
                )
            } else if meta.path.is_ident("group") {
                set_once(
                    &mut args.group,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "group",
                )
            } else if meta.path.is_ident("transparent") {
                let span = meta.path.span();
                set_once(&mut args.transparent, span, span, "transparent")
            } else if meta.path.is_ident("bitmask") {
                let span = meta.path.span();
                set_once(
                    &mut args.bitmask,
                    values::Bitmask::parse(meta)?,
                    span,
                    "bitmask",
                )
            } else if meta.path.is_ident("attr") {
                args.attributes.parse(&meta)
            } else if meta.path.is_ident("default") {
                let span = meta.path.span();
                set_once(&mut args.use_default, span, span, "default")
            } else if meta.path.is_ident("component_capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                set_once(
                    &mut args.component_capabilities,
                    capabilities,
                    span,
                    "component_capabilities",
                )
            } else if meta.path.is_ident("field_capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                set_once(
                    &mut args.field_capabilities,
                    capabilities,
                    span,
                    "field_capabilities",
                )
            } else if meta.path.is_ident("tombstone") {
                args.tombstones.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("crate") {
                let literal: LitStr = meta.value()?.parse()?;
                let path = literal.parse()?;
                set_once(&mut args.crate_path, path, meta.path.span(), "crate")
            } else if meta.path.is_ident("authoring_initial") {
                set_once(
                    &mut args.authoring_initial,
                    meta.path.span(),
                    meta.path.span(),
                    "authoring_initial",
                )
            } else {
                Err(meta.error("unsupported Schema attribute"))
            }
        })?;
    }
    Ok(args)
}

fn reject_cfg_attrs(attrs: &[Attribute]) -> Result<()> {
    if let Some(attribute) = attrs
        .iter()
        .find(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
    {
        return Err(Error::new_spanned(
            attribute,
            "configuration-dependent persistent fields are not supported",
        ));
    }
    Ok(())
}

fn parse_field(
    field: Field,
    tuple_payload: bool,
    component_capabilities: Option<(&[Capability], &[Capability])>,
) -> Result<PersistentField> {
    reject_cfg_attrs(&field.attrs)?;
    let ident = field
        .ident
        .ok_or_else(|| Error::new_spanned(&field.ty, "persistent field must be named"))?;
    let mut args = FieldArgs::default();
    for attribute in field
        .attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            if tuple_payload && (meta.path.is_ident("default") || meta.path.is_ident("id")) {
                return Err(Error::new_spanned(
                    &meta.path,
                    "a tuple payload cannot declare default or id",
                ));
            }
            if component_capabilities.is_none()
                && [
                    "alias",
                    "capabilities",
                    "initial",
                    "read_only",
                    "color_srgb",
                    "step",
                    "unit",
                    "tooltip",
                    "attr",
                ]
                .iter()
                .any(|name| meta.path.is_ident(name))
            {
                return Err(meta.error("attribute is only supported on component fields"));
            }
            if meta.path.is_ident("id") {
                set_once(&mut args.id, meta.value()?.parse()?, meta.path.span(), "id")
            } else if meta.path.is_ident("alias") {
                args.aliases.push(meta.value()?.parse()?);
                Ok(())
            } else if meta.path.is_ident("capabilities") {
                let span = meta.path.span();
                let capabilities = parse_capabilities(meta)?;
                set_once(&mut args.capabilities, capabilities, span, "capabilities")
            } else if meta.path.is_ident("initial") {
                set_once(
                    &mut args.initial,
                    meta.value()?.parse()?,
                    meta.path.span(),
                    "initial",
                )
            } else if meta.path.is_ident("range") {
                let span = meta.path.span();
                let range = parse_numeric_range(meta)?;
                set_once(&mut args.range, range, span, "range")
            } else if meta.path.is_ident("asset_demand") {
                let ident: Ident = meta.value()?.parse()?;
                let demand = AssetDemand::parse(&ident)?;
                set_once(
                    &mut args.asset_demand,
                    (demand, ident.span()),
                    meta.path.span(),
                    "asset_demand",
                )
            } else if args.metadata.parse(&meta)? {
                Ok(())
            } else {
                Err(meta.error("unsupported persistent field attribute"))
            }
        })?;
    }
    if let Some(span) = args.metadata.skip
        && (args.id.is_some()
            || !args.aliases.is_empty()
            || args.capabilities.is_some()
            || args.initial.is_some()
            || args.range.is_some()
            || args.asset_demand.is_some()
            || args.metadata.has_editor_metadata())
    {
        return Err(Error::new(
            span,
            "skip cannot be combined with authored field metadata",
        ));
    }
    let id = args
        .id
        .unwrap_or_else(|| LitStr::new(&ident.unraw().to_string(), ident.span()));
    if args.aliases.is_empty() {
        args.aliases.push(id.clone());
    }
    let (default_capabilities, component_capabilities) = component_capabilities.unwrap_or_default();
    let mut capabilities = args
        .capabilities
        .unwrap_or_else(|| default_capabilities.to_vec());
    validate_field_subset(&capabilities, component_capabilities, ident.span())?;
    if args.metadata.read_only.is_some() {
        capabilities.retain(|capability| *capability != Capability::Edit);
    }
    if let Some(initial) = &args.initial {
        validate_initial_literal(initial)?;
    }
    Ok(PersistentField {
        ident,
        ty: field.ty,
        id,
        aliases: args.aliases,
        capabilities,
        initial: args.initial,
        range: args.range,
        asset_demand: args.asset_demand,
        metadata: args.metadata,
    })
}

fn parse_numeric_range(meta: syn::meta::ParseNestedMeta<'_>) -> Result<NumericRange> {
    if meta.input.peek(Token![=]) {
        let range: ExprRange = meta.value()?.parse()?;
        let inclusive = matches!(range.limits, syn::RangeLimits::Closed(_));
        let min = range
            .start
            .map(|value| numeric_literal(*value).map(|value| (true, value)))
            .transpose()?;
        let max = range
            .end
            .map(|value| numeric_literal(*value).map(|value| (inclusive, value)))
            .transpose()?;
        if min.is_none() && max.is_none() {
            return Err(meta.error("range requires at least one bound"));
        }
        return Ok(NumericRange { min, max });
    }
    let mut range = NumericRange::default();
    meta.parse_nested_meta(|bound| {
        let (side, inclusive) = if bound.path.is_ident("min_inclusive") {
            (&mut range.min, true)
        } else if bound.path.is_ident("min_exclusive") {
            (&mut range.min, false)
        } else if bound.path.is_ident("max_inclusive") {
            (&mut range.max, true)
        } else if bound.path.is_ident("max_exclusive") {
            (&mut range.max, false)
        } else {
            return Err(bound
                .error("expected min_inclusive, min_exclusive, max_inclusive or max_exclusive"));
        };
        if side.is_some() {
            return Err(bound.error("a range may declare each endpoint only once"));
        }
        let value = numeric_literal(bound.value()?.parse()?)?;
        *side = Some((inclusive, value));
        Ok(())
    })?;
    if range.min.is_none() && range.max.is_none() {
        return Err(meta.error("range requires at least one bound"));
    }
    Ok(range)
}

fn numeric_literal(value: Expr) -> Result<Expr> {
    if matches!(
        initial_scalar_literal(&value),
        Ok(Lit::Int(_) | Lit::Float(_))
    ) {
        Ok(value)
    } else {
        Err(Error::new_spanned(
            value,
            "range bounds must be numeric literals or negative numeric literals",
        ))
    }
}

fn initial_scalar_literal(initial: &Expr) -> Result<&Lit> {
    let literal = match initial {
        Expr::Lit(literal) => &literal.lit,
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => match unary.expr.as_ref() {
            Expr::Lit(literal) if matches!(literal.lit, Lit::Int(_) | Lit::Float(_)) => {
                &literal.lit
            }
            _ => {
                return Err(Error::new_spanned(
                    initial,
                    "initial must be a scalar literal or negative numeric literal",
                ));
            }
        },
        _ => {
            return Err(Error::new_spanned(
                initial,
                "initial must be a scalar literal or negative numeric literal",
            ));
        }
    };
    Ok(literal)
}

fn validate_initial_literal(initial: &Expr) -> Result<()> {
    let literal = initial_scalar_literal(initial)?;
    match literal {
        Lit::Bool(_) | Lit::Str(_) | Lit::Int(_) | Lit::Float(_) => Ok(()),
        _ => Err(Error::new_spanned(
            initial,
            "initial must be a scalar literal or negative numeric literal",
        )),
    }
}

fn is_float_literal(literal: &Lit) -> bool {
    match literal {
        Lit::Float(_) => true,
        // Rust permits integer-shaped float literals; syn preserves their lexical shape.
        Lit::Int(literal) => matches!(literal.suffix(), "f32" | "f64"),
        _ => false,
    }
}

fn finite_literal_checks(name: &Ident, fields: &[PersistentField]) -> TokenStream2 {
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

fn asset_demand_checks(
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

fn parse_capabilities(meta: syn::meta::ParseNestedMeta<'_>) -> Result<Vec<Capability>> {
    let mut capabilities = BTreeSet::new();
    meta.parse_nested_meta(|nested| {
        let Some(ident) = nested.path.get_ident() else {
            return Err(nested.error("capability must be a single identifier"));
        };
        let capability = Capability::parse(ident)?;
        if !capabilities.insert(capability) {
            return Err(nested.error("duplicate component capability"));
        }
        Ok(())
    })?;
    Ok(capabilities.into_iter().collect())
}

fn validate_component_capabilities(capabilities: &[Capability], span: Span) -> Result<()> {
    if capabilities
        .iter()
        .any(|capability| !capability.is_component_capability())
    {
        return Err(Error::new(
            span,
            "asset_ref and entity_ref are field-only capabilities",
        ));
    }
    Ok(())
}

fn validate_field_subset(field: &[Capability], component: &[Capability], span: Span) -> Result<()> {
    if let Some(capability) = field
        .iter()
        .find(|capability| capability.is_component_capability() && !component.contains(capability))
    {
        return Err(Error::new(
            span,
            format!("field capability {capability:?} exceeds component capability"),
        ));
    }
    Ok(())
}

fn field_schema(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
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

fn field_shape_fn(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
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

fn field_shape(field: &PersistentField, support: &TokenStream2) -> TokenStream2 {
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

fn field_default(
    field: &PersistentField,
    support: &TokenStream2,
    fallback: Option<TokenStream2>,
) -> TokenStream2 {
    let ty = &field.ty;
    match &field.metadata.default {
        Some(default) => {
            let value = metadata::rust_default(Some(default), ty);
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

fn support_path(explicit: Option<Path>) -> Result<TokenStream2> {
    if let Some(path) = explicit {
        return Ok(quote!(#path::__macro_support));
    }
    for package in ["nara_reflect", "nara"] {
        // The package's doctests compile in an external crate. Both libraries alias their
        // own crate name so this path also works when expanding inside the library itself.
        let name = match crate_name(package) {
            Ok(FoundCrate::Itself) => Ident::new(package, Span::call_site()),
            Ok(FoundCrate::Name(name)) => syn::parse_str::<Ident>(&name)
                .or_else(|_| syn::parse_str::<Ident>(&format!("r#{name}")))?,
            Err(_) => continue,
        };
        return Ok(quote!(::#name::__macro_support));
    }
    Err(Error::new(
        Span::call_site(),
        "Schema requires a direct nara or nara_reflect dependency; use #[schema(crate = \"path\")] to override it",
    ))
}

fn set_once<T>(slot: &mut Option<T>, value: T, span: Span, name: &str) -> Result<()> {
    if slot.is_some() {
        return Err(Error::new(span, format!("duplicate `{name}` attribute")));
    }
    *slot = Some(value);
    Ok(())
}

fn require<T>(value: Option<T>, span: Span, message: &str) -> Result<T> {
    value.ok_or_else(|| Error::new(span, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;
    #[test]
    fn tuple_payload_rejects_record_only_attributes() {
        for attr in [quote!(default), quote!(id = "other")] {
            let input = parse_quote!(
                #[schema(crate = "reflect")]
                enum State {
                    #[schema(discriminant = 0)]
                    Active(#[schema(#attr)] u32),
                }
            );
            assert!(values::expand_value(input).is_err());
        }
    }
    #[test]
    fn conditional_variants_and_newtypes_are_rejected_before_expansion() {
        for input in [
            parse_quote!(
                #[schema(crate = "reflect")]
                enum State {
                    #[cfg(any())]
                    #[schema(discriminant = 1)]
                    Active,
                }
            ),
            parse_quote!(
                #[schema(crate = "reflect", bitmask(bits = 8))]
                struct Flags(#[cfg_attr(any(), doc = "x")] u8);
            ),
        ] {
            assert!(values::expand_value(input).is_err());
        }
    }
    #[test]
    fn invalid_steps_are_macro_errors() {
        for step in [quote!(0), quote!(-0.1), quote!(1e400), quote!(1e40f32)] {
            let field = parse_quote!(#[schema(step=#step)] size:f32);
            assert!(parse_field(field, false, Some((&[], &[]))).is_err());
        }
    }
}
