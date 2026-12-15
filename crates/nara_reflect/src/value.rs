//! Backend-free values for component fields.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
};

use nara_core::{AssetId, EntityUuid};

use crate::{
    codec::ComponentCodecError,
    path::{
        ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
        ComponentVariantMismatch,
    },
    schema::{ComponentShapeError, ComponentValueKind, validate_component_value_tree},
};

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
        if deserializer.is_human_readable() {
            #[cfg(feature = "serde")]
            return wire::deserialize(deserializer);
            #[cfg(not(feature = "serde"))]
            return Err(serde::de::Error::custom(
                "enable the serde feature for human-readable component values",
            ));
        }
        #[cfg(feature = "postcard")]
        return binary_wire::deserialize(deserializer);
        #[cfg(not(feature = "postcard"))]
        Err(serde::de::Error::custom(
            "enable the postcard feature for binary component values",
        ))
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

    pub fn get_path(
        &self,
        path: &ComponentFieldPath,
    ) -> Result<&ComponentValue, ComponentFieldPathError> {
        self.get_path_segments(path.segments())
    }

    fn get_path_segments(
        &self,
        segments: &[ComponentFieldPathSegment],
    ) -> Result<&ComponentValue, ComponentFieldPathError> {
        let mut current = self;

        for (depth, segment) in segments.iter().enumerate() {
            let parent_path = || ComponentFieldPath::new(segments[..depth].iter().cloned());
            let child_path = || ComponentFieldPath::new(segments[..=depth].iter().cloned());
            match segment {
                ComponentFieldPathSegment::Field(field) => {
                    let ComponentValue::Map(fields) = current else {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    };
                    current =
                        fields
                            .get(field)
                            .ok_or_else(|| ComponentFieldPathError::MissingField {
                                path: child_path(),
                                field: field.clone(),
                            })?;
                }
                ComponentFieldPathSegment::Variant(expected) => {
                    current = current.variant_payload(expected, child_path)?;
                }
                ComponentFieldPathSegment::Index(index) => {
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let requested_index = *index;
                    let item_index = usize::try_from(requested_index).unwrap_or(usize::MAX);
                    current = items.get(item_index).ok_or_else(|| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: requested_index,
                            len: items.len(),
                        }
                    })?;
                }
            }
        }

        Ok(current)
    }

    pub fn get_path_mut(
        &mut self,
        path: &ComponentFieldPath,
    ) -> Result<&mut ComponentValue, ComponentFieldPathError> {
        self.get_path_mut_segments(path.segments())
    }

    /// Reads an owned field value, including a scalar addressed inside a packed block.
    pub fn read_path(&self, path: &ComponentFieldPath) -> Result<Self, ComponentFieldPathError> {
        self.path_value(path).map(Cow::into_owned)
    }

    pub(crate) fn path_value(
        &self,
        path: &ComponentFieldPath,
    ) -> Result<Cow<'_, Self>, ComponentFieldPathError> {
        if let Some((ComponentFieldPathSegment::Index(index), parent)) =
            path.segments().split_last()
        {
            let value = self.get_path_segments(parent)?;
            if let Some(len) = value.packed_len() {
                let item = packed_index(path, *index, len)?;
                match value {
                    Self::PackedU16(items) => return Ok(Cow::Owned(Self::U64(items[item].into()))),
                    Self::PackedU32(items) => return Ok(Cow::Owned(Self::U64(items[item].into()))),
                    Self::PackedI32(items) => return Ok(Cow::Owned(Self::I64(items[item].into()))),
                    Self::PackedF32(items) => {
                        return Self::f64(items[item].into()).map(Cow::Owned).map_err(|_| {
                            ComponentFieldPathError::InvalidPackedElement { path: path.clone() }
                        });
                    }
                    Self::Bytes(items) => return Ok(Cow::Owned(Self::U64(items[item].into()))),
                    _ => {}
                }
            }
        }
        self.get_path(path).map(Cow::Borrowed)
    }

    pub fn set_path(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<Option<ComponentValue>, ComponentFieldPathError> {
        if path.is_empty() {
            return Ok(Some(std::mem::replace(self, value)));
        }
        let (last, parent_segments) = path
            .segments()
            .split_last()
            .ok_or(ComponentFieldPathError::EmptyPath)?;
        let parent = self.get_path_mut_segments(parent_segments)?;
        let parent_path = || ComponentFieldPath::new(parent_segments.iter().cloned());

        match last {
            ComponentFieldPathSegment::Field(field) => {
                let ComponentValue::Map(fields) = parent else {
                    return Err(ComponentFieldPathError::ExpectedMap {
                        path: parent_path(),
                    });
                };
                Ok(fields.insert(field.clone(), value))
            }
            ComponentFieldPathSegment::Variant(expected) => {
                let payload = parent.variant_payload_mut(expected, || path.clone())?;
                Ok(Some(std::mem::replace(payload, value)))
            }
            ComponentFieldPathSegment::Index(index) => {
                if let Some(result) = parent.replace_packed(path, *index, &value) {
                    return result.map(Some);
                }
                let ComponentValue::List(items) = parent else {
                    return Err(ComponentFieldPathError::ExpectedList {
                        path: parent_path(),
                    });
                };
                let requested_index = *index;
                let item_index = usize::try_from(requested_index).unwrap_or(usize::MAX);
                if item_index >= items.len() {
                    return Err(ComponentFieldPathError::IndexOutOfBounds {
                        path: path.clone(),
                        index: requested_index,
                        len: items.len(),
                    });
                }
                Ok(Some(std::mem::replace(&mut items[item_index], value)))
            }
        }
    }

    pub fn replace_path(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        if path.is_empty() {
            return Ok(std::mem::replace(self, value));
        }
        let (last, parent_segments) = path
            .segments()
            .split_last()
            .ok_or(ComponentFieldPathError::EmptyPath)?;
        let parent = self.get_path_mut_segments(parent_segments)?;
        let parent_path = || ComponentFieldPath::new(parent_segments.iter().cloned());

        match last {
            ComponentFieldPathSegment::Field(field) => {
                let ComponentValue::Map(fields) = parent else {
                    return Err(ComponentFieldPathError::ExpectedMap {
                        path: parent_path(),
                    });
                };
                let current =
                    fields
                        .get_mut(field)
                        .ok_or_else(|| ComponentFieldPathError::MissingField {
                            path: path.clone(),
                            field: field.clone(),
                        })?;
                Ok(std::mem::replace(current, value))
            }
            ComponentFieldPathSegment::Variant(expected) => {
                let payload = parent.variant_payload_mut(expected, || path.clone())?;
                Ok(std::mem::replace(payload, value))
            }
            ComponentFieldPathSegment::Index(index) => {
                if let Some(result) = parent.replace_packed(path, *index, &value) {
                    return result;
                }
                let ComponentValue::List(items) = parent else {
                    return Err(ComponentFieldPathError::ExpectedList {
                        path: parent_path(),
                    });
                };
                let requested_index = *index;
                let item_index = usize::try_from(requested_index).unwrap_or(usize::MAX);
                if item_index >= items.len() {
                    return Err(ComponentFieldPathError::IndexOutOfBounds {
                        path: path.clone(),
                        index: requested_index,
                        len: items.len(),
                    });
                }
                Ok(std::mem::replace(&mut items[item_index], value))
            }
        }
    }

    pub fn remove_path(
        &mut self,
        path: &ComponentFieldPath,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        let (last, parent_segments) = path
            .segments()
            .split_last()
            .ok_or(ComponentFieldPathError::EmptyPath)?;
        let parent = self.get_path_mut_segments(parent_segments)?;
        let parent_path = || ComponentFieldPath::new(parent_segments.iter().cloned());

        match last {
            ComponentFieldPathSegment::Field(field) => {
                let ComponentValue::Map(fields) = parent else {
                    return Err(ComponentFieldPathError::ExpectedMap {
                        path: parent_path(),
                    });
                };
                fields
                    .remove(field)
                    .ok_or_else(|| ComponentFieldPathError::MissingField {
                        path: path.clone(),
                        field: field.clone(),
                    })
            }
            ComponentFieldPathSegment::Variant(expected) => {
                parent.variant_payload(expected, || path.clone())?;
                Err(ComponentFieldPathError::CannotRemoveVariant { path: path.clone() })
            }
            ComponentFieldPathSegment::Index(index) => {
                let ComponentValue::List(items) = parent else {
                    return Err(ComponentFieldPathError::ExpectedList {
                        path: parent_path(),
                    });
                };
                let requested_index = *index;
                let item_index = usize::try_from(requested_index).unwrap_or(usize::MAX);
                if item_index >= items.len() {
                    return Err(ComponentFieldPathError::IndexOutOfBounds {
                        path: path.clone(),
                        index: requested_index,
                        len: items.len(),
                    });
                }
                Ok(items.remove(item_index))
            }
        }
    }

    fn get_path_mut_segments(
        &mut self,
        segments: &[ComponentFieldPathSegment],
    ) -> Result<&mut ComponentValue, ComponentFieldPathError> {
        let mut current = self;

        for (depth, segment) in segments.iter().enumerate() {
            let parent_path = || ComponentFieldPath::new(segments[..depth].iter().cloned());
            let child_path = || ComponentFieldPath::new(segments[..=depth].iter().cloned());
            match segment {
                ComponentFieldPathSegment::Field(field) => {
                    let ComponentValue::Map(fields) = current else {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    };
                    current = fields.get_mut(field).ok_or_else(|| {
                        ComponentFieldPathError::MissingField {
                            path: child_path(),
                            field: field.clone(),
                        }
                    })?;
                }
                ComponentFieldPathSegment::Variant(expected) => {
                    current = current.variant_payload_mut(expected, child_path)?;
                }
                ComponentFieldPathSegment::Index(index) => {
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let requested_index = *index;
                    let item_index = usize::try_from(requested_index).unwrap_or(usize::MAX);
                    if item_index >= items.len() {
                        return Err(ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: requested_index,
                            len: items.len(),
                        });
                    }
                    current = &mut items[item_index];
                }
            }
        }

        Ok(current)
    }

    fn variant_payload(
        &self,
        expected: &str,
        path: impl FnOnce() -> ComponentFieldPath,
    ) -> Result<&Self, ComponentFieldPathError> {
        let active = match self {
            Self::Map(fields) if fields.len() == 1 => fields.first_key_value(),
            _ => None,
        };
        match active {
            Some((name, value)) if name == expected => Ok(value),
            _ => Err(ComponentFieldPathError::VariantMismatch(Box::new(
                ComponentVariantMismatch {
                    path: path(),
                    expected: expected.into(),
                    actual: active.map(|(name, _)| name.clone()),
                },
            ))),
        }
    }

    fn variant_payload_mut(
        &mut self,
        expected: &str,
        path: impl FnOnce() -> ComponentFieldPath,
    ) -> Result<&mut Self, ComponentFieldPathError> {
        self.variant_payload(expected, path)?;
        let Self::Map(fields) = self else {
            unreachable!()
        };
        Ok(fields
            .get_mut(expected)
            .expect("active variant was checked"))
    }

    fn packed_len(&self) -> Option<usize> {
        match self {
            Self::PackedU16(items) => Some(items.len()),
            Self::PackedU32(items) => Some(items.len()),
            Self::PackedI32(items) => Some(items.len()),
            Self::PackedF32(items) => Some(items.len()),
            Self::Bytes(items) => Some(items.len()),
            _ => None,
        }
    }

    fn replace_packed(
        &mut self,
        path: &ComponentFieldPath,
        index: u32,
        value: &Self,
    ) -> Option<Result<Self, ComponentFieldPathError>> {
        let len = self.packed_len()?;
        let item = match packed_index(path, index, len) {
            Ok(item) => item,
            Err(error) => return Some(Err(error)),
        };
        let invalid = || ComponentFieldPathError::InvalidPackedElement { path: path.clone() };
        macro_rules! replace_integer {
            ($items:expr, $read:ident, $kind:ident, $native:ty) => {
                value
                    .$read()
                    .and_then(|value| <$native>::try_from(value).ok())
                    .ok_or_else(invalid)
                    .map(|value| Self::$kind(std::mem::replace(&mut $items[item], value).into()))
            };
        }
        Some(match self {
            Self::PackedU16(items) => replace_integer!(items, as_u64, U64, u16),
            Self::PackedU32(items) => replace_integer!(items, as_u64, U64, u32),
            Self::PackedI32(items) => replace_integer!(items, as_i64, I64, i32),
            Self::PackedF32(items) => value
                .as_f64()
                .map(|value| value as f32)
                .filter(|value| value.is_finite())
                .and_then(|value| {
                    let old = Self::f64(items[item].into()).ok()?;
                    items[item] = value;
                    Some(old)
                })
                .ok_or_else(invalid),
            Self::Bytes(items) => replace_integer!(items, as_u64, U64, u8),
            _ => return None,
        })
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

fn packed_index(
    path: &ComponentFieldPath,
    index: u32,
    len: usize,
) -> Result<usize, ComponentFieldPathError> {
    match usize::try_from(index) {
        Ok(index) if index < len => Ok(index),
        _ => Err(ComponentFieldPathError::IndexOutOfBounds {
            path: path.clone(),
            index,
            len,
        }),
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
