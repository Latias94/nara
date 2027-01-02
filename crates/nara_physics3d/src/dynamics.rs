use nara_core::Vec3;
use nara_ecs::Component;
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_ecs::bevy_ecs::{self, query::QueryData};

use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
#[cfg(feature = "rapier")]
use rapier3d::{
    math::Pose,
    prelude::{
        LockedAxes, MassProperties, PhysicsWorld, RigidBody, RigidBodyActivation, RigidBodyHandle,
        RigidBodyType, Shape,
    },
};

use crate::positive_finite;
#[cfg(any(feature = "rapier", feature = "baryx"))]
use crate::{PhysicsError3d, nonnegative_finite};
#[cfg(feature = "rapier")]
use crate::{native_vector, scene_vector};

/// World-space velocity input for dynamic and velocity-driven kinematic bodies.
///
/// Dynamic bodies write the resulting velocity back when this component is present. Kinematic
/// bodies use the authored velocity each tick and stop when the component is removed.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.Velocity3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct Velocity3d {
    /// World-space velocity in scene units per second.
    pub linear: Vec3,
    /// World-space angular velocity in radians per second.
    pub angular: Vec3,
}

#[cfg(feature = "rapier")]
impl Velocity3d {
    pub(super) fn from_native(body: &RigidBody) -> Self {
        Self {
            linear: scene_vector(body.linvel()),
            angular: scene_vector(body.angvel()),
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
/// World-space force at the center of mass and torque, applied every fixed step.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalForce3d {
    pub force: Vec3,
    pub torque: Vec3,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
/// One-step continuous world-space force at the center of mass and torque, summed with
/// [`ExternalForce3d`] during the next fixed step and zeroed afterward.
///
/// Subsystems such as buoyancy write here so they integrate continuously alongside gravity across
/// every solver substep without colliding with user-authored [`ExternalForce3d`].
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct StepForce3d {
    pub force: Vec3,
    pub torque: Vec3,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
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
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.Damping3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct Damping3d {
    #[schema(range(min_inclusive = 0.0))]
    pub linear: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub angular: f32,
}

/// Finite multiplier on gravity for a dynamic body. Defaults to `1.0`.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.GravityScale3d",
    version = 1,
    group = "Physics",
    transparent,
    default,
    authoring_initial
)]
pub struct GravityScale3d(pub f32);

impl Default for GravityScale3d {
    fn default() -> Self {
        Self(1.0)
    }
}

/// Enables full continuous collision detection for a dynamic body against kinematic and dynamic
/// obstacles in addition to static colliders.
#[derive(Component, Clone, Copy, Debug, Default, Schema)]
#[component(summary_tick)]
#[schema(id = "nara.Ccd3d", version = 1, group = "Physics", authoring_initial)]
pub struct Ccd3d;

/// Locks translation and rotation about selected world axes on a dynamic body.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.LockedAxes3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct LockedAxes3d {
    pub lock_translation_x: bool,
    pub lock_translation_y: bool,
    pub lock_translation_z: bool,
    pub lock_rotation_x: bool,
    pub lock_rotation_y: bool,
    pub lock_rotation_z: bool,
}

#[cfg(feature = "rapier")]
impl LockedAxes3d {
    pub(crate) fn native(self) -> LockedAxes {
        let mut axes = LockedAxes::empty();
        axes.set(LockedAxes::TRANSLATION_LOCKED_X, self.lock_translation_x);
        axes.set(LockedAxes::TRANSLATION_LOCKED_Y, self.lock_translation_y);
        axes.set(LockedAxes::TRANSLATION_LOCKED_Z, self.lock_translation_z);
        axes.set(LockedAxes::ROTATION_LOCKED_X, self.lock_rotation_x);
        axes.set(LockedAxes::ROTATION_LOCKED_Y, self.lock_rotation_y);
        axes.set(LockedAxes::ROTATION_LOCKED_Z, self.lock_rotation_z);
        axes
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl LockedAxes3d {
    pub(crate) fn constrain_velocity(self, velocity: &mut Velocity3d) {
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

#[cfg(any(feature = "rapier", feature = "baryx"))]
/// A persistent world-space force applied at a world-space point, producing force and torque.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalForceAtPoint3d {
    pub force: Vec3,
    pub point: Vec3,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
/// A queued world-space impulse at a world-space point. Physics clears it once applied.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalImpulseAtPoint3d {
    pub impulse: Vec3,
    pub point: Vec3,
}

/// An explicit collider mass or a density scaled by the shape's volume.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum ColliderMass3d {
    #[schema(discriminant = 0)]
    Mass(f32),
    #[schema(discriminant = 1)]
    Density(f32),
}

/// Overrides collider-derived mass. Inertia follows the shape at the specified mass or density.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.MassProperties3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct MassProperties3d {
    pub mass: ColliderMass3d,
    /// Optional center of mass in body-local scene coordinates.
    pub center_of_mass: Option<Vec3>,
}

impl Default for MassProperties3d {
    fn default() -> Self {
        Self::density(1.0)
    }
}

impl MassProperties3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.is_valid().then_some(()).ok_or_else(|| {
            ComponentCodecError::invalid_field(
                "mass",
                "a positive finite mass or density and finite center of mass",
            )
        })
    }
    #[must_use]
    pub const fn mass(mass: f32) -> Self {
        Self {
            mass: ColliderMass3d::Mass(mass),
            center_of_mass: None,
        }
    }

    #[must_use]
    pub const fn density(density: f32) -> Self {
        Self {
            mass: ColliderMass3d::Density(density),
            center_of_mass: None,
        }
    }

    #[must_use]
    pub const fn with_center_of_mass(mut self, center: Vec3) -> Self {
        self.center_of_mass = Some(center);
        self
    }

    fn is_valid(self) -> bool {
        let (ColliderMass3d::Mass(value) | ColliderMass3d::Density(value)) = self.mass;
        positive_finite(value) && self.center_of_mass.is_none_or(Vec3::is_finite)
    }

    #[cfg(any(feature = "rapier", feature = "baryx"))]
    pub(crate) fn validate(self) -> Result<(), PhysicsError3d> {
        self.is_valid()
            .then_some(())
            .ok_or(PhysicsError3d::InvalidMassProperties)
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native(
        self,
        shape: &dyn Shape,
        local_pose: &Pose,
    ) -> Result<MassProperties, PhysicsError3d> {
        let mut mass = match self.mass {
            ColliderMass3d::Mass(value) => {
                let mut properties = shape.mass_properties(1.0);
                properties.set_mass(value, true);
                properties
            }
            ColliderMass3d::Density(value) => shape.mass_properties(value),
        };
        if let Some(center) = self.center_of_mass {
            mass.local_com = local_pose.inverse() * native_vector(center);
        }
        let inertia = mass.principal_inertia();
        if !positive_finite(mass.mass())
            || !mass.local_com.is_finite()
            || !inertia.is_finite()
            || inertia.min_element() <= 0.0
        {
            return Err(PhysicsError3d::InvalidMassProperties);
        }
        Ok(mass)
    }
}

/// Contact solver dominance. A body with a higher group is unaffected by a lower group's forces.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.Dominance3d",
    version = 1,
    group = "Physics",
    transparent,
    default,
    authoring_initial
)]
pub struct Dominance3d(pub i8);

#[cfg(any(feature = "rapier", feature = "baryx"))]
#[derive(Default)]
pub(crate) struct ConsumedImpulses {
    pub(crate) center: bool,
    pub(crate) at_point: bool,
    pub(crate) step_force: bool,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
/// Optional sleep control and readback for dynamic bodies.
///
/// Edit `sleeping` to request sleep or wake. Physics publishes actual state after each change.
/// Setting `can_sleep` to false keeps the body awake.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[component(summary_tick)]
pub struct Sleeping3d {
    pub sleeping: bool,
    pub can_sleep: bool,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Default for Sleeping3d {
    fn default() -> Self {
        Self {
            sleeping: false,
            can_sleep: true,
        }
    }
}

#[cfg(feature = "rapier")]
impl Sleeping3d {
    #[cfg(feature = "rapier")]
    pub(super) fn synchronize(self, body: &mut RigidBody, requested_sleep: Option<bool>) {
        let thresholds = if self.can_sleep {
            RigidBodyActivation::active()
        } else {
            RigidBodyActivation::cannot_sleep()
        };
        if body.activation().normalized_linear_threshold != thresholds.normalized_linear_threshold {
            let activation = body.activation_mut();
            activation.normalized_linear_threshold = thresholds.normalized_linear_threshold;
            activation.angular_threshold = thresholds.angular_threshold;
        }
        if !self.can_sleep || requested_sleep == Some(false) {
            if body.is_sleeping() {
                body.wake_up(true);
            }
        } else if requested_sleep == Some(true) && !body.is_sleeping() {
            body.sleep();
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
#[derive(QueryData)]
pub(crate) struct DynamicsInput {
    velocity: Option<&'static Velocity3d>,
    force: Option<&'static ExternalForce3d>,
    step_force: Option<&'static StepForce3d>,
    impulse: Option<&'static ExternalImpulse3d>,
    force_at_point: Option<&'static ExternalForceAtPoint3d>,
    impulse_at_point: Option<&'static ExternalImpulseAtPoint3d>,
    dominance: Option<&'static Dominance3d>,
    damping: Option<&'static Damping3d>,
    gravity_scale: Option<&'static GravityScale3d>,
    locked_axes: Option<&'static LockedAxes3d>,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl DynamicsInputItem<'_, '_> {
    #[cfg(feature = "baryx")]
    pub(crate) fn velocity_opt(&self) -> Option<Velocity3d> {
        self.velocity.copied()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn velocity_or_default(&self) -> Velocity3d {
        self.velocity.copied().unwrap_or_default()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn force_or_default(&self) -> ExternalForce3d {
        self.force.copied().unwrap_or_default()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn step_force_or_default(&self) -> StepForce3d {
        self.step_force.copied().unwrap_or_default()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn force_at_point_or_default(&self) -> ExternalForceAtPoint3d {
        self.force_at_point.copied().unwrap_or_default()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn impulse_opt(&self) -> Option<ExternalImpulse3d> {
        self.impulse.copied()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn impulse_at_point_opt(&self) -> Option<ExternalImpulseAtPoint3d> {
        self.impulse_at_point.copied()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn damping_or_default(&self) -> Damping3d {
        self.damping.copied().unwrap_or_default()
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn gravity_scale_or_default(&self) -> f32 {
        self.gravity_scale.copied().unwrap_or_default().0
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn dominance_or_default(&self) -> i8 {
        self.dominance.copied().unwrap_or_default().0
    }
    #[cfg(feature = "baryx")]
    pub(crate) fn locked_axes_or_default(&self) -> LockedAxes3d {
        self.locked_axes.copied().unwrap_or_default()
    }

    pub(crate) fn validate(&self) -> Result<(), PhysicsError3d> {
        if let Some(velocity) = self.velocity
            && (!velocity.linear.is_finite() || !velocity.angular.is_finite())
        {
            return Err(PhysicsError3d::InvalidVelocity);
        }
        if let Some(force) = self.force
            && (!force.force.is_finite() || !force.torque.is_finite())
        {
            return Err(PhysicsError3d::InvalidForce);
        }
        if let Some(force) = self.step_force
            && (!force.force.is_finite() || !force.torque.is_finite())
        {
            return Err(PhysicsError3d::InvalidForce);
        }
        if let Some(impulse) = self.impulse
            && (!impulse.impulse.is_finite() || !impulse.torque_impulse.is_finite())
        {
            return Err(PhysicsError3d::InvalidImpulse);
        }
        if self
            .force_at_point
            .is_some_and(|force| !force.force.is_finite() || !force.point.is_finite())
        {
            return Err(PhysicsError3d::InvalidForce);
        }
        if self
            .impulse_at_point
            .is_some_and(|impulse| !impulse.impulse.is_finite() || !impulse.point.is_finite())
        {
            return Err(PhysicsError3d::InvalidImpulse);
        }
        if let Some(damping) = self.damping
            && (!nonnegative_finite(damping.linear) || !nonnegative_finite(damping.angular))
        {
            return Err(PhysicsError3d::InvalidDamping);
        }
        if let Some(scale) = self.gravity_scale
            && !scale.0.is_finite()
        {
            return Err(PhysicsError3d::InvalidGravityScale);
        }
        Ok(())
    }

    #[cfg(feature = "rapier")]
    pub(super) fn synchronize(
        &self,
        native: &mut PhysicsWorld,
        handle: RigidBodyHandle,
        mass_changed: bool,
        last_velocity: Option<Velocity3d>,
    ) -> Result<ConsumedImpulses, PhysicsError3d> {
        let body = &mut native.bodies[handle];
        let dominance = self.dominance.copied().unwrap_or_default().0;
        if body.dominance_group() != dominance {
            body.set_dominance_group(dominance);
        }
        let authored_velocity = self
            .velocity
            .copied()
            .filter(|velocity| Some(*velocity) != last_velocity);
        if body.body_type() == RigidBodyType::KinematicVelocityBased {
            let velocity = self.velocity.copied().unwrap_or_default();
            if velocity != Velocity3d::from_native(body) {
                body.set_linvel(native_vector(velocity.linear), true);
                body.set_angvel(native_vector(velocity.angular), true);
            }
        }
        if !body.is_dynamic() {
            return Ok(ConsumedImpulses::default());
        }

        let locks = self.locked_axes.copied().unwrap_or_default();
        let damping = self.damping.copied().unwrap_or_default();
        let gravity_scale = self.gravity_scale.copied().unwrap_or_default().0;
        let force = self.force.copied().unwrap_or_default();
        let step_force = self.step_force.copied().unwrap_or_default();
        let force_at_point = self.force_at_point.copied().unwrap_or_default();
        let impulse = self
            .impulse
            .copied()
            .filter(|impulse| *impulse != ExternalImpulse3d::default());
        let impulse_at_point = self
            .impulse_at_point
            .copied()
            .filter(|impulse| impulse.impulse != Vec3::ZERO);
        let current_velocity = Velocity3d::from_native(body);
        let mut velocity = authored_velocity.unwrap_or(current_velocity);
        locks.constrain_velocity(&mut velocity);
        let axes = locks.native();
        if mass_changed {
            // Force application points and impulses use the updated center of mass immediately.
            body.recompute_mass_properties_from_colliders(&native.colliders);
        }
        let linear_force = native_vector(force.force + step_force.force + force_at_point.force);
        let lever = native_vector(force_at_point.point) - body.center_of_mass();
        let torque = native_vector(force.torque + step_force.torque)
            + lever.cross(native_vector(force_at_point.force));
        if !linear_force.is_finite() || !torque.is_finite() {
            return Err(PhysicsError3d::InvalidForce);
        }
        if body.locked_axes() != axes {
            body.set_locked_axes(axes, true);
        }
        if velocity != current_velocity {
            body.set_linvel(native_vector(velocity.linear), true);
            body.set_angvel(native_vector(velocity.angular), true);
        }
        if body.linear_damping() != damping.linear {
            body.set_linear_damping(damping.linear);
        }
        if body.angular_damping() != damping.angular {
            body.set_angular_damping(damping.angular);
        }
        if body.gravity_scale() != gravity_scale {
            body.set_gravity_scale(gravity_scale, true);
        }
        if body.user_force() != linear_force {
            body.reset_forces(true);
            body.add_force(linear_force, true);
        }
        if body.user_torque() != torque {
            body.reset_torques(true);
            body.add_torque(torque, true);
        }
        let step_force_consumed = step_force != StepForce3d::default();
        if body.mass() <= 0.0 {
            return Ok(ConsumedImpulses {
                step_force: step_force_consumed,
                ..ConsumedImpulses::default()
            });
        }
        if let Some(impulse) = impulse_at_point {
            let point = native_vector(impulse.point);
            let vector = native_vector(impulse.impulse);
            let lever = point - body.center_of_mass();
            if !lever.cross(vector).is_finite() {
                return Err(PhysicsError3d::InvalidImpulse);
            }
            body.apply_impulse_at_point(vector, point, true);
        }
        if let Some(impulse) = impulse {
            body.apply_impulse(native_vector(impulse.impulse), true);
            body.apply_torque_impulse(native_vector(impulse.torque_impulse), true);
        }
        Ok(ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
            step_force: step_force_consumed,
        })
    }
}

#[test]
fn mass_schema_rejects_invalid_values_and_centers() {
    assert!(MassProperties3d::density(1.0).validate_schema().is_ok());
    assert!(MassProperties3d::density(0.0).validate_schema().is_err());
    assert!(
        MassProperties3d::mass(f32::INFINITY)
            .validate_schema()
            .is_err()
    );
    assert!(
        MassProperties3d::mass(1.0)
            .with_center_of_mass(Vec3::NAN)
            .validate_schema()
            .is_err()
    );
}
