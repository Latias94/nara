use super::SpringArm3d;
#[cfg(feature = "physics-3d")]
use super::SpringArmSweep3d;
use nara_core::{Quat, Vec3};
#[cfg(feature = "physics-3d")]
use nara_ecs::{
    Allow, Children, Disabled, Local, Query, Res, SystemParam, bevy_ecs::entity::EntityHashSet,
};
use nara_ecs::{Component, Entity};
#[cfg(feature = "physics-3d")]
use nara_physics3d::{
    Collider3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, PreparedShape3d,
};
use nara_scene::spatial::Transform;
#[cfg(feature = "physics-3d")]
use std::collections::HashMap;

use super::runtime::{damping_weight, view_rotation};

/// Smoothed pivot and extension of a [`SpringArm3d`].
#[derive(Component, Debug, Default)]
#[component(clone_behavior = Ignore)]
pub struct SpringArmState3d(Option<ArmState>);

#[derive(Clone, Copy, Debug)]
struct ArmState {
    target: Entity,
    target_position: Vec3,
    pivot: Vec3,
    offset: Vec3,
    distance: f32,
}

pub(super) struct ArmGoal {
    pub target: Entity,
    pub pivot: Vec3,
    pub offset: Vec3,
    pub rotation: Quat,
}

impl ArmGoal {
    pub(super) fn aim(target: Entity, pivot: Vec3, offset: Vec3) -> Self {
        let yaw = offset.x.atan2(offset.z);
        let pitch = offset.y.atan2(offset.x.hypot(offset.z));
        Self {
            target,
            pivot,
            offset,
            rotation: view_rotation(yaw, -pitch),
        }
    }
}

impl SpringArmState3d {
    /// Snap to the next sampled target and safe distance, for example after a teleport.
    pub fn reset(&mut self) {
        self.0 = None;
    }

    pub(super) fn target_changed(&self, target: Entity, position: Vec3) -> bool {
        self.0
            .is_none_or(|state| state.target != target || state.target_position != position)
    }

    pub(super) fn target(&self) -> Option<Entity> {
        self.0.map(|state| state.target)
    }

    pub(super) fn rebase(&mut self, translate: impl Fn(Entity, Vec3) -> Vec3) {
        if let Some(state) = &mut self.0 {
            state.pivot = translate(state.target, state.pivot);
            state.target_position = translate(state.target, state.target_position);
        }
    }

    pub(super) fn refresh_eye(
        &mut self,
        settings: &SpringArm3d,
        #[cfg(feature = "physics-3d")] physics: &mut SpringArmPhysics,
        #[cfg(feature = "physics-3d")] collision: SpringArmCollision3d,
    ) -> Option<Vec3> {
        let state = self.0.as_mut()?;
        #[cfg(feature = "physics-3d")]
        if let Some(safe) = settings.collision.and_then(|sweep| {
            physics.clearance(sweep, collision, state.target, state.pivot, state.offset)
        }) {
            state.distance = if settings.extension_damping > 0.0 {
                state.distance.min(safe)
            } else {
                safe
            };
        }
        #[cfg(not(feature = "physics-3d"))]
        let _ = settings;
        let eye = eye_position(state.pivot, state.offset, state.distance);
        eye.is_finite().then_some(eye)
    }

    pub(super) fn advance(
        &mut self,
        settings: &SpringArm3d,
        pose: &mut Transform,
        goal: ArmGoal,
        seconds: f32,
        #[cfg(feature = "physics-3d")] physics: &mut SpringArmPhysics,
        #[cfg(feature = "physics-3d")] collision: SpringArmCollision3d,
    ) {
        let ArmGoal {
            target,
            pivot: target_position,
            offset,
            rotation,
        } = goal;
        let target_pivot = target_position + settings.pivot_offset;
        let rest_distance = offset.length();
        if !target_pivot.is_finite()
            || !rest_distance.is_finite()
            || !settings.follow_damping.is_finite()
            || !settings.extension_damping.is_finite()
        {
            return;
        }
        let state = self.0.filter(|state| state.target == target);
        let mut pivot = state.map_or(target_pivot, |state| {
            state.pivot.lerp(
                target_pivot,
                damping_weight(settings.follow_damping, seconds),
            )
        });
        if let Some(max_lag) = settings
            .max_lag_distance
            .filter(|lag| lag.is_finite() && *lag >= 0.0)
        {
            let lag = pivot - target_pivot;
            if lag.length_squared() > max_lag * max_lag {
                pivot = target_pivot + lag.clamp_length_max(max_lag);
            }
        }
        #[cfg(feature = "physics-3d")]
        let safe_distance = if let Some(sweep) = settings.collision {
            let previous = state.map_or(rest_distance, |state| state.distance.min(rest_distance));
            physics
                .clearance(sweep, collision, target, pivot, offset)
                .unwrap_or(previous)
        } else {
            rest_distance
        };
        #[cfg(not(feature = "physics-3d"))]
        let safe_distance = rest_distance;
        let distance = state.map_or(safe_distance, |state| {
            let present = state.distance.min(safe_distance);
            (present
                + (safe_distance - present) * damping_weight(settings.extension_damping, seconds))
            .min(safe_distance)
        });
        let translation = eye_position(pivot, offset, distance);
        if !translation.is_finite() {
            return;
        }
        if rest_distance > 0.0 {
            pose.rotation = rotation;
        }
        pose.translation = translation;
        self.0 = Some(ArmState {
            target,
            target_position,
            pivot,
            offset,
            distance,
        });
    }
}

fn eye_position(pivot: Vec3, offset: Vec3, distance: f32) -> Vec3 {
    let length = offset.length();
    if length > 0.0 {
        pivot + offset * (distance / length)
    } else {
        pivot
    }
}

/// Runtime query overrides for a [`SpringArm3d`] with an authored sphere sweep.
#[cfg(feature = "physics-3d")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Component)]
pub struct SpringArmCollision3d {
    /// Omits a subtree. The default omits the followed target and its descendants.
    pub exclude_root: Option<Entity>,
    /// Selects solid colliders by default. `filter.exclude` supersedes the subtree exclusion.
    pub filter: PhysicsQueryFilter3d,
}

#[cfg(feature = "physics-3d")]
#[derive(SystemParam)]
pub(super) struct SpringArmPhysics<'w, 's> {
    world: Option<Res<'w, PhysicsWorld3d>>,
    children: Query<'w, 's, &'static Children, Allow<Disabled>>,
    excluded: Local<'s, EntityHashSet>,
    pending: Local<'s, Vec<Entity>>,
    spheres: Local<'s, HashMap<u32, PreparedShape3d>>,
}

#[cfg(feature = "physics-3d")]
impl SpringArmPhysics<'_, '_> {
    fn clearance(
        &mut self,
        sweep: SpringArmSweep3d,
        collision: SpringArmCollision3d,
        target: Entity,
        pivot: Vec3,
        offset: Vec3,
    ) -> Option<f32> {
        let rest_distance = offset.length();
        let Some(physics) = self.world.as_deref() else {
            return Some(rest_distance);
        };
        if rest_distance == 0.0 {
            return Some(0.0);
        }
        if !sweep.radius.is_finite() || sweep.radius <= 0.0 || !sweep.padding.is_finite() {
            return None;
        }
        // Authored radii are typically stable. Bound retention for animated radii.
        let radius = sweep.radius.to_bits();
        if !self.spheres.contains_key(&radius) {
            let sphere = PreparedShape3d::new(&Collider3d::Sphere {
                radius: sweep.radius,
            })
            .ok()?;
            if self.spheres.len() == 64 {
                self.spheres.clear();
            }
            self.spheres.insert(radius, sphere);
        }
        let sphere = &self.spheres[&radius];
        let pose = PhysicsPose3d::new(pivot, Quat::IDENTITY);
        let hit = if collision.filter.exclude.is_some() {
            physics.cast_prepared(sphere, pose, offset, collision.filter)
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
            physics.cast_prepared_with_predicate(sphere, pose, offset, collision.filter, |entity| {
                !self.excluded.contains(&entity)
            })
        }
        .ok()?;
        Some(hit.map_or(rest_distance, |hit| {
            (rest_distance * hit.fraction - sweep.padding.max(0.0)).clamp(0.0, rest_distance)
        }))
    }
}
