#[cfg(feature = "physics")]
use nara_core::Quat;
use nara_core::Vec3;
use nara_ecs::{Component, Entity, bevy_ecs::error::BevyError};
#[cfg(feature = "physics")]
use nara_physics3d::{Collider3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d};
use nara_scene::spatial::Transform3d;

use super::{damping_weight, view_rotation};

/// A third-person camera looking back along a world-space arm toward a damped target pivot.
/// A missing target leaves the pose unchanged.
#[derive(Component, Debug)]
#[require(Transform3d)]
pub struct SpringArmCamera3d {
    pub target: Entity,
    /// World-space offset from the followed target to the pivot.
    pub pivot_offset: Vec3,
    /// Resting world-space offset from the pivot to the camera.
    pub offset: Vec3,
    /// Exponential pivot response in inverse seconds. Zero snaps to the target.
    pub follow_damping: f32,
    /// Exponential response while extending an arm in inverse seconds. Retraction is immediate.
    pub extension_damping: f32,
    /// Optional sweep against the latest committed 3D physics state. An app without
    /// [`PhysicsWorld3d`] follows without collision.
    #[cfg(feature = "physics")]
    pub collision: Option<SpringArmCollision3d>,
    state: Option<ArmState>,
}

#[derive(Clone, Copy, Debug)]
struct ArmState {
    target: Entity,
    pivot: Vec3,
    distance: f32,
}

impl SpringArmCamera3d {
    #[must_use]
    pub fn new(target: Entity, offset: Vec3) -> Self {
        Self {
            target,
            pivot_offset: Vec3::ZERO,
            offset,
            follow_damping: 10.0,
            extension_damping: 6.0,
            #[cfg(feature = "physics")]
            collision: None,
            state: None,
        }
    }

    /// Snap to the next sampled target and safe distance, for example after a teleport.
    pub fn reset(&mut self) {
        self.state = None;
    }

    pub(super) fn advance(
        &mut self,
        pose: &mut Transform3d,
        target_position: Vec3,
        seconds: f32,
        #[cfg(feature = "physics")] physics: Option<&PhysicsWorld3d>,
    ) -> Result<(), BevyError> {
        let target_pivot = target_position + self.pivot_offset;
        let rest_distance = self.offset.length();
        if !target_pivot.is_finite()
            || !rest_distance.is_finite()
            || !self.follow_damping.is_finite()
            || !self.extension_damping.is_finite()
        {
            return Ok(());
        }
        let state = self.state.filter(|state| state.target == self.target);
        let pivot = state.map_or(target_pivot, |state| {
            state
                .pivot
                .lerp(target_pivot, damping_weight(self.follow_damping, seconds))
        });
        #[cfg(feature = "physics")]
        let safe_distance = match (physics, self.collision) {
            (Some(physics), Some(collision)) if rest_distance > 0.0 => {
                collision.clearance(physics, self.target, pivot, self.offset, rest_distance)?
            }
            _ => rest_distance,
        };
        #[cfg(not(feature = "physics"))]
        let safe_distance = rest_distance;
        let distance = state.map_or(safe_distance, |state| {
            let present = state.distance.min(safe_distance);
            (present + (safe_distance - present) * damping_weight(self.extension_damping, seconds))
                .min(safe_distance)
        });
        let translation = if rest_distance > 0.0 {
            pivot + self.offset * (distance / rest_distance)
        } else {
            pivot
        };
        if !translation.is_finite() {
            return Ok(());
        }
        if rest_distance > 0.0 {
            let yaw = self.offset.x.atan2(self.offset.z);
            let pitch = self.offset.y.atan2(self.offset.x.hypot(self.offset.z));
            pose.rotation = view_rotation(yaw, -pitch);
        }
        pose.translation = translation;
        self.state = Some(ArmState {
            target: self.target,
            pivot,
            distance,
        });
        Ok(())
    }
}

/// Sphere-sweep configuration for a [`SpringArmCamera3d`].
///
/// Choose a sphere radius that encloses the desired camera clearance. If the pivot itself
/// overlaps a solid, the cast collapses the arm to that pivot.
#[cfg(feature = "physics")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringArmCollision3d {
    /// Positive radius in scene units.
    pub radius: f32,
    /// Extra separation along the arm, in scene units.
    pub padding: f32,
    /// Defaults to solid colliders and excludes the followed target unless overridden.
    pub filter: PhysicsQueryFilter3d,
}

#[cfg(feature = "physics")]
impl Default for SpringArmCollision3d {
    fn default() -> Self {
        Self {
            radius: 0.25,
            padding: 0.05,
            filter: PhysicsQueryFilter3d::default(),
        }
    }
}

#[cfg(feature = "physics")]
impl SpringArmCollision3d {
    fn clearance(
        self,
        physics: &PhysicsWorld3d,
        target: Entity,
        pivot: Vec3,
        offset: Vec3,
        rest_distance: f32,
    ) -> Result<f32, BevyError> {
        let filter = PhysicsQueryFilter3d {
            exclude: self.filter.exclude.or(Some(target)),
            ..self.filter
        };
        let hit = physics.cast_shape(
            &Collider3d::Sphere {
                radius: self.radius,
            },
            PhysicsPose3d::new(pivot, Quat::IDENTITY),
            offset,
            filter,
        )?;
        Ok(hit.map_or(rest_distance, |hit| {
            (rest_distance * hit.fraction - self.padding.max(0.0)).clamp(0.0, rest_distance)
        }))
    }
}
