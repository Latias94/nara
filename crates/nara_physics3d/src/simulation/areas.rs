#[cfg(feature = "rapier")]
use std::cmp::Reverse;

use nara_core::Vec3;
#[cfg(feature = "rapier")]
use nara_ecs::Messages;
use nara_ecs::{Entity, Query, Res, SystemParam};
#[cfg(feature = "rapier")]
use nara_physics::AreaOverlaps;
use nara_physics::{AreaProperty, FluidEffects, point_acceleration, submerged_fraction};
#[cfg(feature = "rapier")]
use nara_scene::EntityOrderKey;
use nara_scene::WorldOriginOffset3d;
#[cfg(feature = "rapier")]
use rapier3d::{
    math::Pose,
    parry::{bounding_volume::Aabb, query::intersection_test},
    prelude::{
        Collider, ColliderHandle, PhysicsWorld, QueryFilter, RigidBody, RigidBodyHandle,
        RigidBodySet,
    },
};
use std::collections::BTreeMap;

use crate::PhysicsArea3d;
#[cfg(feature = "rapier")]
use crate::{
    PhysicsAreaEvent3d, PhysicsError3d,
    backend::rapier::{RapierWorld3d, entity_order},
    native_vector, scene_vector,
};

#[derive(SystemParam)]
pub(crate) struct AreaInputs<'w, 's> {
    pub(crate) areas: Query<'w, 's, (Entity, &'static PhysicsArea3d)>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
}

impl AreaInputs<'_, '_> {
    pub(crate) fn origin_y(&self) -> f64 {
        self.origin
            .as_deref()
            .map_or(0.0, |origin| origin.accumulated_offset[1])
    }
}

#[cfg(feature = "rapier")]
#[derive(Default, Clone)]
pub(crate) struct AreaState {
    overlaps: AreaOverlaps,
    effects: AreaEffectTracker,
    restore: Vec<(RigidBodyHandle, BodyForces)>,
    pub(crate) moved_colliders: Vec<ColliderHandle>,
    pub(crate) errors: BTreeMap<Entity, PhysicsError3d>,
}

#[cfg(feature = "rapier")]
pub(crate) struct ActiveArea<'a> {
    entity: Entity,
    collider: ColliderHandle,
    settings: &'a PhysicsArea3d,
}

#[cfg(feature = "rapier")]
type BodyAreas<'a> =
    BTreeMap<(EntityOrderKey, Entity), (Aabb, ColliderHandle, Vec<&'a ActiveArea<'a>>)>;

#[cfg(feature = "rapier")]
impl RapierWorld3d {
    pub(crate) fn active_areas<'a>(&mut self, inputs: &'a AreaInputs) -> Vec<ActiveArea<'a>> {
        self.areas.errors.clear();
        let mut areas = Vec::new();
        for (entity, settings) in &inputs.areas {
            if !settings.is_valid() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidPhysicsArea);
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
                    .insert(entity, PhysicsError3d::AreaRequiresSensor);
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

    pub(crate) fn apply_areas(
        &mut self,
        active: &[ActiveArea<'_>],
        origin_y: f64,
        messages: &mut Messages<PhysicsAreaEvent3d>,
    ) {
        if active.is_empty() {
            self.areas.moved_colliders.clear();
        } else {
            self.areas.refresh_query_bounds(&mut self.native);
        }
        let mut overlapping = BodyAreas::new();
        self.sample_areas(active, messages, Some(&mut overlapping));

        for ((_, entity), (bounds, collider, areas)) in overlapping {
            let entry = &self.bodies[&entity];
            let collider = &self.native.colliders[collider];
            let body = &self.native.bodies[entry.handle];
            let authored = BodyForces::read(body);
            let resolver = AreaEffectResolver {
                center: scene_vector(body.center_of_mass()),
                bounds: [bounds.mins.y, bounds.maxs.y],
                gravity: scene_vector(self.native.gravity),
                mass: body.mass(),
                origin_y,
                authored,
            };
            let samples = areas.iter().map(|area| {
                let c = &self.native.colliders[area.collider];
                let pose = collider_pose(&self.native.bodies, c);
                (
                    area.settings,
                    crate::PhysicsPose3d::from_native(&pose),
                    c.shape().compute_aabb(&pose).maxs.y,
                )
            });
            let Some(effect) =
                resolver.resolve(samples, || collider.shape().mass_properties(1.0).mass())
            else {
                self.areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidAreaEffect);
                continue;
            };
            if effect != authored {
                let body = &mut self.native.bodies[entry.handle];
                if self.areas.effects.record(entity, effect) && body.is_sleeping() {
                    body.wake_up(true);
                }
                effect.write(body);
                self.areas.restore.push((entry.handle, authored));
            }
        }
        for entity in self
            .areas
            .effects
            .finish(|e| self.bodies.get(&e).map(|b| b.order))
        {
            if let Some(entry) = self.bodies.get(&entity) {
                let body = &mut self.native.bodies[entry.handle];
                if body.is_dynamic() && body.is_sleeping() {
                    body.wake_up(true);
                }
            }
        }
    }

    pub(crate) fn finish_areas(
        &mut self,
        active: &[ActiveArea<'_>],
        messages: &mut Messages<PhysicsAreaEvent3d>,
    ) {
        self.sample_areas(active, messages, None);
    }

    fn sample_areas<'a>(
        &mut self,
        areas: &'a [ActiveArea<'a>],
        messages: &mut Messages<PhysicsAreaEvent3d>,
        mut forces: Option<&mut BodyAreas<'a>>,
    ) {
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
                self.areas.overlaps.sample(area.entity, body);
                if let Some(overlapping) = forces.as_deref_mut() {
                    overlapping
                        .entry((self.entity_order(body), body))
                        .or_insert_with(|| {
                            (collider.shape().compute_aabb(&pose), handle, Vec::new())
                        })
                        .2
                        .push(area);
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
                    PhysicsAreaEvent3d::Entered { area, body }
                } else {
                    PhysicsAreaEvent3d::Exited { area, body }
                });
            },
        );
    }
}

// Before Rapier consumes the edits, the parent pose and local collider offset are current.
#[cfg(feature = "rapier")]
fn collider_pose(bodies: &RigidBodySet, collider: &Collider) -> Pose {
    match (collider.parent(), collider.position_wrt_parent()) {
        (Some(parent), Some(local)) => *bodies[parent].position() * *local,
        _ => *collider.position(),
    }
}

#[cfg(feature = "rapier")]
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
pub(crate) struct BodyForces {
    pub(crate) gravity_scale: f32,
    pub(crate) linear_damping: f32,
    pub(crate) angular_damping: f32,
    pub(crate) force: Vec3,
}

#[derive(Clone, Default)]
pub(crate) struct AreaEffectTracker {
    pub(crate) applied: BTreeMap<Entity, BodyForces>,
    next: BTreeMap<Entity, BodyForces>,
}
impl AreaEffectTracker {
    pub(crate) fn record(&mut self, e: Entity, effect: BodyForces) -> bool {
        self.next.insert(e, effect);
        self.applied.get(&e) != Some(&effect)
    }
    pub(crate) fn finish<K: Ord>(&mut self, order: impl Fn(Entity) -> K) -> Vec<Entity> {
        let mut exits: Vec<_> = self
            .applied
            .keys()
            .copied()
            .filter(|e| !self.next.contains_key(e))
            .collect();
        exits.sort_unstable_by_key(|&e| (order(e), e));
        self.applied.clear();
        std::mem::swap(&mut self.applied, &mut self.next);
        exits
    }
    pub(crate) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        let mut effects: Vec<_> = self
            .applied
            .iter()
            .filter(|(e, _)| out.order(**e) != u64::MAX)
            .collect();
        effects.sort_unstable_by_key(|&(&e, _)| out.order(e));
        out.len_prefix(effects.len());
        for (&e, v) in effects {
            out.entity(e);
            out.floats([v.gravity_scale, v.linear_damping, v.angular_damping]);
            out.floats(v.force.to_array());
        }
    }
}

#[cfg(feature = "rapier")]
impl BodyForces {
    fn read(body: &RigidBody) -> Self {
        Self {
            gravity_scale: body.gravity_scale(),
            linear_damping: body.linear_damping(),
            angular_damping: body.angular_damping(),
            force: scene_vector(body.user_force()),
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
        if body.user_force() != native_vector(self.force) {
            body.reset_forces(false);
            body.add_force(native_vector(self.force), false);
        }
    }
}

pub(crate) struct AreaEffectResolver {
    pub(crate) center: Vec3,
    pub(crate) bounds: [f32; 2],
    pub(crate) gravity: Vec3,
    pub(crate) mass: f32,
    pub(crate) origin_y: f64,
    pub(crate) authored: BodyForces,
}
impl AreaEffectResolver {
    pub(crate) fn resolve<'a>(
        &self,
        areas: impl Iterator<Item = (&'a PhysicsArea3d, crate::PhysicsPose3d, f32)>,
        unit_mass: impl FnOnce() -> f32,
    ) -> Option<BodyForces> {
        let authored = self.authored;
        let mut gravity = AreaProperty::default();
        let mut linear = AreaProperty::default();
        let mut angular = AreaProperty::default();
        let mut wind = Vec3::ZERO.as_dvec3();
        let mut fluid_effects = FluidEffects::default();
        let center = self.center.as_dvec3();
        for (settings, pose, top) in areas {
            if gravity.accepts(settings.gravity_mode)
                && (settings.gravity.is_some() || settings.point_gravity.is_some())
            {
                let mut acceleration = settings.gravity.unwrap_or_default().as_dvec3();
                if let Some(point) = settings.point_gravity {
                    let radial_center = pose.translation.as_dvec3()
                        + pose.rotation.as_dquat() * point.center_offset.as_dvec3();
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
            wind += settings.wind_acceleration.as_dvec3();
            if let Some(fluid) = settings.buoyancy {
                let surface = fluid
                    .surface_y
                    .map_or(top, |y| (f64::from(y) - self.origin_y) as f32);
                let fraction = submerged_fraction(self.bounds[0], self.bounds[1], surface);
                fluid_effects.contribute(
                    fraction,
                    fluid.fluid_density,
                    fluid.linear_drag,
                    fluid.angular_drag,
                );
            }
        }

        let baseline = self.gravity.as_dvec3() * f64::from(authored.gravity_scale);
        let resolved = gravity.resolve(baseline);
        let body_mass = f64::from(self.mass);
        let force = (resolved.unwrap_or_default() + wind) * body_mass;
        // Unit-density mass measures displaced area or volume independently of body density.
        let force = fluid_effects.apply_buoyancy(force, resolved.unwrap_or(baseline), || {
            f64::from(unit_mass())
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
            force: authored.force + force.as_vec3(),
        };
        (effect.force.is_finite()
            && effect.linear_damping.is_finite()
            && effect.angular_damping.is_finite())
        .then_some(effect)
    }
}

#[cfg(feature = "rapier")]
impl AreaState {
    pub(crate) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        self.overlaps.encode_tracked(out);
        self.effects.encode(out);
    }
}

#[test]
fn finite_authored_and_area_forces_must_also_have_a_finite_sum() {
    let resolver = AreaEffectResolver {
        center: Vec3::ZERO,
        bounds: [-1., 1.],
        gravity: Vec3::ZERO,
        mass: 1.,
        origin_y: 0.,
        authored: BodyForces {
            gravity_scale: 1.,
            linear_damping: 0.,
            angular_damping: 0.,
            force: Vec3::X * f32::MAX,
        },
    };
    let area = PhysicsArea3d {
        wind_acceleration: Vec3::X * f32::MAX,
        ..Default::default()
    };
    assert!(
        resolver
            .resolve(
                std::iter::once((&area, crate::PhysicsPose3d::IDENTITY, 1.)),
                || 1.
            )
            .is_none()
    );
}

#[cfg(feature = "rapier")]
#[test]
fn rapier_checkpoint_ignores_untracked_area_endpoints() {
    let mut ecs = nara_ecs::World::new();
    let [area, body, other] = std::array::from_fn(|_| ecs.spawn_empty().id());
    let mut physics = RapierWorld3d::default();
    let encode = |world: &RapierWorld3d| {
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
