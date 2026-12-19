use nara_core::Vec2;
use nara_ecs::{
    Component,
    bevy_ecs::{self, query::QueryData},
};
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use rapier2d::prelude::{
    LockedAxes, MassProperties, PhysicsWorld, RigidBody, RigidBodyHandle, RigidBodyType, Shape,
};

use crate::{PhysicsError2d, native_vector, nonnegative_finite, positive_finite, scene_vector};

/// Enables full continuous collision detection for a dynamic [`crate::RigidBody2d`].
///
/// Fast dynamic bodies already sweep static colliders automatically; adding this component upgrades
/// the body to also sweep kinematic and dynamic obstacles across a step. Adding or removing the
/// component changes the setting at the next fixed step.
#[derive(Component, Clone, Copy, Debug, Default, Schema)]
#[schema(id = "nara.Ccd2d", version = 1, group = "Physics", authoring_initial)]
#[component(summary_tick)]
pub struct Ccd2d;

/// World-space velocity input for dynamic and velocity-driven kinematic bodies.
///
/// Dynamic bodies write the resulting velocity back when this component is present. Kinematic
/// bodies use the authored velocity each tick and stop when the component is removed.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[schema(
    id = "nara.Velocity2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct Velocity2d {
    /// World-space velocity in scene units per second.
    pub linear: Vec2,
    /// Counterclockwise angular velocity in radians per second.
    pub angular: f32,
}

impl Velocity2d {
    #[must_use]
    pub const fn linear(velocity: Vec2) -> Self {
        Self {
            linear: velocity,
            angular: 0.0,
        }
    }

    pub(super) fn from_native(body: &RigidBody) -> Self {
        Self {
            linear: scene_vector(body.linvel()),
            angular: body.angvel(),
        }
    }
}

/// Force at a dynamic body's center of mass and torque, applied every fixed step.
///
/// Remove this component or set both fields to zero to stop applying the force and torque.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalForce2d {
    /// World-space force in mass * scene units / seconds².
    pub force: Vec2,
    /// Torque in mass * scene units² / seconds², positive counterclockwise.
    pub torque: f32,
}

/// A one-time impulse at a dynamic body's center of mass and an angular impulse.
///
/// Physics zeroes the fields after the fixed step that applies them. The values remain queued
/// while the entity is invalid, static, kinematic, or lacks a mass-supplying collider.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalImpulse2d {
    /// World-space impulse in mass * scene units / seconds.
    pub impulse: Vec2,
    /// Angular impulse in mass * scene units² / seconds, positive counterclockwise.
    pub torque_impulse: f32,
}

/// Dimensionless, finite, nonnegative coefficients for an entity's collider.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.PhysicsMaterial2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct PhysicsMaterial2d {
    /// Resistance to sliding.
    #[schema(range(min_inclusive = 0.0))]
    pub friction: f32,
    /// Resilience on impact. A value of zero is inelastic.
    #[schema(range(min_inclusive = 0.0))]
    pub restitution: f32,
}

impl Default for PhysicsMaterial2d {
    fn default() -> Self {
        Self::new(0.5, 0.0)
    }
}

impl PhysicsMaterial2d {
    #[must_use]
    pub const fn new(friction: f32, restitution: f32) -> Self {
        Self {
            friction,
            restitution,
        }
    }

    pub(super) fn validate(self) -> Result<(), PhysicsError2d> {
        if nonnegative_finite(self.friction) && nonnegative_finite(self.restitution) {
            Ok(())
        } else {
            Err(PhysicsError2d::InvalidMaterial)
        }
    }
}

/// Dynamic body velocity damping coefficients, in inverse seconds. Both default to zero.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[schema(
    id = "nara.Damping2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct Damping2d {
    #[schema(range(min_inclusive = 0.0))]
    pub linear: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub angular: f32,
}

/// Finite multiplier on gravity for a dynamic body. Defaults to `1.0`.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.GravityScale2d",
    version = 1,
    group = "Physics",
    transparent,
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct GravityScale2d(pub f32);

impl Default for GravityScale2d {
    fn default() -> Self {
        Self(1.0)
    }
}

/// Locks world-space translation axes and/or rotation for a dynamic body.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[schema(
    id = "nara.LockedAxes2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct LockedAxes2d {
    pub lock_translation_x: bool,
    pub lock_translation_y: bool,
    pub lock_rotation: bool,
}

impl LockedAxes2d {
    pub const ROTATION_LOCKED: Self = Self {
        lock_translation_x: false,
        lock_translation_y: false,
        lock_rotation: true,
    };

    fn native(self) -> LockedAxes {
        let mut axes = LockedAxes::empty();
        axes.set(LockedAxes::TRANSLATION_LOCKED_X, self.lock_translation_x);
        axes.set(LockedAxes::TRANSLATION_LOCKED_Y, self.lock_translation_y);
        axes.set(LockedAxes::ROTATION_LOCKED_Z, self.lock_rotation);
        axes
    }

    fn constrain_velocity(self, velocity: &mut Velocity2d) {
        if self.lock_translation_x {
            velocity.linear.x = 0.0;
        }
        if self.lock_translation_y {
            velocity.linear.y = 0.0;
        }
        if self.lock_rotation {
            velocity.angular = 0.0;
        }
    }
}

/// A persistent world-space force applied at a world-space point, producing force and torque.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalForceAtPoint2d {
    pub force: Vec2,
    pub point: Vec2,
}

/// A queued world-space impulse at a world-space point. Physics clears it once applied.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct ExternalImpulseAtPoint2d {
    pub impulse: Vec2,
    pub point: Vec2,
}

/// An explicit collider mass or a density scaled by the shape's area.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum ColliderMass2d {
    #[schema(discriminant = 0)]
    Mass(f32),
    #[schema(discriminant = 1)]
    Density(f32),
}

/// Overrides collider-derived mass. Inertia follows the shape at the specified mass or density.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.MassProperties2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[component(summary_tick)]
pub struct MassProperties2d {
    pub mass: ColliderMass2d,
    /// Optional center of mass in body-local scene coordinates.
    pub center_of_mass: Option<Vec2>,
}

impl Default for MassProperties2d {
    fn default() -> Self {
        Self::density(1.0)
    }
}

impl MassProperties2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.validate().map_err(|_| {
            ComponentCodecError::invalid_field(
                "mass",
                "a positive finite mass or density and finite center of mass",
            )
        })
    }
    #[must_use]
    pub const fn mass(mass: f32) -> Self {
        Self {
            mass: ColliderMass2d::Mass(mass),
            center_of_mass: None,
        }
    }

    #[must_use]
    pub const fn density(density: f32) -> Self {
        Self {
            mass: ColliderMass2d::Density(density),
            center_of_mass: None,
        }
    }

    #[must_use]
    pub const fn with_center_of_mass(mut self, center: Vec2) -> Self {
        self.center_of_mass = Some(center);
        self
    }

    pub(super) fn validate(self) -> Result<(), PhysicsError2d> {
        let (ColliderMass2d::Mass(value) | ColliderMass2d::Density(value)) = self.mass;
        if !positive_finite(value)
            || self
                .center_of_mass
                .is_some_and(|center| !center.is_finite())
        {
            return Err(PhysicsError2d::InvalidMassProperties);
        }
        Ok(())
    }

    pub(super) fn native(self, shape: &dyn Shape) -> Result<MassProperties, PhysicsError2d> {
        let mut mass = match self.mass {
            ColliderMass2d::Mass(value) => {
                let mut properties = shape.mass_properties(1.0);
                properties.set_mass(value, true);
                properties
            }
            ColliderMass2d::Density(value) => shape.mass_properties(value),
        };
        if let Some(center) = self.center_of_mass {
            mass.local_com = native_vector(center);
        }
        let inertia = mass.principal_inertia();
        if !positive_finite(mass.mass()) || !mass.local_com.is_finite() || !positive_finite(inertia)
        {
            return Err(PhysicsError2d::InvalidMassProperties);
        }
        Ok(mass)
    }
}

/// Contact solver dominance. A body with a higher group is unaffected by a lower group's forces.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[schema(
    id = "nara.Dominance2d",
    version = 1,
    group = "Physics",
    transparent,
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct Dominance2d(pub i8);

#[derive(Default)]
pub(super) struct ConsumedImpulses {
    pub(super) center: bool,
    pub(super) at_point: bool,
}

#[derive(QueryData)]
pub(super) struct DynamicsInput {
    velocity: Option<&'static Velocity2d>,
    force: Option<&'static ExternalForce2d>,
    impulse: Option<&'static ExternalImpulse2d>,
    force_at_point: Option<&'static ExternalForceAtPoint2d>,
    impulse_at_point: Option<&'static ExternalImpulseAtPoint2d>,
    dominance: Option<&'static Dominance2d>,
    damping: Option<&'static Damping2d>,
    gravity_scale: Option<&'static GravityScale2d>,
    locked_axes: Option<&'static LockedAxes2d>,
}

impl DynamicsInputItem<'_, '_> {
    pub(super) fn validate(&self) -> Result<(), PhysicsError2d> {
        if let Some(velocity) = self.velocity
            && (!velocity.linear.is_finite() || !velocity.angular.is_finite())
        {
            return Err(PhysicsError2d::InvalidVelocity);
        }
        if let Some(force) = self.force
            && (!force.force.is_finite() || !force.torque.is_finite())
        {
            return Err(PhysicsError2d::InvalidForce);
        }
        if let Some(impulse) = self.impulse
            && (!impulse.impulse.is_finite() || !impulse.torque_impulse.is_finite())
        {
            return Err(PhysicsError2d::InvalidImpulse);
        }
        if self
            .force_at_point
            .is_some_and(|force| !force.force.is_finite() || !force.point.is_finite())
        {
            return Err(PhysicsError2d::InvalidForce);
        }
        if self
            .impulse_at_point
            .is_some_and(|impulse| !impulse.impulse.is_finite() || !impulse.point.is_finite())
        {
            return Err(PhysicsError2d::InvalidImpulse);
        }
        if let Some(damping) = self.damping
            && (!nonnegative_finite(damping.linear) || !nonnegative_finite(damping.angular))
        {
            return Err(PhysicsError2d::InvalidDamping);
        }
        if let Some(scale) = self.gravity_scale
            && !scale.0.is_finite()
        {
            return Err(PhysicsError2d::InvalidGravityScale);
        }
        Ok(())
    }

    pub(super) fn synchronize(
        &self,
        native: &mut PhysicsWorld,
        handle: RigidBodyHandle,
        mass_changed: bool,
    ) -> Result<ConsumedImpulses, PhysicsError2d> {
        // Mutable indexing queues a Rapier modification even if no setter runs.
        // ECS writeback dirties moving bodies, so compare before borrowing mutably.
        let dominance = self.dominance.copied().unwrap_or_default().0;
        if native.bodies[handle].dominance_group() != dominance {
            native.bodies[handle].set_dominance_group(dominance);
        }
        if native.bodies[handle].body_type() == RigidBodyType::KinematicVelocityBased {
            let velocity = self.velocity.copied().unwrap_or_default();
            if velocity != Velocity2d::from_native(&native.bodies[handle]) {
                native.bodies[handle].set_linvel(native_vector(velocity.linear), true);
                native.bodies[handle].set_angvel(velocity.angular, true);
            }
        }
        if !native.bodies[handle].is_dynamic() {
            return Ok(ConsumedImpulses::default());
        }

        let locks = self.locked_axes.copied().unwrap_or_default();
        let damping = self.damping.copied().unwrap_or_default();
        let gravity_scale = self.gravity_scale.copied().unwrap_or_default().0;
        let force = self.force.copied().unwrap_or_default();
        let force_at_point = self.force_at_point.copied().unwrap_or_default();
        let impulse = self
            .impulse
            .copied()
            .filter(|impulse| *impulse != ExternalImpulse2d::default());
        let impulse_at_point = self
            .impulse_at_point
            .copied()
            .filter(|impulse| impulse.impulse != Vec2::ZERO);
        let current_velocity = Velocity2d::from_native(&native.bodies[handle]);
        let mut velocity = self.velocity.copied().unwrap_or(current_velocity);
        locks.constrain_velocity(&mut velocity);
        let axes = locks.native();
        if mass_changed {
            // Force application points and impulses use the updated center of mass immediately.
            native.bodies[handle].recompute_mass_properties_from_colliders(&native.colliders);
        }
        let linear_force = native_vector(force.force + force_at_point.force);
        let lever = native_vector(force_at_point.point) - native.bodies[handle].center_of_mass();
        let torque = force.torque + lever.perp_dot(native_vector(force_at_point.force));
        if !linear_force.is_finite() || !torque.is_finite() {
            return Err(PhysicsError2d::InvalidForce);
        }
        if native.bodies[handle].locked_axes() != axes {
            native.bodies[handle].set_locked_axes(axes, true);
        }
        if velocity != current_velocity {
            native.bodies[handle].set_linvel(native_vector(velocity.linear), true);
            native.bodies[handle].set_angvel(velocity.angular, true);
        }
        if native.bodies[handle].linear_damping() != damping.linear {
            native.bodies[handle].set_linear_damping(damping.linear);
        }
        if native.bodies[handle].angular_damping() != damping.angular {
            native.bodies[handle].set_angular_damping(damping.angular);
        }
        if native.bodies[handle].gravity_scale() != gravity_scale {
            native.bodies[handle].set_gravity_scale(gravity_scale, true);
        }
        if native.bodies[handle].user_force() != linear_force {
            native.bodies[handle].reset_forces(true);
            native.bodies[handle].add_force(linear_force, true);
        }
        if native.bodies[handle].user_torque() != torque {
            native.bodies[handle].reset_torques(true);
            native.bodies[handle].add_torque(torque, true);
        }
        if native.bodies[handle].mass() <= 0.0 {
            return Ok(ConsumedImpulses::default());
        }
        if let Some(impulse) = impulse_at_point {
            let point = native_vector(impulse.point);
            let vector = native_vector(impulse.impulse);
            let lever = point - native.bodies[handle].center_of_mass();
            if !lever.perp_dot(vector).is_finite() {
                return Err(PhysicsError2d::InvalidImpulse);
            }
            native.bodies[handle].apply_impulse_at_point(vector, point, true);
        }
        if let Some(impulse) = impulse {
            native.bodies[handle].apply_impulse(native_vector(impulse.impulse), true);
            native.bodies[handle].apply_torque_impulse(impulse.torque_impulse, true);
        }
        Ok(ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
        })
    }
}
