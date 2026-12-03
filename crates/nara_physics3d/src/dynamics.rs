use bevy_ecs::{component::Component, query::QueryData};
use nara_core::Vec3;
use rapier3d::prelude::{LockedAxes, PhysicsWorld, RigidBody, RigidBodyHandle};

use crate::{PhysicsError, native_vector, nonnegative_finite, scene_vector};

/// Optional velocity input and readback for a dynamic body.
///
/// Omit it to keep the body's velocity in the solver. Inserting or editing it before the fixed
/// step sets the body's velocity. Physics writes the resulting velocity back after the step.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct Velocity3d {
    /// World-space velocity in scene units per second.
    pub linear: Vec3,
    /// World-space angular velocity in radians per second.
    pub angular: Vec3,
}

impl Velocity3d {
    pub(super) fn from_native(body: &RigidBody) -> Self {
        Self {
            linear: scene_vector(body.linvel()),
            angular: scene_vector(body.angvel()),
        }
    }
}

/// World-space force at the center of mass and torque, applied every fixed step.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalForce3d {
    pub force: Vec3,
    pub torque: Vec3,
}

/// One-time world-space impulse at the center of mass and angular impulse.
///
/// Physics zeroes the fields when applied. They remain queued while the body is invalid,
/// nondynamic, or lacks a mass-supplying collider.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalImpulse3d {
    pub impulse: Vec3,
    pub torque_impulse: Vec3,
}

/// Dynamic body velocity damping, in inverse seconds. Both coefficients default to zero.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct Damping3d {
    pub linear: f32,
    pub angular: f32,
}

/// Finite multiplier on gravity for a dynamic body. Defaults to `1.0`.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[component(summary_tick)]
pub struct GravityScale3d(pub f32);

impl Default for GravityScale3d {
    fn default() -> Self {
        Self(1.0)
    }
}

/// Enables full continuous collision detection for a dynamic body against kinematic and dynamic
/// obstacles in addition to static colliders.
#[derive(Component, Clone, Copy, Debug, Default)]
#[component(summary_tick)]
pub struct Ccd3d;

/// Locks translation and rotation about selected world axes on a dynamic body.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
pub struct LockedAxes3d {
    pub lock_translation_x: bool,
    pub lock_translation_y: bool,
    pub lock_translation_z: bool,
    pub lock_rotation_x: bool,
    pub lock_rotation_y: bool,
    pub lock_rotation_z: bool,
}

impl LockedAxes3d {
    fn native(self) -> LockedAxes {
        let mut axes = LockedAxes::empty();
        axes.set(LockedAxes::TRANSLATION_LOCKED_X, self.lock_translation_x);
        axes.set(LockedAxes::TRANSLATION_LOCKED_Y, self.lock_translation_y);
        axes.set(LockedAxes::TRANSLATION_LOCKED_Z, self.lock_translation_z);
        axes.set(LockedAxes::ROTATION_LOCKED_X, self.lock_rotation_x);
        axes.set(LockedAxes::ROTATION_LOCKED_Y, self.lock_rotation_y);
        axes.set(LockedAxes::ROTATION_LOCKED_Z, self.lock_rotation_z);
        axes
    }

    fn constrain_velocity(self, velocity: &mut Velocity3d) {
        if self.lock_translation_x {
            velocity.linear.x = 0.0;
        }
        if self.lock_translation_y {
            velocity.linear.y = 0.0;
        }
        if self.lock_translation_z {
            velocity.linear.z = 0.0;
        }
        if self.lock_rotation_x {
            velocity.angular.x = 0.0;
        }
        if self.lock_rotation_y {
            velocity.angular.y = 0.0;
        }
        if self.lock_rotation_z {
            velocity.angular.z = 0.0;
        }
    }
}

#[derive(QueryData)]
pub(super) struct DynamicsInput {
    velocity: Option<&'static Velocity3d>,
    force: Option<&'static ExternalForce3d>,
    impulse: Option<&'static ExternalImpulse3d>,
    damping: Option<&'static Damping3d>,
    gravity_scale: Option<&'static GravityScale3d>,
    locked_axes: Option<&'static LockedAxes3d>,
}

impl DynamicsInputItem<'_, '_> {
    pub(super) fn validate(&self) -> Result<(), PhysicsError> {
        if let Some(velocity) = self.velocity
            && (!velocity.linear.is_finite() || !velocity.angular.is_finite())
        {
            return Err(PhysicsError::InvalidVelocity);
        }
        if let Some(force) = self.force
            && (!force.force.is_finite() || !force.torque.is_finite())
        {
            return Err(PhysicsError::InvalidForce);
        }
        if let Some(impulse) = self.impulse
            && (!impulse.impulse.is_finite() || !impulse.torque_impulse.is_finite())
        {
            return Err(PhysicsError::InvalidImpulse);
        }
        if let Some(damping) = self.damping
            && (!nonnegative_finite(damping.linear) || !nonnegative_finite(damping.angular))
        {
            return Err(PhysicsError::InvalidDamping);
        }
        if let Some(scale) = self.gravity_scale
            && !scale.0.is_finite()
        {
            return Err(PhysicsError::InvalidGravityScale);
        }
        Ok(())
    }

    /// Returns whether a queued impulse was applied.
    pub(super) fn synchronize(
        &self,
        native: &mut PhysicsWorld,
        handle: RigidBodyHandle,
        mass_changed: bool,
    ) -> bool {
        let body = &native.bodies[handle];
        if !body.is_dynamic() {
            return false;
        }

        let locks = self.locked_axes.copied().unwrap_or_default();
        let damping = self.damping.copied().unwrap_or_default();
        let gravity_scale = self.gravity_scale.copied().unwrap_or_default().0;
        let force = self.force.copied().unwrap_or_default();
        let impulse = self.impulse.copied().filter(|impulse| {
            *impulse != ExternalImpulse3d::default() && !body.colliders().is_empty()
        });
        let current_velocity = Velocity3d::from_native(body);
        let mut velocity = self.velocity.copied().unwrap_or(current_velocity);
        locks.constrain_velocity(&mut velocity);
        let axes = locks.native();
        let linear_force = native_vector(force.force);
        let torque = native_vector(force.torque);
        let force_changed = body.user_force() != linear_force;
        let torque_changed = body.user_torque() != torque;
        let gravity_changed = body.gravity_scale() != gravity_scale;
        if !force_changed
            && !torque_changed
            && !gravity_changed
            && impulse.is_none()
            && body.locked_axes() == axes
            && body.linear_damping() == damping.linear
            && body.angular_damping() == damping.angular
            && current_velocity == velocity
        {
            return false;
        }

        let body = &mut native.bodies[handle];
        body.set_locked_axes(axes, true);
        body.set_linvel(native_vector(velocity.linear), true);
        body.set_angvel(native_vector(velocity.angular), true);
        body.set_linear_damping(damping.linear);
        body.set_angular_damping(damping.angular);
        if gravity_changed {
            body.set_gravity_scale(gravity_scale, true);
        }
        if force_changed {
            body.reset_forces(true);
            body.add_force(linear_force, true);
        }
        if torque_changed {
            body.reset_torques(true);
            body.add_torque(torque, true);
        }
        if let Some(impulse) = impulse {
            if mass_changed {
                // An impulse uses current mass before the solver processes collider edits.
                body.recompute_mass_properties_from_colliders(&native.colliders);
            }
            body.apply_impulse(native_vector(impulse.impulse), true);
            body.apply_torque_impulse(native_vector(impulse.torque_impulse), true);
            return true;
        }
        false
    }
}
