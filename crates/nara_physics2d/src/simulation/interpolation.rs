use std::f32::consts::{PI, TAU};

use nara_app::{FixedTime, RenderTime};
use nara_core::Quat;
use nara_ecs::{DetectChanges, DetectChangesMut, Entity, Has, Mut, Query, Res, ResMut, World};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::spatial::Transform;

use super::{MotorTarget, PhysicsWorld2d, TransformWrite, WorldInner2d};
use crate::{PhysicsPose2d, Teleport2d};

#[derive(Clone)]
pub(crate) struct PreviousPhysicsPose2d {
    pub(crate) previous: PhysicsPose2d,
    pub(crate) current: PhysicsPose2d,
    pub(crate) visual: Option<Transform>,
    pub(crate) character_target: Option<MotorTarget>,
    pub(crate) snap: bool,
    pub(crate) tick: u64,
}

impl PreviousPhysicsPose2d {
    pub(crate) fn new(pose: PhysicsPose2d) -> Self {
        Self {
            previous: pose,
            current: pose,
            visual: None,
            character_target: None,
            snap: true,
            tick: 0,
        }
    }

    pub(crate) fn commit(&mut self, pose: PhysicsPose2d, tick: u64) -> bool {
        let moved =
            nara_physics::commit_pose(&mut self.previous, &mut self.current, &mut self.snap, pose);
        self.tick = tick;
        moved
    }

    pub(crate) fn sample(
        &self,
        mode: PhysicsInterpolation,
        alpha: f32,
        tick: u64,
    ) -> PhysicsPose2d {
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

pub(crate) fn same_rotation(left: Quat, right: Quat) -> bool {
    left == right || left == -right
}

pub(crate) fn same_planar_pose(left: &Transform, right: &Transform) -> bool {
    left.xy() == right.xy() && same_rotation(left.rotation, right.rotation)
}

pub(crate) struct BodyPoseMut<'a> {
    pub(crate) local_target: &'a mut PhysicsPose2d,
    pub(crate) parent_axes: &'a mut Option<nara_core::Affine2>,
    pub(crate) pose: &'a mut PreviousPhysicsPose2d,
    pub(crate) accepted: &'a mut Transform,
    pub(crate) written: &'a mut Option<TransformWrite>,
}
pub(crate) trait InterpolatedBody {
    fn interpolation(&mut self) -> BodyPoseMut<'_>;
}
pub(crate) struct InterpolationSet<'a, T> {
    pub(crate) bodies: &'a mut nara_ecs::bevy_ecs::entity::EntityHashMap<T>,
    pub(crate) visual: &'a mut Vec<Entity>,
    pub(crate) moving: &'a [Entity],
}
#[cfg(feature = "rapier")]
impl InterpolatedBody for crate::backend::rapier::BodyEntry {
    fn interpolation(&mut self) -> BodyPoseMut<'_> {
        BodyPoseMut {
            local_target: &mut self.local_target,
            parent_axes: &mut self.parent_axes,
            pose: &mut self.pose,
            accepted: &mut self.accepted,
            written: &mut self.written,
        }
    }
}
#[cfg(feature = "rapier")]
impl crate::backend::rapier::RapierWorld2d {
    fn interpolation(&mut self) -> InterpolationSet<'_, crate::backend::rapier::BodyEntry> {
        InterpolationSet {
            bodies: &mut self.bodies,
            visual: &mut self.visual_bodies,
            moving: &self.moving_bodies,
        }
    }
}
impl<T: InterpolatedBody> InterpolationSet<'_, T> {
    fn restore(&mut self, world: &mut World) {
        if self.visual.is_empty() {
            return;
        }
        for entity in self.visual.drain(..) {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let entry = entry.interpolation();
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
            if same_planar_pose(&restored, entry.accepted) {
                *entry.accepted = restored;
                if wrote {
                    *entry.written = Some(TransformWrite {
                        snapshot: restored,
                        tick: transform.last_changed(),
                    });
                }
            }
        }
    }

    fn interpolate(
        &mut self,
        time: &RenderTime,
        fixed: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        transforms: &mut Query<(
            &mut Transform,
            Option<&PhysicsInterpolation>,
            nara_ecs::Has<Teleport2d>,
        )>,
    ) {
        self.visual.clear();
        for &entity in self.moving {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let entry = entry.interpolation();
            if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
                let last = entry.pose.visual.unwrap_or(*entry.accepted);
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
                        (!same_planar_pose(&snapshot, entry.accepted)).then_some(snapshot);
                }
            }
            if entry.pose.visual.is_some() {
                self.visual.push(entity);
            }
        }
    }
}

/// Hand fixed-step gameplay the authoritative local transform. Preserve user writes made
/// since the last render frame, including geometric Z and all scale axes.
pub(crate) fn restore_physics_transforms(world: &mut World) {
    world.resource_scope(
        |world, mut physics: Mut<PhysicsWorld2d>| match &mut physics.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(inner) => inner.interpolation().restore(world),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(inner) => inner.interpolation().restore(world),
        },
    );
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
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(inner) => {
            inner
                .interpolation()
                .interpolate(&time, &fixed, &settings, &mut transforms);
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(inner) => {
            inner
                .interpolation()
                .interpolate(&time, &fixed, &settings, &mut transforms);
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
