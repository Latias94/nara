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

mod expand;
mod fields;
mod metadata;
mod parse;
mod postcard;
#[cfg(test)]
mod tests;
mod values;

use expand::{expand_schema, schema_cache};
use fields::{
    asset_demand_checks, field_accessors, field_default, field_schema, field_shape, field_shape_fn,
    finite_literal_checks,
};
use metadata::{Attributes, FieldMetadata};
use parse::{
    component_identity, initial_scalar_literal, is_float_literal, parse_component_args,
    parse_field, reject_cfg_attrs,
};
use postcard::{postcard_checks, postcard_defaults, postcard_methods};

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
    const DEFAULT: &[Self] = &[Self::Scene, Self::Inspect, Self::Edit];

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

// A single component ID and its static schema cache describe a concrete type.
fn require_concrete(generics: &syn::Generics, derive: &str) -> Result<()> {
    if !generics.params.is_empty() {
        return Err(Error::new_spanned(
            &generics.params,
            format!("{derive} supports only non-generic types"),
        ));
    }
    if let Some(clause) = &generics.where_clause {
        return Err(Error::new_spanned(
            clause,
            format!("{derive} does not support a where clause"),
        ));
    }
    Ok(())
}

fn dependency_ident(name: &str, span: Span) -> Result<Ident> {
    use syn::parse::Parser;

    // syn 2 also accepts the Rust 2024 keyword gen as an ordinary identifier.
    if let Ok(mut ident) = syn::parse_str::<Ident>(name)
        && name != "gen"
        && !name.starts_with("r#")
        && ident == name
    {
        ident.set_span(span);
        return Ok(ident);
    }
    if !matches!(name, "self" | "super" | "crate" | "Self" | "_")
        && !name.starts_with("r#")
        && Ident::parse_any
            .parse_str(name)
            .is_ok_and(|ident| ident == name)
    {
        return Ok(Ident::new_raw(name, span));
    }
    Err(Error::new(
        span,
        format!("invalid reflection dependency name {name:?}"),
    ))
}

fn support_path(explicit: Option<Path>, span: Span) -> Result<TokenStream2> {
    if let Some(path) = explicit {
        return Ok(quote!(#path::__macro_support));
    }
    for package in ["nara_reflect", "nara"] {
        // The package's doctests compile in an external crate. Both libraries alias their
        // own crate name so this path also works when expanding inside the library itself.
        let name = match crate_name(package) {
            Ok(FoundCrate::Itself) => Ident::new(package, span),
            Ok(FoundCrate::Name(name)) => dependency_ident(&name, span)?,
            Err(_) => continue,
        };
        return Ok(quote!(::#name::__macro_support));
    }
    Err(Error::new(
        span,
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
