use std::f32::consts::{PI, TAU};

use nara_app::{FixedTime, RenderTime};
use nara_core::Quat;
use nara_ecs::{Has, Mut, Query, Res, ResMut, World};
use nara_physics::{PhysicsInterpolation, PhysicsInterpolationSettings};
use nara_scene::spatial::Transform;

use super::{MotorTarget, PhysicsWorld2d, WorldInner2d};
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

/// Hand fixed-step gameplay the authoritative local transform. Preserve user writes made
/// since the last render frame, including geometric Z and all scale axes.
pub(crate) fn restore_physics_transforms(world: &mut World) {
    world.resource_scope(
        |world, mut physics: Mut<PhysicsWorld2d>| match &mut physics.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(inner) => inner.restore_physics_transforms(world),
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(inner) => inner.restore_physics_transforms(world),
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
            inner.interpolate_physics_transforms(&time, &fixed, &settings, &mut transforms);
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(inner) => {
            inner.interpolate_physics_transforms(&time, &fixed, &settings, &mut transforms);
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
