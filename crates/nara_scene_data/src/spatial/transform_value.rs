//! Nested local transforms use the same TRS fields as the standalone scene component.
use super::Transform;
use nara_core::{Quat, Vec3};
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, SchemaValue,
};
#[derive(SchemaValue)]
struct TransformValue {
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
}
impl From<Transform> for TransformValue {
    fn from(value: Transform) -> Self {
        Self {
            translation: value.translation,
            rotation: value.rotation,
            scale: value.scale,
        }
    }
}
impl From<TransformValue> for Transform {
    fn from(value: TransformValue) -> Self {
        Self {
            translation: value.translation,
            rotation: value.rotation,
            scale: value.scale,
        }
    }
}
impl SchemaValue for Transform {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        TransformValue::value_shape()
    }
    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        let decoded = Self::from(TransformValue::decode(value, field)?);
        decoded.validate()?;
        Ok(decoded)
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.validate()?;
        TransformValue::from(*self).encode()
    }
}
nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for Transform {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> {
            self.validate().map_err(nara_reflect::__macro_support::postcard_serde::ser::Error::custom)?;
            nara_reflect::PostcardField::write(&TransformValue::from(*self), serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> {
            let decoded=Self::from(<TransformValue as nara_reflect::PostcardField>::read(deserializer, depth, budget)?);
            decoded.validate().map_err(nara_reflect::__macro_support::postcard_serde::de::Error::custom)?;
            Ok(decoded)
        }
    }
}
