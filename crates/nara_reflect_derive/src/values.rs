use super::*;
use syn::{
    meta::ParseNestedMeta,
    visit_mut::{self, VisitMut},
};

pub(super) struct Bitmask {
    bits: u8,
    registry: Option<LitStr>,
}

impl Bitmask {
    pub(super) fn parse(meta: ParseNestedMeta<'_>) -> Result<Self> {
        let mut bits = None;
        let mut registry = None;
        meta.parse_nested_meta(|entry| {
            if entry.path.is_ident("bits") {
                let literal: LitInt = entry
                    .value()?
                    .parse()
                    .map_err(|_| entry.error("bitmask width must be an integer in 1..=64"))?;
                let width = literal
                    .base10_parse::<u8>()
                    .ok()
                    .filter(|width| (1..=64).contains(width))
                    .ok_or_else(|| {
                        Error::new(literal.span(), "bitmask width must be an integer in 1..=64")
                    })?;
                set_once(&mut bits, width, literal.span(), "bits")
            } else if entry.path.is_ident("registry") {
                set_once(
                    &mut registry,
                    entry.value()?.parse()?,
                    entry.path.span(),
                    "registry",
                )
            } else {
                Err(entry.error("unsupported bitmask attribute"))
            }
        })?;
        Ok(Self {
            bits: require(bits, meta.path.span(), "bitmask requires `bits`")?,
            registry,
        })
    }
}

pub(super) fn expand_value(input: DeriveInput) -> Result<TokenStream2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            input.generics,
            "SchemaValue supports only non-generic types",
        ));
    }
    let mut crate_path = None;
    let mut bitmask = None;
    for attribute in input
        .attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            let span = meta.path.span();
            if meta.path.is_ident("crate") {
                let literal: LitStr = meta.value()?.parse()?;
                set_once(&mut crate_path, literal.parse()?, span, "crate")
            } else if meta.path.is_ident("bitmask") {
                set_once(&mut bitmask, Bitmask::parse(meta)?, span, "bitmask")
            } else {
                Err(meta.error("unsupported SchemaValue attribute"))
            }
        })?;
    }
    value_impl(
        &input.ident,
        input.data,
        bitmask,
        &support_path(crate_path)?,
    )
}

pub(super) fn expand_root_component(
    input: DeriveInput,
    args: ComponentArgs,
) -> Result<TokenStream2> {
    let name = input.ident;
    let support = support_path(args.crate_path)?;
    let id = require(args.id, name.span(), "missing component `id`")?;
    let version = require(args.version, name.span(), "missing component `version`")?;
    let version_value = version.base10_parse::<u32>()?;
    if version_value == 0 {
        return Err(Error::new(
            version.span(),
            "component version must be non-zero",
        ));
    }
    if let Some(span) = args.authoring_initial
        && args.use_default.is_none()
    {
        return Err(Error::new(
            span,
            "authoring_initial requires a named-field component",
        ));
    }
    if args.transparent.is_some() && (args.bitmask.is_some() || matches!(input.data, Data::Enum(_)))
    {
        return Err(Error::new(
            name.span(),
            "transparent requires an unannotated single-field tuple struct",
        ));
    }
    let capabilities = args
        .component_capabilities
        .unwrap_or_else(|| vec![Capability::Scene, Capability::Inspect, Capability::Edit]);
    let field_capabilities = args
        .field_capabilities
        .unwrap_or_else(|| capabilities.clone());
    validate_component_capabilities(&capabilities, name.span())?;
    validate_field_subset(&field_capabilities, &capabilities, name.span())?;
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
        let field = newtype_field(input.data, "transparent")?;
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
            let field = field.with_default_value(default_value.clone());
        }
    } else {
        TokenStream2::new()
    };
    let authoring_initial = args
        .authoring_initial
        .map(|_| quote!(.with_authoring_initial_value(default_value)));
    let schema_cache = schema_cache(&support);
    let defaults = super::postcard_defaults(&support);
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
                    &*<Self as #support::Schema>::cached_type_schema()?, input,
                )?;
                let value = <#codec as #support::SchemaValue>::decode(input, "value")?;
                ::core::result::Result::Ok(#wrap)
            }

            fn encode_component(&self) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = #support::encode_persistent_field(#receiver)?;
                #support::validate_component_value(
                    &*<Self as #support::Schema>::cached_type_schema()?, &value,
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

fn newtype_field(data: Data, label: &str) -> Result<Field> {
    if let Data::Struct(data) = data
        && let Fields::Unnamed(mut fields) = data.fields
        && fields.unnamed.len() == 1
    {
        let field = fields.unnamed.pop().expect("one tuple field").into_value();
        reject_cfg_attrs(&field.attrs)?;
        if let Some(attribute) = field
            .attrs
            .iter()
            .find(|attr| attr.path().is_ident("schema"))
        {
            return Err(Error::new_spanned(
                attribute,
                "configure the schema of a newtype on the type",
            ));
        }
        return Ok(field);
    }
    Err(Error::new(
        Span::call_site(),
        format!("{label} requires a single-field tuple struct"),
    ))
}

fn value_impl(
    name: &Ident,
    data: Data,
    bitmask: Option<Bitmask>,
    support: &TokenStream2,
) -> Result<TokenStream2> {
    if let Some(bitmask) = bitmask {
        let mut field = newtype_field(data, "bitmask")?;
        ReplaceSelf(name).visit_type_mut(&mut field.ty);
        return Ok(bitmask_impl(name, &field.ty, bitmask, support));
    }
    let (cases, tagged) = match data {
        Data::Struct(data) if matches!(data.fields, Fields::Named(_)) => {
            (vec![Case::new(name, None, data.fields)?], false)
        }
        Data::Enum(data) => {
            if data.variants.is_empty() {
                return Err(Error::new(
                    name.span(),
                    "schema enum must have at least one variant",
                ));
            }
            let mut seen = BTreeMap::new();
            let cases = data
                .variants
                .into_iter()
                .map(|variant| {
                    reject_cfg_attrs(&variant.attrs)?;
                    let discriminant = discriminant(&variant)?;
                    let value = discriminant.base10_parse::<u16>().map_err(|_| {
                        Error::new(
                            discriminant.span(),
                            "schema discriminant must be an integer in 0..=65535",
                        )
                    })?;
                    if let Some(first) = seen.insert(value, discriminant.span()) {
                        let mut error =
                            Error::new(discriminant.span(), "duplicate schema discriminant");
                        error.combine(Error::new(first, "first declared here"));
                        return Err(error);
                    }
                    Case::new(name, Some((variant.ident, value)), variant.fields)
                })
                .collect::<Result<Vec<_>>>()?;
            (cases, true)
        }
        _ => {
            return Err(Error::new(
                name.span(),
                "SchemaValue requires a named struct, tagged enum, or bitmask newtype",
            ));
        }
    };
    let checks = cases.iter().map(|case| {
        let finite = value_range_checks(name, &case.fields);
        let demand = asset_demand_checks(name, &case.fields, support);
        quote!(#finite #demand)
    });
    let types: Vec<_> = cases
        .iter()
        .flat_map(|case| case.fields.iter().map(|field| &field.ty))
        .collect();
    let shapes = cases.iter().map(|case| case.shape(support));
    let value_shape_body = if tagged {
        quote!(::core::result::Result::Ok(#support::ComponentValueShape::enum_variants([#(#shapes),*])))
    } else {
        quote!(#(#shapes)*)
    };
    let encoders = cases.iter().map(|case| case.encode(support));
    let decoders = cases.iter().map(|case| case.decode(support));
    let decode = if tagged {
        quote! {
            let #support::ComponentValueShape::Enum { variants } = shape else { ::core::unreachable!() };
            let (tag, payload) = value.as_map().and_then(|values| ::core::iter::Iterator::next(&mut values.iter()))
                .ok_or_else(|| #support::ComponentCodecError::invalid_field(_field, "an externally tagged enum"))?;
            let variant = ::core::iter::Iterator::find(&mut variants.iter(), |variant| variant.name == tag)
                .ok_or_else(|| #support::ComponentCodecError::invalid_field(_field, "a declared enum variant"))?;
            let _shape = variant.payload.as_ref();
            let value = payload;
            match tag {
                #(#decoders,)*
                _ => ::core::unreachable!(),
            }
        }
    } else {
        quote! { let _shape = ::core::option::Option::Some(shape); #(#decoders)* }
    };
    let updates = cases
        .iter()
        .filter_map(|case| case.prepare_update(cases.len() > 1, support));
    let prepare_update = if tagged {
        quote! {
            if let [#support::ComponentFieldPathSegment::Variant(tag), path @ ..] = _path {
                match tag.as_str() { #(#updates)* _ => {} }
            }
        }
    } else {
        quote!(let _ = _path; #(#updates)*)
    };
    let postcard = postcard_impl(name, &cases, tagged, &types, support);
    let decode_record = (!tagged).then(|| cases[0].decode_record(support));
    Ok(quote! {
        #(#checks)*
        impl #support::SchemaValue for #name {
            const HAS_ASSET_REFERENCES: ::core::primitive::bool = false #(|| <#types as #support::SchemaValue>::HAS_ASSET_REFERENCES)*;
            const HAS_NESTED_OPTION: ::core::primitive::bool = false #(|| <#types as #support::SchemaValue>::HAS_NESTED_OPTION)*;

            fn value_shape() -> ::core::result::Result<#support::ComponentValueShape, #support::ComponentCodecError> {
                #value_shape_body
            }

            fn cached_value_shape() -> ::core::result::Result<
                ::std::borrow::Cow<'static, #support::ValidatedShape>, #support::ComponentCodecError,
            > {
                static CACHE: ::std::sync::OnceLock<#support::ValidatedShape> = ::std::sync::OnceLock::new();
                #support::cached_metadata(&CACHE, || {
                    #support::ValidatedShape::new(<Self as #support::SchemaValue>::value_shape()?)
                })
            }

            fn encode(&self) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = match self { #(#encoders,)* };
                <Self as #support::SchemaValue>::cached_value_shape()?.validate_value(<#support::ComponentValueRef as ::core::convert::From<_>>::from(&value))?;
                ::core::result::Result::Ok(value)
            }

            fn prepare_update_path(
                value: &#support::ComponentValue,
                _path: &[#support::ComponentFieldPathSegment],
                field: &::core::primitive::str,
            ) -> ::core::result::Result<#support::PreparedValueWrite<Self>, #support::ComponentCodecError> {
                #prepare_update
                let replacement = <Self as #support::SchemaValue>::decode(<#support::ComponentValueRef as ::core::convert::From<_>>::from(value), field)?;
                ::core::result::Result::Ok(::std::boxed::Box::new(move |target| *target = replacement))
            }

            fn decode(
                value: #support::ComponentValueRef<'_>,
                _field: &::core::primitive::str,
            ) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                let cached = <Self as #support::SchemaValue>::cached_value_shape()?;
                cached.validate_value(value)?;
                let shape = cached.shape();
                #decode
            }

            #decode_record
        }
        #postcard
    })
}

fn value_range_checks(name: &Ident, fields: &[PersistentField]) -> TokenStream2 {
    let mut checks = TokenStream2::new();
    for field in fields {
        let Some(range) = &field.range else { continue };
        let ty = &field.ty;
        for (_, value) in [range.min.as_ref(), range.max.as_ref()]
            .into_iter()
            .flatten()
        {
            if !matches!(initial_scalar_literal(value), Ok(literal) if is_float_literal(literal)) {
                continue;
            }
            checks.extend(quote_spanned! {value.span()=>
                const _: () = {
                    trait CheckRange { const VALID: (); }
                    impl CheckRange for #name {
                        const VALID: () = {
                            let value: #ty = #value;
                            ::core::assert!(value.is_finite(), "range bounds must be finite for their field type");
                        };
                    }
                    <#name as CheckRange>::VALID
                };
            });
        }
    }
    checks
}

fn discriminant(variant: &syn::Variant) -> Result<LitInt> {
    let mut tag = None;
    for attribute in variant
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("schema"))
    {
        attribute.parse_nested_meta(|meta| {
            if meta.path.is_ident("discriminant") {
                let value: Expr = meta.value()?.parse()?;
                if let Expr::Lit(literal) = &value
                    && let Lit::Int(value) = &literal.lit
                {
                    return set_once(&mut tag, value.clone(), value.span(), "discriminant");
                }
                return Err(Error::new_spanned(
                    value,
                    "schema discriminant must be an integer in 0..=65535",
                ));
            }
            Err(meta.error("unsupported schema enum variant attribute"))
        })?;
    }
    require(
        tag,
        variant.ident.span(),
        "enum variant requires `#[schema(discriminant = ...)]`",
    )
}

enum Style {
    Unit,
    Tuple,
    Named,
}

struct Case {
    tag: Option<(Ident, u16)>,
    style: Style,
    fields: Vec<PersistentField>,
    skipped: Vec<PersistentField>,
}

/// Resolves field types against the derived type before emitting a local Postcard visitor.
struct ReplaceSelf<'a>(&'a Ident);

impl VisitMut for ReplaceSelf<'_> {
    fn visit_path_mut(&mut self, path: &mut Path) {
        if path.leading_colon.is_none()
            && let Some(first) = path.segments.first_mut()
            && first.ident == "Self"
        {
            first.ident = self.0.clone();
        }
        visit_mut::visit_path_mut(self, path);
    }
}

impl Case {
    fn new(name: &Ident, tag: Option<(Ident, u16)>, fields: Fields) -> Result<Self> {
        let (style, fields) = match fields {
            Fields::Unit => (Style::Unit, Vec::new()),
            Fields::Named(fields) => (Style::Named, fields.named.into_iter().collect()),
            Fields::Unnamed(mut fields) if fields.unnamed.len() == 1 => {
                let mut field = fields
                    .unnamed
                    .pop()
                    .expect("one payload field")
                    .into_value();
                field.ident = Some(Ident::new("payload", field.ty.span()));
                (Style::Tuple, vec![field])
            }
            Fields::Unnamed(fields) => {
                return Err(Error::new_spanned(
                    fields,
                    "schema enum tuple variants must have exactly one field",
                ));
            }
        };
        let mut active = Vec::new();
        let mut skipped = Vec::new();
        let mut seen = BTreeMap::new();
        for mut field in fields {
            ReplaceSelf(name).visit_type_mut(&mut field.ty);
            let field = parse_field(field, matches!(style, Style::Tuple), None)?;
            if matches!(style, Style::Tuple)
                && (field.metadata.skip.is_some() || field.metadata.choices.is_some())
            {
                return Err(Error::new(
                    field.ident.span(),
                    "a tuple payload cannot declare skip or choices",
                ));
            }
            if field.metadata.skip.is_some() {
                skipped.push(field);
                continue;
            }
            if let Some(first) = seen.insert(field.id.value(), field.id.span()) {
                let mut error = Error::new(field.id.span(), "duplicate persistent field ID");
                error.combine(Error::new(first, "first declared here"));
                return Err(error);
            }
            active.push(field);
        }
        Ok(Self {
            tag,
            style,
            fields: active,
            skipped,
        })
    }

    fn variant_name(&self) -> Option<String> {
        self.tag.as_ref().map(|(name, _)| name.unraw().to_string())
    }

    fn constructor(
        &self,
        prefix: TokenStream2,
        access: impl Fn(&PersistentField) -> TokenStream2,
        pattern: bool,
    ) -> TokenStream2 {
        let prefix = self
            .tag
            .as_ref()
            .map_or_else(|| prefix.clone(), |(name, _)| quote!(#prefix::#name));
        match self.style {
            Style::Unit => prefix,
            Style::Tuple => {
                let field = access(&self.fields[0]);
                quote!(#prefix(#field))
            }
            Style::Named => {
                let fields = self.fields.iter().map(|field| {
                    let ident = &field.ident;
                    let value = access(field);
                    quote!(#ident: #value)
                });
                if pattern {
                    quote!(#prefix { #(#fields,)* .. })
                } else {
                    let skipped = self.skipped.iter().map(|field| {
                        let ident = &field.ident;
                        let value =
                            metadata::rust_default(field.metadata.default.as_ref(), &field.ty);
                        quote!(#ident: #value)
                    });
                    quote!(#prefix { #(#fields,)* #(#skipped,)* })
                }
            }
        }
    }

    fn shape(&self, support: &TokenStream2) -> TokenStream2 {
        let payload = match self.style {
            Style::Unit => quote!(::core::option::Option::None),
            Style::Tuple => {
                let shape = field_shape(&self.fields[0], support);
                quote!(::core::option::Option::Some(#shape))
            }
            Style::Named => {
                let members = self.fields.iter().map(|field| {
                    let id = &field.id;
                    let shape_fn = field_shape_fn(field, support);
                    let default = field_default(field, support, None);
                    let choices = field.metadata.choices.as_deref().unwrap_or_default();
                    quote!(#support::MemberDescriptor {
                        id: #id,
                        shape: #shape_fn,
                        default: || ::core::result::Result::Ok(#default),
                        choices: &[#(#choices),*],
                    })
                });
                let record = quote!(#support::record_shape(&[#(#members),*]));
                if self.tag.is_none() {
                    return record;
                }
                quote!(::core::option::Option::Some(#record?))
            }
        };
        let name = self.variant_name();
        let discriminant = self.tag.as_ref().map(|(_, value)| value);
        quote!(#support::ComponentEnumVariant { name: <::std::string::String as ::core::convert::From<_>>::from(#name), discriminant: #discriminant, payload: #payload })
    }

    fn bind(ident: &Ident) -> Ident {
        format_ident!("__schema_{}", ident.unraw(), span = Span::mixed_site())
    }

    fn pattern(&self, prefix: TokenStream2) -> TokenStream2 {
        self.constructor(
            prefix,
            |field| {
                let ident = Self::bind(&field.ident);
                quote!(#ident)
            },
            true,
        )
    }

    fn encode(&self, support: &TokenStream2) -> TokenStream2 {
        let pattern = self.pattern(quote!(Self));
        let payload = match self.style {
            Style::Unit => quote!(#support::ComponentValue::Null),
            Style::Tuple => {
                let binding = Self::bind(&self.fields[0].ident);
                quote!(#support::encode_persistent_field(#binding)?)
            }
            Style::Named if self.fields.is_empty() => {
                quote!(#support::ComponentValue::Map(::std::collections::BTreeMap::new()))
            }
            Style::Named => {
                let entries = self.fields.iter().map(|field| {
                    let id = &field.id;
                    let binding = Self::bind(&field.ident);
                    quote!((#id, #support::encode_persistent_field(#binding)?))
                });
                quote!(#support::ComponentValue::map([#(#entries),*]))
            }
        };
        let result = self.variant_name().map_or(
            payload.clone(),
            |name| quote!(#support::ComponentValue::map([(#name, #payload)])),
        );
        quote!(#pattern => #result)
    }

    fn prepare_update(&self, refutable: bool, support: &TokenStream2) -> Option<TokenStream2> {
        if self.fields.is_empty() {
            return None;
        }
        let write_child = |field: &PersistentField| {
            let ty = &field.ty;
            let id = &field.id;
            let pattern = self.constructor(
                quote!(Self),
                |member| {
                    if member.ident == field.ident {
                        quote!(child)
                    } else {
                        quote!(_)
                    }
                },
                true,
            );
            let select = if matches!(self.style, Style::Tuple) {
                quote!(let child_value = payload;)
            } else {
                quote! {
                    let child_value = payload.get(#id)
                        .ok_or_else(|| #support::ComponentCodecError::missing_field(#id))?;
                }
            };
            let bind = if refutable {
                quote!(let #pattern = target else { ::core::unreachable!("prepared enum variant") };)
            } else {
                quote!(let #pattern = target;)
            };
            quote! {
                #select
                let update = <#ty as #support::SchemaValue>::prepare_update_path(child_value, rest, #id)?;
                return ::core::result::Result::Ok(::std::boxed::Box::new(move |target| {
                    #bind
                    update(child);
                }));
            }
        };
        let update = if matches!(self.style, Style::Tuple) {
            let write = write_child(&self.fields[0]);
            quote!(let rest = path; #write)
        } else {
            let writes = self.fields.iter().map(|field| {
                let id = &field.id;
                let write = write_child(field);
                quote!(#id => { #write })
            });
            quote! {
                if let [#support::ComponentFieldPathSegment::Field(name), rest @ ..] = path {
                    match name.as_str() { #(#writes,)* _ => {} }
                }
            }
        };
        Some(match self.variant_name() {
            Some(name) => quote! {
                #name => {
                    let payload = value.get(#name)
                        .ok_or_else(|| #support::ComponentCodecError::missing_field(#name))?;
                    #update
                }
            },
            None => quote!(let path = _path; let payload = value; #update),
        })
    }

    fn decode(&self, support: &TokenStream2) -> TokenStream2 {
        let result = self.constructor(
            quote!(Self),
            |field| {
                let ty = &field.ty;
                let id = &field.id;
                if matches!(self.style, Style::Tuple) {
                    quote!(<#ty as #support::SchemaValue>::decode(value, #id)?)
                } else {
                    let index = self
                        .fields
                        .iter()
                        .position(|candidate| candidate.ident == field.ident)
                        .expect("declared field");
                    quote!(#support::decode_record_member::<#ty>(value, &members[#index])?)
                }
            },
            false,
        );
        let members = (matches!(self.style, Style::Named) && !self.fields.is_empty()).then(|| quote! {
            let ::core::option::Option::Some(#support::ComponentValueShape::Record { members }) = _shape else { ::core::unreachable!() };
        });
        let body = quote!({ #members ::core::result::Result::Ok(#result) });
        self.variant_name()
            .map_or(body.clone(), |name| quote!(#name => #body))
    }

    fn decode_record(&self, support: &TokenStream2) -> TokenStream2 {
        let ids = self.fields.iter().map(|field| &field.id);
        let result = self.constructor(
            quote!(Self),
            |field| {
                let ty = &field.ty;
                let index = self
                    .fields
                    .iter()
                    .position(|candidate| candidate.ident == field.ident)
                    .expect("declared field");
                quote!(#support::decode_record_cell::<#ty>(cells[#index], &members[#index])?)
            },
            false,
        );
        let members = (!self.fields.is_empty()).then(|| quote!(let members = schema.members();));
        quote! {
            fn decode_record<'a>(
                schema: &#support::ComponentRecordSchema,
                cell: impl ::core::ops::Fn(::core::primitive::usize) -> ::core::option::Option<#support::ComponentValueRef<'a>>,
                field: &::core::primitive::str,
            ) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                let cells = schema.read_validated_cells(field, &[#(#ids),*], cell)?;
                #members
                ::core::result::Result::Ok(#result)
            }
        }
    }
}

fn postcard_names(
    name: &Ident,
    types: &[&Type],
    support: &TokenStream2,
) -> impl Fn(&str) -> Ident + use<> {
    let mut reserved = BTreeSet::from([name.unraw().to_string()]);
    let mut pending = vec![support.clone(), quote!(#(#types)*)];
    while let Some(tokens) = pending.pop() {
        for token in tokens {
            match token {
                proc_macro2::TokenTree::Ident(id) => {
                    reserved.insert(id.unraw().to_string());
                }
                proc_macro2::TokenTree::Group(group) => pending.push(group.stream()),
                _ => {}
            }
        }
    }
    move |base: &str| {
        let mut candidate = base.to_owned();
        while reserved.contains(&candidate) {
            candidate.push('_');
        }
        Ident::new(&candidate, Span::mixed_site())
    }
}

fn postcard_impl(
    name: &Ident,
    cases: &[Case],
    tagged: bool,
    types: &[&Type],
    support: &TokenStream2,
) -> TokenStream2 {
    let fresh = postcard_names(name, types, support);
    let visitor = fresh("__NaraReadValue");
    let seq = fresh("__NaraSeqAccess");
    let serializer_ty = fresh("__NaraSerializer");
    let deserializer_ty = fresh("__NaraDeserializer");
    let max_len = usize::from(tagged)
        + cases
            .iter()
            .map(|case| case.fields.len())
            .max()
            .unwrap_or_default();
    let writes = cases.iter().map(|case| {
        let pattern = case.pattern(quote!(Self));
        let checks = postcard_checks(&case.fields, |ident| {
            let binding = Case::bind(ident);
            quote!(*#binding)
        }, support);
        let length = usize::from(tagged) + case.fields.len();
        let tag = case.tag.as_ref().map(|(_, tag)| quote! {
            SerializeTuple::serialize_element(&mut tuple, & #tag)?;
        });
        let extra_depth = usize::from(tagged && matches!(case.style, Style::Named));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            quote!(SerializeTuple::serialize_element(&mut tuple, &#support::WriteField::new(#binding, _depth + 1 + #extra_depth, _budget))?;)
        });
        quote!(#pattern => {
            (|| -> ::core::result::Result<(), #support::ComponentCodecError> {
                #checks
                ::core::result::Result::Ok(())
            })().map_err(#support::postcard_serde::ser::Error::custom)?;
            let mut tuple = serializer.serialize_tuple(#length)?;
            #tag
            #(#fields)*
            SerializeTuple::end(tuple)
        })
    });
    let reads = cases.iter().map(|case| {
        let extra_depth = usize::from(tagged && matches!(case.style, Style::Named));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            let ty = &field.ty;
            let id = &field.id;
            quote!(let #binding = #support::read_tuple_field::<#ty, _>(&mut source, self.0 + #extra_depth, self.1, #id)?;)
        });
        let checks = postcard_checks(&case.fields, |ident| {
            let binding = Case::bind(ident);
            quote!(#binding)
        }, support);
        let constructed = case.constructor(quote!(#name), |field| {
            let binding = Case::bind(&field.ident);
            quote!(#binding)
        }, false);
        let read = quote!({
            #(#fields)*
            (|| -> ::core::result::Result<(), #support::ComponentCodecError> {
                #checks
                ::core::result::Result::Ok(())
            })().map_err(#support::postcard_serde::de::Error::custom)?;
            ::core::result::Result::Ok(#constructed)
        });
        case.tag.as_ref().map_or(read.clone(), |(_, tag)| quote!(#tag => #read))
    });
    let read = if tagged {
        quote! {
            match #support::read_tuple_field::<::core::primitive::u16, _>(&mut source, self.0, self.1, "discriminant")? {
                #(#reads,)*
                tag => ::core::result::Result::Err(#support::postcard_serde::de::Error::custom(
                    ::core::format_args!("unknown schema enum discriminant {tag}")
                )),
            }
        }
    } else {
        quote!(#(#reads)*)
    };
    let references = cases.iter().map(|case| {
        let pattern = case.pattern(quote!(Self));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            match field.asset_demand {
                Some((demand, _)) => {
                    let demand = demand.tokens(support);
                    quote!(#support::visit_postcard_field_references_with_demand(
                        #binding,
                        ::core::option::Option::Some(#demand),
                        _visit,
                    )?;)
                }
                None => quote!(#support::visit_postcard_field_references(#binding, _visit)?;),
            }
        });
        quote!(#pattern => { #(#fields)* })
    });
    quote! {
        #support::__schema_postcard_methods! {
            impl #support::PostcardField for #name {
                const HAS_REFERENCES: ::core::primitive::bool = false #(|| <#types as #support::PostcardField>::HAS_REFERENCES)*;

                fn write<#serializer_ty: #support::postcard_serde::Serializer>(&self, serializer: #serializer_ty, _depth: ::core::primitive::usize, _budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<#serializer_ty::Ok, #serializer_ty::Error> {
                    use #support::postcard_serde::ser::SerializeTuple;
                    match self { #(#writes,)* }
                }

                fn read<'de, #deserializer_ty: #support::postcard_serde::Deserializer<'de>>(deserializer: #deserializer_ty, depth: ::core::primitive::usize, budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<Self, #deserializer_ty::Error> {
                    struct #visitor<'a>(::core::primitive::usize, &'a mut #support::PostcardElementBudget);
                    impl<'de> #support::postcard_serde::de::Visitor<'de> for #visitor<'_> {
                        type Value = #name;

                        fn expecting(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                            formatter.write_str("a schema Postcard tuple")
                        }

                        fn visit_seq<#seq: #support::postcard_serde::de::SeqAccess<'de>>(self, mut source: #seq) -> ::core::result::Result<Self::Value, #seq::Error> {
                            #read
                        }
                    }
                    deserializer.deserialize_tuple(#max_len, #visitor(depth + 1, budget))
                }

                fn visit_references(
                    &self,
                    _visit: &mut dyn ::core::ops::FnMut(#support::PostcardReference),
                ) -> ::core::result::Result<(), #support::ComponentCodecError> {
                    match self { #(#references,)* }
                    ::core::result::Result::Ok(())
                }
            }
        }
    }
}

fn bitmask_impl(
    name: &Ident,
    inner: &Type,
    bitmask: Bitmask,
    support: &TokenStream2,
) -> TokenStream2 {
    let fresh = postcard_names(name, &[inner], support);
    let serializer_ty = fresh("__NaraSerializer");
    let deserializer_ty = fresh("__NaraDeserializer");
    let bits = bitmask.bits;
    let shape = bitmask.registry.map_or(
        quote!(#support::ComponentValueShape::bitmask(#bits)),
        |registry| quote!(#support::ComponentValueShape::bitmask_with_registry(#bits, #registry)),
    );
    let read = quote! {
        #support::validate_bitmask(#bits, raw)?;
        let inner = <#inner as #support::BitmaskStorage>::from_bits(raw)
            .ok_or_else(|| #support::ComponentCodecError::invalid_field(field, "bitmask representable by the inner type"))?;
    };
    let raw = quote!(let raw = <#inner as #support::BitmaskStorage>::bits(&self.0););
    quote! {
        const _: () = ::core::assert!(
            #bits <= <#inner as #support::BitmaskStorage>::MAX_BITS,
            "bitmask width exceeds inner storage capacity",
        );

        impl #support::SchemaValue for #name {
            fn value_shape() -> ::core::result::Result<#support::ComponentValueShape, #support::ComponentCodecError> {
                let shape = #shape;
                shape.validate()?;
                ::core::result::Result::Ok(shape)
            }

            fn decode(value: #support::ComponentValueRef<'_>, field: &::core::primitive::str) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                let raw = <::core::primitive::u64 as #support::SchemaValue>::decode(value, field)?;
                #read
                ::core::result::Result::Ok(Self(inner))
            }

            fn encode(&self) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                #raw
                #support::validate_bitmask(#bits, raw)?;
                ::core::result::Result::Ok(#support::ComponentValue::U64(raw))
            }
        }

        #support::__schema_postcard_methods! {
            impl #support::PostcardField for #name {
                fn write<#serializer_ty: #support::postcard_serde::Serializer>(&self, serializer: #serializer_ty, depth: ::core::primitive::usize, budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<#serializer_ty::Ok, #serializer_ty::Error> {
                    #raw
                    #support::validate_bitmask(#bits, raw).map_err(#support::postcard_serde::ser::Error::custom)?;
                    <::core::primitive::u64 as #support::PostcardField>::write(&raw, serializer, depth, budget)
                }

                fn read<'de, #deserializer_ty: #support::postcard_serde::Deserializer<'de>>(deserializer: #deserializer_ty, depth: ::core::primitive::usize, budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<Self, #deserializer_ty::Error> {
                    let raw = <::core::primitive::u64 as #support::PostcardField>::read(deserializer, depth, budget)?;
                    let value = #support::ComponentValue::U64(raw);
                    <Self as #support::SchemaValue>::decode(<#support::ComponentValueRef as ::core::convert::From<_>>::from(&value), "<bitmask>")
                        .map_err(#support::postcard_serde::de::Error::custom)
                }
            }
        }
    }
}
