#[cfg(feature = "physics")]
use nara_core::Quat;
use nara_core::Vec3;
#[cfg(feature = "physics")]
use nara_ecs::{
    Children, Local, Query, Res, SystemParam,
    bevy_ecs::{entity::EntityHashSet, entity_disabling::Disabled, query::Allow},
};
use nara_ecs::{Component, Entity};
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
    /// Optional maximum lag distance between the damped pivot and the followed target.
    pub max_lag_distance: Option<f32>,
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
            max_lag_distance: None,
            #[cfg(feature = "physics")]
            collision: None,
            state: None,
        }
    }

    #[must_use]
    pub fn with_pivot_offset(mut self, pivot_offset: Vec3) -> Self {
        self.pivot_offset = pivot_offset;
        self
    }

    #[must_use]
    pub fn with_follow_damping(mut self, follow_damping: f32) -> Self {
        self.follow_damping = follow_damping;
        self
    }

    #[must_use]
    pub fn with_extension_damping(mut self, extension_damping: f32) -> Self {
        self.extension_damping = extension_damping;
        self
    }

    #[must_use]
    pub fn with_max_lag_distance(mut self, max_lag_distance: Option<f32>) -> Self {
        self.max_lag_distance = max_lag_distance;
        self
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
        #[cfg(feature = "physics")] physics: &mut SpringArmPhysics,
    ) {
        let target_pivot = target_position + self.pivot_offset;
        let rest_distance = self.offset.length();
        if !target_pivot.is_finite()
            || !rest_distance.is_finite()
            || !self.follow_damping.is_finite()
            || !self.extension_damping.is_finite()
        {
            return;
        }
        let state = self.state.filter(|state| state.target == self.target);
        let mut pivot = state.map_or(target_pivot, |state| {
            state
                .pivot
                .lerp(target_pivot, damping_weight(self.follow_damping, seconds))
        });
        if let Some(max_lag) = self
            .max_lag_distance
            .filter(|lag| lag.is_finite() && *lag >= 0.0)
        {
            let lag = pivot - target_pivot;
            if lag.length_squared() > max_lag * max_lag {
                pivot = target_pivot + lag.clamp_length_max(max_lag);
            }
        }
        #[cfg(feature = "physics")]
        let safe_distance = if let Some(collision) = self.collision {
            let previous = state.map_or(rest_distance, |state| state.distance.min(rest_distance));
            physics
                .clearance(collision, self.target, pivot, self.offset, rest_distance)
                .unwrap_or(previous)
        } else {
            rest_distance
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
            return;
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
    }
}

/// Sphere-sweep configuration for a [`SpringArmCamera3d`].
///
/// Choose a sphere radius that encloses the desired camera clearance. If the pivot itself
/// overlaps a solid, the cast collapses the arm to that pivot. An invalid sweep retains the
/// last arm length, or the resting length on the first sample.
#[cfg(feature = "physics")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringArmCollision3d {
    /// Positive radius in scene units.
    pub radius: f32,
    /// Extra separation along the arm, in scene units.
    pub padding: f32,
    /// Root of the subtree omitted from the sweep, including the root itself. Defaults to
    /// the followed target. Set this to the player when following a child camera pivot.
    pub exclude_root: Option<Entity>,
    /// Selects solid colliders by default. Setting `filter.exclude` overrides the subtree
    /// exclusion and omits only the specified body.
    pub filter: PhysicsQueryFilter3d,
}

#[cfg(feature = "physics")]
impl Default for SpringArmCollision3d {
    fn default() -> Self {
        Self {
            radius: 0.25,
            padding: 0.05,
            exclude_root: None,
            filter: PhysicsQueryFilter3d::default(),
        }
    }
}

#[cfg(feature = "physics")]
#[derive(SystemParam)]
pub(super) struct SpringArmPhysics<'w, 's> {
    world: Option<Res<'w, PhysicsWorld3d>>,
    children: Query<'w, 's, &'static Children, Allow<Disabled>>,
    excluded: Local<'s, EntityHashSet>,
    pending: Local<'s, Vec<Entity>>,
}

#[cfg(feature = "physics")]
impl SpringArmPhysics<'_, '_> {
    fn clearance(
        &mut self,
        collision: SpringArmCollision3d,
        target: Entity,
        pivot: Vec3,
        offset: Vec3,
        rest_distance: f32,
    ) -> Option<f32> {
        let Some(physics) = self.world.as_deref() else {
            return Some(rest_distance);
        };
        if rest_distance == 0.0 {
            return Some(0.0);
        }
        if !collision.radius.is_finite()
            || collision.radius <= 0.0
            || !collision.padding.is_finite()
        {
            return None;
        }
        let sphere = Collider3d::Sphere {
            radius: collision.radius,
        };
        let pose = PhysicsPose3d::new(pivot, Quat::IDENTITY);
        let hit = if collision.filter.exclude.is_some() {
            physics.cast_shape(&sphere, pose, offset, collision.filter)
        } else {
            self.excluded.clear();
            self.pending.push(collision.exclude_root.unwrap_or(target));
            while let Some(entity) = self.pending.pop() {
                if self.excluded.insert(entity)
                    && let Ok(children) = self.children.get(entity)
                {
                    self.pending.extend(children.iter().copied());
                }
            }
            physics.cast_shape_with_predicate(&sphere, pose, offset, collision.filter, |entity| {
                !self.excluded.contains(&entity)
            })
        }
        .ok()?;
        Some(hit.map_or(rest_distance, |hit| {
            (rest_distance * hit.fraction - collision.padding.max(0.0)).clamp(0.0, rest_distance)
        }))
    }
}
