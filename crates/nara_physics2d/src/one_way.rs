use std::{
    collections::{BTreeMap, BTreeSet},
    f32::consts::FRAC_1_SQRT_2,
    sync::{Mutex, PoisonError},
};

use bevy_ecs::prelude::{Component, Entity};
use nara_core::Vec2;
use nara_reflect::Schema;
use rapier2d::{
    math::{Pose, Vector},
    parry::query::{contact, intersection_test},
    pipeline::{ContactModificationContext, PairFilterContext, PhysicsHooks},
    prelude::{Collider, ColliderHandle, RigidBody, RigidBodySet, Shape, SolverFlags},
};

use crate::{
    PhysicsError, PhysicsQueryFilter2d, PhysicsWorld2d, native_vector, nonnegative_finite,
};

const VELOCITY_EPSILON: f32 = 1.0e-5;

/// A collider with a single supporting face direction for rigid bodies and character sweeps.
/// A body can pass through the back and sides, and land on the front while approaching it.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.OneWayCollider2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct OneWayCollider2d {
    /// Local-space outward direction of the supporting face. Physics normalizes this vector.
    pub normal: Vec2,
    /// Contact slop in scene units for bodies resting on the supporting face.
    pub surface_tolerance: f32,
}

impl Default for OneWayCollider2d {
    fn default() -> Self {
        Self {
            normal: Vec2::Y,
            surface_tolerance: 0.02,
        }
    }
}

impl OneWayCollider2d {
    pub(super) fn surface(self) -> Result<OneWaySurface, PhysicsError> {
        let scale = self.normal.abs().max_element();
        if !self.normal.is_finite() || scale == 0.0 || !nonnegative_finite(self.surface_tolerance) {
            return Err(PhysicsError::InvalidOneWayCollider);
        }
        Ok(OneWaySurface {
            normal: native_vector((self.normal / scale).normalize()),
            tolerance: self.surface_tolerance,
        })
    }
}

/// Runtime drop-through state for a dynamic or kinematic body.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct OneWayPassThrough2d {
    /// Ignore every one-way surface while positive. Physics decrements this after each fixed tick.
    pub remaining_seconds: f32,
    /// Ignore these collider entities through their next contact. Physics removes an entry when
    /// that contact ends. To drop through a tile platform, use its generated collider entity.
    pub ignored_platforms: Vec<Entity>,
}

impl OneWayPassThrough2d {
    pub(super) fn ignores(&self, platform: Entity) -> bool {
        (self.remaining_seconds.is_finite() && self.remaining_seconds > 0.0)
            || self.ignored_platforms.contains(&platform)
    }

    pub(super) fn requested(&self) -> bool {
        self.remaining_seconds > 0.0 || !self.ignored_platforms.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct OneWaySurface {
    normal: Vector,
    pub(super) tolerance: f32,
}

impl OneWaySurface {
    pub(super) fn normal(self, pose: &Pose) -> Vector {
        pose.rotation * self.normal
    }

    pub(super) fn faces(normal: Vector, outward: Vector) -> bool {
        normal.dot(outward) >= FRAC_1_SQRT_2
    }
}

// Rapier handles include the generation, so reusing a collider slot cannot inherit a passage.
type ColliderKey = (u32, u32);
type SolverPair = (ColliderKey, ColliderKey);

fn handle((index, generation): ColliderKey) -> ColliderHandle {
    ColliderHandle::from_raw_parts(index, generation)
}

fn owner(collider: &Collider) -> Entity {
    Entity::from_bits(collider.user_data as u64)
}

#[derive(Default)]
pub(super) struct OneWayState {
    surfaces: BTreeMap<ColliderKey, OneWaySurface>,
    solver_pairs: Mutex<BTreeSet<SolverPair>>,
    sweep_pairs: BTreeMap<Entity, BTreeSet<ColliderKey>>,
    sweep_exits: BTreeSet<(Entity, Entity)>,
}

impl OneWayState {
    pub(super) fn has_surfaces(&self) -> bool {
        !self.surfaces.is_empty()
    }

    pub(super) fn surface(&self, collider: ColliderHandle) -> Option<OneWaySurface> {
        self.surfaces.get(&collider.into_raw_parts()).copied()
    }

    pub(super) fn set_surface(&mut self, collider: ColliderHandle, surface: Option<OneWaySurface>) {
        let key = collider.into_raw_parts();
        if let Some(surface) = surface {
            self.surfaces.insert(key, surface);
        } else {
            self.surfaces.remove(&key);
        }
    }

    pub(super) fn finish_step(
        &mut self,
        world: &rapier2d::prelude::PhysicsWorld,
    ) -> PassThroughContacts {
        let mut contacts = PassThroughContacts {
            exited: std::mem::take(&mut self.sweep_exits),
            active: BTreeSet::new(),
        };
        let solver_pairs = self
            .solver_pairs
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        solver_pairs.retain(|&(body, platform)| {
            let (Some(body_collider), Some(platform_collider)) = (
                world.colliders.get(handle(body)),
                world.colliders.get(handle(platform)),
            ) else {
                return false;
            };
            let pair = (owner(body_collider), owner(platform_collider));
            if self.surfaces.contains_key(&platform)
                && intersects(
                    body_collider.position(),
                    body_collider.shape(),
                    platform_collider,
                )
            {
                contacts.active.insert(pair);
                true
            } else {
                contacts.exited.insert(pair);
                false
            }
        });
        self.sweep_pairs.retain(|&body, handles| {
            handles.retain(|&key| {
                if self.surfaces.contains_key(&key)
                    && let Some(collider) = world.colliders.get(handle(key))
                {
                    contacts.active.insert((body, owner(collider)));
                    true
                } else {
                    false
                }
            });
            !handles.is_empty()
        });
        contacts
    }

    pub(super) fn ignores_sweep(
        &self,
        entity: Option<Entity>,
        pass: Option<&OneWayPassThrough2d>,
        collider: ColliderHandle,
        platform: &Collider,
        pose: &Pose,
        shape: &dyn Shape,
    ) -> bool {
        pass.is_some_and(|pass| pass.ignores(owner(platform)))
            || entity
                .and_then(|body| self.sweep_pairs.get(&body))
                .is_some_and(|pairs| pairs.contains(&collider.into_raw_parts()))
                && intersects(pose, shape, platform)
    }
}

pub(super) struct PassThroughContacts {
    active: BTreeSet<(Entity, Entity)>,
    exited: BTreeSet<(Entity, Entity)>,
}

impl PassThroughContacts {
    pub(super) fn ended(&self, body: Entity, platform: Entity) -> bool {
        let pair = (body, platform);
        self.exited.contains(&pair) && !self.active.contains(&pair)
    }
}

impl PhysicsWorld2d {
    pub(super) fn track_character_passages(
        &mut self,
        shape: &dyn Shape,
        start: &Pose,
        end: &Pose,
        filter: PhysicsQueryFilter2d,
        pass: Option<&OneWayPassThrough2d>,
    ) {
        let Some(entity) = filter.exclude else { return };
        if !self.one_way.has_surfaces() {
            return;
        }
        let queries = self.queries(filter);
        let previous = self.one_way.sweep_pairs.get(&entity);
        let mut active = BTreeSet::new();
        for (handle, platform) in queries.intersect_shape(*end, shape) {
            let Some(surface) = self.one_way.surface(handle) else {
                continue;
            };
            let key = handle.into_raw_parts();
            let started_supported = contact(
                platform.position(),
                platform.shape(),
                start,
                shape,
                surface.tolerance,
            )
            .ok()
            .flatten()
            .is_some_and(|hit| {
                OneWaySurface::faces(hit.normal1, surface.normal(platform.position()))
                    && hit.dist >= -surface.tolerance
            });
            if pass.is_some_and(|pass| pass.ignores(owner(platform)))
                || previous
                    .is_some_and(|pairs| pairs.contains(&key) && intersects(start, shape, platform))
                || !started_supported
            {
                active.insert(key);
            }
        }

        if let Some(previous) = self.one_way.sweep_pairs.remove(&entity) {
            for &key in previous.difference(&active) {
                if let Some(platform) = self.native.colliders.get(handle(key)) {
                    self.one_way.sweep_exits.insert((entity, owner(platform)));
                }
            }
        }
        if !active.is_empty() {
            self.one_way.sweep_pairs.insert(entity, active);
        }
    }

    pub(super) fn retire_character_passages(&mut self, entity: Entity) {
        self.one_way.sweep_pairs.remove(&entity);
    }
}

fn intersects(pose: &Pose, shape: &dyn Shape, platform: &Collider) -> bool {
    intersection_test(pose, shape, platform.position(), platform.shape())
        .is_ok_and(|hit| hit.intersecting)
}

pub(super) struct OneWayPhysicsHooks<'a> {
    pub(super) state: &'a OneWayState,
    pub(super) passes: &'a BTreeMap<Entity, &'a OneWayPassThrough2d>,
    pub(super) dt: f32,
}

struct OneWayPair<'a> {
    key: SolverPair,
    surface: OneWaySurface,
    platform: &'a Collider,
    body: &'a Collider,
}

impl OneWayPair<'_> {
    fn normal(&self) -> Vector {
        self.surface.normal(self.platform.position())
    }

    fn is_intersecting(&self) -> bool {
        intersects(self.body.position(), self.body.shape(), self.platform)
    }

    fn relative_speed(&self, bodies: &RigidBodySet, point: Vector, dt: f32) -> f32 {
        let velocity = |collider: &Collider| {
            let body = collider.parent().and_then(|handle| bodies.get(handle));
            body.map_or(Vector::ZERO, |body| velocity_at_point(body, point, dt))
        };
        (velocity(self.body) - velocity(self.platform)).dot(self.normal())
    }
}

fn velocity_at_point(body: &RigidBody, point: Vector, dt: f32) -> Vector {
    if body.is_kinematic() && dt > 0.0 {
        // Rapier builds the first manifolds before computing position-based kinematic velocities.
        let local = body.position().inverse() * point;
        (*body.next_position() * local - point) / dt
    } else {
        body.velocity_at_point(point)
    }
}

impl OneWayPhysicsHooks<'_> {
    fn pair<'a>(
        &self,
        colliders: &'a rapier2d::prelude::ColliderSet,
        platform: ColliderHandle,
        body: ColliderHandle,
    ) -> Option<OneWayPair<'a>> {
        Some(OneWayPair {
            key: (body.into_raw_parts(), platform.into_raw_parts()),
            surface: self.state.surface(platform)?,
            platform: colliders.get(platform)?,
            body: colliders.get(body)?,
        })
    }

    fn requested(&self, pair: &OneWayPair<'_>) -> bool {
        self.passes
            .get(&owner(pair.body))
            .is_some_and(|pass| pass.ignores(owner(pair.platform)))
    }

    fn latched(&self, pair: &OneWayPair<'_>) -> bool {
        let mut pairs = self
            .state
            .solver_pairs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pairs.contains(&pair.key) {
            if pair.is_intersecting() {
                return true;
            }
            // CCD can separate a pair and bring it back together within one fixed tick.
            pairs.remove(&pair.key);
        }
        false
    }

    fn latch(&self, pair: &OneWayPair<'_>) {
        self.state
            .solver_pairs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pair.key);
    }
}

impl PhysicsHooks for OneWayPhysicsHooks<'_> {
    fn filter_contact_pair(&self, context: &PairFilterContext<'_>) -> Option<SolverFlags> {
        // Both automatic and full CCD sweeps use this filter and skip manifold modifiers.
        if [context.rigid_body1, context.rigid_body2]
            .into_iter()
            .flatten()
            .all(|handle| !context.bodies[handle].is_ccd_active())
        {
            return Some(SolverFlags::default());
        }
        let mut pass = false;
        for (platform, body) in [
            (context.collider1, context.collider2),
            (context.collider2, context.collider1),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            let requested = self.requested(&pair);
            let latched = self.latched(&pair);
            let hit = contact(
                pair.platform.position(),
                pair.platform.shape(),
                pair.body.position(),
                pair.body.shape(),
                pair.surface.tolerance,
            )
            .ok()
            .flatten();
            let back_contact =
                hit.is_some_and(|hit| !OneWaySurface::faces(hit.normal1, pair.normal()));
            if requested || back_contact {
                self.latch(&pair);
            }
            let point = hit.map_or(pair.body.position().translation, |hit| hit.point1);
            pass |= requested
                || latched
                || back_contact
                || pair.relative_speed(context.bodies, point, self.dt) > VELOCITY_EPSILON;
        }
        (!pass).then(SolverFlags::default)
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        let Some(rigid) = context.rigid() else { return };
        if rigid.solver_contacts.is_empty() {
            return;
        }
        let mut suppress = false;
        // Rapier's manifold normal points from collider1 to collider2.
        for (platform, body, sign) in [
            (context.collider1, context.collider2, 1.0),
            (context.collider2, context.collider1, -1.0),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            let requested = self.requested(&pair);
            let latched = self.latched(&pair);
            let normal = pair.normal();
            let faces = OneWaySurface::faces(*rigid.normal * sign, normal);
            let center = pair.body.compute_aabb().center();
            let mut behind = true;
            let mut approaching = false;
            for hit in rigid.solver_contacts.iter() {
                let point = if sign > 0.0 { hit.anchor1 } else { hit.anchor2 };
                if (center - point).dot(normal) >= -pair.surface.tolerance
                    || (faces && hit.dist >= -pair.surface.tolerance)
                {
                    behind = false;
                    approaching |=
                        pair.relative_speed(context.bodies, point, self.dt) <= VELOCITY_EPSILON;
                }
            }
            if requested || behind || (*rigid.normal * sign).dot(normal) < -VELOCITY_EPSILON {
                self.latch(&pair);
            }
            suppress |= requested || latched || !faces || !approaching;
        }
        if suppress && let Some(rigid) = context.rigid_mut() {
            rigid.solver_contacts.clear();
        }
    }
}
