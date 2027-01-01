//! Operations on concrete paths, including elements of packed blocks.

use super::ComponentValue;
use crate::path::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentVariantMismatch,
};
use std::borrow::Cow;

impl ComponentValue {
    pub fn get_path(
        &self,
        path: &ComponentFieldPath,
    ) -> Result<&ComponentValue, ComponentFieldPathError> {
        self.get_path_segments(path.segments())
    }

    pub(super) fn get_path_segments(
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

    pub(super) fn variant_payload(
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

    pub(super) fn packed_len(&self) -> Option<usize> {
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
}

pub(super) fn packed_index(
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
