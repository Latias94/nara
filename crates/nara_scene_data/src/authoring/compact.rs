mod decode;
mod encode;
mod layout;

use std::{borrow::Cow, collections::BTreeMap, error::Error, fmt};

use nara_asset::{AssetProductRef, AssetRef, ImportedProductId};
use nara_core::AssetId;
use nara_reflect::{
    ComponentCodecError, ComponentSchema, ComponentSchemaVersion, ComponentShapeError,
    ComponentTypeId, ComponentValue, ComponentValueKind, ComponentValueShape,
    decode_asset_reference_value, encode_asset_reference_value, validate_component_value,
};
use ron::{error::SpannedError, value::RawValue};

use super::{RawRon, SceneAssetRecord, SceneDocumentError, builtin_component_schemas};
use layout::{Layout, Node};

type Assets = BTreeMap<String, SceneAssetRecord>;

type Builtins = BTreeMap<ComponentTypeId, ComponentSchema>;

#[derive(Clone, Copy)]
pub(super) enum SchemaMode {
    Strict,
    AuthoringDraft,
}

impl SchemaMode {
    pub(super) fn builtins(self) -> Result<&'static Builtins, ComponentCodecError> {
        type Cache = std::sync::OnceLock<Result<Builtins, ComponentCodecError>>;
        static STRICT: Cache = Cache::new();
        static DRAFT: Cache = Cache::new();
        let cache = match self {
            Self::Strict => &STRICT,
            Self::AuthoringDraft => &DRAFT,
        };
        cache
            .get_or_init(|| {
                Ok(builtin_component_schemas()?
                    .into_iter()
                    .map(|schema| {
                        let schema = match self {
                            Self::Strict => schema,
                            Self::AuthoringDraft => super::draft::builtin(schema),
                        };
                        (schema.id().clone(), schema)
                    })
                    .collect())
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

pub(super) struct Schemas<'a> {
    builtin: &'static Builtins,
    project: BTreeMap<&'a ComponentTypeId, &'a ComponentSchema>,
}

impl<'a> Schemas<'a> {
    pub(super) fn new(schemas: &'a [ComponentSchema]) -> Result<Self, SceneDocumentError> {
        Self::with_mode(schemas, SchemaMode::Strict)
    }

    pub(super) fn with_mode(
        schemas: &'a [ComponentSchema],
        mode: SchemaMode,
    ) -> Result<Self, SceneDocumentError> {
        let builtin = mode
            .builtins()
            .map_err(SceneDocumentError::BuiltinSchemas)?;
        let mut project = BTreeMap::new();
        for schema in schemas {
            if builtin.contains_key(schema.id()) {
                continue;
            }
            if project.insert(schema.id(), schema).is_some() {
                return Err(SceneDocumentError::DuplicateSchema {
                    component: schema.id().clone(),
                });
            }
        }
        Ok(Self { builtin, project })
    }

    pub(super) fn matching(
        &self,
        id: &ComponentTypeId,
        version: ComponentSchemaVersion,
    ) -> Option<&ComponentSchema> {
        self.builtin
            .get(id)
            .or_else(|| self.project.get(id).copied())
            .filter(|schema| schema.version() == version)
    }
}

pub(crate) fn decode_component(
    raw: &RawRon,
    schema: &ComponentSchema,
    assets: &Assets,
) -> Result<ComponentValue, CompactValueError> {
    let layout = Layout::new(schema)?;
    let value = decode::decode(raw, Node::Layout(&layout), None, assets)?;
    Ok(schema.with_defaults(value)?)
}

pub(super) fn encode_component(
    value: &ComponentValue,
    schema: &ComponentSchema,
    assets: &Assets,
) -> Result<RawRon, CompactValueError> {
    validate_component_value(schema, value)?;
    let layout = Layout::new(schema)?;
    encode::encode(value, Node::Layout(&layout), assets)
}

pub(super) enum ValueShape<'a> {
    Declared(Cow<'a, ComponentValueShape>),
    Dynamic,
}

impl ValueShape<'_> {
    fn node(&self) -> Node<'_> {
        match self {
            Self::Declared(shape) => Node::Shape(shape),
            Self::Dynamic => Node::Dynamic,
        }
    }

    fn validate(&self, value: &ComponentValue, depth: usize) -> Result<(), ComponentShapeError> {
        match self {
            Self::Declared(shape) => shape.validate_value_at(value.into(), depth),
            Self::Dynamic => value.validate_at_depth(depth),
        }
    }
}

pub(super) fn decode_value(
    raw: &RawRon,
    shape: &ValueShape<'_>,
    depth: usize,
    assets: &Assets,
) -> Result<ComponentValue, CompactValueError> {
    let value = decode::decode(raw, shape.node(), Some(depth), assets)?;
    shape.validate(&value, depth)?;
    Ok(value)
}

pub(super) fn encode_value(
    value: &ComponentValue,
    shape: &ValueShape<'_>,
    depth: usize,
    assets: &Assets,
) -> Result<RawRon, CompactValueError> {
    shape.validate(value, depth)?;
    encode::encode(value, shape.node(), assets)
}

pub(super) fn decode_asset(reference: &str, assets: &Assets) -> Result<AssetId, CompactValueError> {
    if let Some(alias) = reference.strip_prefix('@') {
        return assets
            .get(alias)
            .map(|asset| asset.id)
            .ok_or_else(|| CompactValueError::UnknownAssetAlias(alias.to_owned()));
    }
    reference
        .parse()
        .map_err(|_| CompactValueError::InvalidAssetId(reference.to_owned()))
}

fn decode_asset_locator(text: &str, assets: &Assets) -> Result<ComponentValue, CompactValueError> {
    let Some(product) = text.strip_prefix("product:") else {
        return decode_asset(text, assets).map(ComponentValue::AssetReference);
    };
    let invalid = || CompactValueError::InvalidProductReference(text.to_owned());
    let (source, product) = product.split_once('/').ok_or_else(invalid)?;
    let source = decode_asset(source, assets)?;
    let product = if product == "primary" {
        ImportedProductId::PRIMARY
    } else {
        ImportedProductId::parse_subproduct(product).map_err(|_| invalid())?
    };
    let reference = AssetProductRef::new(source, product);
    Ok(encode_asset_reference_value(&AssetRef::Product(reference))?)
}

fn explicit_product(value: &ComponentValue) -> Result<AssetProductRef, CompactValueError> {
    match decode_asset_reference_value(value) {
        Ok(AssetRef::Product(reference)) => Ok(reference),
        Ok(locator) => Err(CompactValueError::InvalidAssetId(locator.to_string())),
        Err(_) => Err(CompactValueError::InvalidValue(value.kind())),
    }
}

pub(super) fn asset_text(id: AssetId, assets: &Assets) -> String {
    assets
        .iter()
        .find(|(_, asset)| asset.id == id)
        .map_or_else(|| id.to_string(), |(alias, _)| format!("@{alias}"))
}

fn make_raw(source: String) -> Result<RawRon, CompactValueError> {
    Ok(RawRon(RawValue::from_boxed_ron(source.into_boxed_str())?))
}

/// A compact value could not be represented by its declared schema or asset aliases.
#[derive(Debug)]
pub enum CompactValueError {
    Parse(Box<SpannedError>),
    Serialize(Box<ron::Error>),
    Codec(ComponentCodecError),
    Shape(ComponentShapeError),
    Layout(String),
    UnknownAssetAlias(String),
    InvalidAssetId(String),
    InvalidProductReference(String),
    OpaqueShape(ComponentValueKind),
    InvalidValue(ComponentValueKind),
}

impl fmt::Display for CompactValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(error) => fmt::Display::fmt(error, formatter),
            Self::Serialize(error) => fmt::Display::fmt(error, formatter),
            Self::Codec(error) => fmt::Display::fmt(error, formatter),
            Self::Shape(error) => fmt::Display::fmt(error, formatter),
            Self::Layout(field) => write!(
                formatter,
                "conflicting scene field declaration at '{field}'"
            ),
            Self::UnknownAssetAlias(alias) => write!(formatter, "unknown asset alias '@{alias}'"),
            Self::InvalidAssetId(id) => write!(
                formatter,
                "expected a non-nil asset UUID or @alias, got {id:?}"
            ),
            Self::InvalidProductReference(reference) => write!(
                formatter,
                "expected product:<source>/<primary or product UUID>, got {reference:?}"
            ),
            Self::OpaqueShape(kind) => write!(
                formatter,
                "no compact wire representation for opaque {kind:?}; declare the element shape"
            ),
            Self::InvalidValue(kind) => write!(
                formatter,
                "schema cannot encode value of kind {kind:?} in compact RON"
            ),
        }
    }
}

impl Error for CompactValueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Parse(error) => Some(error.as_ref()),
            Self::Serialize(error) => Some(error.as_ref()),
            Self::Codec(error) => error.source(),
            Self::Shape(error) => error.source(),
            _ => None,
        }
    }
}

impl From<SpannedError> for CompactValueError {
    fn from(error: SpannedError) -> Self {
        Self::Parse(Box::new(error))
    }
}

impl From<ron::Error> for CompactValueError {
    fn from(error: ron::Error) -> Self {
        Self::Serialize(Box::new(error))
    }
}

impl From<ComponentCodecError> for CompactValueError {
    fn from(error: ComponentCodecError) -> Self {
        Self::Codec(error)
    }
}

impl From<ComponentShapeError> for CompactValueError {
    fn from(error: ComponentShapeError) -> Self {
        Self::Shape(error)
    }
}
