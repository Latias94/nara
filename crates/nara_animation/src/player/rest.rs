use std::mem::discriminant;

use bevy_ecs::{entity::Entity, world::World};
use nara_core::{Color, Quat, Vec2, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentTypeId, ComponentValue, Schema, SchemaValue};

use nara_scene::{
    SchemaPropertyOps,
    spatial::{MorphWeights3d, Transform2d, Transform3d, Visibility},
};

use super::{
    KeyframeValue, PropertyAnimationError, PropertyApplier, PropertyAppliers,
    property3d::{TransformField3d, check_finite, morph_weight_index, read_morph_weight},
    schema::schema_properties,
};

pub(crate) fn read_rest_property(
    world: &World,
    target: Entity,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    use KeyframeValue as Value;
    if let Some(value) = read_registered_rest(world, target, component, path, authored)? {
        return Ok(value);
    }
    let value = match component.as_str() {
        Transform3d::COMPONENT_ID => {
            let transform = world.get::<Transform3d>(target).ok_or(
                PropertyAnimationError::MissingComponent(Transform3d::COMPONENT_ID),
            )?;
            return read_transform3d_rest(transform, path, authored);
        }
        MorphWeights3d::COMPONENT_ID if let Some(index) = morph_weight_index(path) => {
            let morph = world.get::<MorphWeights3d>(target).ok_or(
                PropertyAnimationError::MissingComponent(MorphWeights3d::COMPONENT_ID),
            )?;
            let value = Value::F32(read_morph_weight(morph, index, path)?);
            check_finite(&value)?;
            value
        }
        _ => {
            let ops = schema_properties(world, component, |component| match component {
                Transform2d::COMPONENT_ID => Some(SchemaPropertyOps::of::<Transform2d>()),
                Visibility::COMPONENT_ID => Some(SchemaPropertyOps::of::<Visibility>()),
                MorphWeights3d::COMPONENT_ID => Some(SchemaPropertyOps::of::<MorphWeights3d>()),
                _ => None,
            })?;
            return decode_rest_field(ops.values(world, target)?.read_field(path)?, path, authored);
        }
    };
    match_authored_kind(path, authored, value)
}

pub(crate) fn read_registered_rest(
    world: &World,
    target: Entity,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<Option<KeyframeValue>, PropertyAnimationError> {
    let Some(PropertyApplier {
        read_rest: Some(read),
        ..
    }) = world
        .get_resource::<PropertyAppliers>()
        .and_then(|appliers| appliers.get(component))
    else {
        return Ok(None);
    };
    read(world, target, path, authored)?
        .map(|value| {
            let value = match_authored_kind(path, authored, value)?;
            check_finite(&value)?;
            Ok(value)
        })
        .transpose()
}

/// Reads a saved transform in the authored kind. Quaternion tracks blend its spatial orientation.
/// Vector and axis tracks retain the stored rotation channels.
pub(crate) fn read_transform3d_rest(
    transform: &Transform3d,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    let field = TransformField3d::parse(path)
        .ok_or_else(|| PropertyAnimationError::WrongValue(path.clone()))?;
    let value = match (field.read(transform)?, authored) {
        (KeyframeValue::Quat(_), KeyframeValue::Quat(_)) => {
            KeyframeValue::Quat(transform.orientation())
        }
        (KeyframeValue::Quat(rotation), KeyframeValue::Vec4(_)) => {
            KeyframeValue::Vec4(Vec4::from(rotation))
        }
        (value, _) => value,
    };
    match_authored_kind(path, authored, value)
}

fn match_authored_kind(
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
    value: KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    (discriminant(&value) == discriminant(authored))
        .then_some(value)
        .ok_or_else(|| PropertyAnimationError::WrongValue(path.clone()))
}

pub(crate) fn read_component_field<T: Schema>(
    component: &T,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    decode_rest_field(component.get_field(path)?, path, authored)
}

fn decode_rest_field(
    raw: ComponentValue,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    use KeyframeValue as Value;
    let value = (&raw).into();
    let field = path.to_string();
    Ok(match authored {
        Value::F32(_) => Value::F32(f32::decode(value, &field)?),
        Value::Vec2(_) => Value::Vec2(Vec2::decode(value, &field)?),
        Value::Vec3(_) => Value::Vec3(Vec3::decode(value, &field)?),
        Value::Vec4(_) => Value::Vec4(Vec4::decode(value, &field)?),
        Value::Quat(_) => Value::Quat(Quat::decode(value, &field)?),
        Value::Color(_) => Value::Color(Color::decode(value, &field)?),
        Value::Bool(_) => Value::Bool(bool::decode(value, &field)?),
        Value::I64(_) => Value::I64(match raw {
            ComponentValue::U64(value) => i64::try_from(value)
                .map_err(|_| PropertyAnimationError::WrongValue(path.clone()))?,
            _ => i64::decode(value, &field)?,
        }),
        Value::String(_) => Value::String(match raw {
            ComponentValue::String(value) => value,
            _ => String::decode(value, &field)?,
        }),
    })
}
