use std::{cmp::Reverse, collections::BTreeMap};

use bevy_ecs::prelude::{Entity, Messages, Query};
use nara_core::Vec2;
use nara_physics::{AreaOverlaps, AreaProperty, submerged_fraction};
use rapier2d::prelude::{
    Collider, ColliderHandle, PhysicsWorld, RigidBody, RigidBodyHandle, Vector,
};

use super::PhysicsWorld2d;
use crate::{
    PhysicsArea2d, PhysicsAreaEvent2d, PhysicsError, PointGravity2d, native_vector, scene_vector,
};

pub(super) type AreaInputs<'w, 's> = Query<'w, 's, (Entity, &'static PhysicsArea2d)>;

#[derive(Default)]
pub(super) struct AreaState {
    overlaps: AreaOverlaps,
    applied: BTreeMap<Entity, BodyForces>,
    restore: Vec<(RigidBodyHandle, BodyForces)>,
    pub(super) errors: BTreeMap<Entity, PhysicsError>,
}

pub(super) struct ActiveArea<'a> {
    entity: Entity,
    collider: ColliderHandle,
    settings: &'a PhysicsArea2d,
}

type BodyAreas<'a> = BTreeMap<Entity, (ColliderHandle, Vec<&'a ActiveArea<'a>>)>;

impl PhysicsWorld2d {
    pub(super) fn active_areas<'a>(&mut self, inputs: &'a AreaInputs) -> Vec<ActiveArea<'a>> {
        self.areas.errors.clear();
        let mut areas = Vec::new();
        for (entity, settings) in inputs.iter() {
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
                area.entity.index_u32(),
                area.entity,
            )
        });
        areas
    }

    pub(super) fn apply_areas(
        &mut self,
        active: &[ActiveArea<'_>],
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) {
        let overlapping = self.sample_areas(active, messages);
        let mut applied = BTreeMap::new();
        for (entity, (collider, areas)) in overlapping {
            let entry = &self.bodies[&entity];
            let collider = &self.native.colliders[collider];
            let body = &mut self.native.bodies[entry.handle];
            let authored = BodyForces::read(body);
            let Some(effect) = resolve_effects(
                &self.native.colliders,
                self.native.gravity,
                body,
                collider,
                &areas,
                authored,
            ) else {
                self.areas
                    .errors
                    .insert(entity, PhysicsError::InvalidAreaEffect);
                continue;
            };
            if effect != authored {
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
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) {
        self.sample_areas(active, messages);
    }

    fn sample_areas<'a>(
        &mut self,
        areas: &'a [ActiveArea<'a>],
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) -> BodyAreas<'a> {
        let mut present = std::collections::BTreeSet::new();
        let mut overlapping = BTreeMap::<_, (_, Vec<_>)>::new();
        for area in areas {
            if !self
                .native
                .colliders
                .get(area.collider)
                .is_some_and(Collider::is_enabled)
            {
                continue;
            }
            for (a, b, intersects) in self
                .native
                .narrow_phase
                .intersection_pairs_with(area.collider)
            {
                if !intersects {
                    continue;
                }
                let other = if a == area.collider { b } else { a };
                let Some(collider) = self
                    .native
                    .colliders
                    .get(other)
                    .filter(|co| co.is_enabled())
                else {
                    continue;
                };
                if collider.collision_groups().memberships.bits() & area.settings.affected_layers.0
                    == 0
                    || !collider
                        .parent()
                        .and_then(|handle| self.native.bodies.get(handle))
                        .is_some_and(|body| body.is_dynamic() && body.is_enabled())
                {
                    continue;
                }
                let body = Entity::from_bits(collider.user_data as u64);
                present.insert((area.entity, body));
                overlapping
                    .entry(body)
                    .or_insert_with(|| (other, Vec::new()))
                    .1
                    .push(area);
            }
        }
        self.areas.overlaps.update(present, |area, body, entered| {
            messages.write(if entered {
                PhysicsAreaEvent2d::Entered { area, body }
            } else {
                PhysicsAreaEvent2d::Exited { area, body }
            });
        });
        overlapping
    }
}

impl AreaState {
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
    colliders: &rapier2d::prelude::ColliderSet,
    world_gravity: Vector,
    body: &RigidBody,
    body_collider: &Collider,
    areas: &[&ActiveArea<'_>],
    authored: BodyForces,
) -> Option<BodyForces> {
    let mut gravity = AreaProperty::default();
    let mut linear = AreaProperty::default();
    let mut angular = AreaProperty::default();
    let mut wind = Vec2::ZERO.as_dvec2();
    let mut submerged_density = 0.0;
    let mut linear_drag = 0.0;
    let mut angular_drag = 0.0;
    let body_bounds = body_collider.compute_aabb();
    let center = scene_vector(body.center_of_mass()).as_dvec2();
    for area in areas {
        let settings = area.settings;
        let collider = &colliders[area.collider];
        if gravity.accepts(settings.gravity_mode)
            && (settings.gravity.is_some() || settings.point_gravity.is_some())
        {
            let mut acceleration = settings.gravity.unwrap_or_default().as_dvec2();
            if let Some(point) = settings.point_gravity {
                // Transform position and offset separately so subtraction stays representable.
                let pose = collider.position();
                let radial_center = scene_vector(pose.translation).as_dvec2()
                    + scene_vector(pose.rotation * native_vector(point.center_offset)).as_dvec2();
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
        wind += settings.wind_acceleration.as_dvec2();
        if let Some(fluid) = settings.buoyancy {
            let surface = fluid
                .surface_y
                .unwrap_or_else(|| collider.compute_aabb().maxs.y);
            let fraction = submerged_fraction(body_bounds.mins.y, body_bounds.maxs.y, surface);
            submerged_density += f64::from(fluid.fluid_density) * fraction;
            linear_drag += f64::from(fluid.linear_drag) * fraction;
            angular_drag += f64::from(fluid.angular_drag) * fraction;
        }
    }

    let baseline = scene_vector(world_gravity).as_dvec2() * f64::from(authored.gravity_scale);
    let resolved = gravity.resolve(baseline);
    let body_mass = f64::from(body.mass());
    let mut force =
        scene_vector(authored.force).as_dvec2() + (resolved.unwrap_or_default() + wind) * body_mass;
    if submerged_density > 0.0 {
        // Unit-density mass is the body's area per unit depth. Displaced fluid mass is independent of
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
        force: native_vector(force.as_vec2()),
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

fn point_acceleration(point: PointGravity2d, distance: f64) -> f64 {
    let strength = f64::from(point.strength);
    if point.unit_distance == 0.0 {
        strength
    } else {
        let ratio = f64::from(point.unit_distance) / distance.max(f64::from(point.min_distance));
        strength * ratio * ratio
    }
}
