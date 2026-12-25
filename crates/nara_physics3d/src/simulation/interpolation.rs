use nara_app::{FixedTime, RenderTime};
use nara_core::Vec3;
use nara_ecs::DetectChanges;
use nara_ecs::{Has, Mut, Query, Res, ResMut, World};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::spatial::Transform;

use super::PhysicsWorld3d;
use crate::{PhysicsPose3d, Teleport3d, backend::WorldInner3d, normalize_rotation};

#[derive(Clone)]
pub(crate) struct PreviousPhysicsPose3d {
    pub(crate) previous: PhysicsPose3d,
    pub(crate) current: PhysicsPose3d,
    pub(crate) visual: Option<PhysicsPose3d>,
    pub(crate) character_target: Option<PhysicsPose3d>,
    pub(crate) snap: bool,
    pub(crate) tick: u64,
}

impl PreviousPhysicsPose3d {
    pub(crate) fn translate(&mut self, delta: Vec3) {
        self.previous.translation += delta;
        self.current.translation += delta;
        if let Some(visual) = &mut self.visual {
            visual.translation += delta;
        }
        if let Some(target) = &mut self.character_target {
            target.translation += delta;
        }
    }

    pub(crate) fn new(pose: PhysicsPose3d) -> Self {
        Self {
            previous: pose,
            current: pose,
            visual: None,
            character_target: None,
            snap: true,
            tick: 0,
        }
    }

    pub(crate) fn commit(&mut self, pose: PhysicsPose3d, tick: u64) -> bool {
        let moved =
            nara_physics::commit_pose(&mut self.previous, &mut self.current, &mut self.snap, pose);
        self.tick = if moved { tick } else { 0 };
        moved
    }

    pub(crate) fn sample(
        &self,
        mode: PhysicsInterpolation,
        alpha: f32,
        tick: u64,
    ) -> PhysicsPose3d {
        let current = self.current;
        let previous = self.previous;
        if previous == current {
            return current;
        }
        let Some(weight) = nara_physics::interpolation_weight(mode, alpha, self.tick, tick) else {
            return current;
        };
        let rotation = normalize_rotation(previous.rotation)
            .slerp(normalize_rotation(current.rotation), weight);
        let translation = previous.translation.lerp(current.translation, weight);
        if translation.is_finite() {
            PhysicsPose3d::new(translation, rotation)
        } else {
            current
        }
    }
}

impl PhysicsPose3d {
    pub(crate) fn from_transform(transform: &Transform) -> Self {
        Self::new(transform.translation, transform.rotation)
    }

    pub(crate) fn write_transform(self, transform: &mut Transform) {
        transform.translation = self.translation;
        transform.rotation = self.rotation;
    }
}

fn restore_entry(
    world: &mut World,
    entity: nara_ecs::Entity,
    pose: &mut PreviousPhysicsPose3d,
    transform_written: &mut Option<nara_ecs::bevy_ecs::change_detection::Tick>,
    written: &mut Vec<nara_ecs::Entity>,
) {
    let (Some(visual), Ok(mut actor)) = (pose.visual.take(), world.get_entity_mut(entity)) else {
        return;
    };
    if actor.contains::<Teleport3d>() {
        return;
    }
    let Some(mut transform) = actor.get_mut::<Transform>() else {
        return;
    };
    let local = PhysicsPose3d::from_transform(&transform);
    let current = pose.current;
    let authoritative = PhysicsPose3d::new(
        Vec3::new(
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
            if local.translation.z == visual.translation.z {
                current.translation.z
            } else {
                local.translation.z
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
        if local == visual {
            *transform_written = Some(transform.last_changed());
            written.push(entity);
        }
    }
}

/// Hand fixed-step gameplay the authoritative local transform. Preserve user writes made
/// since the last render frame, including writes to visual scale and draw depth.
pub(crate) fn restore_physics_transforms(world: &mut World) {
    let empty = match &world.resource::<PhysicsWorld3d>().inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(w) => w.visual_bodies.is_empty(),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(w) => w.visual_bodies.is_empty(),
    };
    if empty {
        return;
    }
    world.resource_scope(
        |world, mut physics: Mut<PhysicsWorld3d>| match &mut physics.inner {
            #[cfg(feature = "rapier")]
            WorldInner3d::Rapier(w) => {
                for entity in w.visual_bodies.drain(..) {
                    let Some(entry) = w.bodies.get_mut(&entity) else {
                        continue;
                    };
                    restore_entry(
                        world,
                        entity,
                        &mut entry.pose,
                        &mut entry.transform_written,
                        &mut w.written,
                    );
                }
            }
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(w) => {
                for entity in w.visual_bodies.drain(..) {
                    let Some(entry) = w.bodies.get_mut(&entity) else {
                        continue;
                    };
                    restore_entry(
                        world,
                        entity,
                        &mut entry.pose,
                        &mut entry.transform_written,
                        &mut w.written,
                    );
                }
            }
        },
    );
}

fn interpolate_entry(
    entity: nara_ecs::Entity,
    pose: &mut PreviousPhysicsPose3d,
    transforms: &mut Query<(
        &mut Transform,
        Option<&PhysicsInterpolation>,
        Has<Teleport3d>,
    )>,
    settings: &PhysicsInterpolationSettings,
    alpha: f32,
    tick: u64,
    visual_bodies: &mut Vec<nara_ecs::Entity>,
) {
    if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
        let local = PhysicsPose3d::from_transform(&transform);
        let last = pose.visual.unwrap_or(pose.current);
        if teleported {
            pose.visual = None;
        } else if local == last {
            let mode = mode.copied().unwrap_or(settings.default_mode);
            let visual = pose.sample(mode, alpha, tick);
            if visual != local {
                visual.write_transform(&mut transform);
            }
            pose.visual = (visual != pose.current).then_some(visual);
        }
    }
    if pose.visual.is_some() {
        visual_bodies.push(entity);
    }
}

pub(crate) fn interpolate_physics_transforms(
    time: Res<RenderTime>,
    fixed: Res<FixedTime>,
    settings: Res<PhysicsInterpolationSettings>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut transforms: Query<(
        &mut Transform,
        Option<&PhysicsInterpolation>,
        Has<Teleport3d>,
    )>,
) {
    let alpha = time.interpolation_alpha();
    let tick = fixed.tick();
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(w) => {
            w.visual_bodies.clear();
            for &entity in &w.moving_bodies {
                let Some(entry) = w.bodies.get_mut(&entity) else {
                    continue;
                };
                interpolate_entry(
                    entity,
                    &mut entry.pose,
                    &mut transforms,
                    &settings,
                    alpha,
                    tick,
                    &mut w.visual_bodies,
                );
            }
        }
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(w) => {
            w.visual_bodies.clear();
            for &entity in &w.moving_bodies {
                let Some(entry) = w.bodies.get_mut(&entity) else {
                    continue;
                };
                interpolate_entry(
                    entity,
                    &mut entry.pose,
                    &mut transforms,
                    &settings,
                    alpha,
                    tick,
                    &mut w.visual_bodies,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::{Quat, Vec3};
    use std::f32::consts::PI;

    #[test]
    fn rotation_uses_the_short_arc_across_pi() {
        let previous = PhysicsPose3d::new(Vec3::ZERO, Quat::from_rotation_y(PI - 0.1));
        let current = PhysicsPose3d::new(Vec3::ZERO, Quat::from_rotation_y(-PI + 0.1));
        let mut history = PreviousPhysicsPose3d::new(previous);
        history.commit(previous, 1);
        history.commit(current, 2);
        let halfway = history.sample(PhysicsInterpolation::Interpolate, 0.5, 2);
        assert!((halfway.rotation * Vec3::X).abs_diff_eq(Vec3::NEG_X, 1.0e-6));
    }
}
