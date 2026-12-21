use std::f32::consts::{PI, TAU};

use nara_app::{FixedTime, RenderTime};
use nara_core::Quat;
use nara_ecs::{DetectChanges, DetectChangesMut, Has, Mut, Query, Res, ResMut, World};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::spatial::Transform;

use super::{MotorTarget, PhysicsWorld2d, TransformWrite};
use crate::{PhysicsPose2d, Teleport2d};

#[derive(Clone)]
pub(super) struct PreviousPhysicsPose2d {
    pub(super) previous: PhysicsPose2d,
    pub(super) current: PhysicsPose2d,
    pub(super) visual: Option<Transform>,
    pub(super) character_target: Option<MotorTarget>,
    pub(super) snap: bool,
    pub(super) tick: u64,
}

impl PreviousPhysicsPose2d {
    pub(super) fn new(pose: PhysicsPose2d) -> Self {
        Self {
            previous: pose,
            current: pose,
            visual: None,
            character_target: None,
            snap: true,
            tick: 0,
        }
    }

    pub(super) fn commit(&mut self, pose: PhysicsPose2d, tick: u64) -> bool {
        let moved =
            nara_physics::commit_pose(&mut self.previous, &mut self.current, &mut self.snap, pose);
        self.tick = tick;
        moved
    }

    fn sample(&self, mode: PhysicsInterpolation, alpha: f32, tick: u64) -> PhysicsPose2d {
        let current = self.current;
        let previous = self.previous;
        if previous == current {
            return current;
        }
        let Some(weight) = nara_physics::interpolation_weight(mode, alpha, self.tick, tick) else {
            return current;
        };
        let delta = current.rotation.rem_euclid(TAU) - previous.rotation.rem_euclid(TAU);
        let short_arc = (delta + PI).rem_euclid(TAU) - PI;
        let rotation = previous.rotation + short_arc * weight;
        let translation = previous.translation.lerp(current.translation, weight);
        if translation.is_finite() {
            PhysicsPose2d::new(translation, rotation)
        } else {
            current
        }
    }
}

impl PhysicsPose2d {
    pub(crate) fn from_transform(transform: &Transform) -> Self {
        let angle = transform.z_angle();
        Self::new(transform.xy(), if angle == -PI { PI } else { angle })
    }

    pub(crate) fn write_transform(self, transform: &mut Transform) {
        transform.set_xy(self.translation);
        transform.rotation = Quat::from_rotation_z(self.rotation);
    }
}

pub(super) fn same_rotation(left: Quat, right: Quat) -> bool {
    left == right || left == -right
}

pub(super) fn same_planar_pose(left: &Transform, right: &Transform) -> bool {
    left.xy() == right.xy() && same_rotation(left.rotation, right.rotation)
}

/// Hand fixed-step gameplay the authoritative local transform. Preserve user writes made
/// since the last render frame, including geometric Z and all scale axes.
pub(crate) fn restore_physics_transforms(world: &mut World) {
    if world.resource::<PhysicsWorld2d>().visual_bodies.is_empty() {
        return;
    }
    world.resource_scope(|world, mut physics: Mut<PhysicsWorld2d>| {
        let physics = &mut *physics;
        for entity in physics.visual_bodies.drain(..) {
            let Some(entry) = physics.bodies.get_mut(&entity) else {
                continue;
            };
            // Direct access restores poses even if a disabling component hides the body
            // from the simulation queries on this tick.
            let (Some(visual), Ok(mut actor)) =
                (entry.pose.visual.take(), world.get_entity_mut(entity))
            else {
                continue;
            };
            if actor.contains::<Teleport2d>() {
                continue;
            }
            let Some(mut transform) = actor.get_mut::<Transform>() else {
                continue;
            };
            let mut restored = *transform;
            if restored.translation.x == visual.translation.x {
                restored.translation.x = entry.accepted.translation.x;
            }
            if restored.translation.y == visual.translation.y {
                restored.translation.y = entry.accepted.translation.y;
            }
            if same_rotation(restored.rotation, visual.rotation) {
                restored.rotation = entry.accepted.rotation;
            }
            let wrote = transform.set_if_neq(restored);
            if same_planar_pose(&restored, &entry.accepted) {
                entry.accepted = restored;
                if wrote {
                    entry.written = Some(TransformWrite {
                        snapshot: restored,
                        tick: transform.last_changed(),
                    });
                }
            }
        }
    });
}

pub(crate) fn interpolate_physics_transforms(
    time: Res<RenderTime>,
    fixed: Res<FixedTime>,
    settings: Res<PhysicsInterpolationSettings>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut transforms: Query<(
        &mut Transform,
        Option<&PhysicsInterpolation>,
        Has<Teleport2d>,
    )>,
) {
    let physics = &mut *physics;
    physics.visual_bodies.clear();
    for &entity in &physics.moving_bodies {
        let Some(entry) = physics.bodies.get_mut(&entity) else {
            continue;
        };
        if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
            let last = entry.pose.visual.unwrap_or(entry.accepted);
            if teleported {
                entry.pose.visual = None;
            } else if same_planar_pose(&transform, &last) {
                let mode = mode.copied().unwrap_or(settings.default_mode);
                let visual = entry
                    .pose
                    .sample(mode, time.interpolation_alpha(), fixed.tick());
                let mut snapshot = *transform;
                visual.write_transform(&mut snapshot);
                if visual.rotation == entry.pose.current.rotation {
                    snapshot.rotation = entry.accepted.rotation;
                }
                if visual.translation == entry.pose.current.translation {
                    snapshot.set_xy(entry.accepted.xy());
                }
                transform.set_if_neq(snapshot);
                entry.pose.visual =
                    (!same_planar_pose(&snapshot, &entry.accepted)).then_some(snapshot);
            }
        }
        if entry.pose.visual.is_some() {
            physics.visual_bodies.push(entity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn rotation_uses_the_short_arc_across_pi() {
        let previous = PhysicsPose2d::new(Vec2::ZERO, PI - 0.1);
        let current = PhysicsPose2d::new(Vec2::ZERO, -PI + 0.1);
        let mut history = PreviousPhysicsPose2d::new(previous);
        history.commit(previous, 1);
        history.commit(current, 2);
        let halfway = history.sample(PhysicsInterpolation::Interpolate, 0.5, 2);
        assert!((halfway.rotation.cos() + 1.0).abs() < 1.0e-6);
    }
}
