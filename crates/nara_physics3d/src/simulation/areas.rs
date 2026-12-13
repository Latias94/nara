use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use bevy_ecs::{
    prelude::{Entity, Messages, Query, Res},
    system::SystemParam,
};
use nara_core::Vec3;
use nara_physics::{AreaOverlaps, AreaProperty, PhysicsDimension, submerged_fraction};
use nara_scene::WorldOriginOffset3d;
use rapier3d::{
    math::Pose,
    parry::query::intersection_test,
    prelude::{
        Collider, ColliderHandle, PhysicsWorld, QueryFilter, RigidBody, RigidBodyHandle,
        RigidBodySet, Vector,
    },
};

use rapier3d::parry::bounding_volume::Aabb;

use super::PhysicsWorld3d;
use crate::{
    PhysicsArea3d, PhysicsAreaEvent, PhysicsError, PointGravity3d, native_vector, scene_vector,
};

#[derive(SystemParam)]
pub(crate) struct AreaInputs<'w, 's> {
    areas: Query<'w, 's, (Entity, &'static PhysicsArea3d)>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
}

impl AreaInputs<'_, '_> {
    pub(super) fn origin_y(&self) -> f64 {
        self.origin
            .as_deref()
            .map_or(0.0, |origin| origin.accumulated_offset[1])
    }
}

#[derive(Default)]
pub(super) struct AreaState {
    overlaps: AreaOverlaps,
    applied: BTreeMap<Entity, BodyForces>,
    restore: Vec<(RigidBodyHandle, BodyForces)>,
    pub(super) moved_colliders: Vec<ColliderHandle>,
    pub(super) errors: BTreeMap<Entity, PhysicsError>,
}

pub(super) struct ActiveArea<'a> {
    entity: Entity,
    collider: ColliderHandle,
    settings: &'a PhysicsArea3d,
}

type BodyAreas<'a> = BTreeMap<Entity, (Aabb, ColliderHandle, Vec<&'a ActiveArea<'a>>)>;

impl PhysicsWorld3d {
    pub(super) fn active_areas<'a>(&mut self, inputs: &'a AreaInputs) -> Vec<ActiveArea<'a>> {
        self.areas.errors.clear();
        let mut areas = Vec::new();
        for (entity, settings) in &inputs.areas {
            if !settings.is_valid() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError::InvalidPhysicsArea);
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
                    .insert(entity, PhysicsError::AreaRequiresSensor);
                continue;
            };
            if settings.enabled {
                areas.push(ActiveArea {
                    entity,
                    collider: collider.handle,
                    settings,
                });
            }
        }
        areas.sort_unstable_by_key(|area| {
            (
                Reverse(area.settings.priority),
                self.entity_order(area.entity),
            )
        });
        areas
    }

    pub(super) fn apply_areas(
        &mut self,
        active: &[ActiveArea<'_>],
        origin_y: f64,
        messages: &mut Messages<PhysicsAreaEvent>,
    ) {
        if active.is_empty() {
            self.areas.moved_colliders.clear();
        } else {
            self.areas.refresh_query_bounds(&mut self.native);
        }
        let overlapping = self.sample_areas(active, messages);
        let mut applied = BTreeMap::new();
        for (entity, (bounds, collider, areas)) in overlapping {
            let entry = &self.bodies[&entity];
            let collider = &self.native.colliders[collider];
            let body = &self.native.bodies[entry.handle];
            let authored = BodyForces::read(body);
            let Some(effect) = resolve_effects(
                &self.native,
                body,
                collider,
                bounds,
                &areas,
                authored,
                origin_y,
            ) else {
                self.areas
                    .errors
                    .insert(entity, PhysicsError::InvalidAreaEffect);
                continue;
            };
            if effect != authored {
                let body = &mut self.native.bodies[entry.handle];
                if self.areas.applied.get(&entity) != Some(&effect) && body.is_sleeping() {
                    body.wake_up(true);
                }
                effect.write(body);
                self.areas.restore.push((entry.handle, authored));
                applied.insert(entity, effect);
            }
        }
        for entity in self
            .areas
            .applied
            .keys()
            .filter(|entity| !applied.contains_key(entity))
        {
            if let Some(entry) = self.bodies.get(entity) {
                let body = &mut self.native.bodies[entry.handle];
                if body.is_dynamic() && body.is_sleeping() {
                    body.wake_up(true);
                }
            }
        }
        self.areas.applied = applied;
    }

    pub(super) fn finish_areas(
        &mut self,
        active: &[ActiveArea<'_>],
        messages: &mut Messages<PhysicsAreaEvent>,
    ) {
        self.sample_areas(active, messages);
    }

    fn sample_areas<'a>(
        &mut self,
        areas: &'a [ActiveArea<'a>],
        messages: &mut Messages<PhysicsAreaEvent>,
    ) -> BodyAreas<'a> {
        let mut present = BTreeSet::new();
        let mut overlapping = BTreeMap::<_, (_, _, Vec<_>)>::new();
        let queries = self
            .native
            .query_pipeline_with_filter(QueryFilter::only_dynamic());
        for area in areas {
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
                present.insert((area.entity, body));
                overlapping
                    .entry(body)
                    .or_insert_with(|| (collider.shape().compute_aabb(&pose), handle, Vec::new()))
                    .2
                    .push(area);
            }
        }
        self.areas.overlaps.update(present, |area, body, entered| {
            messages.write(if entered {
                PhysicsAreaEvent::Entered {
                    dimension: PhysicsDimension::ThreeD,
                    area,
                    body,
                }
            } else {
                PhysicsAreaEvent::Exited {
                    dimension: PhysicsDimension::ThreeD,
                    area,
                    body,
                }
            });
        });
        overlapping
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

fn resolve_effects(
    native: &PhysicsWorld,
    body: &RigidBody,
    body_collider: &Collider,
    body_bounds: Aabb,
    areas: &[&ActiveArea<'_>],
    authored: BodyForces,
    origin_y: f64,
) -> Option<BodyForces> {
    let mut gravity = AreaProperty::default();
    let mut linear = AreaProperty::default();
    let mut angular = AreaProperty::default();
    let mut wind = Vec3::ZERO.as_dvec3();
    let mut submerged_density = 0.0;
    let mut linear_drag = 0.0;
    let mut angular_drag = 0.0;
    let center = scene_vector(body.center_of_mass()).as_dvec3();
    for area in areas {
        let settings = area.settings;
        let collider = &native.colliders[area.collider];
        if gravity.accepts(settings.gravity_mode)
            && (settings.gravity.is_some() || settings.point_gravity.is_some())
        {
            let mut acceleration = settings.gravity.unwrap_or_default().as_dvec3();
            if let Some(point) = settings.point_gravity {
                let pose = collider_pose(&native.bodies, collider);
                let rotation = crate::PhysicsPose3d::from_native(&pose).rotation.as_dquat();
                let radial_center = scene_vector(pose.translation).as_dvec3()
                    + rotation * point.center_offset.as_dvec3();
                let direction = radial_center - center;
                let distance = direction.length();
                if distance > 0.0 {
                    acceleration += direction / distance * point_acceleration(point, distance);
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
        wind += settings.wind_acceleration.as_dvec3();
        if let Some(fluid) = settings.buoyancy {
            let surface = fluid.surface_y.map_or_else(
                || {
                    collider
                        .shape()
                        .compute_aabb(&collider_pose(&native.bodies, collider))
                        .maxs
                        .y
                },
                |absolute_y| (f64::from(absolute_y) - origin_y) as f32,
            );
            let fraction = submerged_fraction(body_bounds.mins.y, body_bounds.maxs.y, surface);
            submerged_density += f64::from(fluid.fluid_density) * fraction;
            linear_drag += f64::from(fluid.linear_drag) * fraction;
            angular_drag += f64::from(fluid.angular_drag) * fraction;
        }
    }

    let baseline = scene_vector(native.gravity).as_dvec3() * f64::from(authored.gravity_scale);
    let resolved = gravity.resolve(baseline);
    let body_mass = f64::from(body.mass());
    let mut force =
        scene_vector(authored.force).as_dvec3() + (resolved.unwrap_or_default() + wind) * body_mass;
    if submerged_density > 0.0 {
        // Unit-density mass is the body's volume. Displaced fluid mass is independent of
        // the body's density, so bodies denser than the fluid can sink.
        let volume = f64::from(body_collider.shape().mass_properties(1.0).mass());
        force -= resolved.unwrap_or(baseline) * (volume * submerged_density);
    }
    let effect = BodyForces {
        gravity_scale: if resolved.is_some() {
            0.0
        } else {
            authored.gravity_scale
        },
        linear_damping: damping(linear, authored.linear_damping, linear_drag),
        angular_damping: damping(angular, authored.angular_damping, angular_drag),
        force: native_vector(force.as_vec3()),
    };
    (effect.force.is_finite()
        && effect.linear_damping.is_finite()
        && effect.angular_damping.is_finite())
    .then_some(effect)
}

fn damping(property: AreaProperty<f64>, authored: f32, drag: f64) -> f32 {
    match property.resolve(f64::from(authored)) {
        None if drag == 0.0 => authored,
        effective => (effective.unwrap_or(f64::from(authored)) + drag) as f32,
    }
}

fn point_acceleration(point: PointGravity3d, distance: f64) -> f64 {
    let strength = f64::from(point.strength);
    if point.unit_distance == 0.0 {
        strength
    } else {
        let ratio = f64::from(point.unit_distance) / distance.max(f64::from(point.min_distance));
        strength * ratio * ratio
    }
}
