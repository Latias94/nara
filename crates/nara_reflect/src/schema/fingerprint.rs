use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{AssetReferenceDemand, ComponentFieldPath, ComponentFieldPathSegment, ComponentValue};

use super::{
    CatalogFingerprint, CatalogFingerprintParseError, ComponentCapability,
    ComponentFieldEditorHint, ComponentMemberPathSegment, ComponentNumericDomain, ComponentSchema,
    ComponentSchemaCatalog, ComponentValueKind, ComponentValueShape, GeometryRecord, SchemaHash,
    record_geometry,
};

impl ComponentSchema {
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
}

impl ComponentSchemaCatalog {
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

impl ComponentNumericDomain {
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
