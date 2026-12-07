use std::{
    f32::consts::{FRAC_PI_2, PI},
    f64::consts::TAU,
};

use nara_app::VirtualTime;
use nara_core::{Quat, Vec3};
use nara_ecs::{Component, Entity, World, bevy_ecs::error::BevyError};
use nara_scene::spatial::{ChildOf, Transform3d};

use super::{PoseState, joint, math, parent_affine, propagate_pose, set_rotation, target_position};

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
    heading: f64,
}

impl ReferencePose {
    pub(super) fn reset_damping(&mut self) {
        self.previous = None;
        self.heading = 0.0;
    }
}

pub(super) fn capture_references(world: &mut World, state: &mut PoseState) {
    if let Some(component) = world.component_id::<LookAtIk3d>()
        && let Some(removed) = world.removed_components().get(component)
    {
        if state.removed_look_at.missed_messages(removed) != 0 {
            state.look_at.clear();
        }
        for removal in state.removed_look_at.read(removed).cloned() {
            state.look_at.remove(&Entity::from(removal));
        }
    }
    state.look_at.retain(|&entity, _| {
        world.get::<LookAtIk3d>(entity).is_some() && world.get::<Transform3d>(entity).is_some()
    });
    for (entity, _, local, parent) in world
        .query::<(Entity, &LookAtIk3d, &Transform3d, Option<&ChildOf>)>()
        .iter(world)
    {
        let parent = parent.map(ChildOf::parent);
        if local.rotation.is_finite()
            && state
                .look_at
                .get(&entity)
                .is_none_or(|reference| reference.parent != parent)
        {
            state.look_at.insert(
                entity,
                ReferencePose {
                    parent,
                    orientation: local.orientation(),
                    previous: None,
                    heading: 0.0,
                },
            );
        }
    }
}

#[derive(Clone, Copy)]
struct AimAngles {
    yaw: f64,
    pitch: f64,
    roll: f64,
}

impl AimAngles {
    // Yaw and pitch are coordinates in signed limit intervals. Only unconstrained roll wraps.
    fn difference(self, other: Self) -> Self {
        Self {
            yaw: other.yaw - self.yaw,
            pitch: other.pitch - self.pitch,
            roll: wrap_angle(other.roll - self.roll),
        }
    }

    fn step(self, delta: Self, fraction: f64) -> Self {
        Self {
            yaw: self.yaw + delta.yaw * fraction,
            pitch: self.pitch + delta.pitch * fraction,
            roll: self.roll + delta.roll * fraction,
        }
    }
}

fn wrap_angle(angle: f64) -> f64 {
    let pi = std::f64::consts::PI;
    (angle + pi).rem_euclid(TAU) - pi
}

struct AimFrame {
    rest: Quat,
    forward: Vec3,
    right: Vec3,
    up: Vec3,
}

impl AimFrame {
    fn new(rest: Quat, scale: Vec3, solver: &LookAtIk3d) -> Option<Self> {
        let forward = (solver.forward_axis.as_dvec3() * scale.as_dvec3()).try_normalize()?;
        let up_hint = (solver.up_axis.as_dvec3() * scale.as_dvec3()).try_normalize()?;
        let right = forward.cross(up_hint);
        if right.length_squared() < 1e-12 {
            return None;
        }
        let right = right.normalize();
        Some(Self {
            rest,
            forward: forward.as_vec3(),
            right: right.as_vec3(),
            up: right.cross(forward).as_vec3(),
        })
    }

    fn rotation(&self, angles: AimAngles) -> Quat {
        (self.rest
            * Quat::from_axis_angle(self.up, -angles.yaw as f32)
            * Quat::from_axis_angle(self.right, angles.pitch as f32)
            * Quat::from_axis_angle(self.forward, angles.roll as f32))
        .normalize()
    }

    fn angles(&self, rotation: Quat, heading: f64) -> AimAngles {
        let relative =
            self.rest.as_dquat().normalize().conjugate() * rotation.as_dquat().normalize();
        let aim = relative * self.forward.as_dvec3();
        let lateral = aim.dot(self.right.as_dvec3());
        let forward = aim.dot(self.forward.as_dvec3());
        let horizontal = lateral.hypot(forward);
        let mut angles = AimAngles {
            yaw: if horizontal < 1e-6 {
                heading
            } else {
                lateral.atan2(forward)
            },
            pitch: aim.dot(self.up.as_dvec3()).atan2(horizontal),
            roll: 0.0,
        };
        let twist = self.rotation(angles).conjugate() * rotation;
        angles.roll =
            wrap_angle(2.0 * f64::from(twist.xyz().dot(self.forward)).atan2(f64::from(twist.w)));
        angles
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
    let Some((base, rotation, heading)) = orientation(world, entity, solver, reference) else {
        reference.reset_damping();
        return Ok(());
    };
    reference.previous = Some(rotation);
    reference.heading = heading;
    state.remember_rotation(entity, base, rotation);
    if base != rotation {
        set_rotation(world, entity, rotation);
        propagate_pose(world, state, entity)?;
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
    let frame = AimFrame::new(reference.orientation, local.scale, solver)?;
    // Aim in the reference frame after removing the entire parent affine, including scale/shear.
    let direction = frame.rest.as_dquat().normalize().conjugate()
        * parent
            .as_daffine3()
            .inverse()
            .transform_vector3(direction)
            .try_normalize()?;
    let lateral = direction.dot(frame.right.as_dvec3());
    let forward = direction.dot(frame.forward.as_dvec3());
    let horizontal = lateral.hypot(forward);
    let yaw_limit = f64::from(solver.max_yaw_rad.clamp(0.0, PI));
    let pitch_limit = f64::from(solver.max_pitch_rad.clamp(0.0, FRAC_PI_2));
    // Retain the last well-conditioned horizontal axis through the pole, easing back to the
    // target heading as its horizontal projection becomes reliable again.
    let target_yaw = lateral.atan2(forward).clamp(-yaw_limit, yaw_limit);
    let previous_yaw = reference.heading.clamp(-yaw_limit, yaw_limit);
    let yaw_delta = target_yaw - previous_yaw;
    let confidence = math::smoothstep((horizontal - 1e-5) / (1e-3 - 1e-5));
    let yaw = previous_yaw + yaw_delta * confidence;
    let heading = if confidence == 1.0 {
        target_yaw
    } else {
        previous_yaw
    };
    let desired = AimAngles {
        yaw,
        pitch: direction
            .dot(frame.up.as_dvec3())
            .atan2(horizontal)
            .clamp(-pitch_limit, pitch_limit),
        roll: 0.0,
    };

    let base = local.orientation();
    let start = frame.angles(base, heading);
    let weighted = start.step(
        start.difference(desired),
        f64::from(solver.weight.clamp(0.0, 1.0)),
    );
    let angles = if let Some(speed) = solver.max_angular_speed_rad_per_sec {
        if !speed.is_finite() {
            return None;
        }
        let dt = world
            .get_resource::<VirtualTime>()
            .map_or(0.0, |time| time.delta.as_secs_f64());
        let previous = frame.angles(reference.previous.unwrap_or(base), heading);
        let delta = previous.difference(weighted);
        // Yaw and pitch axes stay orthogonal along the path. Roll adds at most its own speed.
        let travel = delta.yaw.hypot(delta.pitch) + delta.roll.abs();
        let limit = f64::from(speed.max(0.0)) * dt;
        if travel > limit {
            previous.step(delta, limit / travel)
        } else {
            weighted
        }
    } else {
        weighted
    };
    let rotation = frame.rotation(angles);
    rotation
        .is_finite()
        .then_some((local.rotation, rotation, heading))
}
