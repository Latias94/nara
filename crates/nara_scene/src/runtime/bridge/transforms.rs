use bevy_ecs::{
    change_detection::DetectChangesMut,
    component::Mutable,
    prelude::{Entity, World},
};
use nara_core::{Quat, Vec2, Vec3};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeCapabilities, Schema,
};

use crate::spatial::{Transform2d, Transform3d};

use super::{LiveEntityAddress, ResponseBudget, RuntimeBridgeError, RuntimeBridgeLimits, resolve};

pub(super) trait PackedTransform: Schema<Mutability = Mutable> + Copy + PartialEq {
    const STRIDE: usize;
    const FIELDS: [&str; 3] = ["translation", "rotation", "scale"];

    fn append(self, values: &mut Vec<f32>);
    fn with_row(self, values: &[f32]) -> Result<Self, &'static str>;
}

impl PackedTransform for Transform2d {
    const STRIDE: usize = 5;

    fn append(self, values: &mut Vec<f32>) {
        values.extend(self.translation.to_array());
        values.push(self.rotation);
        values.extend(self.scale.to_array());
    }

    fn with_row(self, values: &[f32]) -> Result<Self, &'static str> {
        let &[tx, ty, rotation, sx, sy] = values else {
            return Err("invalid 2D transform stride");
        };
        Ok(Self {
            translation: Vec2::new(tx, ty),
            rotation,
            scale: Vec2::new(sx, sy),
            ..self
        })
    }
}

impl PackedTransform for Transform3d {
    const STRIDE: usize = 10;

    fn append(self, values: &mut Vec<f32>) {
        values.extend(self.translation.to_array());
        let rotation = if self.rotation.length_squared() <= 1e-12 {
            Quat::IDENTITY
        } else {
            self.rotation
        };
        values.extend(rotation.to_array());
        values.extend(self.scale.to_array());
    }

    fn with_row(self, values: &[f32]) -> Result<Self, &'static str> {
        let &[tx, ty, tz, qx, qy, qz, qw, sx, sy, sz] = values else {
            return Err("invalid 3D transform stride");
        };
        let rotation = Quat::from_xyzw(qx, qy, qz, qw);
        let length = rotation.length();
        if !length.is_finite() || length <= 1e-6 {
            return Err("quaternion length must be finite and greater than 1e-6");
        }
        Ok(Self {
            translation: Vec3::new(tx, ty, tz),
            rotation: rotation.normalize(),
            scale: Vec3::new(sx, sy, sz),
        })
    }
}

pub(super) fn read<Transform: PackedTransform>(
    world: &World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    targets: &[LiveEntityAddress],
    budget: &mut ResponseBudget,
) -> Result<Vec<f32>, RuntimeBridgeError> {
    let component = check_access::<Transform>(
        capabilities,
        limits,
        targets.len(),
        RuntimeAccessOperation::Read,
    )?;
    let mut remaining = *budget;
    remaining.reserve::<f32>(targets.len() * Transform::STRIDE)?;
    let mut values = Vec::with_capacity(targets.len() * Transform::STRIDE);
    for &target in targets {
        let (_, transform) = resolve_transform::<Transform>(world, target, &component)?;
        transform.append(&mut values);
    }
    check_finite(&component, &values)?;
    *budget = remaining;
    Ok(values)
}

pub(super) fn write<Transform: PackedTransform>(
    world: &mut World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    targets: &[LiveEntityAddress],
    values: &[f32],
) -> Result<bool, RuntimeBridgeError> {
    let component = check_access::<Transform>(
        capabilities,
        limits,
        targets.len(),
        RuntimeAccessOperation::Write,
    )?;
    let expected = targets.len() * Transform::STRIDE;
    if values.len() != expected {
        return Err(validation(
            &component,
            format!(
                "expected {expected} packed transform values, received {}",
                values.len()
            ),
        ));
    }
    check_finite(&component, values)?;
    let writes = targets
        .iter()
        .zip(values.chunks_exact(Transform::STRIDE))
        .map(|(&target, row)| {
            let (entity, previous) = resolve_transform::<Transform>(world, target, &component)?;
            let next = previous
                .with_row(row)
                .map_err(|reason| validation(&component, reason))?;
            Ok((entity, next))
        })
        .collect::<Result<Vec<_>, RuntimeBridgeError>>()?;

    let mut changed = false;
    for (entity, next) in writes {
        let mut transform = world
            .get_mut::<Transform>(entity)
            .ok_or_else(|| RuntimeAccessError::MissingComponent(component.clone()))?;
        changed |= transform.set_if_neq(next);
    }
    Ok(changed)
}

fn check_access<Transform: PackedTransform>(
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    rows: usize,
    operation: RuntimeAccessOperation,
) -> Result<ComponentTypeId, RuntimeBridgeError> {
    let maximum = limits.bulk_transform_cap();
    if rows > maximum as usize {
        return Err(RuntimeBridgeError::TooManyTransformTargets { maximum });
    }
    let fields = Transform::FIELDS.map(|field| ComponentFieldPath::from_fields([field]));
    Ok(capabilities.check_typed_access::<Transform>(operation, &fields)?)
}

fn check_finite(component: &ComponentTypeId, values: &[f32]) -> Result<(), RuntimeBridgeError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(validation(
            component,
            "packed transform values must be finite",
        ));
    }
    Ok(())
}

fn validation(component: &ComponentTypeId, message: impl Into<String>) -> RuntimeBridgeError {
    RuntimeAccessError::Validation {
        component: component.clone(),
        message: message.into(),
    }
    .into()
}

fn resolve_transform<'world, Transform: Schema>(
    world: &'world World,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
) -> Result<(Entity, &'world Transform), RuntimeBridgeError> {
    let entity = resolve(world, target)?;
    let transform = world
        .get::<Transform>(entity)
        .ok_or_else(|| RuntimeAccessError::MissingComponent(component.clone()))?;
    Ok((entity, transform))
}
