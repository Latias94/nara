use std::f64::consts::FRAC_PI_2;

use bevy_ecs::{
    change_detection::DetectChangesMut,
    prelude::{Entity, Query, With, Without},
    query::QueryData,
    system::SystemParam,
};
use nara_core::{Quat, Vec3};
use nara_scene::spatial::{ChildOf, Transform3d};
use rapier3d::prelude::{
    ColliderHandle, PhysicsWorld, RigidBody, RigidBodyHandle, RigidBodyPosition, RigidBodyType,
    Vector,
};

use super::{RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d};
use crate::{
    CollisionGroups3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, native_vector,
    scene_vector,
};

const MIN_SUPPORT_DOT: f32 = 0.2;
const MIN_SLIP_SPEED: f64 = 1.0;

#[derive(SystemParam)]
pub(crate) struct VehicleInputs<'w, 's> {
    chassis: Query<
        'w,
        's,
        (
            &'static RaycastVehicle3d,
            Option<&'static VehicleInput3d>,
            Option<&'static CollisionGroups3d>,
        ),
    >,
    wheels: Query<'w, 's, WheelInput>,
}

#[derive(QueryData)]
#[query_data(mutable)]
struct WheelInput {
    entity: Entity,
    parent: Option<&'static ChildOf>,
    settings: &'static VehicleWheel3d,
    state: &'static mut VehicleWheelState3d,
}

#[derive(Default)]
pub(crate) struct VehicleStep {
    wheels: Vec<WheelStep>,
    forces: Vec<ContactForce>,
    saved: Vec<(RigidBodyHandle, Wrench)>,
}

impl VehicleStep {
    pub(crate) fn collect(&mut self, physics: &PhysicsWorld3d, inputs: &mut VehicleInputs) -> bool {
        self.wheels.clear();
        for mut wheel in &mut inputs.wheels {
            let parent = wheel.parent.map(ChildOf::parent).filter(|&entity| {
                inputs
                    .chassis
                    .get(entity)
                    .is_ok_and(|(vehicle, _, _)| vehicle.enabled && vehicle.is_valid())
                    && dynamic_chassis(physics, entity).is_some()
            });
            if let Some(chassis) = parent
                && wheel.settings.is_valid()
            {
                self.wheels.push(WheelStep {
                    entity: wheel.entity,
                    chassis,
                    settings: *wheel.settings,
                    state: VehicleWheelState3d {
                        active: true,
                        spin_angle: finite_or_zero(wheel.state.spin_angle),
                        angular_speed: finite_or_zero(wheel.state.angular_speed),
                        ..Default::default()
                    },
                    patch: None,
                });
            } else {
                wheel.state.set_if_neq(VehicleWheelState3d::default());
            }
        }
        self.wheels
            .sort_unstable_by_key(|wheel| (wheel.chassis, wheel.settings.axle, wheel.entity));
        !self.wheels.is_empty()
    }

    pub(crate) fn apply(
        &mut self,
        physics: &mut PhysicsWorld3d,
        inputs: &mut VehicleInputs,
        dt: f32,
    ) {
        self.forces.clear();
        for wheels in self.wheels.chunk_by_mut(|a, b| a.chassis == b.chassis) {
            let entity = wheels[0].chassis;
            let Some((handle, body)) = dynamic_chassis(physics, entity) else {
                continue;
            };
            let Ok((settings, input, groups)) = inputs.chassis.get(entity) else {
                continue;
            };
            let input = input.copied().unwrap_or_default().bounded();
            let chassis = ChassisStep {
                handle,
                body,
                pose: PhysicsPose3d::from_native(body.position()),
                filter: PhysicsQueryFilter3d {
                    exclude: Some(entity),
                    groups: Some(CollisionGroups3d::new(
                        groups.copied().unwrap_or_default().memberships.0,
                        settings.ground_layers.0,
                    )),
                    ..Default::default()
                },
                input,
                steer_angle: settings.max_steering_angle * input.steering,
                steer_pivot: steering_pivot(wheels),
                dt,
            };
            for wheel in &mut *wheels {
                chassis.sample(physics, wheel);
            }
            if settings.anti_roll_stiffness > 0.0 {
                for axle in wheels.chunk_by_mut(|a, b| a.settings.axle == b.settings.axle) {
                    balance_axle(axle, settings.anti_roll_stiffness);
                }
            }
            let loaded = wheels
                .iter()
                .filter(|wheel| wheel.state.normal_load > 0.0)
                .count();
            // Distribute the low-speed damping budget over the simultaneous tire contacts.
            let stop_share = 0.5 / loaded.max(1) as f64;
            for wheel in wheels {
                chassis.queue_forces(physics, wheel, stop_share, &mut self.forces);
                if let Ok(mut input) = inputs.wheels.get_mut(wheel.entity) {
                    input.state.set_if_neq(wheel.state);
                }
            }
        }
        self.apply_forces(&mut physics.native);
    }

    fn apply_forces(&mut self, native: &mut PhysicsWorld) {
        self.forces
            .sort_unstable_by_key(|force| (force.body.into_raw_parts(), force.order));
        for forces in self.forces.chunk_by(|a, b| a.body == b.body) {
            let handle = forces[0].body;
            let body = &mut native.bodies[handle];
            let original = Wrench {
                force: body.user_force(),
                torque: body.user_torque(),
            };
            let center = body.center_of_mass();
            let total = forces.iter().fold(Wrench::default(), |sum, force| Wrench {
                force: sum.force + force.force,
                torque: sum.torque + (force.point - center).cross(force.force),
            });
            if (total.force == Vector::ZERO && total.torque == Vector::ZERO)
                || !(original.force + total.force).is_finite()
                || !(original.torque + total.torque).is_finite()
            {
                continue;
            }
            self.saved.push((handle, original));
            body.add_force(total.force, true);
            body.add_torque(total.torque, true);
        }
    }

    pub(crate) fn restore(&mut self, native: &mut PhysicsWorld) {
        // Rapier's user forces persist across steps. Restore the exact pre-vehicle forces so
        // the next dirty-body sync sees its usual authored values, including force at point.
        for (handle, original) in self.saved.drain(..) {
            let body = &mut native.bodies[handle];
            if body.user_force() != original.force {
                body.reset_forces(false);
                body.add_force(original.force, false);
            }
            if body.user_torque() != original.torque {
                body.reset_torques(false);
                body.add_torque(original.torque, false);
            }
        }
    }
}

fn dynamic_chassis(
    physics: &PhysicsWorld3d,
    entity: Entity,
) -> Option<(RigidBodyHandle, &RigidBody)> {
    let handle = physics.body_handle(entity)?;
    let body = physics.native.bodies.get(handle)?;
    (body.is_dynamic() && body.is_enabled() && body.mass().is_finite() && body.mass() > 0.0)
        .then_some((handle, body))
}

/// Publish synchronized collider poses to the ray query before the fixed integration begins.
/// Rapier considers these same BVH edits in its upcoming collision pass.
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
    settings: VehicleWheel3d,
    state: VehicleWheelState3d,
    patch: Option<ContactPatch>,
}

struct ContactPatch {
    ground: Option<RigidBodyHandle>,
    forward: Vec3,
    side: Vec3,
    forward_speed: f64,
    center_forward_speed: f64,
    side_speed: f64,
}

struct ChassisStep<'a> {
    handle: RigidBodyHandle,
    body: &'a RigidBody,
    pose: PhysicsPose3d,
    filter: PhysicsQueryFilter3d,
    input: VehicleInput3d,
    steer_angle: f32,
    steer_pivot: Option<f32>,
    dt: f32,
}

impl ChassisStep<'_> {
    fn sample(&self, physics: &PhysicsWorld3d, wheel: &mut WheelStep) {
        let settings = wheel.settings;
        let state = &mut wheel.state;
        let extended = settings.rest_length + settings.max_droop;
        state.suspension_length = extended;
        if settings.steerable {
            state.steering_angle = ackermann(settings.mount, self.steer_pivot, self.steer_angle);
        }
        let up = self.pose.rotation * Vec3::Y;
        let origin = self.pose.translation + self.pose.rotation * settings.mount;
        let hit = physics
            .cast_ray(origin, -up, extended + settings.radius, self.filter)
            .ok()
            .flatten()
            .map(|hit| (hit, hit.normal.dot(up)));
        if let Some((hit, alignment)) = hit
            && alignment >= MIN_SUPPORT_DOT
        {
            let ground = physics.body_handle(hit.entity);
            let point = native_vector(hit.point);
            let ground_velocity = ground.map_or(Vector::ZERO, |handle| {
                velocity_at_contact(&physics.native.bodies[handle], point, self.dt)
            });
            let ground_velocity = scene_vector(ground_velocity).as_dvec3();
            let relative =
                scene_vector(self.body.velocity_at_point(point)).as_dvec3() - ground_velocity;
            if relative.is_finite() {
                let length = (hit.distance - settings.radius)
                    .clamp(settings.rest_length - settings.max_compression, extended);
                state.suspension_length = length;
                state.contact = Some(hit);
                let steer = Quat::from_rotation_y(state.steering_angle);
                let heading = self.pose.rotation * (steer * Vec3::NEG_Z);
                let side = heading.cross(hit.normal).normalize_or_zero();
                let forward = hit.normal.cross(side);
                let forward_speed = relative.dot(forward.as_dvec3());
                let relative_center = scene_vector(self.body.linvel()).as_dvec3() - ground_velocity;
                let side_speed = relative.dot(side.as_dvec3());
                state.normal_load = suspension_load(
                    settings,
                    length,
                    alignment,
                    relative.dot(hit.normal.as_dvec3()),
                );
                wheel.patch = Some(ContactPatch {
                    ground,
                    forward,
                    side,
                    forward_speed,
                    center_forward_speed: relative_center.dot(forward.as_dvec3()),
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

    fn queue_forces(
        &self,
        physics: &PhysicsWorld3d,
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
        let point = native_vector(hit.point);
        let ground = patch
            .ground
            .and_then(|handle| physics.native.bodies.get(handle));
        let stop_force = |axis: Vec3, speed: f64| {
            let axis = native_vector(axis);
            let response = inverse_mass_at_point(self.body, point, axis)
                + ground.map_or(0.0, |body| inverse_mass_at_point(body, point, axis));
            if response > 0.0 {
                speed.abs() * stop_share / (f64::from(response) * f64::from(self.dt))
            } else {
                0.0
            }
        };
        let settings = wheel.settings;
        let long_limit = grip_limit(load, settings.longitudinal_grip);
        let side_limit = grip_limit(load, settings.lateral_grip);
        let brake = f64::from(self.input.brake) * f64::from(settings.brake_force)
            + f64::from(self.input.handbrake) * f64::from(settings.handbrake_force);
        let long = if brake > 0.0 {
            // Pitch can keep the patch moving as the chassis stops. Use the speed shared
            // by the patch and center of mass along the braking direction.
            let direction = patch.forward_speed.signum();
            let speed =
                (direction * patch.center_forward_speed).clamp(0.0, patch.forward_speed.abs());
            -direction * brake.min(stop_force(patch.forward, speed))
        } else {
            f64::from(self.input.throttle) * f64::from(settings.drive_force)
        };
        let slip = patch
            .side_speed
            .abs()
            .atan2(patch.forward_speed.abs().max(MIN_SLIP_SPEED));
        let side = -patch.side_speed.signum()
            * (side_limit * lateral_grip(settings, slip))
                .min(stop_force(patch.side, patch.side_speed));
        let (long, side) = limit_combined_grip(long, side, long_limit, side_limit);
        let force = native_vector(hit.normal * load + patch.forward * long + patch.side * side);
        if force.is_finite() {
            ContactForce::push(forces, self.handle, point, force);
            if let Some(handle) = patch.ground
                && ground.is_some_and(RigidBody::is_dynamic)
            {
                ContactForce::push(forces, handle, point, -force);
            }
        }
    }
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
}

fn suspension_load(wheel: VehicleWheel3d, length: f32, alignment: f32, normal_speed: f64) -> f32 {
    let alignment = f64::from(alignment);
    // Differentiate the ray distance along the surface normal, including platform motion.
    let length_rate = normal_speed / alignment;
    let damping = if length_rate < 0.0 {
        wheel.compression_damping
    } else {
        wheel.rebound_damping
    };
    let spring = f64::from(wheel.rest_length - length) * f64::from(wheel.spring_stiffness);
    ((spring - length_rate * f64::from(damping)) / alignment)
        .clamp(0.0, f64::from(wheel.max_suspension_force)) as f32
}

fn velocity_at_contact(body: &RigidBody, point: Vector, dt: f32) -> Vector {
    if body.body_type() == RigidBodyType::KinematicPositionBased {
        let position = RigidBodyPosition {
            position: *body.position(),
            next_position: *body.next_position(),
        };
        let center = body.local_center_of_mass();
        position
            .interpolate_velocity(dt.recip(), center)
            .velocity_at_point(point, position.position * center)
    } else {
        body.velocity_at_point(point)
    }
}

fn inverse_mass_at_point(body: &RigidBody, point: Vector, axis: Vector) -> f32 {
    if !body.is_dynamic() {
        return 0.0;
    }
    let mass = body.mass_properties();
    let torque = (point - body.center_of_mass()).cross(axis);
    axis.dot(mass.effective_inv_mass * axis) + torque.dot(mass.effective_world_inv_inertia * torque)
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
    let wheelbase = (f64::from(pivot) - f64::from(mount.z)).abs();
    if wheelbase <= 1.0e-5 || angle == 0.0 {
        return angle;
    }
    let (sin, cos) = f64::from(angle).sin_cos();
    let numerator = wheelbase * sin;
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
    body: RigidBodyHandle,
    order: usize,
    point: Vector,
    force: Vector,
}

impl ContactForce {
    fn push(forces: &mut Vec<Self>, body: RigidBodyHandle, point: Vector, force: Vector) {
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
    force: Vector,
    torque: Vector,
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct WheelVisual {
    parent: &'static ChildOf,
    wheel: &'static VehicleWheel3d,
    state: &'static VehicleWheelState3d,
    transform: &'static mut Transform3d,
}

pub(crate) fn write_wheel_visuals(
    chassis: Query<&Transform3d, With<RaycastVehicle3d>>,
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
        if center.is_finite() {
            let rotation = Quat::from_rotation_y(wheel.state.steering_angle)
                * Quat::from_rotation_x(wheel.state.spin_angle);
            let transform = Transform3d {
                translation: center,
                rotation,
                scale: wheel.transform.scale,
            };
            wheel.transform.set_if_neq(transform);
        }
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

    #[test]
    fn suspension_damps_both_directions_and_stops_at_load_bounds() {
        let wheel = VehicleWheel3d::default();
        let length = wheel.rest_length - 0.05;
        let resting = suspension_load(wheel, length, 1.0, 0.0);
        assert!(suspension_load(wheel, length, 1.0, -0.1) > resting);
        assert!(suspension_load(wheel, length, 1.0, 0.1) < resting);
        assert_eq!(suspension_load(wheel, length, 1.0, 20.0), 0.0);
        assert_eq!(
            suspension_load(wheel, length, 1.0, -20.0),
            wheel.max_suspension_force
        );
    }
}
