//! Scalar, color, identity and asset reference codecs.

use nara_core::source::{AssetProductRef, AssetRef};
use nara_core::{
    AssetId, CollisionLayerMask, Color, EntityUuid, InputSeatId, LinearRgb, RenderLayerMask,
};

use super::{PersistentNumericField, SchemaValue, validate_bitmask};
use crate::{
    AssetReferenceDemand, ComponentCodecError, ComponentFieldEditorHint, ComponentNumericDomain,
    ComponentValue, ComponentValueKind, ComponentValueRef, ComponentValueShape,
};

fn map_bound<T, U>(
    bound: Option<crate::ComponentNumericBound<T>>,
    convert: impl FnOnce(T) -> Result<U, crate::ComponentValueError>,
) -> Result<Option<crate::ComponentNumericBound<U>>, crate::ComponentValueError> {
    use crate::ComponentNumericBound::{Excluded, Included};
    match bound {
        Some(Included(value)) => convert(value).map(Included).map(Some),
        Some(Excluded(value)) => convert(value).map(Excluded).map(Some),
        None => Ok(None),
    }
}

macro_rules! numeric_interval_codec {
    ($variant:ident, $convert:expr; $($ty:ty),+ $(,)?) => {$(
        impl PersistentNumericField for $ty {
            fn numeric_interval(
                min: Option<crate::ComponentNumericBound<Self>>,
                max: Option<crate::ComponentNumericBound<Self>>,
            ) -> Result<crate::ComponentNumericInterval, crate::ComponentValueError> {
                Ok(crate::ComponentNumericInterval::$variant {
                    min: map_bound(min, $convert)?,
                    max: map_bound(max, $convert)?,
                })
            }
        }
    )+};
}

numeric_interval_codec!(I64, |value| Ok(i64::from(value)); i8, i16, i32);
numeric_interval_codec!(I64, Ok; i64);
numeric_interval_codec!(U64, |value| Ok(u64::from(value)); u8, u16, u32);
numeric_interval_codec!(U64, Ok; u64);
numeric_interval_codec!(F64, |value| crate::ComponentFloat::new(f64::from(value)); f32);
numeric_interval_codec!(F64, crate::ComponentFloat::new; f64);

impl SchemaValue for bool {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::Bool))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_bool()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "bool"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::Bool(*self))
    }
}

impl SchemaValue for String {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::String))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "string"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::String(self.clone()))
    }
}

macro_rules! narrow_integer_codec {
    ($ty:ty, $kind:ident, $getter:ident, $wire:ty, $domain:ident) => {
        impl SchemaValue for $ty {
            const HAS_ASSET_REFERENCES: bool = false;

            fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
                Ok(ComponentValueShape::scalar(ComponentValueKind::$kind)
                    .with_numeric_domain(ComponentNumericDomain::$domain))
            }

            fn decode(
                value: ComponentValueRef<'_>,
                field: &str,
            ) -> Result<Self, ComponentCodecError> {
                value
                    .$getter()
                    .and_then(|value| Self::try_from(value).ok())
                    .ok_or_else(|| ComponentCodecError::invalid_field(field, stringify!($ty)))
            }

            fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
                Ok(ComponentValue::$kind(<$wire>::from(*self)))
            }
        }
    };
}

narrow_integer_codec!(i8, I64, as_i64, i64, I8);
narrow_integer_codec!(i16, I64, as_i64, i64, I16);
narrow_integer_codec!(i32, I64, as_i64, i64, I32);
narrow_integer_codec!(u8, U64, as_u64, u64, U8);
narrow_integer_codec!(u16, U64, as_u64, u64, U16);
narrow_integer_codec!(u32, U64, as_u64, u64, U32);

impl SchemaValue for f32 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::F64)
            .with_numeric_domain(ComponentNumericDomain::F32))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_f64()
            .filter(|number| (f64::from(f32::MIN)..=f64::from(f32::MAX)).contains(number))
            .map(|number| number as f32)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "finite f32"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::f64(f64::from(*self))?)
    }
}

impl SchemaValue for f64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::F64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_f64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "finite f64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::f64(*self)?)
    }
}

impl SchemaValue for i64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::I64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_i64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "i64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::I64(*self))
    }
}

impl SchemaValue for u64 {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::scalar(ComponentValueKind::U64))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_u64()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "u64"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(*self))
    }
}

impl SchemaValue for CollisionLayerMask {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::bitmask_with_registry(
            32,
            "collision_layers",
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let raw = u64::decode(value, field)?;
        validate_bitmask(32, raw)?;
        Ok(Self(raw as u32))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(u64::from(self.0)))
    }
}

impl SchemaValue for InputSeatId {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        u32::value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        u32::decode(value, field).map(Self::new)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.get().encode()
    }
}

impl SchemaValue for RenderLayerMask {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::bitmask_with_registry(
            Self::MAX_LAYERS,
            "render_layers",
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        u64::decode(value, field).map(Self::from_bits)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::U64(self.bits()))
    }
}

impl SchemaValue for Color {
    const HAS_ASSET_REFERENCES: bool = false;
    const EDITOR_HINT: Option<ComponentFieldEditorHint> =
        Some(ComponentFieldEditorHint::LinearRgba);

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::record(["r", "g", "b", "a"].map(
            |channel| {
                (
                    channel.to_owned(),
                    ComponentValueShape::scalar(ComponentValueKind::F64)
                        .with_numeric_domain(ComponentNumericDomain::F32),
                )
            },
        )))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        if value.as_map().is_none_or(|members| members.len() != 4) {
            return Err(ComponentCodecError::invalid_field(
                field,
                "a closed r/g/b/a record of finite linear f32 values",
            ));
        }
        Ok(Self::rgba(
            decode_f32_component(value, field, "r")?,
            decode_f32_component(value, field, "g")?,
            decode_f32_component(value, field, "b")?,
            decode_f32_component(value, field, "a")?,
        ))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("r", self.r.encode()?),
            ("g", self.g.encode()?),
            ("b", self.b.encode()?),
            ("a", self.a.encode()?),
        ]))
    }
}

impl SchemaValue for LinearRgb {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        let channel = f32::value_shape()?;
        Ok(ComponentValueShape::record(
            ["r", "g", "b"].map(|name| (name.to_owned(), channel.clone())),
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        if value.as_map().is_none_or(|members| members.len() != 3) {
            return Err(ComponentCodecError::invalid_field(
                field,
                "a linear RGB record",
            ));
        }
        Ok(Self::new(
            decode_f32_component(value, field, "r")?,
            decode_f32_component(value, field, "g")?,
            decode_f32_component(value, field, "b")?,
        ))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([
            ("r", self.r.encode()?),
            ("g", self.g.encode()?),
            ("b", self.b.encode()?),
        ]))
    }
}

impl SchemaValue for EntityUuid {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::EntityRef)
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_entity_reference()
            .copied()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "entity reference"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::EntityReference(*self))
    }
}

impl SchemaValue for AssetId {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::stable_asset_ref(
            AssetReferenceDemand::Immediate,
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        value
            .as_asset_reference()
            .copied()
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "stable asset UUID"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::AssetReference(*self))
    }
}

impl SchemaValue for AssetRef {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::asset_ref(
            AssetReferenceDemand::Immediate,
        ))
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        crate::decode_asset_reference_value(value)
            .map_err(|_| ComponentCodecError::invalid_field(field, "canonical asset reference"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        crate::encode_asset_reference_value(self)
    }
}

impl SchemaValue for AssetProductRef {
    const HAS_ASSET_REFERENCES: bool = true;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Ok(ComponentValueShape::AssetProductRef {
            demand: AssetReferenceDemand::Immediate,
        })
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        crate::schema::asset_product(value)
            .ok_or_else(|| ComponentCodecError::invalid_field(field, "stable asset product"))
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        if self.is_primary() {
            self.source_id().encode()
        } else {
            AssetRef::Product(*self).encode()
        }
    }
}

fn decode_f32_component(
    value: ComponentValueRef<'_>,
    field: &str,
    axis: &str,
) -> Result<f32, ComponentCodecError> {
    <f32 as SchemaValue>::decode(
        value
            .field(axis)
            .map_err(|_| ComponentCodecError::missing_field(format!("{field}.{axis}")))?,
        axis,
    )
    .map_err(|_| ComponentCodecError::invalid_field(format!("{field}.{axis}"), "finite f32"))
}
