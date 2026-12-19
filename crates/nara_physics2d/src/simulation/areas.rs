use std::{cmp::Reverse, collections::BTreeMap};

use nara_core::Vec2;
use nara_ecs::{Entity, Messages, Query};
use nara_physics::{
    AreaOverlaps, AreaProperty, FluidEffects, point_acceleration, submerged_fraction,
};
use rapier2d::{
    math::Pose,
    parry::query::intersection_test,
    prelude::{
        Collider, ColliderHandle, PhysicsWorld, QueryFilter, RigidBody, RigidBodyHandle,
        RigidBodySet, Vector,
    },
};

use rapier2d::parry::bounding_volume::Aabb;

use super::{BodyOrder, PhysicsWorld2d};
use crate::{PhysicsArea2d, PhysicsAreaEvent2d, PhysicsError2d, native_vector, scene_vector};

pub(super) type AreaInputs<'w, 's> = Query<'w, 's, (Entity, &'static PhysicsArea2d)>;

#[derive(Default, Clone)]
pub(super) struct AreaState {
    overlaps: AreaOverlaps,
    applied: Vec<(Entity, BodyForces)>,
    restore: Vec<(RigidBodyHandle, BodyForces)>,
    pub(super) moved_colliders: Vec<ColliderHandle>,
    pub(super) errors: BTreeMap<Entity, PhysicsError2d>,
}

pub(super) struct ActiveArea {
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
    pub(super) active: Vec<ActiveArea>,
    hits: Vec<AreaHit>,
    applied: Vec<(Entity, BodyForces)>,
    exited: Vec<(BodyOrder, Entity)>,
}

impl PhysicsWorld2d {
    pub(super) fn active_areas(&mut self, inputs: &AreaInputs, areas: &mut Vec<ActiveArea>) {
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
            )
        });
    }

    pub(super) fn apply_areas(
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

    pub(super) fn finish_areas(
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
        let order = |entity| super::entity_order(entries, retired, entity);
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

    pub(super) fn restore_authored(&mut self, native: &mut PhysicsWorld) {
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
    let mut gravity = AreaProperty::default();
    let mut linear = AreaProperty::default();
    let mut angular = AreaProperty::default();
    let mut wind = Vec2::ZERO.as_dvec2();
    let mut fluid_effects = FluidEffects::default();
    let center = scene_vector(body.center_of_mass()).as_dvec2();
    for area in areas {
        let settings = area.settings;
        let collider = &native.colliders[area.collider];
        if gravity.accepts(settings.gravity_mode)
            && (settings.gravity.is_some() || settings.point_gravity.is_some())
        {
            let mut acceleration = settings.gravity.unwrap_or_default().as_dvec2();
            if let Some(point) = settings.point_gravity {
                let pose = collider_pose(&native.bodies, collider);
                let right = scene_vector(pose.rotation * Vector::X).as_dvec2();
                let offset = point.center_offset.as_dvec2();
                let radial_center = scene_vector(pose.translation).as_dvec2()
                    + right * offset.x
                    + right.perp() * offset.y;
                let direction = radial_center - center;
                let distance = direction.length();
                if distance > 0.0 {
                    acceleration += direction / distance
                        * point_acceleration(
                            point.strength,
                            point.unit_distance,
                            point.min_distance,
                            distance,
                        );
                }
            }
            gravity.contribute(settings.gravity_mode, acceleration);
        }
        if let Some(damping) = settings.linear_damping {
            linear.contribute(settings.linear_damping_mode, f64::from(damping));
        }
        if let Some(damping) = settings.angular_damping {
            angular.contribute(settings.angular_damping_mode, f64::from(damping));
        }
        wind += settings.wind_acceleration.as_dvec2();
        if let Some(fluid) = settings.buoyancy {
            let surface = fluid.surface_y.unwrap_or_else(|| {
                collider
                    .shape()
                    .compute_aabb(&collider_pose(&native.bodies, collider))
                    .maxs
                    .y
            });
            let fraction = submerged_fraction(body_bounds.mins.y, body_bounds.maxs.y, surface);
            fluid_effects.contribute(
                fraction,
                fluid.fluid_density,
                fluid.linear_drag,
                fluid.angular_drag,
            );
        }
    }

    let baseline = scene_vector(native.gravity).as_dvec2() * f64::from(authored.gravity_scale);
    let resolved = gravity.resolve(baseline);
    let body_mass = f64::from(body.mass());
    let force =
        scene_vector(authored.force).as_dvec2() + (resolved.unwrap_or_default() + wind) * body_mass;
    // Unit-density mass measures displaced area or volume independently of body density.
    let force = fluid_effects.apply_buoyancy(force, resolved.unwrap_or(baseline), || {
        f64::from(body_collider.shape().mass_properties(1.0).mass())
    });
    let [linear_damping, angular_damping] = fluid_effects.resolve_damping(
        linear,
        angular,
        [authored.linear_damping, authored.angular_damping],
    );
    let effect = BodyForces {
        gravity_scale: if resolved.is_some() {
            0.0
        } else {
            authored.gravity_scale
        },
        linear_damping,
        angular_damping,
        force: native_vector(force.as_vec2()),
    };
    (effect.force.is_finite()
        && effect.linear_damping.is_finite()
        && effect.angular_damping.is_finite())
    .then_some(effect)
}

impl AreaState {
    pub(super) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        let mut overlaps: Vec<_> = self
            .overlaps
            .pairs()
            .map(|(a, b)| (out.order(a), out.order(b)))
            .collect();
        overlaps.sort_unstable();
        out.len_prefix(overlaps.len());
        for (a, b) in overlaps {
            out.u64(a);
            out.u64(b);
        }
        let mut applied: Vec<_> = self.applied.iter().collect();
        applied.sort_unstable_by_key(|entry| out.order(entry.0));
        out.len_prefix(applied.len());
        for &(e, v) in applied {
            out.entity(e);
            out.floats([v.gravity_scale, v.linear_damping, v.angular_damping]);
            out.floats(v.force.to_array());
        }
    }
}
