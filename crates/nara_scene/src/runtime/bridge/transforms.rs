use nara_core::{Quat, Vec3};
use nara_ecs::{DetectChangesMut, Entity, World};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeCapabilities,
};

use crate::spatial::Transform;

use super::{LiveEntityAddress, ResponseBudget, RuntimeBridgeError, RuntimeBridgeLimits, resolve};

#[derive(Clone, Copy)]
pub(super) enum PackedTransform {
    Trs,
    Xy,
}

impl PackedTransform {
    pub(super) const fn stride(self) -> usize {
        match self {
            Self::Trs => 10,
            Self::Xy => 2,
        }
    }

    pub(super) fn fields(self) -> Vec<ComponentFieldPath> {
        match self {
            Self::Trs => ["translation", "rotation", "scale"]
                .map(|field| ComponentFieldPath::from_fields([field]))
                .to_vec(),
            Self::Xy => ["x", "y"]
                .map(|axis| ComponentFieldPath::from_fields(["translation", axis]))
                .to_vec(),
        }
    }

    fn append(self, transform: &Transform, values: &mut Vec<f32>) {
        match self {
            Self::Xy => values.extend(transform.xy().to_array()),
            Self::Trs => {
                values.extend(transform.translation.to_array());
                let rotation = if transform.rotation.is_finite() {
                    transform.orientation()
                } else {
                    transform.rotation
                };
                values.extend(rotation.to_array());
                values.extend(transform.scale.to_array());
            }
        }
    }

    fn decode(self, previous: Transform, values: &[f32]) -> Result<Transform, &'static str> {
        match (self, values) {
            (Self::Xy, &[tx, ty]) => Ok(previous.with_xy(tx, ty)),
            (Self::Trs, &[tx, ty, tz, qx, qy, qz, qw, sx, sy, sz]) => {
                let rotation = Quat::from_xyzw(qx, qy, qz, qw);
                if rotation == Quat::from_array([0.0; 4]) {
                    return Err("quaternion must have nonzero length");
                }
                let mut next = Transform {
                    translation: Vec3::new(tx, ty, tz),
                    rotation,
                    scale: Vec3::new(sx, sy, sz),
                };
                next.rotation = next.orientation();
                Ok(next)
            }
            _ => Err("invalid packed transform stride"),
        }
    }
}

pub(super) fn read(
    layout: PackedTransform,
    world: &World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    targets: &[LiveEntityAddress],
    budget: &mut ResponseBudget,
) -> Result<Vec<f32>, RuntimeBridgeError> {
    let component = check_access(
        layout,
        capabilities,
        limits,
        targets.len(),
        RuntimeAccessOperation::Read,
    )?;
    let mut remaining = *budget;
    remaining.reserve::<f32>(targets.len() * layout.stride())?;
    let mut values = Vec::with_capacity(targets.len() * layout.stride());
    for &target in targets {
        let (_, transform) = resolve_transform(world, target, &component)?;
        layout.append(transform, &mut values);
    }
    check_finite(&component, &values)?;
    *budget = remaining;
    Ok(values)
}

pub(super) fn write(
    layout: PackedTransform,
    world: &mut World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    targets: &[LiveEntityAddress],
    values: &[f32],
    precommit: impl FnOnce() -> Result<(), RuntimeBridgeError>,
) -> Result<bool, RuntimeBridgeError> {
    let component = check_access(
        layout,
        capabilities,
        limits,
        targets.len(),
        RuntimeAccessOperation::Write,
    )?;
    let expected = targets.len() * layout.stride();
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
        .zip(values.chunks_exact(layout.stride()))
        .map(|(&target, row)| {
            let (entity, previous) = resolve_transform(world, target, &component)?;
            let next = layout
                .decode(*previous, row)
                .map_err(|reason| validation(&component, reason))?;
            Ok((entity, next))
        })
        .collect::<Result<Vec<_>, RuntimeBridgeError>>()?;

    precommit()?;
    let mut changed = false;
    for (entity, next) in writes {
        let mut transform = world
            .get_mut::<Transform>(entity)
            .expect("validated packed transform target during this exclusive operation");
        match layout {
            PackedTransform::Trs => changed |= transform.set_if_neq(next),
            PackedTransform::Xy if transform.xy() != next.xy() => {
                transform.set_xy(next.xy());
                changed = true;
            }
            PackedTransform::Xy => {}
        }
    }
    #[cfg(feature = "serde")]
    super::live::record_transform_writes(world, targets, &component, &layout.fields());
    Ok(changed)
}

fn check_access(
    layout: PackedTransform,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    rows: usize,
    operation: RuntimeAccessOperation,
) -> Result<ComponentTypeId, RuntimeBridgeError> {
    let maximum = limits.bulk_transform_cap();
    if rows > maximum as usize {
        return Err(RuntimeBridgeError::TooManyTransformTargets { maximum });
    }
    let fields = layout.fields();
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

fn resolve_transform<'world>(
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
