use std::mem::discriminant;

use bevy_ecs::{entity::Entity, world::World};
use nara_core::{Color, Quat, Vec2, Vec3, Vec4};
use nara_reflect::{
    __macro_support::PersistentFieldCodec, ComponentFieldPath, ComponentTypeId, ComponentValue,
    Schema,
};

use super::{
    KeyframeValue, MorphWeights3d, PropertyAnimationError, PropertyApplier, PropertyAppliers,
    SceneRegistry, Transform2d, Transform3d, Visibility,
    property3d::{TransformField3d, check_finite, morph_weight_index, read_morph_weight},
};

pub(crate) type ReadSchemaProperty = fn(
    &World,
    Entity,
    &ComponentFieldPath,
    &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError>;

pub(in crate::animation) fn read_rest_property(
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
            let read = world
                .get_resource::<SceneRegistry>()
                .and_then(|registry| registry.property_reader(component))
                .or_else(|| match component.as_str() {
                    Transform2d::COMPONENT_ID => Some(read_schema_field::<Transform2d>),
                    Visibility::COMPONENT_ID => Some(read_schema_field::<Visibility>),
                    MorphWeights3d::COMPONENT_ID => Some(read_schema_field::<MorphWeights3d>),
                    _ => None,
                })
                .ok_or_else(|| PropertyAnimationError::MissingApplier(component.clone()))?;
            return read(world, target, path, authored);
        }
    };
    match_authored_kind(path, authored, value)
}

pub(in crate::animation) fn read_registered_rest(
    world: &World,
    target: Entity,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<Option<KeyframeValue>, PropertyAnimationError> {
    let Some(PropertyApplier::Prepared {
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
pub(in crate::animation) fn read_transform3d_rest(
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

pub(crate) fn read_schema_field<T: Schema>(
    world: &World,
    target: Entity,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    let component = world
        .get::<T>(target)
        .ok_or(PropertyAnimationError::MissingComponent(T::COMPONENT_ID))?;
    read_component_field(component, path, authored)
}

pub(in crate::animation) fn read_component_field<T: Schema>(
    component: &T,
    path: &ComponentFieldPath,
    authored: &KeyframeValue,
) -> Result<KeyframeValue, PropertyAnimationError> {
    use KeyframeValue as Value;
    let raw = component.get_field(path)?;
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
