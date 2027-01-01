//! Runtime-independent component schema identities and catalog data.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{
    AssetReferenceDemand, ComponentCodecError, ComponentFieldPath, ComponentFieldPathError,
    ComponentFloat, ComponentNumericInterval, ComponentValue, ComponentValueRef,
    registry::{validate_component_structure, validate_semantics},
};

#[cfg(feature = "serde")]
fn deserialize_bounded_optional_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ComponentValue>, D::Error> {
    struct Bounded(ComponentValue);
    impl<'de> serde::Deserialize<'de> for Bounded {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            crate::ComponentValueDecodeBudget::default()
                .deserialize_tagged(de, 0)
                .map(Self)
        }
    }
    <Option<Bounded> as serde::Deserialize>::deserialize(deserializer)
        .map(|value| value.map(|v| v.0))
}

mod attributes;
mod diff;
mod field;
mod fingerprint;
mod patch;
mod path;
mod shape;
mod validation;
pub use diff::{SchemaChangeKind, SchemaDiff};
pub use validation::{ComponentRecordSchema, ValidatedShape};

#[cfg(feature = "serde")]
use attributes::deserialize_attributes;
pub(crate) use attributes::validate_attributes;
pub use patch::{
    BitmaskPatch, InsertAnchor, KeyedListInsert, KeyedListPatch, KeyedListPatchError,
    KeyedListReorder, MAX_KEYED_LIST_PATCH_OPS, SetPatch, same_set_members, sort_set_items,
};
pub(crate) use patch::{SetItemKey, asset_product, validate_mask};
pub(crate) use path::validate_alias;
pub use path::validate_bitmask_registry_name;
use path::{SchemaIdErrorKind, insert_field_default, stable_schema_id, validate_schema_id};
#[cfg(feature = "serde")]
use shape::{default_immediate_demand, serialize_asset_reference_demand};
pub(crate) use validation::{
    record_geometry, valid_string_choices, validate_component_shape_budget,
    validate_component_value_tree, validate_dynamic_map,
};

pub(crate) const MAX_SHAPE_BYTES: usize = 4 * 1024 * 1024;

stable_schema_id!(ComponentTypeId, ComponentTypeIdError, "component type ID");
stable_schema_id!(
    ComponentFieldId,
    ComponentFieldIdError,
    "component field ID"
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasError {
    Empty,
    TooLong { length: usize, maximum: usize },
    ControlCharacter { index: usize, character: char },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ComponentSchemaVersion(pub u32);

type ComponentValueValidator =
    fn(&ComponentSchema, ComponentValueRef<'_>) -> Result<(), ComponentCodecError>;

/// Component metadata for human-readable schema catalogs.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ComponentSchema {
    pub id: ComponentTypeId,
    pub aliases: Vec<String>,
    pub version: ComponentSchemaVersion,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub group: Option<String>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub capabilities: BTreeSet<ComponentCapability>,
    pub fields: Vec<ComponentFieldSchema>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub field_tombstones: Vec<ComponentFieldId>,
    /// The native component supports the Postcard layout described by this schema.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "std::ops::Not::not")
    )]
    pub supports_postcard: bool,
    /// Complete data copied by an explicit authoring creation transaction.
    /// This does not supply missing fields when decoding stored components.
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "deserialize_bounded_optional_value",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub authoring_initial_value: Option<ComponentValue>,
    /// Extension metadata keyed by portable identifiers such as `editor.group`.
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            skip_serializing_if = "BTreeMap::is_empty",
            deserialize_with = "deserialize_attributes"
        )
    )]
    pub attributes: BTreeMap<String, ComponentValue>,
    #[cfg_attr(feature = "serde", serde(skip))]
    pub(crate) value_validator: Option<ComponentValueValidator>,
}

impl PartialEq for ComponentSchema {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.aliases == other.aliases
            && self.version == other.version
            && self.group == other.group
            && self.capabilities == other.capabilities
            && self.fields == other.fields
            && self.field_tombstones == other.field_tombstones
            && self.supports_postcard == other.supports_postcard
            && self.authoring_initial_value == other.authoring_initial_value
            && self.attributes == other.attributes
    }
}

/// Metadata exported by a native [`crate::Schema`] implementation.
pub type TypeSchema = ComponentSchema;

impl ComponentSchema {
    #[must_use]
    pub fn new(
        id: ComponentTypeId,
        alias: impl Into<String>,
        version: ComponentSchemaVersion,
    ) -> Self {
        Self {
            id,
            aliases: vec![alias.into()],
            version,
            group: None,
            capabilities: BTreeSet::new(),
            fields: Vec::new(),
            field_tombstones: Vec::new(),
            supports_postcard: false,
            authoring_initial_value: None,
            attributes: BTreeMap::new(),
            value_validator: None,
        }
    }

    /// Installs a native semantic check that runs after field and shape validation.
    /// Catalog files carry the portable metadata only. A native definition must be supplied
    /// when admitting a built-in schema to retain its validator.
    #[must_use]
    pub fn with_value_validator(mut self, validate: ComponentValueValidator) -> Self {
        self.value_validator = Some(validate);
        self
    }

    #[must_use]
    pub const fn has_value_validator(&self) -> bool {
        self.value_validator.is_some()
    }

    #[must_use]
    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases.extend(aliases.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    #[must_use]
    pub fn group(&self) -> Option<&str> {
        self.group.as_deref()
    }

    #[must_use]
    pub fn attributes(&self) -> &BTreeMap<String, ComponentValue> {
        &self.attributes
    }

    #[must_use]
    pub fn attribute(&self, key: &str) -> Option<&ComponentValue> {
        self.attributes.get(key)
    }

    #[must_use]
    pub fn with_attribute(self, key: impl Into<String>, value: ComponentValue) -> Self {
        self.with_attributes([(key, value)])
    }

    #[must_use]
    pub fn with_attributes(
        mut self,
        attributes: impl IntoIterator<Item = (impl Into<String>, ComponentValue)>,
    ) -> Self {
        self.attributes.extend(
            attributes
                .into_iter()
                .map(|(key, value)| (key.into(), value)),
        );
        self
    }

    #[must_use]
    pub fn with_capabilities(
        mut self,
        capabilities: impl IntoIterator<Item = ComponentCapability>,
    ) -> Self {
        self.capabilities.extend(capabilities);
        self
    }

    #[must_use]
    pub fn with_fields(mut self, fields: impl IntoIterator<Item = ComponentFieldSchema>) -> Self {
        self.fields.extend(fields);
        self
    }

    #[must_use]
    pub fn with_field_tombstones(
        mut self,
        tombstones: impl IntoIterator<Item = ComponentFieldId>,
    ) -> Self {
        self.field_tombstones.extend(tombstones);
        self
    }

    /// Declares a native Postcard codec that matches this schema's field order and types.
    ///
    /// A handwritten [`crate::Schema`] must implement `encode_postcard` and `decode_postcard`
    /// with the `postcard` feature enabled, plus `visit_postcard_references` when the schema
    /// has asset or entity reference fields. Declare support in metadata-only builds as well.
    #[must_use]
    pub const fn with_postcard_codec(mut self) -> Self {
        self.supports_postcard = true;
        self
    }

    #[must_use]
    pub const fn supports_postcard(&self) -> bool {
        self.supports_postcard
    }

    /// Declares a complete creation template, validated when the catalog is admitted.
    #[must_use]
    pub fn with_authoring_initial_value(mut self, value: ComponentValue) -> Self {
        self.authoring_initial_value = Some(value);
        self
    }

    #[must_use]
    pub const fn authoring_initial_value(&self) -> Option<&ComponentValue> {
        self.authoring_initial_value.as_ref()
    }

    #[must_use]
    pub const fn id(&self) -> &ComponentTypeId {
        &self.id
    }

    #[must_use]
    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }

    #[must_use]
    pub const fn version(&self) -> ComponentSchemaVersion {
        self.version
    }

    #[must_use]
    pub fn fields(&self) -> &[ComponentFieldSchema] {
        &self.fields
    }

    #[must_use]
    pub fn field_tombstones(&self) -> &[ComponentFieldId] {
        &self.field_tombstones
    }

    #[must_use]
    pub fn has_capability(&self, capability: ComponentCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// Resolves a concrete path to its enclosing declared field.
    #[must_use]
    pub fn field_at_path(&self, path: &ComponentFieldPath) -> Option<&ComponentFieldSchema> {
        self.fields.iter().find(|field| {
            path.segments()
                .strip_prefix(field.path().segments())
                .is_some_and(|tail| field.shape().path_kind(tail).is_ok())
        })
    }

    /// Validates this component and its field declarations for catalog admission.
    pub fn validate(&self) -> Result<(), crate::ComponentRegistryError> {
        crate::registry::validate_schema(self)
    }

    /// Fills omitted fields from the exported schema, then validates the component.
    /// Explicit nulls are values and are never replaced with a default.
    pub fn with_defaults(
        &self,
        mut value: ComponentValue,
    ) -> Result<ComponentValue, ComponentCodecError> {
        for field in &self.fields {
            if let Some(default) = field.default_value()
                && matches!(
                    value.get_path(field.path()),
                    Err(ComponentFieldPathError::MissingField { .. })
                )
            {
                insert_field_default(&mut value, field.path(), default)?;
            }
        }
        validate_component_structure(self, &value)?;
        for field in &self.fields {
            if let Ok(value) = value.get_path_mut(field.path()) {
                field.shape().materialize_defaults(value);
            }
        }
        validate_semantics(self, (&value).into())?;
        Ok(value)
    }

    pub(crate) fn canonicalize(&mut self) {
        self.aliases.sort();
        self.field_tombstones.sort();
        for field in &mut self.fields {
            field.aliases.sort();
            field.member_tombstones.sort();
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ComponentSchemaCatalog {
    pub(crate) components: Vec<ComponentSchema>,
}

impl ComponentSchemaCatalog {
    pub(crate) fn canonicalize(&mut self) {
        self.components
            .sort_by(|left, right| left.id.cmp(&right.id));
        for schema in &mut self.components {
            schema.canonicalize();
        }
    }

    #[must_use]
    pub fn components(&self) -> &[ComponentSchema] {
        &self.components
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&ComponentSchema> {
        let index = self
            .components
            .binary_search_by(|schema| schema.id().as_str().cmp(id))
            .ok()?;
        self.components.get(index)
    }

    /// Copies selected schemas from a validated catalog, keeping any entries already present.
    pub fn extend_from_catalog<'a>(
        &mut self,
        source: &Self,
        ids: impl IntoIterator<Item = &'a str>,
    ) {
        for id in ids {
            if let Err(index) = self
                .components
                .binary_search_by(|schema| schema.id().as_str().cmp(id))
                && let Some(schema) = source.get(id)
            {
                self.components.insert(index, schema.clone());
            }
        }
    }
}

/// A declaration coordinate below one stable root field, not a concrete value locator.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(
        tag = "kind",
        content = "value",
        rename_all = "snake_case",
        deny_unknown_fields
    )
)]
pub enum ComponentMemberPathSegment {
    Member(ComponentFieldId),
    ListItem,
    MapEntry,
    Variant(ComponentFieldId),
}

/// Root-relative member lineage retained even when the current shape has no Record.
/// Optional shapes are transparent; collection segments describe schema wildcards.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct ComponentMemberPath {
    segments: Vec<ComponentMemberPathSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentMemberPathError {
    MustEndWithMember,
    InvalidMemberId(ComponentFieldId),
    DepthLimit,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(tag = "shape", rename_all = "snake_case", deny_unknown_fields)
)]
pub enum ComponentValueShape {
    Scalar {
        kind: ComponentValueKind,
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        numeric_domain: Option<ComponentNumericDomain>,
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        numeric_interval: Option<ComponentNumericInterval>,
    },
    EntityRef,
    /// A native locator. Compact scenes accept only its exact stable UUID form.
    AssetRef {
        #[cfg_attr(
            feature = "serde",
            serde(serialize_with = "serialize_asset_reference_demand")
        )]
        demand: AssetReferenceDemand,
    },
    /// A stable product identity. Primary products use the stable UUID wire representation.
    AssetProductRef {
        #[cfg_attr(
            feature = "serde",
            serde(serialize_with = "serialize_asset_reference_demand")
        )]
        demand: AssetReferenceDemand,
    },
    /// A stable source UUID, without a path or product selector.
    StableAssetRef {
        #[cfg_attr(
            feature = "serde",
            serde(serialize_with = "serialize_asset_reference_demand")
        )]
        demand: AssetReferenceDemand,
    },
    Record {
        members: Vec<ComponentShapeMember>,
    },
    List {
        item: Box<Self>,
    },
    Set {
        item: Box<Self>,
    },
    Enum {
        variants: Vec<ComponentEnumVariant>,
    },
    Bitmask {
        bits: u8,
        #[cfg_attr(
            feature = "serde",
            serde(default, skip_serializing_if = "Option::is_none")
        )]
        registry: Option<String>,
    },
    /// An ordered collection whose items are identified by one required Record member.
    KeyedList {
        item: Box<Self>,
        key: ComponentFieldId,
    },
    Map {
        value: Box<Self>,
    },
    /// A string-keyed map of tagged values. Asset references identify primary products.
    DynamicMap {
        #[cfg_attr(
            feature = "serde",
            serde(
                default = "default_immediate_demand",
                serialize_with = "serialize_asset_reference_demand"
            )
        )]
        demand: AssetReferenceDemand,
    },
    Optional {
        value: Box<Self>,
    },
    Opaque {
        kind: ComponentValueKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub(crate) enum GeometryRecord {
    Ray3d,
    Aabb3d,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ComponentEnumVariant {
    pub name: String,
    pub discriminant: u16,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub payload: Option<ComponentValueShape>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ComponentShapeMember {
    pub name: String,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub id: Option<ComponentFieldId>,
    pub shape: ComponentValueShape,
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "deserialize_bounded_optional_value",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub default_value: Option<ComponentValue>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub choices: Vec<String>,
    // The direction or maximum marks its containing record as built-in geometry.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub(crate) record_geometry: Option<GeometryRecord>,
}

pub(crate) fn keyed_list_member<'a>(
    item: &'a ComponentValueShape,
    key: &ComponentFieldId,
) -> Result<&'a ComponentShapeMember, ComponentShapeErrorKind> {
    let ComponentValueShape::Record { members } = item else {
        return Err(ComponentShapeErrorKind::InvalidKeyedListItem);
    };
    let mut matches = members
        .iter()
        .filter(|member| member.id.as_ref() == Some(key));
    let member = matches
        .next()
        .ok_or_else(|| ComponentShapeErrorKind::MissingListKey(key.clone()))?;
    if matches.next().is_some() {
        return Err(ComponentShapeErrorKind::AmbiguousListKey(key.clone()));
    }
    if member.default_value.is_some()
        || !matches!(
            &member.shape,
            ComponentValueShape::Scalar {
                kind: ComponentValueKind::String
                    | ComponentValueKind::I64
                    | ComponentValueKind::U64,
                ..
            }
        )
    {
        return Err(ComponentShapeErrorKind::InvalidListKeyShape(key.clone()));
    }
    Ok(member)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentShapeError {
    pub path: ComponentFieldPath,
    pub kind: ComponentShapeErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum ComponentPropertyKey {
    String(String),
    I64(i64),
    U64(u64),
}

impl Display for ComponentPropertyKey {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(value) => write!(formatter, "{value:?}"),
            Self::I64(value) => write!(formatter, "{value}i"),
            Self::U64(value) => write!(formatter, "{value}u"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentShapeErrorKind {
    InvalidScalarKind(ComponentValueKind),
    InvalidOpaqueKind(ComponentValueKind),
    InvalidNumericDomain {
        kind: ComponentValueKind,
        domain: ComponentNumericDomain,
    },
    InvalidNumericIntervalKind {
        expected: ComponentValueKind,
        actual: ComponentValueKind,
    },
    NumericIntervalBoundOutsideDomain,
    EmptyNumericInterval,
    InvalidRecordMember,
    InvalidChoices,
    InvalidMemberId(ComponentFieldId),
    DuplicateMemberId(ComponentFieldId),
    InvalidMemberPath(ComponentMemberPathError),
    DuplicateRecordMember(String),
    InvalidGeometryRecord,
    InvalidListKey(ComponentFieldId),
    InvalidKeyedListItem,
    MissingListKey(ComponentFieldId),
    AmbiguousListKey(ComponentFieldId),
    InvalidListKeyShape(ComponentFieldId),
    DuplicateListKey(ComponentPropertyKey),
    InvalidOptional,
    EmptyEnum,
    InvalidVariantName(String),
    DuplicateVariantName(String),
    DuplicateDiscriminant(u16),
    ExpectedTaggedVariant,
    UnknownVariant(String),
    InvalidSetItemShape,
    DuplicateSetItem,
    InvalidBitmaskWidth(u8),
    InvalidBitmaskRegistry(String),
    BitmaskOutOfRange {
        bits: u8,
        value: u64,
    },
    MissingAssetReferenceLeaf,
    DepthLimit,
    NodeLimit,
    ByteLimit,
    ValueKind {
        expected: ComponentValueKind,
        actual: ComponentValueKind,
    },
    NumericDomain(ComponentNumericDomain),
    NumericInterval,
    NonFinitePackedFloat,
    InvalidRayDirection,
    UnorderedAabbBounds,
    UndeclaredChoice(String),
    MissingMember(String),
    UndeclaredMember(String),
}

#[derive(Default)]
pub(crate) struct ShapeBudget {
    nodes: usize,
    bytes: usize,
}

/// An optional presentation hint for an authored field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ComponentFieldEditorHint {
    /// A closed r/g/b/a record with linear-sRGB RGB and straight alpha. RGB may be HDR.
    LinearRgba,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct ComponentFieldSchema {
    pub id: ComponentFieldId,
    pub aliases: Vec<String>,
    pub path: ComponentFieldPath,
    pub shape: ComponentValueShape,
    pub required: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub capabilities: BTreeSet<ComponentCapability>,
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "deserialize_bounded_optional_value",
            skip_serializing_if = "Option::is_none"
        )
    )]
    pub default_value: Option<ComponentValue>,
    /// Ordered, allowed string choices displayed by a generic Inspector.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub choices: Vec<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub step: Option<ComponentFloat>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub unit: Option<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub tooltip: Option<String>,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub editor_hint: Option<ComponentFieldEditorHint>,
    /// Retired nested declaration paths, retained independently of the current value shape.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub member_tombstones: Vec<ComponentMemberPath>,
    /// Extension metadata keyed by portable identifiers such as `editor.widget`.
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            skip_serializing_if = "BTreeMap::is_empty",
            deserialize_with = "deserialize_attributes"
        )
    )]
    pub attributes: BTreeMap<String, ComponentValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ComponentCapability {
    Scene,
    Inspect,
    Edit,
    AssetRef,
    EntityRef,
}

impl ComponentCapability {
    pub const SCENE_AUTHORING: [Self; 3] = [Self::Scene, Self::Inspect, Self::Edit];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentValueKind {
    Null,
    Bool,
    I64,
    U64,
    F64,
    String,
    List,
    Map,
    AssetRef,
    EntityRef,
    PackedU16,
    PackedU32,
    PackedI32,
    PackedF32,
    Bytes,
}

/// The admitted Rust numeric widths whose range is narrower than their wire kind.
///
/// An absent domain keeps the full I64/U64/F64 range. F32 accepts finite values within its
/// range; ordinary rounding and underflow during f64-to-f32 conversion are permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentNumericDomain {
    I8,
    I16,
    I32,
    U8,
    U16,
    U32,
    F32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CatalogFingerprint([u8; 32]);

/// Stable fingerprint of a single component schema.
pub type SchemaHash = CatalogFingerprint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogFingerprintParseError;
