use super::*;
use syn::{
    meta::ParseNestedMeta,
    visit_mut::{self, VisitMut},
};

mod case;
use case::{Case, Style};
mod postcard;
mod root;
use postcard::{postcard_impl, postcard_names};
pub(super) use root::expand_root_component;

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
    require_concrete(&input.generics, "SchemaValue")?;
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
                set_once(
                    &mut crate_path,
                    literal.parse_with(Path::parse_mod_style)?,
                    span,
                    "crate",
                )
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
        &support_path(crate_path, input.ident.span())?,
    )
}

fn newtype_field(data: Data, label: &str, span: Span) -> Result<Field> {
    let span = match &data {
        Data::Struct(data) if !matches!(data.fields, Fields::Unit) => data.fields.span(),
        _ => span,
    };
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
        span,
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
        let mut field = newtype_field(data, "bitmask", name.span())?;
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
        other => {
            let span = match other {
                Data::Struct(data) if !matches!(data.fields, Fields::Unit) => data.fields.span(),
                _ => name.span(),
            };
            return Err(Error::new(
                span,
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
                ::std::borrow::Cow<'static, #support::ValidatedShape>,
                #support::ComponentCodecError,
            > {
                static CACHE: ::std::sync::OnceLock<#support::ValidatedShape> = ::std::sync::OnceLock::new();
                #support::cached_metadata(&CACHE, || {
                    #support::ValidatedShape::new(<Self as #support::SchemaValue>::value_shape()?)
                })
            }

            fn encode(&self) -> ::core::result::Result<#support::ComponentValue, #support::ComponentCodecError> {
                let value = match self { #(#encoders,)* };
                <Self as #support::SchemaValue>::cached_value_shape()?.validate_value(
                    <#support::ComponentValueRef as ::core::convert::From<_>>::from(&value),
                )?;
                ::core::result::Result::Ok(value)
            }

            fn prepare_update_path(
                value: &#support::ComponentValue,
                _path: &[#support::ComponentFieldPathSegment],
                field: &::core::primitive::str,
            ) -> ::core::result::Result<#support::PreparedValueWrite<Self>, #support::ComponentCodecError> {
                #prepare_update
                let replacement = <Self as #support::SchemaValue>::decode(
                    <#support::ComponentValueRef as ::core::convert::From<_>>::from(value),
                    field,
                )?;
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

/// Resolves field types and skipped defaults against the derived type before emitting a local Postcard visitor.
struct ReplaceSelf<'a>(&'a Ident);

impl VisitMut for ReplaceSelf<'_> {
    fn visit_path_mut(&mut self, path: &mut Path) {
        if path.leading_colon.is_none()
            && let Some(first) = path.segments.first_mut()
            && first.ident == "Self"
        {
            let span = first.ident.span();
            first.ident = self.0.clone();
            first.ident.set_span(span);
        }
        visit_mut::visit_path_mut(self, path);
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
                    <Self as #support::SchemaValue>::decode(
                        <#support::ComponentValueRef as ::core::convert::From<_>>::from(&value),
                        "<bitmask>",
                    )
                    .map_err(#support::postcard_serde::de::Error::custom)
                }
            }
        }
    }
}
