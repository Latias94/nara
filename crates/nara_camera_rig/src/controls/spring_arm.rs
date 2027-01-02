#[cfg(feature = "physics-3d")]
use super::SpringArmSweep3d;
use super::{SpringArm3d, arm_length_and_direction};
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
pub struct SpringArmState3d {
    solved: Option<ArmState>,
    pub(crate) target_exempt: bool,
}

#[derive(Clone, Copy, Debug)]
struct ArmState {
    target: Entity,
    target_position: Vec3,
    pivot: Vec3,
    offset: Vec3,
    distance: f32,
    safe: f32,
}

pub(super) struct ArmGoal {
    pub target: Entity,
    pub pivot: Vec3,
    pub offset: Vec3,
    pub rotation: Quat,
}

impl ArmGoal {
    pub(super) fn aim(target: Entity, pivot: Vec3, offset: Vec3) -> Self {
        // At the vertical pole yaw is unconstrained, including for signed zero.
        let yaw = if offset.x == 0. && offset.z == 0. {
            0.
        } else {
            offset.x.atan2(offset.z)
        };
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
    pub(super) fn confine(
        &mut self,
        bounds: &crate::confiner::PreparedBounds,
    ) -> Option<(Vec3, bool)> {
        let s = self.solved.as_mut()?;
        let (distance, conflict) = bounds.arm(s.pivot, s.offset, s.safe, s.distance);
        s.distance = distance;
        Some((eye_position(s.pivot, s.offset, distance), conflict))
    }
    /// Snap to the next sampled target and safe distance, for example after a teleport.
    pub fn reset(&mut self) {
        self.solved = None;
    }

    pub(super) fn target_changed(&self, target: Entity, position: Vec3) -> bool {
        self.solved
            .is_none_or(|state| state.target != target || state.target_position != position)
    }

    pub(crate) fn target(&self) -> Option<Entity> {
        self.solved.map(|state| state.target)
    }

    pub(super) fn rebase(&mut self, translate: impl Fn(Entity, Vec3) -> Vec3) {
        if let Some(state) = &mut self.solved {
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
        let state = self.solved.as_mut()?;
        #[cfg(feature = "physics-3d")]
        if let Some(safe) = settings.collision.and_then(|sweep| {
            physics.clearance(sweep, collision, state.target, state.pivot, state.offset)
        }) {
            state.safe = safe;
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
        let (rest_distance, _) = arm_length_and_direction(offset);
        if !target_pivot.is_finite()
            || !rest_distance.is_finite()
            || !seconds.is_finite()
            || seconds < 0.
            || settings.follow_damping.is_nan()
            || settings.extension_damping.is_nan()
        {
            return;
        }
        let state = self.solved.filter(|state| state.target == target);
        let target_d = target_pivot.as_dvec3();
        let mut pivot_d = state.map_or(target_d, |state| {
            let weight = f64::from(damping_weight(settings.follow_damping, seconds));
            if weight >= 1.0 {
                target_d
            } else {
                state.pivot.as_dvec3().lerp(target_d, weight)
            }
        });
        if let Some(max_lag) = settings
            .max_lag_distance
            .filter(|lag| lag.is_finite() && *lag >= 0.0)
        {
            let lag = pivot_d - target_d;
            let max_lag = f64::from(max_lag);
            let length = lag.length();
            if length > max_lag {
                pivot_d = if length > 0.0 {
                    target_d + (lag / length) * max_lag
                } else {
                    target_d
                };
            }
        }
        let pivot = pivot_d.as_vec3();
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
        self.solved = Some(ArmState {
            target,
            target_position,
            pivot,
            offset,
            distance,
            safe: safe_distance,
        });
    }
}

fn eye_position(pivot: Vec3, offset: Vec3, distance: f32) -> Vec3 {
    let (length, direction) = arm_length_and_direction(offset);
    if distance == length {
        pivot + offset
    } else {
        pivot + direction * distance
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
        let (rest_distance, _) = arm_length_and_direction(offset);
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

/// Re-sweep a changed presentation direction without advancing pivot lag or damping.
#[derive(nara_ecs::SystemParam)]
pub(crate) struct EyeSolver<'w, 's> {
    constraints: crate::confiner::Constraints<'w, 's>,
    bounds: nara_ecs::Query<'w, 's, &'static crate::CameraConfiner>,
    arms: nara_ecs::Query<'w, 's, (&'static SpringArm3d, &'static SpringArmState3d)>,
    #[cfg(feature = "physics-3d")]
    physics: SpringArmPhysics<'w, 's>,
    #[cfg(feature = "physics-3d")]
    collisions: Query<'w, 's, &'static SpringArmCollision3d>,
}
/// Separate from the physical arm, which may be pointing in another direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DirectedArm {
    target: Entity,
    distance: f32,
    recovering: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct EyeSolution {
    pub eye: Vec3,
    pub arm: Option<DirectedArm>,
    conflict: bool,
}
impl EyeSolution {
    fn free(eye: Vec3) -> Self {
        Self {
            eye,
            arm: None,
            conflict: false,
        }
    }
    pub fn apply(self, mut shot: crate::CameraShot) -> crate::CameraShot {
        if let crate::ShotPose::Pbr(ref mut pose) = shot.pose {
            pose.translation = self.eye.into();
        }
        shot
    }
}

impl EyeSolver<'_, '_> {
    pub fn prune_confiners(&mut self) {
        self.constraints.prune(|e| self.bounds.contains(e));
    }

    pub fn local_bounds(
        &mut self,
        entity: Entity,
    ) -> Option<std::sync::Arc<crate::confiner::PreparedBounds>> {
        self.constraints.local(entity, self.bounds.get(entity).ok())
    }

    // Trials may query collision geometry, but only the adopted eye commits history and issues.
    pub fn solve(
        &mut self,
        entity: Entity,
        eye: Vec3,
        previous: Option<DirectedArm>,
        seconds: f32,
    ) -> EyeSolution {
        let seconds = if seconds.is_finite() && seconds >= 0. {
            seconds
        } else {
            0.
        };
        let bounds = self.local_bounds(entity);
        let Some((arm, state)) = self
            .arms
            .get(entity)
            .ok()
            .and_then(|(a, s)| Some((a, s.solved?)))
        else {
            return EyeSolution::free(bounds.as_ref().map_or(eye, |b| b.project_eye(eye)));
        };
        let previous = previous.filter(|p| p.target == state.target);
        let offset = eye - state.pivot;
        let (requested, _) = arm_length_and_direction(offset);
        if !requested.is_finite() {
            return EyeSolution::free(eye_position(state.pivot, state.offset, state.distance));
        }
        #[cfg(feature = "physics-3d")]
        let safe = arm.collision.map_or(requested, |sweep| {
            self.physics
                .clearance(
                    sweep,
                    self.collisions.get(entity).copied().unwrap_or_default(),
                    state.target,
                    state.pivot,
                    offset,
                )
                .unwrap_or_else(|| {
                    previous
                        .map_or(state.distance, |p| p.distance)
                        .min(requested)
                })
        });
        #[cfg(not(feature = "physics-3d"))]
        let safe = requested;
        let desired = previous
            .filter(|p| p.recovering && p.distance < safe)
            .map_or(safe, |p| {
                p.distance + (safe - p.distance) * damping_weight(arm.extension_damping, seconds)
            });
        let (distance, conflict) = bounds.map_or((desired, false), |b| {
            b.arm(state.pivot, offset, safe, desired)
        });
        EyeSolution {
            eye: if distance == requested {
                eye
            } else {
                eye_position(state.pivot, offset, distance)
            },
            arm: Some(DirectedArm {
                target: state.target,
                distance,
                recovering: distance < requested,
            }),
            conflict,
        }
    }
    pub fn commit(&mut self, entity: Entity, result: EyeSolution) -> Vec3 {
        if result.conflict {
            self.constraints
                .diagnostics
                .report(entity, crate::RigIssue::ConfinerCollisionConflict);
        }
        result.eye
    }
    pub fn resolve(&mut self, entity: Entity, eye: Vec3) -> Vec3 {
        let result = self.solve(entity, eye, None, 0.);
        self.commit(entity, result)
    }
}

#[test]
fn vertical_arm_has_a_unique_yaw_even_with_signed_zero() {
    for y in [-1., 1.] {
        let aim = |x, z| ArmGoal::aim(Entity::PLACEHOLDER, Vec3::ZERO, Vec3::new(x, y, z)).rotation;
        let rotation = aim(0., 0.);
        assert_eq!(rotation, aim(-0., -0.));
        assert!((rotation * Vec3::Z).abs_diff_eq(Vec3::Y * y, 1e-6));
    }
}

#[test]
fn spring_arm_max_lag_clamp_survives_huge_opposite_coordinates() {
    let settings = SpringArm3d::new(Vec3::Z * 5.0)
        .with_follow_damping(1.0)
        .with_max_lag_distance(Some(10.0));
    let mut state = SpringArmState3d::default();
    let mut pose = Transform::default();
    let target = Entity::PLACEHOLDER;

    // Seed solved pivot at -2e38.
    state.solved = Some(ArmState {
        target,
        target_position: Vec3::new(-2e38, 0.0, 0.0),
        pivot: Vec3::new(-2e38, 0.0, 0.0),
        offset: settings.offset,
        distance: 5.0,
        safe: 5.0,
    });

    // Target jumps to +2e38 (difference 4e38 overflows f32::MAX): f64 lerp + lag clamp stays finite.
    let target_pos = Vec3::new(2e38, 0.0, 0.0);
    #[cfg(feature = "physics-3d")]
    {
        let mut world = nara_ecs::World::new();
        let mut system =
            nara_ecs::bevy_ecs::system::SystemState::<SpringArmPhysics>::new(&mut world);
        let mut physics = system.get_mut(&mut world).unwrap();
        state.advance(
            &settings,
            &mut pose,
            ArmGoal::aim(target, target_pos, settings.offset),
            0.016,
            &mut physics,
            SpringArmCollision3d::default(),
        );
    }
    #[cfg(not(feature = "physics-3d"))]
    state.advance(
        &settings,
        &mut pose,
        ArmGoal::aim(target, target_pos, settings.offset),
        0.016,
    );

    assert!(pose.translation.is_finite(), "pose={:?}", pose.translation);
    let solved = state.solved.unwrap();
    assert!(solved.pivot.is_finite(), "pivot={:?}", solved.pivot);
    assert!(
        (solved.pivot.as_dvec3() - target_pos.as_dvec3()).length() <= 10.0 + 1e31,
        "clamped pivot must stay near +2e38 without NaN/Inf: {:?}",
        solved.pivot
    );
}
