//! Backend-free values for component fields.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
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
    schema::{
        ComponentPropertyKey, ComponentSchema, ComponentShapeError, ComponentValueKind,
        ComponentValueShape, keyed_list_member, validate_component_value_tree,
    },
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
                ComponentFieldPathSegment::Key(_) => {
                    return Err(ComponentFieldPathError::KeyRequiresSchema { path: child_path() });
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
            ComponentFieldPathSegment::Key(_) => {
                Err(ComponentFieldPathError::KeyRequiresSchema { path: path.clone() })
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
            ComponentFieldPathSegment::Key(_) => {
                Err(ComponentFieldPathError::KeyRequiresSchema { path: path.clone() })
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
            ComponentFieldPathSegment::Key(_) => {
                Err(ComponentFieldPathError::KeyRequiresSchema { path: path.clone() })
            }
        }
    }

    /// Resolves any [`ComponentFieldPathSegment::Key`] segments in `path` against `schema` into
    /// their current concrete list indices, returning an index-resolved path usable with
    /// [`Self::get_path`], [`Self::read_path`], or [`Self::set_path`].
    pub fn resolve_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_path_with_schema_inner(path, schema, false, false)
    }

    /// Resolves any [`ComponentFieldPathSegment::Key`] segments in `path` against a known root
    /// `shape` (for nested sub-values such as a `KeyedList` or `Record`).
    pub fn resolve_path_with_shape(
        &self,
        path: &ComponentFieldPath,
        shape: &ComponentValueShape,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_segments_with_shape(path.segments(), Some(shape), false, false, None)
            .map(|(path, _)| path)
    }

    /// Resolves a mutation path against a known root `shape`, allowing missing leaf map/optional
    /// fields while forbidding mutations to any declared `KeyedList` key member along the path.
    pub fn resolve_set_path_with_shape(
        &self,
        path: &ComponentFieldPath,
        shape: &ComponentValueShape,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        self.resolve_segments_with_shape(path.segments(), Some(shape), true, true, None)
            .map(|(path, _)| path)
    }

    /// Canonicalizes any `Index` segments targeting a declared `KeyedList` in `schema` into
    /// stable [`ComponentFieldPathSegment::Key`] segments so overrides and editor writes track
    /// element identity across reorders and insertions.
    pub fn canonicalize_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        let segments = path.segments();
        if segments.is_empty() {
            return Ok(ComponentFieldPath::empty());
        }
        let (prefix_len, shape) = match_schema_field_prefix(segments, schema);
        let mut current = self.get_path_segments(&segments[..prefix_len])?;
        let mut out = segments[..prefix_len].to_vec();
        let mut current_shape = shape;
        for (offset, segment) in segments[prefix_len..].iter().enumerate() {
            let depth = prefix_len + offset;
            let parent_path = || ComponentFieldPath::new(segments[..depth].iter().cloned());
            let child_path = || ComponentFieldPath::new(segments[..=depth].iter().cloned());
            current_shape = unwrap_optional_shape(current_shape);
            match segment {
                ComponentFieldPathSegment::Field(name) => {
                    let ComponentValue::Map(fields) = current else {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    };
                    current =
                        fields
                            .get(name)
                            .ok_or_else(|| ComponentFieldPathError::MissingField {
                                path: child_path(),
                                field: name.clone(),
                            })?;
                    current_shape = step_field_shape(current_shape, name);
                    out.push(segment.clone());
                }
                ComponentFieldPathSegment::Variant(expected) => {
                    current = current.variant_payload(expected, child_path)?;
                    current_shape = step_variant_shape(current_shape, expected);
                    out.push(segment.clone());
                }
                ComponentFieldPathSegment::Index(index) => {
                    if depth + 1 == segments.len() && current.packed_len().is_some() {
                        packed_index(&child_path(), *index, current.packed_len().unwrap())?;
                        out.push(segment.clone());
                        break;
                    }
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let item_index = usize::try_from(*index).unwrap_or(usize::MAX);
                    let item_value = items.get(item_index).ok_or_else(|| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: *index,
                            len: items.len(),
                        }
                    })?;
                    if let Some(ComponentValueShape::KeyedList { item, key }) = current_shape
                        && let Ok(member) = keyed_list_member(item, key)
                        && let Some(prop_key) = item_value
                            .get(&member.name)
                            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                    {
                        out.push(ComponentFieldPathSegment::Key(prop_key));
                        current = item_value;
                        current_shape = Some(item.as_ref());
                    } else {
                        out.push(segment.clone());
                        current = item_value;
                        current_shape = step_list_shape(current_shape);
                    }
                }
                ComponentFieldPathSegment::Key(target_key) => {
                    let Some(ComponentValueShape::KeyedList { item, key }) = current_shape else {
                        return Err(ComponentFieldPathError::KeyRequiresSchema {
                            path: child_path(),
                        });
                    };
                    let member = keyed_list_member(item, key).map_err(|_| {
                        ComponentFieldPathError::KeyRequiresSchema { path: child_path() }
                    })?;
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let found = find_keyed_item_index(items, &member.name, target_key).ok_or_else(
                        || ComponentFieldPathError::KeyNotFound {
                            path: child_path(),
                            key: target_key.clone(),
                        },
                    )?;
                    out.push(segment.clone());
                    current = &items[found];
                    current_shape = Some(item.as_ref());
                }
            }
        }
        Ok(ComponentFieldPath::new(out))
    }

    pub fn get_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<&ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema(path, schema)?;
        self.get_path(&resolved)
    }

    pub fn get_path_mut_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<&mut ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema(path, schema)?;
        self.get_path_mut(&resolved)
    }

    pub fn read_path_with_schema(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<Self, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema(path, schema)?;
        self.read_path(&resolved)
    }

    pub fn set_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &ComponentSchema,
    ) -> Result<Option<ComponentValue>, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema_inner(path, schema, true, true)?;
        self.set_path(&resolved, value)
    }

    pub fn replace_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &ComponentSchema,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema_inner(path, schema, false, true)?;
        self.replace_path(&resolved, value)
    }

    pub fn remove_path_with_schema(
        &mut self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
    ) -> Result<ComponentValue, ComponentFieldPathError> {
        let resolved = self.resolve_path_with_schema_inner(path, schema, false, true)?;
        self.remove_path(&resolved)
    }

    fn resolve_path_with_schema_inner(
        &self,
        path: &ComponentFieldPath,
        schema: &ComponentSchema,
        allow_missing_leaf_field: bool,
        forbid_key_member_mutation: bool,
    ) -> Result<ComponentFieldPath, ComponentFieldPathError> {
        let segments = path.segments();
        if segments.is_empty() {
            return Ok(ComponentFieldPath::empty());
        }
        let (prefix_len, shape) = match_schema_field_prefix(segments, schema);
        let prefix = &segments[..prefix_len];
        if allow_missing_leaf_field
            && prefix_len == segments.len()
            && matches!(segments.last(), Some(ComponentFieldPathSegment::Field(_)))
        {
            // Verify parent container exists without requiring leaf key to exist yet.
            let parent = self.get_path_segments(&segments[..prefix_len - 1])?;
            if !matches!(parent, ComponentValue::Map(_)) {
                return Err(ComponentFieldPathError::ExpectedMap {
                    path: ComponentFieldPath::new(segments[..prefix_len - 1].iter().cloned()),
                });
            }
            return Ok(path.clone());
        }
        let current = self.get_path_segments(prefix)?;
        let (tail, _) = current.resolve_segments_with_shape(
            &segments[prefix_len..],
            shape,
            allow_missing_leaf_field,
            forbid_key_member_mutation,
            None,
        )?;
        let mut out = prefix.to_vec();
        out.extend(tail.into_segments());
        Ok(ComponentFieldPath::new(out))
    }

    fn resolve_segments_with_shape<'a>(
        &self,
        segments: &[ComponentFieldPathSegment],
        root_shape: Option<&'a ComponentValueShape>,
        allow_missing_leaf_field: bool,
        forbid_key_member_mutation: bool,
        mut indexes: Option<&mut NestedIndexes>,
    ) -> Result<(ComponentFieldPath, Option<&'a ComponentValueShape>), ComponentFieldPathError>
    {
        let mut current = self;
        let mut current_shape = root_shape;
        let mut out = Vec::with_capacity(segments.len());
        let mut forbidden_key_member: Option<&str> = None;
        for (depth, segment) in segments.iter().enumerate() {
            let is_last = depth + 1 == segments.len();
            let parent_path = || ComponentFieldPath::new(segments[..depth].iter().cloned());
            let child_path = || ComponentFieldPath::new(segments[..=depth].iter().cloned());
            current_shape = unwrap_optional_shape(current_shape);
            let active_key_member = forbidden_key_member.take();
            match segment {
                ComponentFieldPathSegment::Field(field) => {
                    if forbid_key_member_mutation
                        && active_key_member.is_some_and(|key_name| key_name == field)
                    {
                        return Err(ComponentFieldPathError::CannotMutateKeyMember {
                            path: child_path(),
                            member: field.clone(),
                        });
                    }
                    let ComponentValue::Map(fields) = current else {
                        return Err(ComponentFieldPathError::ExpectedMap {
                            path: parent_path(),
                        });
                    };
                    if let Some(next) = fields.get(field) {
                        current = next;
                        current_shape = step_field_shape(current_shape, field);
                        out.push(segment.clone());
                    } else if is_last && allow_missing_leaf_field {
                        current_shape = step_field_shape(current_shape, field);
                        out.push(segment.clone());
                        break;
                    } else {
                        return Err(ComponentFieldPathError::MissingField {
                            path: child_path(),
                            field: field.clone(),
                        });
                    }
                }
                ComponentFieldPathSegment::Variant(expected) => {
                    current = current.variant_payload(expected, child_path)?;
                    current_shape = step_variant_shape(current_shape, expected);
                    out.push(segment.clone());
                }
                ComponentFieldPathSegment::Index(index) => {
                    if is_last && current.packed_len().is_some() {
                        packed_index(&child_path(), *index, current.packed_len().unwrap())?;
                        current_shape = None;
                        out.push(segment.clone());
                        break;
                    }
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let item_index = usize::try_from(*index).unwrap_or(usize::MAX);
                    current = items.get(item_index).ok_or_else(|| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: *index,
                            len: items.len(),
                        }
                    })?;
                    if forbid_key_member_mutation
                        && let Some(ComponentValueShape::KeyedList { item, key }) = current_shape
                        && let Ok(member) = keyed_list_member(item, key)
                    {
                        forbidden_key_member = Some(member.name.as_str());
                    }
                    current_shape = step_list_shape(current_shape);
                    out.push(segment.clone());
                }
                ComponentFieldPathSegment::Key(target_key) => {
                    let Some(ComponentValueShape::KeyedList { item, key }) = current_shape else {
                        return Err(ComponentFieldPathError::KeyRequiresSchema {
                            path: child_path(),
                        });
                    };
                    let member = keyed_list_member(item, key).map_err(|_| {
                        ComponentFieldPathError::KeyRequiresSchema { path: child_path() }
                    })?;
                    let ComponentValue::List(items) = current else {
                        return Err(ComponentFieldPathError::ExpectedList {
                            path: parent_path(),
                        });
                    };
                    let idx = match indexes.as_deref_mut() {
                        Some(cache) => cache.lookup(&out, items, &member.name, target_key),
                        None => find_keyed_item_index(items, &member.name, target_key),
                    }
                    .ok_or_else(|| ComponentFieldPathError::KeyNotFound {
                        path: child_path(),
                        key: target_key.clone(),
                    })?;
                    let index = u32::try_from(idx).map_err(|_| {
                        ComponentFieldPathError::IndexOutOfBounds {
                            path: child_path(),
                            index: u32::MAX,
                            len: items.len(),
                        }
                    })?;
                    if forbid_key_member_mutation {
                        forbidden_key_member = Some(member.name.as_str());
                    }
                    current = &items[idx];
                    current_shape = Some(item.as_ref());
                    out.push(ComponentFieldPathSegment::Index(index));
                }
            }
        }
        Ok((ComponentFieldPath::new(out), current_shape))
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
                ComponentFieldPathSegment::Key(_) => {
                    return Err(ComponentFieldPathError::KeyRequiresSchema { path: child_path() });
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

fn match_schema_field_prefix<'a>(
    segments: &[ComponentFieldPathSegment],
    schema: &'a ComponentSchema,
) -> (usize, Option<&'a ComponentValueShape>) {
    let mut best: Option<(usize, &'a ComponentValueShape)> = None;
    for field in schema.fields() {
        let prefix = field.path().segments();
        if prefix.len() <= segments.len()
            && segments[..prefix.len()] == *prefix
            && best.is_none_or(|(len, _)| prefix.len() >= len)
        {
            best = Some((prefix.len(), field.shape()));
        }
    }
    best.map_or((0, None), |(len, shape)| (len, Some(shape)))
}

fn unwrap_optional_shape(mut shape: Option<&ComponentValueShape>) -> Option<&ComponentValueShape> {
    while let Some(ComponentValueShape::Optional { value }) = shape {
        shape = Some(value.as_ref());
    }
    shape
}

fn step_field_shape<'a>(
    shape: Option<&'a ComponentValueShape>,
    field: &str,
) -> Option<&'a ComponentValueShape> {
    match shape? {
        ComponentValueShape::Record { members } => members
            .iter()
            .find(|member| member.name == field)
            .map(|member| &member.shape),
        ComponentValueShape::Map { value } => Some(value.as_ref()),
        _ => None,
    }
}

fn step_variant_shape<'a>(
    shape: Option<&'a ComponentValueShape>,
    expected: &str,
) -> Option<&'a ComponentValueShape> {
    match shape? {
        ComponentValueShape::Enum { variants } => variants
            .iter()
            .find(|variant| variant.name == expected)
            .and_then(|variant| variant.payload.as_ref()),
        _ => None,
    }
}

fn step_list_shape(shape: Option<&ComponentValueShape>) -> Option<&ComponentValueShape> {
    match shape? {
        ComponentValueShape::List { item }
        | ComponentValueShape::KeyedList { item, .. }
        | ComponentValueShape::Set { item } => Some(item.as_ref()),
        _ => None,
    }
}

/// Per-target indexes keyed by resolved locations, so numeric and keyed aliases
/// share a cache. Only prefixes leading to accessed lists allocate nodes.
#[derive(Default)]
pub(crate) struct NestedIndexes {
    #[cfg(test)]
    builds: usize,
    keys: Option<HashMap<ComponentPropertyKey, usize>>,
    children: HashMap<ComponentFieldPathSegment, Self>,
}

impl NestedIndexes {
    #[cfg(test)]
    pub(crate) fn builds(&self) -> usize {
        self.builds + self.children.values().map(Self::builds).sum::<usize>()
    }

    fn lookup(
        &mut self,
        prefix: &[ComponentFieldPathSegment],
        items: &[ComponentValue],
        member: &str,
        key: &ComponentPropertyKey,
    ) -> Option<usize> {
        let mut node = self;
        for segment in prefix {
            node = node.children.entry(segment.clone()).or_default();
        }
        node.keys
            .get_or_insert_with(|| {
                #[cfg(test)]
                {
                    node.builds += 1;
                }
                let mut keys = HashMap::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    if let Some(key) = item
                        .get(member)
                        .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                    {
                        // Preserve first-match resolution until final validation rejects duplicates.
                        keys.entry(key).or_insert(i);
                    }
                }
                keys
            })
            .get(key)
            .copied()
    }

    pub(crate) fn resolve_write<'a>(
        &mut self,
        target: &ComponentValue,
        path: &ComponentFieldPath,
        shape: &'a ComponentValueShape,
    ) -> Result<(ComponentFieldPath, Option<&'a ComponentValueShape>), ComponentFieldPathError>
    {
        let (resolved, leaf) = target.resolve_segments_with_shape(
            path.segments(),
            Some(shape),
            true,
            true,
            Some(self),
        )?;
        self.invalidate(resolved.segments());
        Ok((resolved, leaf))
    }

    fn invalidate(&mut self, path: &[ComponentFieldPathSegment]) {
        let Some((leaf, prefix)) = path.split_last() else {
            *self = Self::default();
            return;
        };
        let mut node = self;
        for segment in prefix {
            let Some(next) = node.children.get_mut(segment) else {
                return;
            };
            node = next;
        }
        node.children.remove(leaf);
        if matches!(leaf, ComponentFieldPathSegment::Index(_)) {
            // Replacing a whole item can also change its identity in the parent list.
            node.keys = None;
        }
    }
}

fn find_keyed_item_index(
    items: &[ComponentValue],
    key_member_name: &str,
    target_key: &ComponentPropertyKey,
) -> Option<usize> {
    items.iter().position(|item| {
        item.get(key_member_name)
            .and_then(|value| ComponentPropertyKey::from_value(value.into()))
            .as_ref()
            == Some(target_key)
    })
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
