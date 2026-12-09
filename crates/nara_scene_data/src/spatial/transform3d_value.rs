//! Nested local transforms use the same TRS fields as the standalone scene component.
use super::Transform3d;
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
impl From<Transform3d> for TransformValue {
    fn from(value: Transform3d) -> Self {
        Self {
            translation: value.translation,
            rotation: value.rotation,
            scale: value.scale,
        }
    }
}
impl From<TransformValue> for Transform3d {
    fn from(value: TransformValue) -> Self {
        Self {
            translation: value.translation,
            rotation: value.rotation,
            scale: value.scale,
        }
    }
}
impl SchemaValue for Transform3d {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        TransformValue::value_shape()
    }
    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        TransformValue::decode(value, field).map(Into::into)
    }
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        TransformValue::from(*self).encode()
    }
}
nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for Transform3d {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> { nara_reflect::PostcardField::write(&TransformValue::from(*self), serializer, depth, budget) }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> { <TransformValue as nara_reflect::PostcardField>::read(deserializer, depth, budget).map(Into::into) }
    }
}
