//! Collection, optional and packed value codecs.

use super::{PreparedValueWrite, SchemaValue};
use crate::{
    Bytes, ComponentCodecError, ComponentFieldPath, ComponentFieldPathError,
    ComponentFieldPathSegment, ComponentValue, ComponentValueError, ComponentValueKind,
    ComponentValueRef, ComponentValueShape, PackedF32, PackedI32, PackedU16, PackedU32,
    schema::validate_dynamic_map,
};
use nara_core::{AssetId, EntityUuid, source::AssetProductRef};
use std::collections::{BTreeMap, BTreeSet};

macro_rules! set_codec {
    ($($item:ty),+ $(,)?) => {$(
        impl SchemaValue for BTreeSet<$item> {
            const HAS_ASSET_REFERENCES: bool = <$item>::HAS_ASSET_REFERENCES;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::set(<$item>::value_shape()?))
            }

            fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
                Self::value_shape()?.validate_value(value)?;
                let items = value.as_list().ok_or_else(|| ComponentCodecError::invalid_field(field, "set"))?;
                items.iter().map(|value| <$item>::decode(value, field)).collect()
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                self.iter().map(SchemaValue::encode).collect::<Result<Vec<_>, _>>().map(ComponentValue::List)
            }
        }
    )+};
}

set_codec!(
    String,
    u32,
    u64,
    i32,
    i64,
    bool,
    EntityUuid,
    AssetId,
    AssetProductRef
);

impl<T: SchemaValue> SchemaValue for Vec<T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const HAS_NESTED_OPTION: bool = T::HAS_NESTED_OPTION;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::list(T::value_shape()?))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let Some(items) = value.as_list() else {
            return Err(ComponentCodecError::invalid_field(field, "list"));
        };
        items
            .iter()
            .enumerate()
            .map(|(index, item)| T::decode(item, &format!("{field}[{index}]")))
            .collect()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.iter()
            .map(SchemaValue::encode)
            .collect::<Result<Vec<_>, _>>()
            .map(ComponentValue::List)
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if let [ComponentFieldPathSegment::Index(index), rest @ ..] = path {
            let index = *index as usize;
            let ComponentValue::List(items) = value else {
                return Err(ComponentCodecError::invalid_field(field, "list"));
            };
            let Some(item) = items.get(index) else {
                return Err(ComponentCodecError::missing_field(field));
            };
            let update = T::prepare_update_path(item, rest, field)?;
            return Ok(Box::new(move |target| update(&mut target[index])));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match path.segments().get(depth) {
            None => self.encode(),
            Some(ComponentFieldPathSegment::Index(index)) => self
                .get(*index as usize)
                .ok_or_else(|| ComponentFieldPathError::IndexOutOfBounds {
                    path: ComponentFieldPath::new(path.segments()[..=depth].iter().cloned()),
                    index: *index,
                    len: self.len(),
                })?
                .read_path(path, depth + 1),
            Some(ComponentFieldPathSegment::Key(_)) => {
                Err(ComponentFieldPathError::KeyRequiresSchema {
                    path: ComponentFieldPath::new(path.segments()[..=depth].iter().cloned()),
                }
                .into())
            }
            Some(_) => Err(ComponentFieldPathError::ExpectedList {
                path: ComponentFieldPath::new(path.segments()[..depth].iter().cloned()),
            }
            .into()),
        }
    }
}

impl<T: SchemaValue> SchemaValue for BTreeMap<String, T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const HAS_NESTED_OPTION: bool = T::HAS_NESTED_OPTION;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::map(T::value_shape()?))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let Some(entries) = value.as_map() else {
            return Err(ComponentCodecError::invalid_field(field, "string-key map"));
        };
        entries
            .iter()
            .map(|(key, entry)| {
                T::decode(entry, &format!("{field}[{key:?}]"))
                    .map(|decoded| (key.to_owned(), decoded))
            })
            .collect()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.iter()
            .map(|(key, entry)| entry.encode().map(|encoded| (key.clone(), encoded)))
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map(ComponentValue::Map)
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if let [ComponentFieldPathSegment::Field(key), rest @ ..] = path {
            let entry = value
                .get(key)
                .ok_or_else(|| ComponentCodecError::missing_field(key))?;
            let update = T::prepare_update_path(entry, rest, key)?;
            let key = key.clone();
            return Ok(Box::new(move |target| {
                update(target.get_mut(&key).expect("prepared map entry"))
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        if depth == path.segments().len() {
            return self.encode();
        }
        read_map_entry(self, path, depth)?.read_path(path, depth + 1)
    }
}

impl SchemaValue for BTreeMap<String, ComponentValue> {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::dynamic_map())
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let ComponentValue::Map(values) = value.as_value() else {
            return Err(ComponentCodecError::invalid_field(field, "dynamic map"));
        };
        validate_dynamic_map(values, 0)
            .map_err(|error| ComponentCodecError::invalid_field(field, error.to_string()))?;
        Ok(values.clone())
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        validate_dynamic_map(self, 0)
            .map_err(|error| ComponentCodecError::Message(error.to_string()))?;
        Ok(ComponentValue::Map(self.clone()))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        let segments = path.segments();
        let shape_error =
            |error: crate::ComponentShapeError| ComponentCodecError::Message(error.to_string());
        if depth == segments.len() {
            validate_dynamic_map(self, depth).map_err(shape_error)?;
            return Ok(ComponentValue::Map(self.clone()));
        }
        let entry = read_map_entry(self, path, depth)?;
        let relative = ComponentFieldPath::new(segments[depth + 1..].iter().cloned());
        let value = entry.path_value(&relative)?;
        let value_depth = segments.len() - usize::from(matches!(value, std::borrow::Cow::Owned(_)));
        value.validate_at_depth(value_depth).map_err(shape_error)?;
        Ok(value.into_owned())
    }
}

fn read_map_entry<'a, T>(
    map: &'a BTreeMap<String, T>,
    path: &ComponentFieldPath,
    depth: usize,
) -> Result<&'a T, ComponentFieldPathError> {
    let segments = path.segments();
    let ComponentFieldPathSegment::Field(key) = &segments[depth] else {
        return Err(ComponentFieldPathError::ExpectedMap {
            path: ComponentFieldPath::new(segments[..depth].iter().cloned()),
        });
    };
    map.get(key)
        .ok_or_else(|| ComponentFieldPathError::MissingField {
            path: ComponentFieldPath::new(segments[..=depth].iter().cloned()),
            field: key.clone(),
        })
}

impl<T: SchemaValue> SchemaValue for Option<T> {
    const HAS_ASSET_REFERENCES: bool = T::HAS_ASSET_REFERENCES;
    const IS_OPTION: bool = true;
    const HAS_NESTED_OPTION: bool = T::IS_OPTION || T::HAS_NESTED_OPTION;

    fn default_value() -> Option<ComponentValue> {
        Some(ComponentValue::Null)
    }

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::Optional {
            value: Box::new(T::value_shape()?),
        })
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        match value.kind() {
            ComponentValueKind::Null => Ok(None),
            _ => T::decode(value, field).map(Some),
        }
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        match self {
            None => Ok(ComponentValue::Null),
            Some(value) => value.encode(),
        }
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        if !path.is_empty() {
            let update = T::prepare_update_path(value, path, field)?;
            return Ok(Box::new(move |target| {
                update(target.as_mut().expect("prepared optional value"))
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }

    fn read_path(
        &self,
        path: &ComponentFieldPath,
        depth: usize,
    ) -> Result<ComponentValue, ComponentCodecError> {
        match self {
            Some(value) => value.read_path(path, depth),
            None => {
                let relative = ComponentFieldPath::new(path.segments()[depth..].iter().cloned());
                Ok(ComponentValue::Null.read_path(&relative)?)
            }
        }
    }
}

macro_rules! packed_codec {
    ($kind:ident, $is_valid:expr) => {
        impl SchemaValue for $kind {
            const HAS_ASSET_REFERENCES: bool = false;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::scalar(ComponentValueKind::$kind))
            }

            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                match value.as_value() {
                    ComponentValue::$kind(values) if ($is_valid)(values.as_slice()) => {
                        Ok(Self(values.clone()))
                    }
                    _ => Err(ComponentCodecError::invalid_field(field, stringify!($kind))),
                }
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                if !($is_valid)(self.0.as_slice()) {
                    return Err(ComponentValueError::NonFiniteFloat.into());
                }
                Ok(ComponentValue::$kind(self.0.clone()))
            }
        }
    };
}

packed_codec!(PackedU16, |_| true);
packed_codec!(PackedU32, |_| true);
packed_codec!(PackedI32, |_| true);
packed_codec!(PackedF32, |values: &[f32]| values
    .iter()
    .all(|value| value.is_finite()));
packed_codec!(Bytes, |_| true);
