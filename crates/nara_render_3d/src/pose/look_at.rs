use std::{
    collections::BTreeMap,
    f32::consts::{FRAC_PI_2, PI},
};

use nara_app::VirtualTime;
use nara_core::{Quat, Vec3};
use nara_ecs::{Component, Entity, World, bevy_ecs::error::BevyError};
use nara_scene::spatial::{ChildOf, Transform3d};

use super::{PoseState, joint, math, parent_affine, propagate, set_rotation, target_position};

/// A look-at constraint on the entity's own bone. The first unprocessed local orientation is
/// its reference pose, captured before animation when possible. It stays fixed until the
/// component is removed or the bone is reparented. Yaw and pitch are relative to that pose.
/// Each frame blends the clamped orientation with the current animation/base pose.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(Transform3d)]
pub struct LookAtIk3d {
    /// Target in world space when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<Entity>,
    /// Point in the target entity's local space.
    pub target_offset: Vec3,
    pub forward_axis: Vec3,
    pub up_axis: Vec3,
    pub max_yaw_rad: f32,
    pub max_pitch_rad: f32,
    pub weight: f32,
    /// Maximum local angular displacement per second of virtual time.
    pub max_angular_speed_rad_per_sec: Option<f32>,
    pub enabled: bool,
}

impl LookAtIk3d {
    #[must_use]
    pub fn new(target: Vec3) -> Self {
        Self {
            target,
            ..Self::default()
        }
    }
}

impl Default for LookAtIk3d {
    fn default() -> Self {
        Self {
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            forward_axis: Vec3::NEG_Z,
            up_axis: Vec3::Y,
            max_yaw_rad: PI,
            max_pitch_rad: FRAC_PI_2,
            weight: 1.0,
            max_angular_speed_rad_per_sec: None,
            enabled: true,
        }
    }
}

pub(super) struct ReferencePose {
    parent: Option<Entity>,
    orientation: Quat,
    previous: Option<Quat>,
    yaw: f64,
}

impl ReferencePose {
    pub(super) fn reset_damping(&mut self) {
        self.previous = None;
        self.yaw = 0.0;
    }
}

pub(super) fn capture_references(
    world: &mut World,
    references: &mut BTreeMap<Entity, ReferencePose>,
) {
    references.retain(|&entity, _| {
        world.get::<LookAtIk3d>(entity).is_some() && world.get::<Transform3d>(entity).is_some()
    });
    for (entity, _, local, parent) in world
        .query::<(Entity, &LookAtIk3d, &Transform3d, Option<&ChildOf>)>()
        .iter(world)
    {
        let parent = parent.map(ChildOf::parent);
        if local.rotation.is_finite()
            && references
                .get(&entity)
                .is_none_or(|reference| reference.parent != parent)
        {
            references.insert(
                entity,
                ReferencePose {
                    parent,
                    orientation: local.orientation(),
                    previous: None,
                    yaw: 0.0,
                },
            );
        }
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    entity: Entity,
    solver: &LookAtIk3d,
) -> Result<(), BevyError> {
    let Some(reference) = state.look_at.get_mut(&entity) else {
        return Ok(());
    };
    let Some((base, rotation, yaw)) = orientation(world, entity, solver, reference) else {
        reference.reset_damping();
        return Ok(());
    };
    reference.previous = Some(rotation);
    reference.yaw = yaw;
    state.remember_rotation(entity, base, rotation);
    if base != rotation {
        set_rotation(world, entity, rotation);
        propagate(world)?;
    }
    Ok(())
}

fn orientation(
    world: &World,
    entity: Entity,
    solver: &LookAtIk3d,
    reference: &ReferencePose,
) -> Option<(Quat, Quat, f64)> {
    let (local, global) = joint(world, entity)?;
    let parent = parent_affine(world, entity)?;
    if !math::invertible(parent)
        || !solver.max_yaw_rad.is_finite()
        || !solver.max_pitch_rad.is_finite()
    {
        return None;
    }
    let target = target_position(
        world,
        solver.target,
        solver.target_entity,
        solver.target_offset,
    )?;
    let direction = target.as_dvec3() - global.translation.as_dvec3();
    if direction.length() < 1e-5 {
        return None;
    }
    // Invert the full parent affine so aiming stays correct under scaled and sheared ancestors.
    let rest = reference.orientation.as_dquat().normalize();
    let direction = rest.conjugate()
        * parent
            .as_daffine3()
            .inverse()
            .transform_vector3(direction)
            .try_normalize()?;
    let forward = (solver.forward_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
    let up_hint = (solver.up_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
    let right = forward.cross(up_hint);
    if right.length_squared() < 1e-12 {
        return None;
    }
    let right = right.normalize();
    let up = right.cross(forward);
    let horizontal = direction.dot(forward);
    let lateral = direction.dot(right);
    let vertical = direction.dot(up);
    let horizontal_length = horizontal.hypot(lateral);
    // At either pole, retain the last heading rather than choosing an arbitrary roll.
    let yaw = if horizontal_length < 1e-6 {
        reference.yaw
    } else {
        lateral.atan2(horizontal)
    };
    let yaw_limit = f64::from(solver.max_yaw_rad.clamp(0.0, PI));
    let pitch_limit = f64::from(solver.max_pitch_rad.clamp(0.0, FRAC_PI_2));
    let yaw = yaw.clamp(-yaw_limit, yaw_limit);
    let pitch = vertical
        .atan2(horizontal_length)
        .clamp(-pitch_limit, pitch_limit);
    let desired = (reference.orientation
        * Quat::from_axis_angle(up.as_vec3(), -yaw as f32)
        * Quat::from_axis_angle(right.as_vec3(), pitch as f32))
    .normalize();
    let base = local.orientation();
    let weighted = math::blend(base, desired, solver.weight.clamp(0.0, 1.0));
    let rotation = if let Some(speed) = solver.max_angular_speed_rad_per_sec {
        if !speed.is_finite() {
            return None;
        }
        let dt = world
            .get_resource::<VirtualTime>()
            .map_or(0.0, |time| time.delta.as_secs_f64());
        let previous = reference.previous.unwrap_or(base);
        let angle = previous
            .as_dquat()
            .normalize()
            .angle_between(weighted.as_dquat().normalize());
        let limit = f64::from(speed.max(0.0)) * dt;
        if angle > limit {
            math::blend(previous, weighted, (limit / angle) as f32)
        } else {
            weighted
        }
    } else {
        weighted
    };
    rotation
        .is_finite()
        .then_some((local.rotation, rotation, yaw))
}
