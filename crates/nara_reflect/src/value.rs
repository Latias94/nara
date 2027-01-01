//! Backend-free values for component fields.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
};

use nara_core::{AssetId, EntityUuid};

use crate::{
    codec::ComponentCodecError,
    schema::{ComponentShapeError, ComponentValueKind, validate_component_value_tree},
};

mod ops;
mod path;
pub(crate) use path::NestedIndexes;

#[cfg(feature = "postcard")]
mod binary_wire;
#[cfg(any(feature = "serde", feature = "postcard"))]
mod decode;
#[cfg(feature = "serde")]
mod wire;

#[cfg(any(feature = "serde", feature = "postcard"))]
pub use decode::ComponentValueDecodeBudget;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComponentFloat(f64);

impl ComponentFloat {
    pub fn new(value: f64) -> Result<Self, ComponentValueError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(ComponentValueError::NonFiniteFloat)
        }
    }

    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentFloat {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_f64(self.0)
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentFloat {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum ComponentValue {
    #[default]
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(ComponentFloat),
    String(String),
    List(Vec<ComponentValue>),
    Map(BTreeMap<String, ComponentValue>),
    AssetReference(AssetId),
    EntityReference(EntityUuid),
    PackedU16(Vec<u16>),
    PackedU32(Vec<u32>),
    PackedI32(Vec<i32>),
    PackedF32(Vec<f32>),
    Bytes(Vec<u8>),
}

macro_rules! component_value_from {
    ($variant:ident: $($source:ty),+ $(,)?) => {$(
        impl From<$source> for ComponentValue {
            fn from(value: $source) -> Self {
                Self::$variant(value.into())
            }
        }
    )+};
}

component_value_from!(Bool: bool);
component_value_from!(I64: i32, i64);
component_value_from!(U64: u32, u64);
component_value_from!(String: &str, String);
component_value_from!(AssetReference: AssetId);
component_value_from!(EntityReference: EntityUuid);

impl TryFrom<f32> for ComponentValue {
    type Error = ComponentValueError;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        Self::f64(value.into())
    }
}

impl TryFrom<f64> for ComponentValue {
    type Error = ComponentValueError;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::f64(value)
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for ComponentValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = match self {
            Self::List(items) => decode::list_bytes(items.len()),
            Self::PackedU16(items) => std::mem::size_of_val(items.as_slice()),
            Self::PackedU32(items) => std::mem::size_of_val(items.as_slice()),
            Self::PackedI32(items) => std::mem::size_of_val(items.as_slice()),
            Self::PackedF32(items) => std::mem::size_of_val(items.as_slice()),
            Self::Bytes(items) => items.len(),
            _ => 0,
        };
        decode::check_wire_bytes(bytes).map_err(serde::ser::Error::custom)?;
        if serializer.is_human_readable() {
            #[cfg(feature = "serde")]
            return wire::serialize(self, serializer);
            #[cfg(not(feature = "serde"))]
            return Err(serde::ser::Error::custom(
                "enable the serde feature for human-readable component values",
            ));
        }
        #[cfg(feature = "postcard")]
        return binary_wire::serialize(self, serializer);
        #[cfg(not(feature = "postcard"))]
        Err(serde::ser::Error::custom(
            "enable the postcard feature for binary component values",
        ))
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl<'de> serde::Deserialize<'de> for ComponentValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ComponentValueDecodeBudget::standalone().deserialize_tagged(deserializer, 0)
    }
}

impl ComponentValue {
    pub fn f64(value: f64) -> Result<Self, ComponentValueError> {
        Ok(Self::F64(ComponentFloat::new(value)?))
    }

    /// Checks the depth, size, and finite floating-point values in a dynamic value tree.
    pub fn validate(&self) -> Result<(), ComponentShapeError> {
        self.validate_at_depth(0)
    }

    /// Checks a dynamic value at its existing depth within a field, whose root has depth zero.
    pub fn validate_at_depth(&self, depth: usize) -> Result<(), ComponentShapeError> {
        validate_component_value_tree(self, depth)
    }

    #[must_use]
    pub fn map(entries: impl IntoIterator<Item = (impl Into<String>, ComponentValue)>) -> Self {
        Self::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    #[must_use]
    pub fn get(&self, field: &str) -> Option<&ComponentValue> {
        self.as_map()?.get(field)
    }

    #[must_use]
    pub const fn as_map(&self) -> Option<&BTreeMap<String, ComponentValue>> {
        match self {
            Self::Map(fields) => Some(fields),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_list(&self) -> Option<&[ComponentValue]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn field(&self, field: &str) -> Result<&ComponentValue, ComponentCodecError> {
        self.get(field)
            .ok_or_else(|| ComponentCodecError::missing_field(field))
    }

    #[must_use]
    pub const fn kind(&self) -> ComponentValueKind {
        match self {
            Self::Null => ComponentValueKind::Null,
            Self::Bool(_) => ComponentValueKind::Bool,
            Self::I64(_) => ComponentValueKind::I64,
            Self::U64(_) => ComponentValueKind::U64,
            Self::F64(_) => ComponentValueKind::F64,
            Self::String(_) => ComponentValueKind::String,
            Self::List(_) => ComponentValueKind::List,
            Self::Map(_) => ComponentValueKind::Map,
            Self::AssetReference(_) => ComponentValueKind::AssetRef,
            Self::EntityReference(_) => ComponentValueKind::EntityRef,
            Self::PackedU16(_) => ComponentValueKind::PackedU16,
            Self::PackedU32(_) => ComponentValueKind::PackedU32,
            Self::PackedI32(_) => ComponentValueKind::PackedI32,
            Self::PackedF32(_) => ComponentValueKind::PackedF32,
            Self::Bytes(_) => ComponentValueKind::Bytes,
        }
    }

    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I64(value) => Some(*value),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::U64(value) => Some(*value),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::F64(value) => Some(value.get()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_entity_reference(&self) -> Option<&EntityUuid> {
        match self {
            Self::EntityReference(reference) => Some(reference),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_asset_reference(&self) -> Option<&AssetId> {
        match self {
            Self::AssetReference(reference) => Some(reference),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentValueError {
    NonFiniteFloat,
}

impl Display for ComponentValueError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFiniteFloat => formatter.write_str("component float must be finite"),
        }
    }
}

impl Error for ComponentValueError {}

impl ComponentValue {
    /// Logical retained storage including the inline value, spare vector capacity and
    /// nested allocations. Map entries include their inline keys and values.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let heap = match self {
            Self::String(text) => text.capacity(),
            Self::Bytes(v) => v.capacity(),
            Self::PackedU16(v) => v.capacity().saturating_mul(size_of::<u16>()),
            Self::PackedU32(v) => v.capacity().saturating_mul(size_of::<u32>()),
            Self::PackedI32(v) => v.capacity().saturating_mul(size_of::<i32>()),
            Self::PackedF32(v) => v.capacity().saturating_mul(size_of::<f32>()),
            Self::List(v) => v.iter().fold(
                (v.capacity() - v.len()).saturating_mul(size_of::<Self>()),
                |n, item| n.saturating_add(item.retained_bytes()),
            ),
            Self::Map(map) => map.iter().fold(0usize, |n, (key, item)| {
                n.saturating_add(size_of::<String>())
                    .saturating_add(key.capacity())
                    .saturating_add(item.retained_bytes())
            }),
            Self::Null
            | Self::Bool(_)
            | Self::I64(_)
            | Self::U64(_)
            | Self::F64(_)
            | Self::AssetReference(_)
            | Self::EntityReference(_) => 0,
        };
        size_of::<Self>().saturating_add(heap)
    }
}
