use std::f64::consts::FRAC_PI_2;

use nara_core::{Mat3, Quat, Vec3};
use nara_ecs::{
    DetectChangesMut, Entity, EntityHashMap, Query, SystemParam, With, Without,
    bevy_ecs::{self, query::QueryData},
};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{ChildOf, Transform},
};
#[cfg(feature = "rapier")]
use rapier3d::prelude::{ColliderHandle, PhysicsWorld};

use super::{RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d};
use crate::{CollisionGroups3d, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, RayHit3d};

mod suspension;

const MIN_SUPPORT_DOT: f32 = 0.2;
const MIN_SLIP_SPEED: f64 = 1.0;

#[derive(Clone, Copy)]
pub(crate) struct VehicleBodySnapshot {
    pub(crate) pose: PhysicsPose3d,
    pub(crate) is_dynamic: bool,
    pub(crate) is_sleeping: bool,
    pub(crate) center_of_mass: Vec3,
    pub(crate) linear_velocity: Vec3,
    pub(crate) angular_velocity: Vec3,
    pub(crate) effective_inv_mass: Vec3,
    pub(crate) effective_world_inv_inertia: Mat3,
    pub(crate) user_force: Vec3,
    pub(crate) user_torque: Vec3,
    pub(crate) gravity_scale: f32,
}

impl VehicleBodySnapshot {
    fn velocity_at_point(&self, point: Vec3) -> Vec3 {
        self.linear_velocity + self.angular_velocity.cross(point - self.center_of_mass)
    }

    fn inverse_mass_at_point(&self, point: Vec3, axis: Vec3) -> f32 {
        if !self.is_dynamic {
            return 0.0;
        }
        let torque = (point - self.center_of_mass).cross(axis);
        axis.dot(self.effective_inv_mass * axis)
            + torque.dot(self.effective_world_inv_inertia * torque)
    }
}

pub(crate) trait VehiclePhysicsBackend {
    fn vehicle_entity_order(&self, entity: Entity) -> EntityOrderKey;
    fn vehicle_gravity(&self) -> Vec3;
    fn vehicle_supports_mut(&mut self) -> &mut EntityHashMap<Support>;
    fn dynamic_chassis_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot>;
    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot>;
    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3;
    fn vehicle_cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d>;
    fn vehicle_cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d>;
    fn wake_dynamic_body(&mut self, entity: Entity);
    fn apply_vehicle_wrench(
        &mut self,
        entity: Entity,
        force: Vec3,
        torque: Vec3,
    ) -> Option<(Vec3, Vec3)>;
    fn restore_vehicle_wrench(
        &mut self,
        entity: Entity,
        original_force: Vec3,
        original_torque: Vec3,
    );
}

#[derive(SystemParam)]
pub(crate) struct VehicleInputs<'w, 's> {
    pub(crate) chassis: Query<
        'w,
        's,
        (
            &'static RaycastVehicle3d,
            Option<&'static VehicleInput3d>,
            Option<&'static crate::CollisionGroups3d>,
        ),
    >,
    pub(crate) wheels: Query<'w, 's, WheelInput>,
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct WheelInput {
    pub(crate) entity: Entity,
    pub(crate) identity: Option<&'static EntityIdentity>,
    pub(crate) parent: Option<&'static ChildOf>,
    pub(crate) settings: &'static VehicleWheel3d,
    pub(crate) state: &'static mut VehicleWheelState3d,
}

#[derive(Default)]
pub(crate) struct VehicleStep {
    wheels: Vec<WheelStep>,
    pending_states: Vec<(Entity, VehicleWheelState3d)>,
    suspension: suspension::Solver,
    wake: Vec<Entity>,
    forces: Vec<ContactForce>,
    saved: Vec<(Entity, Wrench)>,
}

impl VehicleStep {
    pub(crate) fn collect<W: VehiclePhysicsBackend>(
        &mut self,
        physics: &mut W,
        inputs: &mut VehicleInputs,
    ) -> bool {
        self.pending_states.clear();
        self.wheels.clear();
        self.wake.clear();
        for wheel in &inputs.wheels {
            let parent = wheel.parent.map(ChildOf::parent).filter(|&entity| {
                inputs
                    .chassis
                    .get(entity)
                    .is_ok_and(|(vehicle, _, _)| vehicle.enabled && vehicle.is_valid())
                    && physics.dynamic_chassis_snapshot(entity).is_some()
            });
            if let Some(chassis) = parent
                && wheel.settings.is_valid()
            {
                let chassis_key = physics.vehicle_entity_order(chassis);
                let support = physics.vehicle_supports_mut().remove(&wheel.entity);
                self.wheels.push(WheelStep {
                    entity: wheel.entity,
                    chassis,
                    chassis_key,
                    wheel_key: EntityOrderKey::new(wheel.entity, wheel.identity),
                    settings: *wheel.settings,
                    state: VehicleWheelState3d {
                        active: true,
                        spin_angle: finite_or_zero(wheel.state.spin_angle),
                        angular_speed: finite_or_zero(wheel.state.angular_speed),
                        ..Default::default()
                    },
                    patch: None,
                    support,
                });
            } else {
                self.pending_states
                    .push((wheel.entity, VehicleWheelState3d::default()));
            }
        }
        self.wheels.sort_unstable_by_key(|wheel| {
            (
                (wheel.chassis_key, wheel.chassis),
                wheel.settings.axle,
                (wheel.wheel_key, wheel.entity),
            )
        });
        for (_, support) in physics.vehicle_supports_mut().drain() {
            if support.ground.is_some() {
                support.queue_wake(&mut self.wake);
            }
        }
        !self.wheels.is_empty() || !self.wake.is_empty()
    }

    pub(crate) fn apply<W: VehiclePhysicsBackend>(
        &mut self,
        physics: &mut W,
        inputs: &mut VehicleInputs,
        dt: f32,
    ) {
        self.forces.clear();
        for wheels in self.wheels.chunk_by_mut(|a, b| a.chassis == b.chassis) {
            if let Some(chassis) = ChassisStep::new(physics, inputs, wheels, dt) {
                for wheel in wheels {
                    chassis.sample(physics, wheel);
                }
            }
        }
        self.suspension.solve(&mut self.wheels, dt);
        for wheels in self.wheels.chunk_by_mut(|a, b| a.chassis == b.chassis) {
            let Some(chassis) = ChassisStep::new(physics, inputs, wheels, dt) else {
                continue;
            };
            if chassis.anti_roll_stiffness > 0.0 {
                for axle in wheels.chunk_by_mut(|a, b| a.settings.axle == b.settings.axle) {
                    balance_axle(axle, chassis.anti_roll_stiffness);
                }
            }
            let loaded = wheels
                .iter()
                .filter(|wheel| wheel.state.normal_load > 0.0)
                .count();
            // Distribute the low-speed damping budget over the simultaneous tire contacts.
            let stop_share = 0.5 / loaded.max(1) as f64;
            for wheel in wheels {
                let support = Support::from_wheel(&chassis, wheel);
                let previous = wheel.support;
                let changed = previous.is_some_and(|old| support.differs_from(old));
                if changed || previous.is_none() && support.ground.is_some() {
                    support.queue_wake(&mut self.wake);
                    if let Some(old) = previous
                        && (old.chassis != support.chassis || old.ground != support.ground)
                    {
                        old.queue_wake(&mut self.wake);
                    }
                }
                // While parked, compare gradual changes against the last solved support.
                let support = if chassis.body.is_sleeping && !changed {
                    previous.unwrap_or(support)
                } else {
                    support
                };
                wheel.support = Some(support);
                chassis.queue_forces(physics, wheel, stop_share, &mut self.forces);
                self.pending_states.push((wheel.entity, wheel.state));
            }
        }
        physics.vehicle_supports_mut().extend(
            self.wheels
                .iter()
                .filter_map(|wheel| wheel.support.map(|support| (wheel.entity, support))),
        );
        self.wake
            .sort_unstable_by_key(|&entity| (physics.vehicle_entity_order(entity), entity));
        self.wake.dedup();
        for &entity in &self.wake {
            physics.wake_dynamic_body(entity);
        }
        self.apply_forces(physics);
    }

    pub(crate) fn publish(&mut self, inputs: &mut VehicleInputs) {
        for (entity, state) in self.pending_states.drain(..) {
            if let Ok(mut input) = inputs.wheels.get_mut(entity) {
                input.state.set_if_neq(state);
            }
        }
    }

    fn apply_forces<W: VehiclePhysicsBackend>(&mut self, physics: &mut W) {
        self.forces.sort_unstable_by_key(|force| {
            (
                physics.vehicle_entity_order(force.body),
                force.body,
                force.order,
            )
        });
        for forces in self.forces.chunk_by(|a, b| a.body == b.body) {
            let entity = forces[0].body;
            let Some(snapshot) = physics.body_snapshot(entity) else {
                continue;
            };
            let center = snapshot.center_of_mass;
            let total = forces.iter().fold(Wrench::default(), |sum, force| Wrench {
                force: sum.force + force.force,
                torque: sum.torque + (force.point - center).cross(force.force),
            });
            if total.force == Vec3::ZERO && total.torque == Vec3::ZERO {
                continue;
            }
            if let Some((original_force, original_torque)) =
                physics.apply_vehicle_wrench(entity, total.force, total.torque)
            {
                self.saved.push((
                    entity,
                    Wrench {
                        force: original_force,
                        torque: original_torque,
                    },
                ));
            }
        }
    }

    pub(crate) fn restore<W: VehiclePhysicsBackend>(&mut self, physics: &mut W) {
        for (entity, original) in self.saved.drain(..) {
            physics.restore_vehicle_wrench(entity, original.force, original.torque);
        }
    }
}

/// Publish synchronized collider poses to the ray query before the fixed integration begins.
/// Rapier considers these same BVH edits in its upcoming collision pass.
#[cfg(feature = "rapier")]
pub(crate) fn refresh_vehicle_queries(
    native: &mut PhysicsWorld,
    changed: impl IntoIterator<Item = ColliderHandle>,
) {
    for handle in changed {
        let Some(collider) = native
            .colliders
            .get(handle)
            .filter(|collider| collider.is_enabled())
        else {
            continue;
        };
        let pose = collider
            .parent()
            .zip(collider.position_wrt_parent())
            .map_or(*collider.position(), |(body, local)| {
                *native.bodies[body].position() * *local
            });
        let bounds = collider.shape().compute_aabb(&pose);
        if !bounds.mins.is_finite() || !bounds.maxs.is_finite() {
            continue;
        }
        if pose != *collider.position() {
            native.colliders[handle].set_position(pose);
        }
        native
            .broad_phase
            .set_aabb(&native.integration_parameters, handle, bounds);
    }
}

struct WheelStep {
    entity: Entity,
    chassis: Entity,
    chassis_key: EntityOrderKey,
    wheel_key: EntityOrderKey,
    settings: VehicleWheel3d,
    state: VehicleWheelState3d,
    patch: Option<ContactPatch>,
    support: Option<Support>,
}

struct ContactPatch {
    ground: Option<Entity>,
    ground_velocity: Vec3,
    suspension: Option<suspension::Contact>,
    forward: Vec3,
    side: Vec3,
    forward_speed: f64,
    side_speed: f64,
}

#[derive(Clone, Copy)]
pub(crate) struct Support {
    pub(crate) chassis: Entity,
    pub(crate) ground: Option<Entity>,
    pub(crate) ground_velocity: Vec3,
    pub(crate) normal: Vec3,
    pub(crate) length: f32,
    pub(crate) normal_load: f32,
    pub(crate) input: VehicleInput3d,
}

impl Support {
    fn from_wheel(chassis: &ChassisStep, wheel: &WheelStep) -> Self {
        Self {
            chassis: chassis.entity,
            ground: wheel.patch.as_ref().and_then(|patch| patch.ground),
            ground_velocity: wheel
                .patch
                .as_ref()
                .map_or(Vec3::ZERO, |patch| patch.ground_velocity),
            normal: wheel.state.contact.map_or(Vec3::ZERO, |hit| hit.normal),
            length: wheel.state.suspension_length,
            normal_load: wheel.state.normal_load,
            input: chassis.input,
        }
    }

    fn differs_from(self, previous: Self) -> bool {
        self.chassis != previous.chassis
            || self.ground != previous.ground
            || self.input.differs_from(previous.input)
            || (self.length - previous.length).abs() > 0.001
            || (self.normal - previous.normal).length_squared() > 0.01_f32.powi(2)
            || (self.ground_velocity - previous.ground_velocity).length_squared() > 0.02_f32.powi(2)
            || (self.normal_load - previous.normal_load).abs()
                > 0.02 * self.normal_load.max(previous.normal_load).max(1.0)
    }

    fn queue_wake(self, wake: &mut Vec<Entity>) {
        wake.push(self.chassis);
        wake.extend(self.ground);
    }
}

struct ChassisStep {
    entity: Entity,
    body: VehicleBodySnapshot,
    filter: PhysicsQueryFilter3d,
    input: VehicleInput3d,
    anti_roll_stiffness: f32,
    steer_angle: f32,
    steer_pivot: Option<f32>,
    dt: f32,
}

impl ChassisStep {
    fn new<W: VehiclePhysicsBackend>(
        physics: &W,
        inputs: &VehicleInputs,
        wheels: &[WheelStep],
        dt: f32,
    ) -> Option<Self> {
        let entity = wheels.first()?.chassis;
        let body = physics.dynamic_chassis_snapshot(entity)?;
        let (settings, input, groups) = inputs.chassis.get(entity).ok()?;
        let input = input.copied().unwrap_or_default().bounded();
        Some(Self {
            entity,
            body,
            filter: PhysicsQueryFilter3d {
                exclude: Some(entity),
                groups: Some(CollisionGroups3d::new(
                    groups.copied().unwrap_or_default().memberships.0,
                    settings.ground_layers.0,
                )),
                ..Default::default()
            },
            input,
            anti_roll_stiffness: settings.anti_roll_stiffness,
            steer_angle: settings.max_steering_angle * input.steering,
            steer_pivot: steering_pivot(wheels),
            dt,
        })
    }

    fn sample<W: VehiclePhysicsBackend>(&self, physics: &W, wheel: &mut WheelStep) {
        let settings = wheel.settings;
        let state = &mut wheel.state;
        let extended = settings.rest_length + settings.max_droop;
        state.suspension_length = extended;
        if settings.steerable {
            state.steering_angle = ackermann(settings.mount, self.steer_pivot, self.steer_angle);
        }
        let up = self.body.pose.rotation * Vec3::Y;
        let origin = self.body.pose.translation + self.body.pose.rotation * settings.mount;
        if let Some(hit) = support_hit(physics, origin, up, extended + settings.radius, self.filter)
        {
            let ground_body = physics.body_snapshot(hit.entity);
            let ground = ground_body.map(|_| hit.entity);
            let point = hit.point;
            let ground_velocity = ground.map_or(Vec3::ZERO, |entity| {
                physics.body_velocity_at_contact(entity, point, self.dt)
            });
            let relative =
                self.body.velocity_at_point(point).as_dvec3() - ground_velocity.as_dvec3();
            if relative.is_finite() {
                let length = (hit.distance - settings.radius)
                    .clamp(settings.rest_length - settings.max_compression, extended);
                state.suspension_length = length;
                state.contact = Some(hit);
                let steer = Quat::from_rotation_y(state.steering_angle);
                let heading = self.body.pose.rotation * (steer * Vec3::NEG_Z);
                let side = heading.cross(hit.normal).normalize_or_zero();
                let forward = hit.normal.cross(side);
                let forward_speed = relative.dot(forward.as_dvec3());
                let side_speed = relative.dot(side.as_dvec3());
                let normal = hit.normal;
                let gravity = physics.vehicle_gravity();
                let chassis_contact =
                    suspension::ContactBody::new(self.entity, &self.body, point, normal, gravity);
                let ground_contact = ground
                    .zip(ground_body)
                    .filter(|(_, body)| body.is_dynamic)
                    .map(|(entity, body)| {
                        suspension::ContactBody::new(entity, &body, point, -normal, gravity)
                    });
                let suspension = suspension::Contact::new(
                    settings,
                    length,
                    hit.normal.dot(up),
                    relative.dot(hit.normal.as_dvec3()),
                    self.dt,
                    chassis_contact,
                    ground_contact,
                );
                wheel.patch = Some(ContactPatch {
                    ground,
                    ground_velocity,
                    suspension,
                    forward,
                    side,
                    forward_speed,
                    side_speed,
                });
                state.angular_speed = (-forward_speed / f64::from(settings.radius))
                    .clamp(-f64::from(f32::MAX), f64::from(f32::MAX))
                    as f32;
            }
        }
        state.spin_angle = (f64::from(state.spin_angle)
            + f64::from(state.angular_speed) * f64::from(self.dt))
        .rem_euclid(std::f64::consts::TAU) as f32;
    }

    fn queue_forces<W: VehiclePhysicsBackend>(
        &self,
        physics: &W,
        wheel: &WheelStep,
        stop_share: f64,
        forces: &mut Vec<ContactForce>,
    ) {
        let (Some(hit), Some(patch)) = (wheel.state.contact, &wheel.patch) else {
            return;
        };
        let load = wheel.state.normal_load;
        if load <= 0.0 {
            return;
        }
        let point = hit.point;
        let ground = patch
            .ground
            .and_then(|entity| physics.body_snapshot(entity));
        let stop_force = |axis: Vec3, speed: f64| {
            let response = self.body.inverse_mass_at_point(point, axis)
                + ground.map_or(0.0, |body| body.inverse_mass_at_point(point, axis));
            if response > 0.0 {
                speed.abs() * stop_share / (f64::from(response) * f64::from(self.dt))
            } else {
                0.0
            }
        };
        let settings = wheel.settings;
        let long_limit = grip_limit(load, settings.longitudinal_grip);
        let side_limit = grip_limit(load, settings.lateral_grip);
        let brake = if settings.brake_force > 0.0 {
            self.input.brake
        } else {
            0.0
        };
        let handbrake = if settings.handbrake_force > 0.0 {
            self.input.handbrake
        } else {
            0.0
        };
        let drive = f64::from(self.input.throttle)
            * f64::from(settings.drive_force)
            * f64::from(1.0 - brake.max(handbrake));
        let brake_force = f64::from(brake) * f64::from(settings.brake_force)
            + f64::from(handbrake) * f64::from(settings.handbrake_force);
        let braking = if brake_force > 0.0 {
            // Bound point braking by the rolling component as well. Pitch about a stationary
            // chassis can move both patches together, while yaw gives genuine opposing slip.
            let radius = (point - self.body.center_of_mass).as_dvec3();
            let normal = hit.normal.as_dvec3();
            let vertical_lever = normal * radius.dot(normal);
            let pitch_speed = self
                .body
                .angular_velocity
                .as_dvec3()
                .cross(vertical_lever)
                .dot(patch.forward.as_dvec3());
            let direction = patch.forward_speed.signum();
            let speed = (direction * (patch.forward_speed - pitch_speed))
                .clamp(0.0, patch.forward_speed.abs());
            -direction * brake_force.min(stop_force(patch.forward, speed))
        } else {
            0.0
        };
        let slip = patch
            .side_speed
            .abs()
            .atan2(patch.forward_speed.abs().max(MIN_SLIP_SPEED));
        let side = -patch.side_speed.signum()
            * (side_limit * lateral_grip(settings, slip))
                .min(stop_force(patch.side, patch.side_speed));
        let (long, side) = limit_combined_grip(drive + braking, side, long_limit, side_limit);
        let force = hit.normal * load + patch.forward * long + patch.side * side;
        if force.is_finite() {
            ContactForce::push(forces, self.entity, point, force);
            if let Some(ground_entity) = patch.ground
                && ground.is_some_and(|body| body.is_dynamic)
            {
                ContactForce::push(forces, ground_entity, point, -force);
            }
        }
    }
}

fn support_hit<W: VehiclePhysicsBackend>(
    physics: &W,
    origin: Vec3,
    up: Vec3,
    distance: f32,
    filter: PhysicsQueryFilter3d,
) -> Option<RayHit3d> {
    let supports = |hit: &RayHit3d| hit.normal.dot(up) >= MIN_SUPPORT_DOT;
    let nearest = physics
        .vehicle_cast_ray(origin, -up, distance, filter)
        .ok()??;
    if supports(&nearest) {
        return Some(nearest);
    }
    physics
        .vehicle_cast_ray_all(origin, -up, distance, filter)
        .ok()?
        .into_iter()
        .find(supports)
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

impl VehicleInput3d {
    fn bounded(self) -> Self {
        Self {
            throttle: finite_or_zero(self.throttle).clamp(-1.0, 1.0),
            steering: finite_or_zero(self.steering).clamp(-1.0, 1.0),
            brake: finite_or_zero(self.brake).clamp(0.0, 1.0),
            handbrake: finite_or_zero(self.handbrake).clamp(0.0, 1.0),
        }
    }

    fn differs_from(self, previous: Self) -> bool {
        let delta = (self.throttle - previous.throttle)
            .abs()
            .max((self.steering - previous.steering).abs())
            .max((self.brake - previous.brake).abs())
            .max((self.handbrake - previous.handbrake).abs());
        delta > 0.01
    }
}

fn lateral_grip(wheel: VehicleWheel3d, slip: f64) -> f64 {
    let peak = f64::from(wheel.peak_slip_angle);
    if slip <= peak {
        slip / peak
    } else {
        let slide = (slip - peak) / (FRAC_PI_2 - peak);
        1.0 - slide * (1.0 - f64::from(wheel.sliding_grip))
    }
}

fn grip_limit(load: f32, grip: f32) -> f64 {
    (f64::from(load) * f64::from(grip)).min(f64::from(f32::MAX))
}

fn limit_combined_grip(long: f64, side: f64, long_limit: f64, side_limit: f64) -> (f32, f32) {
    let long_fraction = if long_limit > 0.0 {
        long / long_limit
    } else {
        0.0
    };
    let side_fraction = if side_limit > 0.0 {
        side / side_limit
    } else {
        0.0
    };
    // Drive and braking consume the same traction budget as lateral cornering forces.
    let usage = long_fraction.hypot(side_fraction).max(1.0);
    (
        (long_fraction / usage * long_limit) as f32,
        (side_fraction / usage * side_limit) as f32,
    )
}

fn steering_pivot(wheels: &[WheelStep]) -> Option<f32> {
    let (distance, count) = wheels
        .iter()
        .filter(|wheel| !wheel.settings.steerable)
        .fold((0.0, 0u32), |(sum, count), wheel| {
            (sum + f64::from(wheel.settings.mount.z), count + 1)
        });
    (count > 0).then(|| (distance / f64::from(count)) as f32)
}

fn ackermann(mount: Vec3, pivot: Option<f32>, angle: f32) -> f32 {
    let Some(pivot) = pivot else {
        return angle;
    };
    let offset = f64::from(pivot) - f64::from(mount.z);
    let wheelbase = offset.abs();
    if wheelbase <= 1.0e-5 || angle == 0.0 {
        return angle;
    }
    let (sin, cos) = f64::from(angle).sin_cos();
    let numerator = offset * sin;
    let denominator = wheelbase * cos + f64::from(mount.x) * sin;
    // Cap steering before the turn center crosses the inner wheel's line of travel.
    numerator.atan2(denominator.max(numerator.abs() * 0.01)) as f32
}

#[derive(Default)]
struct AxleSide {
    compression: f64,
    load: f64,
    headroom: f64,
    contacts: u32,
}

fn loaded_side(wheel: &WheelStep) -> Option<usize> {
    (wheel.state.contact.is_some() && wheel.settings.mount.x != 0.0)
        .then_some(usize::from(wheel.settings.mount.x > 0.0))
}

fn balance_axle(wheels: &mut [WheelStep], stiffness: f32) {
    let mut sides = [AxleSide::default(), AxleSide::default()];
    for wheel in &*wheels {
        if let Some(side) = loaded_side(wheel) {
            let side = &mut sides[side];
            let load = f64::from(wheel.state.normal_load);
            side.compression +=
                f64::from(wheel.settings.rest_length - wheel.state.suspension_length);
            side.load += load;
            side.headroom += f64::from(wheel.settings.max_suspension_force) - load;
            side.contacts += 1;
        }
    }
    let [left, right] = &sides;
    if left.contacts == 0 || right.contacts == 0 {
        return;
    }
    let difference =
        left.compression / f64::from(left.contacts) - right.compression / f64::from(right.contacts);
    let transfer = (difference * f64::from(stiffness)).clamp(
        -left.load.min(right.headroom),
        right.load.min(left.headroom),
    );
    if transfer == 0.0 {
        return;
    }
    for wheel in wheels {
        if let Some(index) = loaded_side(wheel) {
            let side = &sides[index];
            let delta = if index == 0 { transfer } else { -transfer };
            let load = f64::from(wheel.state.normal_load);
            let max = f64::from(wheel.settings.max_suspension_force);
            let share = if delta > 0.0 {
                (max - load) / side.headroom
            } else {
                load / side.load
            };
            wheel.state.normal_load = (load + delta * share).clamp(0.0, max) as f32;
        }
    }
}

struct ContactForce {
    body: Entity,
    order: usize,
    point: Vec3,
    force: Vec3,
}

impl ContactForce {
    fn push(forces: &mut Vec<Self>, body: Entity, point: Vec3, force: Vec3) {
        forces.push(Self {
            body,
            order: forces.len(),
            point,
            force,
        });
    }
}

#[derive(Default)]
struct Wrench {
    force: Vec3,
    torque: Vec3,
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct WheelVisual {
    parent: &'static ChildOf,
    wheel: &'static VehicleWheel3d,
    state: &'static VehicleWheelState3d,
    transform: &'static mut Transform,
}

pub(crate) fn write_wheel_visuals(
    chassis: Query<&Transform, With<RaycastVehicle3d>>,
    mut wheels: Query<WheelVisual, Without<RaycastVehicle3d>>,
) {
    for mut wheel in &mut wheels {
        if !wheel.state.active {
            continue;
        }
        let Ok(chassis) = chassis.get(wheel.parent.parent()) else {
            continue;
        };
        let center = (wheel.wheel.mount - Vec3::Y * wheel.state.suspension_length) / chassis.scale;
        let orientation = Quat::from_rotation_y(wheel.state.steering_angle)
            * Quat::from_rotation_x(wheel.state.spin_angle);
        if center.is_finite()
            && let Some(rotation) = wheel_local_rotation(orientation, chassis.scale)
        {
            let transform = Transform {
                translation: center,
                rotation,
                scale: wheel.transform.scale,
            };
            wheel.transform.set_if_neq(transform);
        }
    }
}

fn wheel_local_rotation(orientation: Quat, parent_scale: Vec3) -> Option<Quat> {
    if parent_scale.x == parent_scale.y && parent_scale.x == parent_scale.z && parent_scale.x > 0.0
    {
        return Some(orientation);
    }
    // Map the axle and spoke through the inverse parent scale. Orthogonalizing in local
    // space leaves the world axle exact and keeps the spoke in the physical spin plane's
    // intended direction when projected perpendicular to the axle.
    let scale = parent_scale.as_dvec3();
    let axle = ((orientation * Vec3::X).as_dvec3() / scale).try_normalize()?;
    let spoke = (orientation * Vec3::Y).as_dvec3() / scale;
    let side = axle.cross(spoke).try_normalize()?;
    let up = side.cross(axle);
    Some(Quat::from_mat3(&Mat3::from_cols(
        axle.as_vec3(),
        up.as_vec3(),
        side.as_vec3(),
    )))
}

impl Support {
    #[cfg(feature = "baryx")]
    pub(crate) fn coupled_bodies(&self) -> Option<(Entity, Entity)> {
        self.ground.map(|ground| (self.chassis, ground))
    }

    pub(crate) fn encode(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.entity(self.chassis);
        out.option(self.ground, |o, entity| o.entity(entity));
        out.floats(self.ground_velocity.to_array());
        out.floats(self.normal.to_array());
        out.floats([
            self.length,
            self.normal_load,
            self.input.throttle,
            self.input.steering,
            self.input.brake,
            self.input.handbrake,
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ackermann_mirrors_left_and_right_and_handles_zero_wheelbase() {
        let left = Vec3::new(-0.8, 0.0, -1.0);
        let right = Vec3::new(0.8, 0.0, -1.0);
        let pivot = Some(1.0);
        let center = 0.4;
        let inner = ackermann(left, pivot, center);
        let outer = ackermann(right, pivot, center);
        assert!(inner > center && outer < center);
        assert_eq!(ackermann(right, pivot, -center), -inner);
        assert_eq!(ackermann(left, pivot, -center), -outer);
        assert_eq!(ackermann(left, Some(left.z), center), center);
        assert_eq!(ackermann(right, None, center), center);
    }

    #[test]
    fn lateral_slide_and_drive_share_a_bounded_traction_budget() {
        let wheel = VehicleWheel3d::default();
        let peak = f64::from(wheel.peak_slip_angle);
        assert_eq!(lateral_grip(wheel, 0.0), 0.0);
        assert_eq!(lateral_grip(wheel, peak * 0.5), 0.5);
        assert_eq!(lateral_grip(wheel, peak), 1.0);
        assert_eq!(
            lateral_grip(wheel, FRAC_PI_2),
            f64::from(wheel.sliding_grip)
        );

        let (drive, side) = limit_combined_grip(12.0, -3.0, 4.0, 3.0);
        assert!(drive > 0.0 && side < 0.0 && side.abs() < 1.0);
        assert!(((drive / 4.0).hypot(side / 3.0) - 1.0).abs() < 1e-6);
        assert_eq!(limit_combined_grip(12.0, 1.0, 0.0, 3.0), (0.0, 1.0));
    }
}
