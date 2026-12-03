//! Runtime-independent component schema identities and catalog data.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{
    AssetReferenceDemand, ComponentCodecError, ComponentFieldPath, ComponentFieldPathError,
    ComponentFieldPathSegment, ComponentFloat, ComponentNumericInterval, ComponentValue,
    ComponentValueRef, validate_component_value,
};

const MAX_ALIAS_BYTES: usize = 128;

mod attributes;

#[cfg(feature = "serde")]
use attributes::deserialize_attributes;
pub(crate) use attributes::validate_attributes;

macro_rules! stable_schema_id {
    ($name:ident, $error_name:ident, $label:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub const MAX_BYTES: usize = 128;

            /// Creates a registry candidate ID. Freeze validates the candidate.
            #[must_use]
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn try_new(id: impl Into<String>) -> Result<Self, $error_name> {
                let id = id.into();
                validate_schema_id(&id, Self::MAX_BYTES).map_err($error_name)?;
                Ok(Self(id))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub(crate) fn validate(&self) -> Result<(), $error_name> {
                validate_schema_id(self.as_str(), Self::MAX_BYTES).map_err($error_name)
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $error_name(SchemaIdErrorKind);

        impl Display for $error_name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!($label, " {}"), self.0)
            }
        }

        impl Error for $error_name {}

        #[cfg(any(feature = "serde", feature = "postcard"))]
        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        #[cfg(any(feature = "serde", feature = "postcard"))]
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let id = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::try_new(id).map_err(serde::de::Error::custom)
            }
        }
    };
}

stable_schema_id!(ComponentTypeId, ComponentTypeIdError, "component type ID");
stable_schema_id!(
    ComponentFieldId,
    ComponentFieldIdError,
    "component field ID"
);

#[derive(Debug, Clone, PartialEq, Eq)]
enum SchemaIdErrorKind {
    Empty,
    TooLong { length: usize, maximum: usize },
    InvalidStart(char),
    InvalidCharacter { index: usize, character: char },
}

impl Display for SchemaIdErrorKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("is empty"),
            Self::TooLong { length, maximum } => {
                write!(formatter, "has {length} bytes, maximum is {maximum}")
            }
            Self::InvalidStart(character) => write!(
                formatter,
                "must start with an ASCII letter or digit, found '{character}'"
            ),
            Self::InvalidCharacter { index, character } => write!(
                formatter,
                "contains invalid character '{character}' at byte {index}"
            ),
        }
    }
}

fn validate_schema_id(value: &str, maximum: usize) -> Result<(), SchemaIdErrorKind> {
    let Some(first) = value.chars().next() else {
        return Err(SchemaIdErrorKind::Empty);
    };
    if value.len() > maximum {
        return Err(SchemaIdErrorKind::TooLong {
            length: value.len(),
            maximum,
        });
    }
    if !first.is_ascii_alphanumeric() {
        return Err(SchemaIdErrorKind::InvalidStart(first));
    }
    if let Some((index, character)) = value.char_indices().find(|(_, character)| {
        !character.is_ascii_alphanumeric() && !matches!(character, '_' | '-' | '.')
    }) {
        return Err(SchemaIdErrorKind::InvalidCharacter { index, character });
    }
    Ok(())
}

pub(crate) fn validate_alias(alias: &str) -> Result<(), AliasError> {
    if alias.is_empty() {
        return Err(AliasError::Empty);
    }
    if alias.len() > MAX_ALIAS_BYTES {
        return Err(AliasError::TooLong {
            length: alias.len(),
            maximum: MAX_ALIAS_BYTES,
        });
    }
    if let Some((index, character)) = alias
        .char_indices()
        .find(|(_, character)| character.is_control())
    {
        return Err(AliasError::ControlCharacter { index, character });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasError {
    Empty,
    TooLong { length: usize, maximum: usize },
    ControlCharacter { index: usize, character: char },
}

impl Display for AliasError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("alias is empty"),
            Self::TooLong { length, maximum } => {
                write!(formatter, "alias has {length} bytes, maximum is {maximum}")
            }
            Self::ControlCharacter { index, character } => write!(
                formatter,
                "alias contains control character '{character}' at byte {index}"
            ),
        }
    }
}

impl Error for AliasError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ComponentSchemaVersion(pub u32);

impl ComponentSchemaVersion {
    pub const ONE: Self = Self(1);

    #[must_use]
    pub const fn new(value: u32) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl Default for ComponentSchemaVersion {
    fn default() -> Self {
        Self::ONE
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentSchemaVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u32(self.get())
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentSchemaVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <u32 as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(value)
            .ok_or_else(|| serde::de::Error::custom("component schema version must be non-zero"))
    }
}

/// Component metadata for human-readable schema catalogs.
#[derive(Debug, Clone, PartialEq)]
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
        serde(default, skip_serializing_if = "Option::is_none")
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
        }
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
        validate_component_value(self, &value)?;
        Ok(value)
    }

    /// Hashes this type, including declaration order and wire shape.
    #[must_use]
    pub fn schema_hash(&self) -> SchemaHash {
        let mut hasher = blake3::Hasher::new();
        feed_bytes(&mut hasher, b"nara.type-schema");
        feed_schema(&mut hasher, self, true);
        CatalogFingerprint(*hasher.finalize().as_bytes())
    }

    /// Hashes the Postcard schema for column compatibility.
    #[cfg(feature = "postcard")]
    #[must_use]
    pub fn postcard_schema_hash(&self) -> SchemaHash {
        let mut hasher = blake3::Hasher::new();
        feed_bytes(&mut hasher, b"nara.postcard-schema.v1");
        feed_schema(&mut hasher, self, false);
        CatalogFingerprint(*hasher.finalize().as_bytes())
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

fn insert_field_default(
    value: &mut ComponentValue,
    path: &ComponentFieldPath,
    default: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    for (index, segment) in path.segments().iter().enumerate() {
        let prefix = ComponentFieldPath::new(path.segments()[..=index].iter().cloned());
        if matches!(
            value.get_path(&prefix),
            Err(ComponentFieldPathError::MissingField { .. })
        ) && matches!(segment, ComponentFieldPathSegment::Field(_))
        {
            let inserted = if index + 1 == path.segments().len() {
                default.clone()
            } else {
                ComponentValue::Map(Default::default())
            };
            value.set_path(&prefix, inserted)?;
        }
    }
    Ok(())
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
    pub fn fingerprint(&self) -> CatalogFingerprint {
        let mut hasher = blake3::Hasher::new();
        feed_bytes(&mut hasher, b"nara.schema-catalog");
        feed_len(&mut hasher, self.components.len());
        for schema in &self.components {
            feed_schema(&mut hasher, schema, true);
        }
        CatalogFingerprint(*hasher.finalize().as_bytes())
    }
}

const MAX_SHAPE_DEPTH: usize = 40;
const MAX_SHAPE_NODES: usize = 16_384;
pub(crate) const MAX_SHAPE_BYTES: usize = 4 * 1024 * 1024;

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
}

/// Root-relative member lineage retained even when the current shape has no Record.
/// Optional shapes are transparent; collection segments describe schema wildcards.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct ComponentMemberPath {
    segments: Vec<ComponentMemberPathSegment>,
}

impl ComponentMemberPath {
    #[must_use]
    pub fn new(segments: impl IntoIterator<Item = ComponentMemberPathSegment>) -> Self {
        Self {
            segments: segments.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn segments(&self) -> &[ComponentMemberPathSegment] {
        &self.segments
    }

    pub fn validate(&self) -> Result<(), ComponentMemberPathError> {
        if self.segments.len() > MAX_SHAPE_DEPTH {
            return Err(ComponentMemberPathError::DepthLimit);
        }
        if !matches!(
            self.segments.last(),
            Some(ComponentMemberPathSegment::Member(_))
        ) {
            return Err(ComponentMemberPathError::MustEndWithMember);
        }
        for segment in &self.segments {
            if let ComponentMemberPathSegment::Member(id) = segment {
                id.validate()
                    .map_err(|_| ComponentMemberPathError::InvalidMemberId(id.clone()))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentMemberPathError {
    MustEndWithMember,
    InvalidMemberId(ComponentFieldId),
    DepthLimit,
}

impl Display for ComponentMemberPathError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid component member declaration path: {self:?}"
        )
    }
}

impl Error for ComponentMemberPathError {}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ComponentMemberPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let segments =
            <Vec<ComponentMemberPathSegment> as serde::Deserialize>::deserialize(deserializer)?;
        let path = Self::new(segments);
        path.validate().map_err(serde::de::Error::custom)?;
        Ok(path)
    }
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

#[cfg(feature = "serde")]
const fn default_immediate_demand() -> AssetReferenceDemand {
    AssetReferenceDemand::Immediate
}

// A string preserves the demand name when Serde buffers an internally tagged shape.
#[cfg(feature = "serde")]
fn serialize_asset_reference_demand<S: serde::Serializer>(
    demand: &AssetReferenceDemand,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match demand {
        AssetReferenceDemand::Immediate => "immediate",
        AssetReferenceDemand::Deferred => "deferred",
    })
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
pub struct ComponentShapeMember {
    pub name: String,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub id: Option<ComponentFieldId>,
    pub shape: ComponentValueShape,
    // The direction or maximum marks its containing record as built-in geometry.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub(crate) record_geometry: Option<GeometryRecord>,
}

impl ComponentShapeMember {
    #[must_use]
    pub fn new(name: impl Into<String>, shape: impl Into<ComponentValueShape>) -> Self {
        Self {
            name: name.into(),
            id: None,
            shape: shape.into(),
            record_geometry: None,
        }
    }

    #[must_use]
    pub fn with_id(mut self, id: ComponentFieldId) -> Self {
        self.id = Some(id);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentShapeError {
    pub path: ComponentFieldPath,
    pub kind: ComponentShapeErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComponentPropertyKey {
    String(String),
    I64(i64),
    U64(u64),
}

impl ComponentPropertyKey {
    fn from_value(value: ComponentValueRef<'_>) -> Option<Self> {
        match value.kind() {
            ComponentValueKind::String => value.as_str().map(|value| Self::String(value.into())),
            ComponentValueKind::I64 => value.as_i64().map(Self::I64),
            ComponentValueKind::U64 => value.as_u64().map(Self::U64),
            _ => None,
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

impl Display for ComponentShapeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "component shape at '{}': {:?}",
            self.path, self.kind
        )
    }
}

impl Error for ComponentShapeError {}

#[derive(Default)]
pub(crate) struct ShapeBudget {
    nodes: usize,
    bytes: usize,
}

impl ShapeBudget {
    pub(crate) fn check_depth(depth: usize) -> Result<(), ComponentShapeErrorKind> {
        if depth > MAX_SHAPE_DEPTH {
            Err(ComponentShapeErrorKind::DepthLimit)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_nodes(&self, count: usize) -> Result<(), ComponentShapeErrorKind> {
        if count > MAX_SHAPE_NODES - self.nodes {
            Err(ComponentShapeErrorKind::NodeLimit)
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_bytes(&self, bytes: usize) -> Result<(), ComponentShapeErrorKind> {
        if self.bytes.saturating_add(bytes) > MAX_SHAPE_BYTES {
            Err(ComponentShapeErrorKind::ByteLimit)
        } else {
            Ok(())
        }
    }

    pub(crate) fn add_bytes(&mut self, bytes: usize) -> Result<(), ComponentShapeErrorKind> {
        self.check_bytes(bytes)?;
        self.bytes += bytes;
        Ok(())
    }

    pub(crate) fn add_node(
        &mut self,
        depth: usize,
        bytes: usize,
    ) -> Result<(), ComponentShapeErrorKind> {
        Self::check_depth(depth)?;
        self.check_nodes(1)?;
        self.add_bytes(bytes)?;
        self.nodes += 1;
        Ok(())
    }

    fn observe(
        &mut self,
        depth: usize,
        bytes: usize,
        path: &[ComponentFieldPathSegment],
    ) -> Result<(), ComponentShapeError> {
        self.add_node(depth, bytes)
            .map_err(|kind| shape_error(path, kind))
    }
}

fn shape_error(
    path: &[ComponentFieldPathSegment],
    kind: ComponentShapeErrorKind,
) -> ComponentShapeError {
    ComponentShapeError {
        path: ComponentFieldPath::new(path.iter().cloned()),
        kind,
    }
}

impl From<ComponentValueKind> for ComponentValueShape {
    fn from(kind: ComponentValueKind) -> Self {
        match kind {
            ComponentValueKind::AssetRef => Self::asset_ref(AssetReferenceDemand::Immediate),
            ComponentValueKind::EntityRef => Self::EntityRef,
            ComponentValueKind::List | ComponentValueKind::Map => Self::Opaque { kind },
            _ => Self::scalar(kind),
        }
    }
}

impl ComponentValueShape {
    /// Declares a logical asset reference and its current preparation demand.
    #[must_use]
    pub const fn asset_ref(demand: AssetReferenceDemand) -> Self {
        Self::AssetRef { demand }
    }

    #[must_use]
    pub const fn stable_asset_ref(demand: AssetReferenceDemand) -> Self {
        Self::StableAssetRef { demand }
    }

    #[must_use]
    pub const fn scalar(kind: ComponentValueKind) -> Self {
        Self::Scalar {
            kind,
            numeric_domain: None,
            numeric_interval: None,
        }
    }

    #[must_use]
    pub fn list(item: Self) -> Self {
        Self::List {
            item: Box::new(item),
        }
    }

    #[must_use]
    pub fn keyed_list(item: Self, key: ComponentFieldId) -> Self {
        Self::KeyedList {
            item: Box::new(item),
            key,
        }
    }

    #[must_use]
    pub fn map(value: Self) -> Self {
        Self::Map {
            value: Box::new(value),
        }
    }

    /// Declares a heterogeneous parameter map with immediate asset demand.
    #[must_use]
    pub const fn dynamic_map() -> Self {
        Self::DynamicMap {
            demand: AssetReferenceDemand::Immediate,
        }
    }

    #[must_use]
    pub fn optional(value: Self) -> Self {
        match value {
            Self::Optional { .. }
            | Self::Scalar {
                kind: ComponentValueKind::Null,
                ..
            } => value,
            value => Self::Optional {
                value: Box::new(value),
            },
        }
    }

    #[must_use]
    pub fn record(members: impl IntoIterator<Item = (String, Self)>) -> Self {
        Self::record_members(
            members
                .into_iter()
                .map(|(name, shape)| ComponentShapeMember::new(name, shape)),
        )
    }

    #[must_use]
    pub fn record_members(members: impl IntoIterator<Item = ComponentShapeMember>) -> Self {
        Self::Record {
            members: members.into_iter().collect(),
        }
    }

    #[must_use]
    pub const fn opaque(kind: ComponentValueKind) -> Self {
        Self::Opaque { kind }
    }

    /// Overrides every declared asset leaf, preserving containers and opaque data.
    ///
    /// Validates the complete shape with the ordinary shape limits before recursion. A shape
    /// without an actual AssetRef leaf returns MissingAssetReferenceLeaf; opaque containers do
    /// not declare reference leaves.
    pub fn with_asset_reference_demand(
        mut self,
        demand: AssetReferenceDemand,
    ) -> Result<Self, ComponentShapeError> {
        self.validate()?;
        if !self.replace_asset_reference_demand(demand) {
            return Err(shape_error(
                &[],
                ComponentShapeErrorKind::MissingAssetReferenceLeaf,
            ));
        }
        Ok(self)
    }

    fn replace_asset_reference_demand(&mut self, replacement: AssetReferenceDemand) -> bool {
        match self {
            Self::AssetRef { demand }
            | Self::StableAssetRef { demand }
            | Self::DynamicMap { demand } => {
                *demand = replacement;
                true
            }
            Self::Record { members } => {
                let mut replaced = false;
                for member in members {
                    replaced |= member.shape.replace_asset_reference_demand(replacement);
                }
                replaced
            }
            Self::List { item } | Self::KeyedList { item, .. } => {
                item.replace_asset_reference_demand(replacement)
            }
            Self::Map { value } | Self::Optional { value } => {
                value.replace_asset_reference_demand(replacement)
            }
            Self::Scalar { .. } | Self::EntityRef | Self::Opaque { .. } => false,
        }
    }

    #[must_use]
    pub fn with_numeric_domain(
        mut self,
        domain: impl Into<Option<ComponentNumericDomain>>,
    ) -> Self {
        let domain = domain.into();
        let mut current = &mut self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Optional { value } => current = value,
                Self::Scalar { numeric_domain, .. } => {
                    *numeric_domain = domain;
                    return self;
                }
                shape => {
                    if domain.is_some() && shape.validate().is_ok() {
                        *shape = Self::Scalar {
                            kind: shape.value_kind(),
                            numeric_domain: domain,
                            numeric_interval: None,
                        };
                    }
                    return self;
                }
            }
        }
        self
    }

    /// Adds a validation interval to a scalar, optionally wrapped in Optional.
    ///
    /// Applying an interval to another shape produces an invalid schema candidate rather than
    /// silently ignoring the constraint or propagating it into container children.
    #[must_use]
    pub fn with_numeric_interval(
        mut self,
        interval: impl Into<Option<ComponentNumericInterval>>,
    ) -> Self {
        let interval = interval.into();
        let mut current = &mut self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Optional { value } => current = value,
                Self::Scalar {
                    numeric_interval, ..
                } => {
                    *numeric_interval = interval;
                    return self;
                }
                shape => {
                    if interval.is_some() && shape.validate().is_ok() {
                        *shape = Self::Scalar {
                            kind: shape.value_kind(),
                            numeric_domain: None,
                            numeric_interval: interval,
                        };
                    }
                    return self;
                }
            }
        }
        self
    }

    #[must_use]
    pub fn value_kind(&self) -> ComponentValueKind {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar { kind, .. } | Self::Opaque { kind } => return *kind,
                Self::EntityRef => return ComponentValueKind::EntityRef,
                Self::AssetRef { .. } | Self::StableAssetRef { .. } => {
                    return ComponentValueKind::AssetRef;
                }
                Self::Record { .. } | Self::Map { .. } | Self::DynamicMap { .. } => {
                    return ComponentValueKind::Map;
                }
                Self::List { .. } | Self::KeyedList { .. } => return ComponentValueKind::List,
                Self::Optional { value } => current = value,
            }
        }
        ComponentValueKind::Null
    }

    #[must_use]
    pub fn numeric_domain(&self) -> Option<ComponentNumericDomain> {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar { numeric_domain, .. } => return *numeric_domain,
                Self::Optional { value } => current = value,
                _ => return None,
            }
        }
        None
    }

    #[must_use]
    pub fn numeric_interval(&self) -> Option<ComponentNumericInterval> {
        let mut current = self;
        for _depth in 0..=MAX_SHAPE_DEPTH {
            match current {
                Self::Scalar {
                    numeric_interval, ..
                } => return *numeric_interval,
                Self::Optional { value } => current = value,
                _ => return None,
            }
        }
        None
    }

    #[must_use]
    pub fn contains_kind(&self, kind: ComponentValueKind) -> bool {
        self.validate().is_ok() && self.declares_kind(kind)
    }

    pub(crate) fn declares_kind(&self, kind: ComponentValueKind) -> bool {
        match self {
            Self::Record { members } => members
                .iter()
                .any(|member| member.shape.declares_kind(kind)),
            Self::List { item } | Self::KeyedList { item, .. } => item.declares_kind(kind),
            Self::Map { value } | Self::Optional { value } => value.declares_kind(kind),
            Self::DynamicMap { .. } => true,
            Self::Opaque { .. } => false,
            _ => self.value_kind() == kind,
        }
    }

    pub fn validate(&self) -> Result<(), ComponentShapeError> {
        self.validate_shape_node(0, &mut ShapeBudget::default(), &mut Vec::new())
    }

    fn validate_shape_node(
        &self,
        depth: usize,
        budget: &mut ShapeBudget,
        path: &mut Vec<ComponentFieldPathSegment>,
    ) -> Result<(), ComponentShapeError> {
        budget.observe(depth, 1, path)?;
        match self {
            Self::Scalar {
                kind,
                numeric_domain,
                numeric_interval,
            } => {
                if let Some(domain) = numeric_domain
                    && domain.value_kind() != *kind
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::InvalidNumericDomain {
                            kind: *kind,
                            domain: *domain,
                        },
                    ));
                }
                if matches!(
                    kind,
                    ComponentValueKind::List
                        | ComponentValueKind::Map
                        | ComponentValueKind::AssetRef
                        | ComponentValueKind::EntityRef
                ) {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::InvalidScalarKind(*kind),
                    ));
                }
                if let Some(interval) = numeric_interval {
                    interval
                        .validate(*kind, *numeric_domain)
                        .map_err(|kind| shape_error(path, kind))?;
                }
            }
            Self::Opaque { kind }
                if !matches!(kind, ComponentValueKind::List | ComponentValueKind::Map) =>
            {
                return Err(shape_error(
                    path,
                    ComponentShapeErrorKind::InvalidOpaqueKind(*kind),
                ));
            }
            Self::Record { members } => {
                let mut names = BTreeSet::new();
                let mut ids = BTreeSet::new();
                for member in members {
                    if let Some(geometry) = member.record_geometry
                        && !geometry.matches_shape(members)
                    {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidGeometryRecord,
                        ));
                    }
                    if member.name.is_empty()
                        || member.name.len() > ComponentFieldId::MAX_BYTES
                        || member.name.chars().any(char::is_control)
                    {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::InvalidRecordMember,
                        ));
                    }
                    if !names.insert(&member.name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateRecordMember(member.name.clone()),
                        ));
                    }
                    budget.bytes = budget.bytes.saturating_add(member.name.len());
                    path.push(ComponentFieldPathSegment::field(&member.name));
                    if let Some(id) = &member.id {
                        id.validate().map_err(|_| {
                            shape_error(path, ComponentShapeErrorKind::InvalidMemberId(id.clone()))
                        })?;
                        if !ids.insert(id) {
                            return Err(shape_error(
                                path,
                                ComponentShapeErrorKind::DuplicateMemberId(id.clone()),
                            ));
                        }
                        budget.bytes = budget.bytes.saturating_add(id.as_str().len());
                    }
                    member.shape.validate_shape_node(depth + 1, budget, path)?;
                    path.pop();
                }
            }
            Self::List { item } => item.validate_shape_node(depth + 1, budget, path)?,
            Self::KeyedList { item, key } => {
                key.validate().map_err(|_| {
                    shape_error(path, ComponentShapeErrorKind::InvalidListKey(key.clone()))
                })?;
                budget.bytes = budget.bytes.saturating_add(key.as_str().len());
                item.validate_shape_node(depth + 1, budget, path)?;
                keyed_list_member(item, key).map_err(|kind| shape_error(path, kind))?;
            }
            Self::Map { value } => value.validate_shape_node(depth + 1, budget, path)?,
            Self::Optional { value } => {
                if matches!(
                    value.as_ref(),
                    Self::Optional { .. }
                        | Self::Scalar {
                            kind: ComponentValueKind::Null,
                            ..
                        }
                ) {
                    return Err(shape_error(path, ComponentShapeErrorKind::InvalidOptional));
                }
                value.validate_shape_node(depth + 1, budget, path)?;
            }
            _ => {}
        }
        Ok(())
    }

    #[must_use]
    pub fn accepts_value<'a>(&self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        self.validate_value(value).is_ok()
    }

    /// Checks the declared shape of a component value.
    pub fn validate_value<'a>(
        &self,
        value: impl Into<ComponentValueRef<'a>>,
    ) -> Result<(), ComponentShapeError> {
        self.validate_value_at(value.into(), 0)
    }

    /// Checks a value at its existing depth within a field, whose root has depth zero.
    pub fn validate_value_at(
        &self,
        value: ComponentValueRef<'_>,
        outer_depth: usize,
    ) -> Result<(), ComponentShapeError> {
        self.validate()?;
        self.validate_value_node(value, outer_depth, &mut Vec::new())
    }

    fn validate_value_node(
        &self,
        value: ComponentValueRef<'_>,
        outer_depth: usize,
        path: &mut Vec<ComponentFieldPathSegment>,
    ) -> Result<(), ComponentShapeError> {
        let expected = self.value_kind();
        match (self, value.kind()) {
            (Self::Optional { .. }, ComponentValueKind::Null) => Ok(()),
            (Self::Optional { value: shape }, _) => {
                shape.validate_value_node(value, outer_depth, path)
            }
            (
                Self::Scalar {
                    kind,
                    numeric_domain,
                    numeric_interval,
                },
                actual,
            ) if actual == *kind => {
                if let ComponentValue::PackedF32(values) = value.as_value()
                    && values.iter().any(|value| !value.is_finite())
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::NonFinitePackedFloat,
                    ));
                }
                if let Some(domain) = numeric_domain
                    && !domain.accepts_value(value)
                {
                    return Err(shape_error(
                        path,
                        ComponentShapeErrorKind::NumericDomain(*domain),
                    ));
                }
                if let Some(interval) = numeric_interval
                    && !interval.accepts_value(value, *numeric_domain)
                {
                    return Err(shape_error(path, ComponentShapeErrorKind::NumericInterval));
                }
                Ok(())
            }
            (Self::EntityRef, ComponentValueKind::EntityRef) => Ok(()),
            (Self::StableAssetRef { .. }, ComponentValueKind::AssetRef) => Ok(()),
            (Self::AssetRef { .. }, _) if crate::decode_asset_reference_value(value).is_ok() => {
                Ok(())
            }
            (Self::Opaque { kind }, actual) if actual == *kind => Ok(()),
            (Self::DynamicMap { .. }, ComponentValueKind::Map) => validate_value_tree(
                value.as_value(),
                outer_depth.saturating_add(path.len()),
                &mut ShapeBudget::default(),
                path,
            ),
            (Self::Record { members }, ComponentValueKind::Map) => {
                let values = value.as_map().expect("Map kind checked");
                let declared = members
                    .iter()
                    .map(|member| member.name.as_str())
                    .collect::<BTreeSet<_>>();
                for member in members {
                    let value = values.get(&member.name).ok_or_else(|| {
                        shape_error(
                            path,
                            ComponentShapeErrorKind::MissingMember(member.name.clone()),
                        )
                    })?;
                    path.push(ComponentFieldPathSegment::field(&member.name));
                    member.shape.validate_value_node(value, outer_depth, path)?;
                    path.pop();
                }
                for name in values.keys() {
                    if !declared.contains(name) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::UndeclaredMember(name.to_owned()),
                        ));
                    }
                }
                if let Some(geometry) = record_geometry(members) {
                    geometry
                        .validate_value(value)
                        .map_err(|kind| shape_error(path, kind))?;
                }
                Ok(())
            }
            (Self::List { item }, ComponentValueKind::List) => {
                let values = value.as_list().expect("List kind checked");
                for (index, value) in values.iter().enumerate() {
                    path.push(ComponentFieldPathSegment::index(index as u32));
                    item.validate_value_node(value, outer_depth, path)?;
                    path.pop();
                }
                Ok(())
            }
            (Self::KeyedList { item, key }, ComponentValueKind::List) => {
                let values = value.as_list().expect("List kind checked");
                let member =
                    keyed_list_member(item, key).map_err(|kind| shape_error(path, kind))?;
                let mut keys = BTreeSet::new();
                for (index, value) in values.iter().enumerate() {
                    path.push(ComponentFieldPathSegment::index(index as u32));
                    item.validate_value_node(value, outer_depth, path)?;
                    let key = value
                        .get(&member.name)
                        .and_then(ComponentPropertyKey::from_value)
                        .ok_or_else(|| {
                            shape_error(
                                path,
                                ComponentShapeErrorKind::MissingMember(member.name.clone()),
                            )
                        })?;
                    if !keys.insert(key.clone()) {
                        return Err(shape_error(
                            path,
                            ComponentShapeErrorKind::DuplicateListKey(key),
                        ));
                    }
                    path.pop();
                }
                Ok(())
            }
            (Self::Map { value: shape }, ComponentValueKind::Map) => {
                for (name, value) in value.as_map().expect("Map kind checked").iter() {
                    path.push(ComponentFieldPathSegment::field(name));
                    shape.validate_value_node(value, outer_depth, path)?;
                    path.pop();
                }
                Ok(())
            }
            _ => Err(shape_error(
                path,
                ComponentShapeErrorKind::ValueKind {
                    expected,
                    actual: value.kind(),
                },
            )),
        }
    }
}

pub(crate) fn record_geometry(members: &[ComponentShapeMember]) -> Option<GeometryRecord> {
    members.get(1).and_then(|member| member.record_geometry)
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
    if !matches!(
        &member.shape,
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::String | ComponentValueKind::I64 | ComponentValueKind::U64,
            ..
        }
    ) {
        return Err(ComponentShapeErrorKind::InvalidListKeyShape(key.clone()));
    }
    Ok(member)
}

fn collect_member_paths(
    shape: &ComponentValueShape,
    declaration: &mut Vec<ComponentMemberPathSegment>,
    paths: &mut Vec<ComponentMemberPath>,
) {
    match shape {
        ComponentValueShape::Record { members } => {
            for member in members {
                let Some(id) = &member.id else { continue };
                declaration.push(ComponentMemberPathSegment::Member(id.clone()));
                paths.push(ComponentMemberPath::new(declaration.iter().cloned()));
                collect_member_paths(&member.shape, declaration, paths);
                declaration.pop();
            }
        }
        ComponentValueShape::KeyedList { item, .. } => {
            declaration.push(ComponentMemberPathSegment::ListItem);
            collect_member_paths(item, declaration, paths);
            declaration.pop();
        }
        ComponentValueShape::Map { value } => {
            declaration.push(ComponentMemberPathSegment::MapEntry);
            collect_member_paths(value, declaration, paths);
            declaration.pop();
        }
        ComponentValueShape::Optional { value } => collect_member_paths(value, declaration, paths),
        _ => {}
    }
}

fn validate_value_tree(
    value: &ComponentValue,
    depth: usize,
    budget: &mut ShapeBudget,
    path: &mut Vec<ComponentFieldPathSegment>,
) -> Result<(), ComponentShapeError> {
    let bytes = match value {
        ComponentValue::Map(values) => return validate_map_node(values, depth, budget, path),
        ComponentValue::String(value) => value.len(),
        ComponentValue::AssetReference(_) | ComponentValue::EntityReference(_) => 16,
        ComponentValue::PackedU16(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedU32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedI32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::PackedF32(values) => std::mem::size_of_val(values.as_slice()),
        ComponentValue::Bytes(values) => values.len(),
        _ => 8,
    };
    budget.observe(depth, bytes, path)?;
    match value {
        ComponentValue::List(values) => {
            for (index, value) in values.iter().enumerate() {
                path.push(ComponentFieldPathSegment::index(index as u32));
                validate_value_tree(value, depth + 1, budget, path)?;
                path.pop();
            }
        }
        ComponentValue::PackedF32(values) if values.iter().any(|value| !value.is_finite()) => {
            return Err(shape_error(
                path,
                ComponentShapeErrorKind::NonFinitePackedFloat,
            ));
        }
        _ => {}
    }
    Ok(())
}

fn validate_map_node(
    values: &BTreeMap<String, ComponentValue>,
    depth: usize,
    budget: &mut ShapeBudget,
    path: &mut Vec<ComponentFieldPathSegment>,
) -> Result<(), ComponentShapeError> {
    budget.observe(depth, 8, path)?;
    for (name, value) in values {
        budget
            .add_bytes(name.len())
            .map_err(|kind| shape_error(path, kind))?;
        path.push(ComponentFieldPathSegment::field(name));
        validate_value_tree(value, depth + 1, budget, path)?;
        path.pop();
    }
    Ok(())
}

pub(crate) fn validate_dynamic_map(
    values: &BTreeMap<String, ComponentValue>,
    depth: usize,
) -> Result<(), ComponentShapeError> {
    validate_map_node(values, depth, &mut ShapeBudget::default(), &mut Vec::new())
}

pub(crate) fn validate_component_shape_budget(
    schema: &ComponentSchema,
) -> Result<(), (ComponentFieldId, ComponentShapeError)> {
    let mut budget = ShapeBudget::default();
    for field in &schema.fields {
        validate_field_shape_budget(field, &mut budget)
            .map_err(|error| (field.id.clone(), error))?;
    }
    Ok(())
}

fn validate_field_shape_budget(
    field: &ComponentFieldSchema,
    budget: &mut ShapeBudget,
) -> Result<(), ComponentShapeError> {
    if field.path.segments().len() > MAX_SHAPE_DEPTH {
        return Err(shape_error(&[], ComponentShapeErrorKind::DepthLimit));
    }
    let path_bytes = field
        .path
        .segments()
        .iter()
        .fold(0_usize, |bytes, segment| {
            bytes.saturating_add(match segment {
                ComponentFieldPathSegment::Field(name) => name.len(),
                ComponentFieldPathSegment::Index(_) => 4,
            })
        });
    budget.bytes = budget.bytes.saturating_add(path_bytes);
    if budget.bytes > MAX_SHAPE_BYTES {
        return Err(shape_error(&[], ComponentShapeErrorKind::ByteLimit));
    }
    let mut path = field.path.segments().to_vec();
    for tombstone in &field.member_tombstones {
        tombstone.validate().map_err(|error| {
            shape_error(&path, ComponentShapeErrorKind::InvalidMemberPath(error))
        })?;
        for (index, segment) in tombstone.segments().iter().enumerate() {
            let bytes = match segment {
                ComponentMemberPathSegment::Member(id) => id.as_str().len(),
                _ => 1,
            };
            budget.observe(index.saturating_add(1), bytes, &path)?;
        }
    }
    field
        .shape
        .validate_shape_node(path.len(), budget, &mut path)
}

pub(crate) fn validate_component_value_tree(
    value: &ComponentValue,
    depth: usize,
) -> Result<(), ComponentShapeError> {
    validate_value_tree(value, depth, &mut ShapeBudget::default(), &mut Vec::new())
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
        serde(default, skip_serializing_if = "Option::is_none")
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

impl ComponentFieldSchema {
    #[must_use]
    pub fn required(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
    ) -> Self {
        Self {
            id,
            aliases: vec![alias.into()],
            path,
            shape: shape.into(),
            required: true,
            capabilities: BTreeSet::new(),
            default_value: None,
            choices: Vec::new(),
            step: None,
            unit: None,
            tooltip: None,
            editor_hint: None,
            member_tombstones: Vec::new(),
            attributes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn optional(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
    ) -> Self {
        let mut field =
            Self::required(id, alias, path, ComponentValueShape::optional(shape.into()));
        field.required = false;
        field
    }

    #[must_use]
    pub fn optional_with_default(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
        default_value: ComponentValue,
    ) -> Self {
        Self::optional(id, alias, path, shape).with_default_value(default_value)
    }

    #[must_use]
    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases.extend(aliases.into_iter().map(Into::into));
        self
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

    /// Sets the accepted values of a string field.
    #[must_use]
    pub fn with_choices(mut self, choices: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.choices = choices.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn choices(&self) -> &[String] {
        &self.choices
    }

    #[must_use]
    pub fn with_default_value(mut self, value: ComponentValue) -> Self {
        self.default_value = Some(value);
        self
    }

    #[must_use]
    pub fn with_step(mut self, step: ComponentFloat) -> Self {
        self.step = Some(step);
        self
    }

    #[must_use]
    pub fn step(&self) -> Option<f64> {
        self.step.map(ComponentFloat::get)
    }

    #[must_use]
    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    #[must_use]
    pub fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }

    #[must_use]
    pub fn with_tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    #[must_use]
    pub fn tooltip(&self) -> Option<&str> {
        self.tooltip.as_deref()
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        !self.has_capability(ComponentCapability::Edit)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_reference_capabilities(mut self) -> Self {
        if self.shape.declares_kind(ComponentValueKind::AssetRef) {
            self.capabilities.insert(ComponentCapability::AssetRef);
        }
        if self.shape.declares_kind(ComponentValueKind::EntityRef) {
            self.capabilities.insert(ComponentCapability::EntityRef);
        }
        self
    }

    #[must_use]
    pub fn with_editor_hint(mut self, hint: impl Into<Option<ComponentFieldEditorHint>>) -> Self {
        self.editor_hint = hint.into();
        self
    }

    #[must_use]
    pub const fn editor_hint(&self) -> Option<ComponentFieldEditorHint> {
        self.editor_hint
    }

    #[must_use]
    pub fn with_member_tombstones(
        mut self,
        tombstones: impl IntoIterator<Item = ComponentMemberPath>,
    ) -> Self {
        self.member_tombstones.extend(tombstones);
        self
    }

    pub(crate) fn active_member_paths(&self) -> Vec<ComponentMemberPath> {
        let mut paths = Vec::new();
        collect_member_paths(&self.shape, &mut Vec::new(), &mut paths);
        paths
    }

    #[must_use]
    pub fn with_numeric_domain(
        mut self,
        domain: impl Into<Option<ComponentNumericDomain>>,
    ) -> Self {
        self.shape = self.shape.with_numeric_domain(domain);
        self
    }

    #[must_use]
    pub fn with_numeric_interval(
        mut self,
        interval: impl Into<Option<ComponentNumericInterval>>,
    ) -> Self {
        self.shape = self.shape.with_numeric_interval(interval);
        self
    }

    #[must_use]
    pub fn with_capability(mut self, capability: ComponentCapability) -> Self {
        self.capabilities.insert(capability);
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
    pub const fn id(&self) -> &ComponentFieldId {
        &self.id
    }

    #[must_use]
    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }

    #[must_use]
    pub const fn path(&self) -> &ComponentFieldPath {
        &self.path
    }

    #[must_use]
    pub fn value_kind(&self) -> ComponentValueKind {
        self.shape.value_kind()
    }

    #[must_use]
    pub fn numeric_domain(&self) -> Option<ComponentNumericDomain> {
        self.shape.numeric_domain()
    }

    #[must_use]
    pub fn numeric_interval(&self) -> Option<ComponentNumericInterval> {
        self.shape.numeric_interval()
    }

    #[must_use]
    pub const fn shape(&self) -> &ComponentValueShape {
        &self.shape
    }

    /// Checks the declared wire kind, finite numeric domain and validation interval.
    ///
    /// Optional fields retain their explicit-null semantics. Native codecs may impose further
    /// component-specific invariants that are not represented by this schema.
    #[must_use]
    pub fn accepts_value<'a>(&self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        self.validate_value(value).is_ok()
    }

    pub fn validate_value<'a>(
        &self,
        value: impl Into<ComponentValueRef<'a>>,
    ) -> Result<(), ComponentShapeError> {
        let value = value.into();
        // The first path segment selects the root field. Deeper segments consume its budget.
        let outer_depth = self.path.segments().len().saturating_sub(1);
        self.shape.validate_value_at(value, outer_depth)?;
        if !self.choices.is_empty()
            && let Some(text) = value.as_str()
            && !self.choices.iter().any(|choice| choice == text)
        {
            return Err(shape_error(
                &[],
                ComponentShapeErrorKind::UndeclaredChoice(text.into()),
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn is_required(&self) -> bool {
        self.required
    }

    #[must_use]
    /// The canonical field value restored when the field is absent from an authored record.
    pub const fn default_value(&self) -> Option<&ComponentValue> {
        self.default_value.as_ref()
    }

    #[must_use]
    pub fn has_capability(&self, capability: ComponentCapability) -> bool {
        self.capabilities.contains(&capability)
    }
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

#[cfg(any(feature = "serde", feature = "postcard"))]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "ComponentValueKind", rename_all = "snake_case")]
enum BinaryComponentValueKind {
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

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentValueKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            return BinaryComponentValueKind::serialize(self, serializer);
        }
        serializer.serialize_str(match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::I64 => "i64",
            Self::U64 => "u64",
            Self::F64 => "f64",
            Self::String => "string",
            Self::List => "list",
            Self::Map => "map",
            Self::AssetRef => "asset_ref",
            Self::EntityRef => "entity_ref",
            Self::PackedU16 => "packed_u16",
            Self::PackedU32 => "packed_u32",
            Self::PackedI32 => "packed_i32",
            Self::PackedF32 => "packed_f32",
            Self::Bytes => "bytes",
        })
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentValueKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !deserializer.is_human_readable() {
            return BinaryComponentValueKind::deserialize(deserializer);
        }
        match <String as serde::Deserialize>::deserialize(deserializer)?.as_str() {
            "null" => Ok(Self::Null),
            "bool" => Ok(Self::Bool),
            "i64" => Ok(Self::I64),
            "u64" => Ok(Self::U64),
            "f64" => Ok(Self::F64),
            "string" => Ok(Self::String),
            "list" => Ok(Self::List),
            "map" => Ok(Self::Map),
            "asset_ref" => Ok(Self::AssetRef),
            "entity_ref" => Ok(Self::EntityRef),
            "packed_u16" => Ok(Self::PackedU16),
            "packed_u32" => Ok(Self::PackedU32),
            "packed_i32" => Ok(Self::PackedI32),
            "packed_f32" => Ok(Self::PackedF32),
            "bytes" => Ok(Self::Bytes),
            _ => Err(serde::de::Error::custom("unknown component value kind")),
        }
    }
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

#[cfg(feature = "serde")]
impl serde::Serialize for ComponentNumericDomain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::I8 => "i8",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::U8 => "u8",
            Self::U16 => "u16",
            Self::U32 => "u32",
            Self::F32 => "f32",
        })
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ComponentNumericDomain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match <String as serde::Deserialize>::deserialize(deserializer)?.as_str() {
            "i8" => Ok(Self::I8),
            "i16" => Ok(Self::I16),
            "i32" => Ok(Self::I32),
            "u8" => Ok(Self::U8),
            "u16" => Ok(Self::U16),
            "u32" => Ok(Self::U32),
            "f32" => Ok(Self::F32),
            _ => Err(serde::de::Error::custom("unknown component numeric domain")),
        }
    }
}

impl ComponentNumericDomain {
    #[must_use]
    pub const fn value_kind(self) -> ComponentValueKind {
        match self {
            Self::I8 | Self::I16 | Self::I32 => ComponentValueKind::I64,
            Self::U8 | Self::U16 | Self::U32 => ComponentValueKind::U64,
            Self::F32 => ComponentValueKind::F64,
        }
    }

    #[must_use]
    pub fn accepts_value<'a>(self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        let value = value.into();
        match self {
            Self::I8 => value
                .as_i64()
                .is_some_and(|value| i8::try_from(value).is_ok()),
            Self::I16 => value
                .as_i64()
                .is_some_and(|value| i16::try_from(value).is_ok()),
            Self::I32 => value
                .as_i64()
                .is_some_and(|value| i32::try_from(value).is_ok()),
            Self::U8 => value
                .as_u64()
                .is_some_and(|value| u8::try_from(value).is_ok()),
            Self::U16 => value
                .as_u64()
                .is_some_and(|value| u16::try_from(value).is_ok()),
            Self::U32 => value
                .as_u64()
                .is_some_and(|value| u32::try_from(value).is_ok()),
            Self::F32 => value
                .as_f64()
                .is_some_and(|value| value >= f64::from(f32::MIN) && value <= f64::from(f32::MAX)),
        }
    }

    const fn fingerprint_tag(self) -> u8 {
        match self {
            Self::I8 => 0,
            Self::I16 => 1,
            Self::I32 => 2,
            Self::U8 => 3,
            Self::U16 => 4,
            Self::U32 => 5,
            Self::F32 => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CatalogFingerprint([u8; 32]);

/// Stable fingerprint of a single component schema.
pub type SchemaHash = CatalogFingerprint;

impl CatalogFingerprint {
    pub const HEX_LENGTH: usize = 64;

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn from_hex(value: &str) -> Result<Self, CatalogFingerprintParseError> {
        if value.len() != Self::HEX_LENGTH
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (byte.is_ascii_lowercase() && byte <= b'f'))
        {
            return Err(CatalogFingerprintParseError);
        }
        let hash = blake3::Hash::from_hex(value).map_err(|_| CatalogFingerprintParseError)?;
        Ok(Self(*hash.as_bytes()))
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }
}

impl Display for CatalogFingerprint {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogFingerprintParseError;

impl Display for CatalogFingerprintParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("catalog fingerprint must contain exactly 64 lowercase hex digits")
    }
}

impl Error for CatalogFingerprintParseError {}

#[cfg(feature = "serde")]
impl serde::Serialize for CatalogFingerprint {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for CatalogFingerprint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        Self::from_hex(&value).map_err(serde::de::Error::custom)
    }
}

fn feed_schema(hasher: &mut blake3::Hasher, schema: &ComponentSchema, include_metadata: bool) {
    feed_bytes(hasher, b"component");
    feed_str(hasher, schema.id.as_str());
    feed_len(hasher, schema.aliases.len());
    let mut aliases = schema.aliases.iter().collect::<Vec<_>>();
    aliases.sort();
    for alias in aliases {
        feed_str(hasher, alias);
    }
    feed_bytes(hasher, &schema.version.get().to_le_bytes());
    if let Some(group) = &schema.group {
        feed_bytes(hasher, b"group");
        feed_str(hasher, group);
    }
    feed_len(hasher, schema.capabilities.len());
    for capability in &schema.capabilities {
        feed_bytes(hasher, &[component_capability_tag(*capability)]);
    }
    feed_len(hasher, schema.fields.len());
    for field in &schema.fields {
        feed_bytes(hasher, b"field");
        feed_str(hasher, field.id.as_str());
        feed_len(hasher, field.aliases.len());
        let mut aliases = field.aliases.iter().collect::<Vec<_>>();
        aliases.sort();
        for alias in aliases {
            feed_str(hasher, alias);
        }
        feed_path(hasher, &field.path);
        feed_shape(hasher, &field.shape, include_metadata);
        let mut tombstones = field.member_tombstones.iter().collect::<Vec<_>>();
        tombstones.sort();
        feed_len(hasher, tombstones.len());
        for tombstone in tombstones {
            feed_len(hasher, tombstone.segments().len());
            for segment in tombstone.segments() {
                match segment {
                    ComponentMemberPathSegment::Member(id) => {
                        feed_bytes(hasher, &[0]);
                        feed_str(hasher, id.as_str());
                    }
                    ComponentMemberPathSegment::ListItem => feed_bytes(hasher, &[1]),
                    ComponentMemberPathSegment::MapEntry => feed_bytes(hasher, &[2]),
                }
            }
        }
        feed_bytes(hasher, &[u8::from(field.required)]);
        feed_len(hasher, field.capabilities.len());
        for capability in &field.capabilities {
            feed_bytes(hasher, &[component_capability_tag(*capability)]);
        }
        match &field.default_value {
            Some(value) => {
                feed_bytes(hasher, &[1]);
                feed_value(hasher, value);
            }
            None => feed_bytes(hasher, &[0]),
        }
        if !field.choices.is_empty() {
            feed_bytes(hasher, b"field-choices");
            feed_len(hasher, field.choices.len());
            for choice in &field.choices {
                feed_str(hasher, choice);
            }
        }
        if let Some(step) = field.step {
            feed_bytes(hasher, b"field-step");
            feed_bytes(hasher, &step.get().to_le_bytes());
        }
        for (tag, text) in [
            (b"field-unit".as_slice(), &field.unit),
            (b"field-tooltip", &field.tooltip),
        ] {
            if let Some(text) = text {
                feed_bytes(hasher, tag);
                feed_str(hasher, text);
            }
        }
        match field.editor_hint {
            Some(ComponentFieldEditorHint::LinearRgba) => feed_bytes(hasher, b"editor-linear-rgba"),
            None => {}
        }
        if include_metadata {
            feed_attributes(hasher, &field.attributes);
        }
    }
    feed_len(hasher, schema.field_tombstones.len());
    let mut tombstones = schema.field_tombstones.iter().collect::<Vec<_>>();
    tombstones.sort();
    for tombstone in tombstones {
        feed_bytes(hasher, b"field-tombstone");
        feed_str(hasher, tombstone.as_str());
    }
    if include_metadata && schema.supports_postcard() {
        feed_bytes(hasher, b"supports-postcard");
    }
    // Creation metadata changes authoring identity, while absent metadata preserves v1 hashes.
    if include_metadata && let Some(value) = &schema.authoring_initial_value {
        feed_bytes(hasher, b"authoring-initial-value");
        feed_value(hasher, value);
    }
    if include_metadata {
        feed_attributes(hasher, &schema.attributes);
    }
}

fn feed_attributes(hasher: &mut blake3::Hasher, attributes: &BTreeMap<String, ComponentValue>) {
    if !attributes.is_empty() {
        feed_bytes(hasher, b"attributes");
        feed_len(hasher, attributes.len());
        for (key, value) in attributes {
            feed_str(hasher, key);
            feed_value(hasher, value);
        }
    }
}

fn feed_shape(hasher: &mut blake3::Hasher, shape: &ComponentValueShape, include_metadata: bool) {
    match shape {
        ComponentValueShape::Scalar {
            kind,
            numeric_domain,
            numeric_interval,
        } => {
            feed_bytes(hasher, &[0, component_value_kind_tag(*kind)]);
            match numeric_domain {
                Some(domain) => feed_bytes(hasher, &[1, domain.fingerprint_tag()]),
                None => feed_bytes(hasher, &[0]),
            }
            // No absence tag: existing unconstrained shapes retain their exact fingerprints.
            if let Some(interval) = numeric_interval {
                feed_bytes(hasher, b"numeric-interval");
                interval.feed_fingerprint(hasher);
            }
        }
        ComponentValueShape::EntityRef => feed_bytes(hasher, &[1]),
        ComponentValueShape::AssetRef { demand }
        | ComponentValueShape::StableAssetRef { demand }
        | ComponentValueShape::DynamicMap { demand } => {
            let demand = match demand {
                AssetReferenceDemand::Immediate => 0,
                AssetReferenceDemand::Deferred => 1,
            };
            let tag = match shape {
                ComponentValueShape::StableAssetRef { .. } => 9,
                ComponentValueShape::DynamicMap { .. } => 10,
                _ => 2,
            };
            feed_bytes(hasher, &[tag, demand]);
        }
        ComponentValueShape::Record { members } => {
            feed_bytes(hasher, &[3]);
            // Geometry uses the existing Postcard layout. Only the authoring metadata changes.
            if include_metadata && let Some(geometry) = record_geometry(members) {
                feed_bytes(hasher, b"record-geometry");
                feed_bytes(
                    hasher,
                    &[match geometry {
                        GeometryRecord::Ray3d => 0,
                        GeometryRecord::Aabb3d => 1,
                    }],
                );
            }
            feed_len(hasher, members.len());
            for member in members {
                feed_str(hasher, &member.name);
                match &member.id {
                    Some(id) => {
                        feed_bytes(hasher, &[1]);
                        feed_str(hasher, id.as_str());
                    }
                    None => feed_bytes(hasher, &[0]),
                }
                feed_shape(hasher, &member.shape, include_metadata);
            }
        }
        ComponentValueShape::List { item } => {
            feed_bytes(hasher, &[4]);
            feed_shape(hasher, item, include_metadata);
        }
        ComponentValueShape::KeyedList { item, key } => {
            feed_bytes(hasher, &[8]);
            feed_str(hasher, key.as_str());
            feed_shape(hasher, item, include_metadata);
        }
        ComponentValueShape::Map { value } => {
            feed_bytes(hasher, &[5]);
            feed_shape(hasher, value, include_metadata);
        }
        ComponentValueShape::Optional { value } => {
            feed_bytes(hasher, &[6]);
            feed_shape(hasher, value, include_metadata);
        }
        ComponentValueShape::Opaque { kind } => {
            feed_bytes(hasher, &[7, component_value_kind_tag(*kind)])
        }
    }
}

fn feed_path(hasher: &mut blake3::Hasher, path: &ComponentFieldPath) {
    feed_len(hasher, path.segments().len());
    for segment in path.segments() {
        match segment {
            ComponentFieldPathSegment::Field(field) => {
                feed_bytes(hasher, &[0]);
                feed_str(hasher, field);
            }
            ComponentFieldPathSegment::Index(index) => {
                feed_bytes(hasher, &[1]);
                feed_bytes(hasher, &index.to_le_bytes());
            }
        }
    }
}

fn feed_value(hasher: &mut blake3::Hasher, value: &ComponentValue) {
    feed_bytes(hasher, &[component_value_kind_tag(value.kind())]);
    match value {
        ComponentValue::Null => {}
        ComponentValue::Bool(value) => feed_bytes(hasher, &[u8::from(*value)]),
        ComponentValue::I64(value) => feed_bytes(hasher, &value.to_le_bytes()),
        ComponentValue::U64(value) => feed_bytes(hasher, &value.to_le_bytes()),
        ComponentValue::F64(value) => {
            let number = value.get();
            let number = if number == 0.0 { 0.0 } else { number };
            feed_bytes(hasher, &number.to_bits().to_le_bytes());
        }
        ComponentValue::String(value) => feed_str(hasher, value),
        ComponentValue::List(values) => {
            feed_len(hasher, values.len());
            for value in values {
                feed_value(hasher, value);
            }
        }
        ComponentValue::Map(values) => {
            feed_len(hasher, values.len());
            for (key, value) in values {
                feed_str(hasher, key);
                feed_value(hasher, value);
            }
        }
        ComponentValue::EntityReference(uuid) => feed_bytes(hasher, uuid.as_uuid().as_bytes()),
        ComponentValue::AssetReference(uuid) => feed_bytes(hasher, uuid.as_uuid().as_bytes()),
        ComponentValue::PackedU16(values) => feed_packed(hasher, values, u16::to_le_bytes),
        ComponentValue::PackedU32(values) => feed_packed(hasher, values, u32::to_le_bytes),
        ComponentValue::PackedI32(values) => feed_packed(hasher, values, i32::to_le_bytes),
        ComponentValue::PackedF32(values) => feed_packed(hasher, values, |value| {
            if value == 0.0 {
                0_f32.to_le_bytes()
            } else {
                value.to_le_bytes()
            }
        }),
        ComponentValue::Bytes(values) => feed_bytes(hasher, values),
    }
}

fn feed_packed<T: Copy, const WIDTH: usize>(
    hasher: &mut blake3::Hasher,
    values: &[T],
    to_bytes: impl Fn(T) -> [u8; WIDTH],
) {
    feed_len(hasher, values.len());
    for value in values {
        hasher.update(&to_bytes(*value));
    }
}

const fn component_capability_tag(capability: ComponentCapability) -> u8 {
    match capability {
        ComponentCapability::Scene => 0,
        ComponentCapability::Inspect => 1,
        ComponentCapability::Edit => 2,
        ComponentCapability::AssetRef => 3,
        ComponentCapability::EntityRef => 4,
    }
}

const fn component_value_kind_tag(kind: ComponentValueKind) -> u8 {
    match kind {
        ComponentValueKind::Null => 0,
        ComponentValueKind::Bool => 1,
        ComponentValueKind::I64 => 2,
        ComponentValueKind::U64 => 3,
        ComponentValueKind::F64 => 4,
        ComponentValueKind::String => 5,
        ComponentValueKind::List => 6,
        ComponentValueKind::Map => 7,
        ComponentValueKind::AssetRef => 8,
        ComponentValueKind::EntityRef => 9,
        ComponentValueKind::PackedU16 => 10,
        ComponentValueKind::PackedU32 => 11,
        ComponentValueKind::PackedI32 => 12,
        ComponentValueKind::PackedF32 => 13,
        ComponentValueKind::Bytes => 14,
    }
}

fn feed_str(hasher: &mut blake3::Hasher, value: &str) {
    feed_bytes(hasher, value.as_bytes());
}

fn feed_len(hasher: &mut blake3::Hasher, len: usize) {
    let len = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
}

fn feed_bytes(hasher: &mut blake3::Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}
