use std::collections::HashMap;

use rapier3d::prelude::{RigidBody, RigidBodyHandle, Vector};

use super::{VehicleWheel3d, WheelStep};

const MAX_ITERATIONS: usize = 16;
const SPEED_TOLERANCE: f64 = 1e-5;

#[derive(Default)]
pub(super) struct Solver {
    velocity_deltas: HashMap<RigidBodyHandle, Motion>,
}

impl Solver {
    pub(super) fn solve(&mut self, wheels: &mut [WheelStep], dt: f32) {
        self.velocity_deltas.clear();
        // Share each predicted velocity change with every wheel on the same bodies.
        for _ in 0..MAX_ITERATIONS {
            let mut largest_update: f64 = 0.0;
            for contact in wheels.iter_mut().filter_map(|wheel| wheel.suspension_mut()) {
                largest_update = largest_update.max(contact.solve(&mut self.velocity_deltas));
            }
            if largest_update < SPEED_TOLERANCE {
                break;
            }
        }
        for wheel in wheels {
            if let Some(contact) = wheel.suspension_mut() {
                wheel.state.normal_load = (contact.impulse / f64::from(dt)) as f32;
            }
        }
    }
}

impl WheelStep {
    fn suspension_mut(&mut self) -> Option<&mut Contact> {
        self.patch.as_mut()?.suspension.as_mut()
    }
}

pub(super) struct Contact {
    chassis: ContactBody,
    ground: Option<ContactBody>,
    free_speed: f64,
    target_speed: f64,
    compliance: f64,
    denominator: f64,
    max_impulse: f64,
    impulse: f64,
}

impl Contact {
    pub(super) fn new(
        wheel: VehicleWheel3d,
        length: f32,
        alignment: f32,
        normal_speed: f64,
        dt: f32,
        chassis: ContactBody,
        ground: Option<ContactBody>,
    ) -> Option<Self> {
        let dt = f64::from(dt);
        let alignment = f64::from(alignment);
        let stiffness = f64::from(wheel.spring_stiffness);
        let damping = f64::from(if normal_speed < 0.0 {
            wheel.compression_damping
        } else {
            wheel.rebound_damping
        });
        let inverse_mass = chassis.inverse_mass() + ground.map_or(0.0, ContactBody::inverse_mass);
        let free_speed = normal_speed
            + dt * (chassis.acceleration + ground.map_or(0.0, |body| body.acceleration));
        let implicit_damping = (damping + stiffness * dt) / alignment.powi(2);
        if implicit_damping == 0.0
            || wheel.max_suspension_force == 0.0
            || dt <= 0.0
            || inverse_mass <= 0.0
            || !inverse_mass.is_finite()
            || !free_speed.is_finite()
        {
            return None;
        }

        // Evaluate both compression and damping at the predicted end-of-step speed.
        // Ray travel changes by normal speed divided by the ray-normal alignment.
        let spring = stiffness * f64::from(wheel.rest_length - length) / alignment;
        let compliance = 1.0 / (implicit_damping * dt);
        Some(Self {
            chassis,
            ground,
            free_speed,
            target_speed: spring / implicit_damping,
            compliance,
            denominator: inverse_mass + compliance,
            max_impulse: f64::from(wheel.max_suspension_force) * dt,
            impulse: 0.0,
        })
    }

    fn solve(&mut self, deltas: &mut HashMap<RigidBodyHandle, Motion>) -> f64 {
        let speed = self.free_speed
            + self.chassis.speed_delta(deltas)
            + self.ground.map_or(0.0, |body| body.speed_delta(deltas));
        let update =
            (self.target_speed - speed - self.compliance * self.impulse) / self.denominator;
        let impulse = (self.impulse + update).clamp(0.0, self.max_impulse);
        let change = impulse - self.impulse;
        if change != 0.0 {
            self.chassis.apply(deltas, change as f32);
            if let Some(ground) = self.ground {
                ground.apply(deltas, change as f32);
            }
            self.impulse = impulse;
        }
        change.abs() * self.denominator
    }
}

#[derive(Clone, Copy)]
pub(super) struct ContactBody {
    handle: RigidBodyHandle,
    direction: Motion,
    response: Motion,
    acceleration: f64,
}

impl ContactBody {
    pub(super) fn new(
        handle: RigidBodyHandle,
        body: &RigidBody,
        point: Vector,
        axis: Vector,
        gravity: Vector,
    ) -> Self {
        let mass = body.mass_properties();
        let direction = Motion {
            linear: axis,
            angular: (point - body.center_of_mass()).cross(axis),
        };
        let response = Motion {
            linear: mass.effective_inv_mass * direction.linear,
            angular: mass.effective_world_inv_inertia * direction.angular,
        };
        let acceleration = direction.project(Motion {
            linear: mass.effective_inv_mass
                * (body.user_force() + gravity * mass.effective_mass() * body.gravity_scale()),
            angular: mass.effective_world_inv_inertia * body.user_torque(),
        });
        Self {
            handle,
            direction,
            response,
            acceleration,
        }
    }

    fn inverse_mass(self) -> f64 {
        self.direction.project(self.response)
    }

    fn speed_delta(self, deltas: &HashMap<RigidBodyHandle, Motion>) -> f64 {
        deltas
            .get(&self.handle)
            .map_or(0.0, |motion| self.direction.project(*motion))
    }

    fn apply(self, deltas: &mut HashMap<RigidBodyHandle, Motion>, impulse: f32) {
        let motion = deltas.entry(self.handle).or_default();
        motion.linear += self.response.linear * impulse;
        motion.angular += self.response.angular * impulse;
    }
}

#[derive(Clone, Copy, Default)]
struct Motion {
    linear: Vector,
    angular: Vector,
}

impl Motion {
    fn project(self, motion: Self) -> f64 {
        f64::from(self.linear.dot(motion.linear)) + f64::from(self.angular.dot(motion.angular))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_suspension_damps_motion_and_respects_force_limits() {
        let chassis = ContactBody {
            handle: RigidBodyHandle::from_raw_parts(0, 0),
            direction: Motion {
                linear: Vector::Y,
                ..Default::default()
            },
            response: Motion {
                linear: Vector::Y / 100.0,
                ..Default::default()
            },
            acceleration: 0.0,
        };
        let wheel = VehicleWheel3d::default();
        let dt = 1.0 / 60.0;
        let impulse = |speed| {
            let mut contact = Contact::new(
                wheel,
                wheel.rest_length - 0.05,
                1.0,
                speed,
                dt,
                chassis,
                None,
            )
            .unwrap();
            contact.solve(&mut HashMap::new());
            contact.impulse
        };
        assert!(impulse(-0.1) > impulse(0.0));
        assert!(impulse(0.1) < impulse(0.0));
        assert_eq!(impulse(20.0), 0.0);
        assert_eq!(
            impulse(-20.0),
            f64::from(wheel.max_suspension_force) * f64::from(dt)
        );
    }
}
