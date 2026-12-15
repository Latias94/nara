use std::f32::consts::{PI, TAU};

use nara_app::{FixedTime, RenderTime};
use nara_core::Vec2;
use nara_ecs::{Has, Mut, Query, Res, ResMut, World};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::spatial::Transform2d;

use super::PhysicsWorld2d;
use crate::{PhysicsPose2d, Teleport2d};

#[derive(Clone)]
pub(super) struct PreviousPhysicsPose2d {
    pub(super) previous: PhysicsPose2d,
    pub(super) current: PhysicsPose2d,
    visual: Option<PhysicsPose2d>,
    pub(super) character_target: Option<PhysicsPose2d>,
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
        // `current` still holds the authoritative pose from the start of this step.
        self.previous = if std::mem::take(&mut self.snap) {
            pose
        } else {
            self.current
        };
        self.current = pose;
        self.tick = tick;
        self.previous != self.current
    }

    fn sample(&self, mode: PhysicsInterpolation, alpha: f32, tick: u64) -> PhysicsPose2d {
        let current = self.current;
        let previous = self.previous;
        if self.tick != tick || previous == current {
            return current;
        }
        let weight = match mode {
            PhysicsInterpolation::None => return current,
            PhysicsInterpolation::Interpolate => alpha,
            PhysicsInterpolation::Extrapolate => 1.0 + alpha,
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
    pub(crate) fn from_transform(transform: &Transform2d) -> Self {
        Self::new(transform.translation, transform.rotation)
    }

    pub(crate) fn write_transform(self, transform: &mut Transform2d) {
        transform.translation = self.translation;
        transform.rotation = self.rotation;
    }
}

/// Hand fixed-step gameplay the authoritative local transform. Preserve user writes made
/// since the last render frame, including writes to visual scale and draw depth.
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
            let Some(mut transform) = actor.get_mut::<Transform2d>() else {
                continue;
            };
            let local = PhysicsPose2d::from_transform(&transform);
            let current = entry.pose.current;
            let authoritative = PhysicsPose2d::new(
                Vec2::new(
                    if local.translation.x == visual.translation.x {
                        current.translation.x
                    } else {
                        local.translation.x
                    },
                    if local.translation.y == visual.translation.y {
                        current.translation.y
                    } else {
                        local.translation.y
                    },
                ),
                if local.rotation == visual.rotation {
                    current.rotation
                } else {
                    local.rotation
                },
            );
            if authoritative != local {
                authoritative.write_transform(&mut transform);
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
        &mut Transform2d,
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
            let local = PhysicsPose2d::from_transform(&transform);
            let last = entry.pose.visual.unwrap_or(entry.pose.current);
            if teleported {
                entry.pose.visual = None;
            } else if local == last {
                let mode = mode.copied().unwrap_or(settings.default_mode);
                let visual = entry
                    .pose
                    .sample(mode, time.interpolation_alpha(), fixed.tick());
                if visual != local {
                    visual.write_transform(&mut transform);
                }
                entry.pose.visual = (visual != entry.pose.current).then_some(visual);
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
