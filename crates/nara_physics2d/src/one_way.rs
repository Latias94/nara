use std::{
    collections::{BTreeMap, BTreeSet},
    f32::consts::FRAC_1_SQRT_2,
    sync::{Mutex, PoisonError},
};

use bevy_ecs::{
    entity::Entities,
    prelude::{Component, Entity},
};
use nara_core::Vec2;
use nara_reflect::Schema;
use rapier2d::{
    math::{Pose, Vector},
    parry::bounding_volume::BoundingVolume,
    parry::query::{
        NonlinearRigidMotion, ShapeCastHit, ShapeCastOptions, ShapeCastStatus, cast_shapes,
        cast_shapes_nonlinear, contact, intersection_test,
    },
    pipeline::{ContactModificationContext, PairFilterContext, PhysicsHooks},
    prelude::{
        Collider, ColliderHandle, ColliderSet, RigidBody, RigidBodyPosition, RigidBodySet,
        RigidBodyType, RigidBodyVelocity, Shape, SolverFlags,
    },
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
        Self::for_pixels_per_meter(1.0)
    }
}

impl OneWayCollider2d {
    /// Uses the default normal and expresses the default 2 cm contact slop in scene units.
    #[must_use]
    pub const fn for_pixels_per_meter(pixels_per_meter: f32) -> Self {
        Self {
            normal: Vec2::Y,
            surface_tolerance: 0.02 * pixels_per_meter,
        }
    }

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
type EntityPair = (Entity, Entity);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SubshapePair {
    colliders: SolverPair,
    body: u32,
    platform: u32,
}

#[derive(Default)]
struct SolverPassages {
    natural: BTreeSet<SubshapePair>,
    pending_natural: BTreeSet<SubshapePair>,
    explicit: BTreeMap<SolverPair, EntityPair>,
    pending_explicit: BTreeMap<SolverPair, EntityPair>,
    swept_explicit: BTreeMap<SolverPair, (ColliderSweep, ColliderSweep)>,
    exits: BTreeSet<EntityPair>,
}

fn handle((index, generation): ColliderKey) -> ColliderHandle {
    ColliderHandle::from_raw_parts(index, generation)
}

fn owner(collider: &Collider) -> Entity {
    Entity::from_bits(collider.user_data as u64)
}

#[derive(Default)]
pub(super) struct OneWayState {
    surfaces: BTreeMap<ColliderKey, OneWaySurface>,
    solver: Mutex<SolverPassages>,
    sweep_pairs: BTreeMap<Entity, BTreeMap<ColliderKey, CharacterPassage>>,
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
        entities: &Entities,
    ) -> PassThroughContacts {
        let solver = self
            .solver
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let mut contacts = PassThroughContacts {
            exited: std::mem::take(&mut self.sweep_exits),
            active: BTreeSet::new(),
        };
        contacts.exited.append(&mut solver.exits);
        let colliders = &world.colliders;
        let live_pair = |(body, platform)| {
            if !self.surfaces.contains_key(&platform) {
                return None;
            }
            Some((
                colliders.get(handle(body))?,
                colliders.get(handle(platform))?,
            ))
        };
        let touching = |key| {
            live_pair(key)
                .is_some_and(|(body, platform)| intersects(body.position(), body.shape(), platform))
        };
        let touching_subshapes = |key: &SubshapePair| {
            live_pair(key.colliders).is_some_and(|(body, platform)| {
                intersects_parts(body, key.body, platform, key.platform)
            })
        };
        solver.natural.retain(touching_subshapes);
        solver.natural.extend(
            std::mem::take(&mut solver.pending_natural)
                .into_iter()
                .filter(touching_subshapes),
        );
        solver.explicit.retain(|&key, &mut entities| {
            if touching(key) {
                contacts.active.insert(entities);
                true
            } else {
                contacts.exited.insert(entities);
                false
            }
        });
        for (key, entities) in std::mem::take(&mut solver.pending_explicit) {
            if touching(key) {
                solver.explicit.insert(key, entities);
                contacts.active.insert(entities);
            }
        }
        for (key, (platform_start, body_start)) in std::mem::take(&mut solver.swept_explicit) {
            let Some((body, platform)) = live_pair(key) else {
                continue;
            };
            let entities = (owner(body), owner(platform));
            // CCD hooks see candidate motion before any nearer obstacle clamps it. Check the
            // committed segment to avoid consuming a request for a platform it never reached.
            if !solver.explicit.contains_key(&key)
                && cast_motion(
                    &platform_start.to(*platform.position()),
                    platform.shape(),
                    &body_start.to(*body.position()),
                    body.shape(),
                )
                .is_some_and(|hit| hit.status == ShapeCastStatus::Converged)
            {
                contacts.exited.insert(entities);
            }
        }
        self.sweep_pairs.retain(|&body, platforms| {
            if !entities.contains_spawned(body) {
                return false;
            }
            platforms.retain(|&key, passage| {
                let live = self.surfaces.contains_key(&key) && colliders.contains(handle(key));
                if passage.explicit {
                    let pair = (body, passage.platform);
                    if live {
                        contacts.active.insert(pair);
                    } else {
                        contacts.exited.insert(pair);
                    }
                }
                live
            });
            !platforms.is_empty()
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
            || self
                .character_passage(entity, collider)
                .is_some_and(|passage| passage.explicit && intersects(pose, shape, platform))
    }

    fn character_passage(
        &self,
        entity: Option<Entity>,
        collider: ColliderHandle,
    ) -> Option<&CharacterPassage> {
        self.sweep_pairs
            .get(&entity?)?
            .get(&collider.into_raw_parts())
    }

    pub(super) fn ignores_sweep_part(
        &self,
        entity: Option<Entity>,
        collider: ColliderHandle,
        part: u32,
    ) -> bool {
        self.character_passage(entity, collider)
            .is_some_and(|passage| passage.natural.contains(&part))
    }
}

struct CharacterPassage {
    platform: Entity,
    explicit: bool,
    natural: BTreeSet<u32>,
}

#[derive(Default)]
pub(super) struct CharacterPath(Vec<Pose>);

impl CharacterPath {
    pub(super) fn from_start(start: Pose) -> Self {
        Self(vec![start])
    }

    pub(super) fn record(&mut self, pose: Pose) {
        if self.0.last().is_some_and(|last| *last != pose) {
            self.0.push(pose);
        }
    }

    pub(super) fn segments(&self) -> impl Iterator<Item = (&Pose, &Pose)> {
        self.0.iter().zip(self.0.iter().skip(1))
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
        path: &CharacterPath,
        filter: PhysicsQueryFilter2d,
        pass: Option<&OneWayPassThrough2d>,
    ) {
        let (Some(entity), Some(start), Some(end)) =
            (filter.exclude, path.0.first(), path.0.last())
        else {
            return;
        };
        let queries = self.queries(filter);
        let mut active = BTreeMap::new();
        let mut exited = BTreeSet::new();
        for (handle, platform) in queries.intersect_shape(*end, shape) {
            let Some(surface) = self.one_way.surface(handle) else {
                continue;
            };
            let explicit =
                self.one_way
                    .ignores_sweep(Some(entity), pass, handle, platform, start, shape);
            let mut natural = BTreeSet::new();
            if !explicit {
                let previous = self.one_way.character_passage(Some(entity), handle);
                let normal = surface.normal(platform.position());
                let mut consider = |part, pose: &Pose, platform_shape: &dyn Shape| {
                    if !shapes_intersect(end, shape, pose, platform_shape) {
                        return;
                    }
                    let latched = previous.is_some_and(|passage| passage.natural.contains(&part))
                        && shapes_intersect(start, shape, pose, platform_shape);
                    let started_supported =
                        contact(pose, platform_shape, start, shape, surface.tolerance)
                            .ok()
                            .flatten()
                            .is_some_and(|hit| {
                                OneWaySurface::faces(hit.normal1, normal)
                                    && hit.dist >= -surface.tolerance
                            });
                    if latched || !started_supported {
                        natural.insert(part);
                    }
                };
                if let Some(composite) = platform.shape().as_composite_shape() {
                    let bounds = shape
                        .compute_aabb(end)
                        .transform_by(&platform.position().inverse());
                    for part in composite
                        .bvh()
                        .leaves(|node| node.aabb().intersects(&bounds))
                    {
                        with_part(platform, part, |pose, shape| consider(part, pose, shape));
                    }
                } else {
                    consider(0, platform.position(), platform.shape());
                }
            }
            if explicit || !natural.is_empty() {
                active.insert(
                    handle.into_raw_parts(),
                    CharacterPassage {
                        platform: owner(platform),
                        explicit,
                        natural,
                    },
                );
            }
        }
        // Only executed motion can complete a request. Include the starting pose for a drop
        // that starts overlapping and ends clear, even if no cast reports an initial hit.
        if let Some(pass) = pass {
            for &platform in &pass.ignored_platforms {
                let Some(body) = self.body_handle(platform) else {
                    continue;
                };
                for &handle in queries.bodies[body].colliders() {
                    let collider = &queries.colliders[handle];
                    if self.one_way.surface(handle).is_some()
                        && !active.contains_key(&handle.into_raw_parts())
                        && queries.filter.test(queries.bodies, handle, collider)
                        && (intersects(start, shape, collider)
                            || path
                                .segments()
                                .any(|(from, to)| crosses(from, to, shape, collider)))
                    {
                        exited.insert((entity, platform));
                    }
                }
            }
        }
        if let Some(previous) = self.one_way.sweep_pairs.remove(&entity) {
            for (key, passage) in previous {
                if passage.explicit && !active.get(&key).is_some_and(|next| next.explicit) {
                    exited.insert((entity, passage.platform));
                }
            }
        }
        self.one_way.sweep_exits.append(&mut exited);
        if !active.is_empty() {
            self.one_way.sweep_pairs.insert(entity, active);
        }
    }

    pub(super) fn retire_character_passages(&mut self, entity: Entity) {
        self.one_way.sweep_pairs.remove(&entity);
    }
}

fn intersects(pose: &Pose, shape: &dyn Shape, platform: &Collider) -> bool {
    shapes_intersect(pose, shape, platform.position(), platform.shape())
}

pub(super) fn shapes_intersect(
    first: &Pose,
    first_shape: &dyn Shape,
    second: &Pose,
    second_shape: &dyn Shape,
) -> bool {
    intersection_test(first, first_shape, second, second_shape).is_ok_and(|hit| hit.intersecting)
}

fn crosses(start: &Pose, end: &Pose, shape: &dyn Shape, platform: &Collider) -> bool {
    cast_shapes(
        start,
        end.translation - start.translation,
        shape,
        platform.position(),
        Vector::ZERO,
        platform.shape(),
        ShapeCastOptions::with_max_time_of_impact(1.0),
    )
    .is_ok_and(|hit| hit.is_some())
}

// Manifold ids index the composite's leaves. Each leaf can separate independently.
fn with_part<R>(
    collider: &Collider,
    part: u32,
    f: impl FnOnce(&Pose, &dyn Shape) -> R,
) -> Option<R> {
    let pose = collider.position();
    let shape = collider.shape();
    if let Some(composite) = shape.as_composite_shape() {
        let mut f = Some(f);
        let mut result = None;
        composite.map_part_at(part, &mut |local, shape, _| {
            if let Some(f) = f.take() {
                result = Some(f(&local.map_or(*pose, |local| *pose * *local), shape));
            }
        });
        result
    } else {
        Some(f(pose, shape))
    }
}

fn intersects_parts(
    body: &Collider,
    body_part: u32,
    platform: &Collider,
    platform_part: u32,
) -> bool {
    with_part(body, body_part, |body_pose, body_shape| {
        with_part(platform, platform_part, |platform_pose, platform_shape| {
            shapes_intersect(body_pose, body_shape, platform_pose, platform_shape)
        }) == Some(true)
    }) == Some(true)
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
    fn entities(&self) -> EntityPair {
        (owner(self.body), owner(self.platform))
    }

    fn subshapes(&self, platform: u32, body: u32) -> SubshapePair {
        SubshapePair {
            colliders: self.key,
            body,
            platform,
        }
    }

    fn intersects(&self) -> bool {
        intersects(self.body.position(), self.body.shape(), self.platform)
    }

    fn intersects_subshapes(&self, key: SubshapePair) -> bool {
        intersects_parts(self.body, key.body, self.platform, key.platform)
    }

    fn relative_speed(&self, bodies: &RigidBodySet, point: Vector, dt: f32) -> f32 {
        let velocity = |collider: &Collider| {
            collider
                .parent()
                .and_then(|handle| bodies.get(handle))
                .map_or(Vector::ZERO, |body| velocity_at_point(body, point, dt))
        };
        (velocity(self.body) - velocity(self.platform))
            .dot(self.surface.normal(self.platform.position()))
    }

    fn ccd_allows(&self, solver: &mut SolverPassages, bodies: &RigidBodySet) -> bool {
        if solver.explicit_latched(self) {
            return false;
        }
        let (platform_start, platform_end) = ColliderSweep::from_collider(self.platform, bodies);
        let (body_start, body_end) = ColliderSweep::from_collider(self.body, bodies);
        let platform = platform_start.to(platform_end);
        let body = body_start.to(body_end);
        // Rapier supplies the candidate pair before casting. Evaluate the first impact
        // normal in the platform's frame at that instant.
        let Some(hit) = cast_motion(&platform, self.platform.shape(), &body, self.body.shape())
        else {
            return true;
        };
        let key = self.subshapes(hit.subshape1, hit.subshape2);
        let at_impact = platform.position_at_time(hit.time_of_impact);
        if !OneWaySurface::faces(
            at_impact.rotation * hit.normal1,
            self.surface.normal(&at_impact),
        ) {
            // Narrow phase already classified existing overlaps. For a new passage,
            // confirm that these parts intersect once CCD commits the motion.
            if !self.intersects_subshapes(key) {
                solver.pending_natural.insert(key);
            }
            return false;
        }
        !solver.natural_latched(self, key)
    }
}

fn interpolated_velocity(body: &RigidBody, target: Pose, dt: f32) -> RigidBodyVelocity<f32> {
    RigidBodyPosition {
        position: *body.position(),
        next_position: target,
    }
    .interpolate_velocity(dt.recip(), body.mass_properties().local_mprops.local_com)
}

fn velocity_at_point(body: &RigidBody, point: Vector, dt: f32) -> Vector {
    if body.body_type() == RigidBodyType::KinematicPositionBased && dt > 0.0 {
        // The first manifolds are built before Rapier updates the kinematic velocities.
        interpolated_velocity(body, *body.next_position(), dt)
            .velocity_at_point(point, body.center_of_mass())
    } else {
        body.velocity_at_point(point)
    }
}

struct ColliderSweep {
    start: Pose,
    local_com: Vector,
}

impl ColliderSweep {
    fn from_collider(collider: &Collider, bodies: &RigidBodySet) -> (Self, Pose) {
        let start = *collider.position();
        let (end, local_com) = collider
            .parent()
            .and_then(|handle| bodies.get(handle))
            .zip(collider.position_wrt_parent())
            .map_or((start, Vector::ZERO), |(body, offset)| {
                (
                    *body.next_position() * *offset,
                    offset.inverse_transform_point(body.mass_properties().local_mprops.local_com),
                )
            });
        (Self { start, local_com }, end)
    }

    fn to(self, end: Pose) -> NonlinearRigidMotion {
        let velocity = RigidBodyPosition {
            position: self.start,
            next_position: end,
        }
        .interpolate_velocity(1.0, self.local_com);
        NonlinearRigidMotion::new(self.start, self.local_com, velocity.linvel, velocity.angvel)
    }
}

fn cast_motion(
    platform: &NonlinearRigidMotion,
    platform_shape: &dyn Shape,
    body: &NonlinearRigidMotion,
    body_shape: &dyn Shape,
) -> Option<ShapeCastHit> {
    if platform.angvel == 0.0 && body.angvel == 0.0 {
        cast_shapes(
            &platform.start,
            platform.linvel,
            platform_shape,
            &body.start,
            body.linvel,
            body_shape,
            ShapeCastOptions {
                max_time_of_impact: 1.0,
                stop_at_penetration: false,
                compute_impact_geometry_on_penetration: true,
                target_distance: 0.0,
            },
        )
    } else {
        cast_shapes_nonlinear(platform, platform_shape, body, body_shape, 0.0, 1.0, false)
    }
    .ok()
    .flatten()
}

impl SolverPassages {
    fn explicit_latched(&mut self, pair: &OneWayPair<'_>) -> bool {
        let Some(&entities) = self.explicit.get(&pair.key) else {
            return false;
        };
        if pair.intersects() {
            true
        } else {
            self.explicit.remove(&pair.key);
            self.exits.insert(entities);
            false
        }
    }

    fn natural_latched(&mut self, pair: &OneWayPair<'_>, key: SubshapePair) -> bool {
        if !self.natural.contains(&key) {
            return false;
        }
        if pair.intersects_subshapes(key) {
            true
        } else {
            self.natural.remove(&key);
            false
        }
    }

    fn request(&mut self, pair: &OneWayPair<'_>, touching: bool) {
        let tracked = if touching {
            &mut self.explicit
        } else {
            &mut self.pending_explicit
        };
        tracked.insert(pair.key, pair.entities());
    }
}

impl OneWayPhysicsHooks<'_> {
    fn pair<'a>(
        &self,
        colliders: &'a ColliderSet,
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

    fn requested(&self, pair: &OneWayPair<'_>) -> Option<&OneWayPassThrough2d> {
        let (body, platform) = pair.entities();
        self.passes
            .get(&body)
            .copied()
            .filter(|pass| pass.ignores(platform))
    }
}

impl PhysicsHooks for OneWayPhysicsHooks<'_> {
    fn filter_contact_pair(&self, context: &PairFilterContext<'_>) -> Option<SolverFlags> {
        // Rapier's CCD pass sees the solved target pose before it is committed. Keep ordinary
        // narrow-phase pairs on the manifold path, even if their CCD flag is still active.
        if self.dt <= 0.0
            || context.colliders[context.collider1].is_sensor()
            || context.colliders[context.collider2].is_sensor()
            || [context.rigid_body1, context.rigid_body2]
                .into_iter()
                .flatten()
                .all(|handle| {
                    let body = &context.bodies[handle];
                    !body.is_ccd_active() || body.next_position() == body.position()
                })
        {
            return Some(SolverFlags::default());
        }
        let mut solver = self
            .state
            .solver
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut accepts = true;
        for (platform, body) in [
            (context.collider1, context.collider2),
            (context.collider2, context.collider1),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            if let Some(pass) = self.requested(&pair) {
                let touching = pair.intersects();
                solver.request(&pair, touching);
                if !touching && pass.ignored_platforms.contains(&owner(pair.platform)) {
                    solver.swept_explicit.entry(pair.key).or_insert_with(|| {
                        (
                            ColliderSweep::from_collider(pair.platform, context.bodies).0,
                            ColliderSweep::from_collider(pair.body, context.bodies).0,
                        )
                    });
                }
                accepts = false;
            } else {
                accepts &= pair.ccd_allows(&mut solver, context.bodies);
            }
        }
        accepts.then(SolverFlags::default)
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        let Some(rigid) = context.rigid() else { return };
        if rigid.solver_contacts.is_empty() {
            return;
        }
        let mut solver = self
            .state
            .solver
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut suppress = false;
        let touching = rigid.manifold.points.iter().any(|hit| hit.dist <= 0.0);
        // Rapier's manifold normal points from collider1 to collider2.
        for (platform, body, platform_part, body_part, sign) in [
            (
                context.collider1,
                context.collider2,
                rigid.manifold.subshape1,
                rigid.manifold.subshape2,
                1.0,
            ),
            (
                context.collider2,
                context.collider1,
                rigid.manifold.subshape2,
                rigid.manifold.subshape1,
                -1.0,
            ),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            let requested = self.requested(&pair).is_some();
            let explicitly_latched = solver.explicit_latched(&pair);
            if requested || explicitly_latched {
                if requested {
                    solver.request(&pair, touching);
                }
                suppress = true;
                continue;
            }
            let key = pair.subshapes(platform_part, body_part);
            if solver.natural_latched(&pair, key) {
                suppress = true;
                continue;
            }
            let normal = pair.surface.normal(pair.platform.position());
            let faces = OneWaySurface::faces(*rigid.normal * sign, normal);
            let center = with_part(pair.body, body_part, |pose, shape| {
                shape.compute_aabb(pose).center()
            })
            .unwrap_or_else(|| pair.body.compute_aabb().center());
            let mut front = false;
            let mut approaching = false;
            if faces {
                for hit in rigid.solver_contacts.iter() {
                    let point = if sign > 0.0 { hit.anchor1 } else { hit.anchor2 };
                    if (center - point).dot(normal) >= -pair.surface.tolerance
                        || hit.dist >= -pair.surface.tolerance
                    {
                        front = true;
                        approaching |=
                            pair.relative_speed(context.bodies, point, self.dt) <= VELOCITY_EPSILON;
                    }
                }
            }
            if !front {
                let tracked = if touching {
                    &mut solver.natural
                } else {
                    &mut solver.pending_natural
                };
                tracked.insert(key);
            }
            suppress |= !approaching;
        }
        if suppress && let Some(rigid) = context.rigid_mut() {
            rigid.solver_contacts.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::App;

    use super::*;
    use crate::{Collider2d, Physics2dPlugin, PhysicsPose2d, TopDownCharacter};

    #[test]
    fn despawning_a_query_only_character_reclaims_its_passage() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let platform = world
            .spawn((
                Collider2d::Box {
                    half_extents: Vec2::new(2.0, 0.1),
                },
                OneWayCollider2d::default(),
            ))
            .id();
        let character = world.spawn_empty().id();
        let step = Duration::from_millis(10);
        app.step_fixed(step).unwrap();

        let controller = TopDownCharacter::new(Collider2d::Circle { radius: 0.25 }, 0.01).unwrap();
        let filter = PhysicsQueryFilter2d {
            exclude: Some(character),
            ..Default::default()
        };
        let pass = OneWayPassThrough2d {
            ignored_platforms: vec![platform],
            ..Default::default()
        };
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .move_top_down_character_with_pass(
                &controller,
                PhysicsPose2d::new(Vec2::ZERO, 0.0),
                Vec2::ZERO,
                step,
                filter,
                Some(&pass),
            )
            .unwrap();
        app.step_fixed(step).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert!(physics.body_handle(character).is_none());
        assert!(physics.one_way.sweep_pairs.contains_key(&character));

        app.world_mut().unwrap().entity_mut(character).despawn();
        app.step_fixed(step).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert!(physics.body_handle(platform).is_some());
        assert!(!physics.one_way.sweep_pairs.contains_key(&character));
    }
}
