use std::{cmp::Reverse, collections::BTreeMap};

use crate::area::effects::{AreaEffectResolver, AreaSample};
use nara_ecs::{Entity, Messages};
use nara_physics::AreaOverlaps;
use rapier2d::{
    math::Pose,
    parry::query::intersection_test,
    prelude::{
        Collider, ColliderHandle, PhysicsWorld, QueryFilter, RigidBody, RigidBodyHandle,
        RigidBodySet, Vector,
    },
};

use rapier2d::parry::bounding_volume::Aabb;

use super::{AreaInputs, BodyOrder};
use crate::{
    PhysicsArea2d, PhysicsAreaEvent2d, PhysicsError2d,
    backend::rapier::{RapierWorld2d, entity_order},
    native_vector, scene_vector,
};

#[derive(Default, Clone)]
pub(crate) struct AreaState {
    overlaps: AreaOverlaps,
    applied: Vec<(Entity, BodyForces)>,
    restore: Vec<(RigidBodyHandle, BodyForces)>,
    pub(crate) moved_colliders: Vec<ColliderHandle>,
    pub(crate) errors: BTreeMap<Entity, PhysicsError2d>,
}

pub(crate) struct ActiveArea {
    entity: Entity,
    collider: ColliderHandle,
    settings: PhysicsArea2d,
}

struct AreaHit {
    order: BodyOrder,
    body: Entity,
    collider: ColliderHandle,
    area: usize,
}

// Keep transient query results out of checkpoints. Area indices refer only to
// this tick's priority-sorted input and never outlive that sample.
#[derive(Default)]
pub(crate) struct AreaScratch {
    pub(crate) active: Vec<ActiveArea>,
    hits: Vec<AreaHit>,
    applied: Vec<(Entity, BodyForces)>,
    exited: Vec<(BodyOrder, Entity)>,
}

impl RapierWorld2d {
    pub(crate) fn active_areas(&mut self, inputs: &AreaInputs, areas: &mut Vec<ActiveArea>) {
        self.areas.errors.clear();
        areas.clear();
        for (entity, settings) in inputs.iter() {
            if !settings.is_valid() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError2d::InvalidPhysicsArea);
                continue;
            }
            let collider = self
                .bodies
                .get(&entity)
                .and_then(|body| body.collider.as_ref());
            let Some(collider) =
                collider.filter(|entry| self.native.colliders[entry.handle].is_sensor())
            else {
                self.areas
                    .errors
                    .insert(entity, PhysicsError2d::AreaRequiresSensor);
                continue;
            };
            if settings.enabled {
                areas.push(ActiveArea {
                    entity,
                    collider: collider.handle,
                    settings: *settings,
                });
            }
        }
        areas.sort_unstable_by_key(|area| {
            (
                Reverse(area.settings.priority),
                self.body_order_key(area.entity),
                area.entity,
            )
        });
    }

    pub(crate) fn apply_areas(
        &mut self,
        scratch: &mut AreaScratch,
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) {
        let AreaScratch {
            active,
            hits,
            applied,
            exited,
        } = scratch;
        if active.is_empty() {
            self.areas.moved_colliders.clear();
        } else {
            self.areas.refresh_query_bounds(&mut self.native);
        }
        hits.clear();
        self.sample_areas(active, messages, Some(hits));
        // Group by body without losing the priority order of overlapping areas.
        hits.sort_unstable_by_key(|hit| (hit.order, hit.body, hit.area));
        applied.clear();
        for group in hits.chunk_by(|a, b| a.body == b.body) {
            let entity = group[0].body;
            let entry = &self.bodies[&entity];
            let collider = &self.native.colliders[group[0].collider];
            let bounds = collider
                .shape()
                .compute_aabb(&collider_pose(&self.native.bodies, collider));
            let areas = group.iter().map(|hit| &active[hit.area]);
            let body = &self.native.bodies[entry.handle];
            let authored = BodyForces::read(body);
            let Some(effect) =
                resolve_effects(&self.native, body, collider, bounds, areas, authored)
            else {
                self.areas
                    .errors
                    .insert(entity, PhysicsError2d::InvalidAreaEffect);
                continue;
            };
            if effect != authored {
                let body = &mut self.native.bodies[entry.handle];
                if body.is_sleeping()
                    && !self
                        .areas
                        .applied
                        .binary_search_by_key(&entity, |&(id, _)| id)
                        .is_ok_and(|index| self.areas.applied[index].1 == effect)
                {
                    body.wake_up(true);
                }
                effect.write(body);
                self.areas.restore.push((entry.handle, authored));
                applied.push((entity, effect));
            }
        }
        applied.sort_unstable_by_key(|&(entity, _)| entity);
        exited.clear();
        for &(entity, _) in &self.areas.applied {
            if applied
                .binary_search_by_key(&entity, |&(id, _)| id)
                .is_err()
                && let Some(entry) = self.bodies.get(&entity)
            {
                exited.push((entry.order, entity));
            }
        }
        exited.sort_unstable();
        for &(_, entity) in exited.iter() {
            let entry = &self.bodies[&entity];
            let body = &mut self.native.bodies[entry.handle];
            if !entry.parked && body.is_dynamic() && body.is_sleeping() {
                body.wake_up(true);
            }
        }
        std::mem::swap(&mut self.areas.applied, applied);
    }

    pub(crate) fn finish_areas(
        &mut self,
        active: &[ActiveArea],
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) {
        self.sample_areas(active, messages, None);
    }

    fn sample_areas(
        &mut self,
        areas: &[ActiveArea],
        messages: &mut Messages<PhysicsAreaEvent2d>,
        mut forces: Option<&mut Vec<AreaHit>>,
    ) {
        let queries = self
            .native
            .query_pipeline_with_filter(QueryFilter::only_dynamic());
        for (index, area) in areas.iter().enumerate() {
            let sensor = &self.native.colliders[area.collider];
            if !sensor.is_enabled() {
                continue;
            }
            let sensor_pose = collider_pose(&self.native.bodies, sensor);
            let bounds = sensor.shape().compute_aabb(&sensor_pose);
            let sensor_groups = sensor.collision_groups();
            for (handle, collider) in queries.intersect_aabb_conservative(bounds) {
                let groups = collider.collision_groups();
                if !collider.is_enabled()
                    || collider.parent() == sensor.parent()
                    || groups.memberships.bits() & area.settings.affected_layers.0 == 0
                    || !sensor_groups.test(groups)
                    || !collider
                        .parent()
                        .is_some_and(|parent| self.native.bodies[parent].is_enabled())
                {
                    continue;
                }
                let pose = collider_pose(&self.native.bodies, collider);
                if !intersection_test(&sensor_pose, sensor.shape(), &pose, collider.shape())
                    .is_ok_and(|hit| hit.intersecting)
                {
                    continue;
                }
                let body = Entity::from_bits(collider.user_data as u64);
                self.areas.overlaps.sample(area.entity, body);
                if let Some(overlapping) = forces.as_deref_mut() {
                    overlapping.push(AreaHit {
                        order: self.body_order_key(body),
                        body,
                        collider: handle,
                        area: index,
                    });
                }
            }
        }
        let entries = &self.bodies;
        let retired = &self.retired_order;
        let order = |entity| entity_order(entries, retired, entity);
        self.areas.overlaps.finish_sample(
            |area, body| (order(area), order(body)),
            |area, body, entered| {
                messages.write(if entered {
                    PhysicsAreaEvent2d::Entered { area, body }
                } else {
                    PhysicsAreaEvent2d::Exited { area, body }
                });
            },
        );
    }
}

// Before Rapier consumes the edits, the parent pose and local collider offset are current.
fn collider_pose(bodies: &RigidBodySet, collider: &Collider) -> Pose {
    match (collider.parent(), collider.position_wrt_parent()) {
        (Some(parent), Some(local)) => *bodies[parent].position() * *local,
        _ => *collider.position(),
    }
}

impl AreaState {
    fn refresh_query_bounds(&mut self, native: &mut PhysicsWorld) {
        // Only newly inserted, reshaped, or repositioned dynamic colliders can be missing from
        // an area query. Rapier tracks these leaf updates for its regular broad-phase pass.
        for handle in self.moved_colliders.drain(..) {
            let Some(collider) = native.colliders.get(handle) else {
                continue;
            };
            let pose = collider_pose(&native.bodies, collider);
            let bounds = collider.shape().compute_aabb(&pose);
            if bounds.mins.is_finite() && bounds.maxs.is_finite() {
                native
                    .broad_phase
                    .set_aabb(&native.integration_parameters, handle, bounds);
            }
        }
    }

    pub(crate) fn restore_authored(&mut self, native: &mut PhysicsWorld) {
        for (handle, authored) in self.restore.drain(..) {
            authored.write(&mut native.bodies[handle]);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct BodyForces {
    gravity_scale: f32,
    linear_damping: f32,
    angular_damping: f32,
    force: Vector,
}

impl BodyForces {
    fn read(body: &RigidBody) -> Self {
        Self {
            gravity_scale: body.gravity_scale(),
            linear_damping: body.linear_damping(),
            angular_damping: body.angular_damping(),
            force: body.user_force(),
        }
    }

    // Both temporary effects and restoration leave ECS change detection and native sleep alone.
    fn write(self, body: &mut RigidBody) {
        if body.gravity_scale().to_bits() != self.gravity_scale.to_bits() {
            body.set_gravity_scale(self.gravity_scale, false);
        }
        if body.linear_damping().to_bits() != self.linear_damping.to_bits() {
            body.set_linear_damping(self.linear_damping);
        }
        if body.angular_damping().to_bits() != self.angular_damping.to_bits() {
            body.set_angular_damping(self.angular_damping);
        }
        if body.user_force() != self.force {
            body.reset_forces(false);
            body.add_force(self.force, false);
        }
    }
}

fn resolve_effects<'a>(
    native: &PhysicsWorld,
    body: &RigidBody,
    body_collider: &Collider,
    body_bounds: Aabb,
    areas: impl Iterator<Item = &'a ActiveArea>,
    authored: BodyForces,
) -> Option<BodyForces> {
    let resolver = AreaEffectResolver {
        center: scene_vector(body.center_of_mass()),
        vertical_bounds: [body_bounds.mins.y, body_bounds.maxs.y],
        mass: body.mass(),
        gravity: scene_vector(native.gravity),
        gravity_scale: authored.gravity_scale,
        damping: [authored.linear_damping, authored.angular_damping],
        authored_force: scene_vector(authored.force),
    };
    let samples = areas.map(|area| {
        let collider = &native.colliders[area.collider];
        let pose = collider_pose(&native.bodies, collider);
        AreaSample::new(
            &area.settings,
            scene_vector(pose.translation),
            scene_vector(pose.rotation * Vector::X),
            || collider.shape().compute_aabb(&pose).maxs.y,
        )
    });
    let effect = resolver.resolve(samples, || {
        body_collider.shape().mass_properties(1.0).mass()
    })?;
    Some(BodyForces {
        gravity_scale: effect.gravity_scale,
        linear_damping: effect.damping[0],
        angular_damping: effect.damping[1],
        force: authored.force + native_vector(effect.extra_force),
    })
}

impl AreaState {
    pub(crate) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        self.overlaps.encode_tracked(out);
        let mut applied: Vec<_> = self
            .applied
            .iter()
            .filter(|entry| out.order(entry.0) != u64::MAX)
            .collect();
        applied.sort_unstable_by_key(|entry| out.order(entry.0));
        out.len_prefix(applied.len());
        for &(e, v) in applied {
            out.entity(e);
            out.floats([v.gravity_scale, v.linear_damping, v.angular_damping]);
            out.floats(v.force.to_array());
        }
    }
}

#[cfg(feature = "rapier")]
#[test]
fn rapier_checkpoint_ignores_untracked_area_endpoints() {
    let mut ecs = nara_ecs::World::new();
    let [area, body, other] = std::array::from_fn(|_| ecs.spawn_empty().id());
    let mut physics = RapierWorld2d::default();
    let encode = |world: &RapierWorld2d| {
        let ordinal = |e| {
            [area, body]
                .iter()
                .position(|&id| e == id)
                .map(|i| i as u64)
        };
        let mut out = nara_app::FixedBytes::new(&ordinal);
        world.encode_solver_state(&[area, body], &mut out);
        out.try_finish().unwrap()
    };
    let empty = encode(&physics);
    physics.areas.overlaps.update(
        [(area, other), (other, body)].into(),
        |a, b| (a, b),
        |_, _, _| {},
    );
    assert_eq!(empty, encode(&physics));
    physics
        .areas
        .overlaps
        .update([(area, body)].into(), |a, b| (a, b), |_, _, _| {});
    assert_ne!(empty, encode(&physics));
}
