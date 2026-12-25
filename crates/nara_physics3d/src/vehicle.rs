//! Fixed-step raycast vehicles with a dynamic chassis and visual wheel children.
//!
//! Install `Physics3dPlugin`, add [`RaycastVehicle3d`] and a mass-supplying collider to
//! a scene root, and attach [`VehicleWheel3d`] entities directly to that root with `ChildOf`.
//! Cooked scene and prefab hierarchies bind the same wheel children to each spawned chassis.
//! The chassis uses local `+Y` up, `-Z` forward, and `+X` right.

#[cfg(any(feature = "rapier", feature = "baryx"))]
mod solver;

use std::f32::consts::FRAC_PI_2;

use nara_core::Vec3;
use nara_ecs::{
    Component, DetectChangesMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::{ComponentCodecError, Schema};
use nara_scene::spatial::Transform;

use crate::{CollisionLayerMask, RayHit3d, RigidBody3d, nonnegative_finite, positive_finite};

#[cfg(feature = "rapier")]
pub(crate) use solver::refresh_vehicle_queries;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) use solver::{
    Support, VehicleBodySnapshot, VehicleInputs, VehiclePhysicsBackend, VehicleStep,
    write_wheel_visuals,
};

/// Enables raycast suspension and tire forces on a dynamic chassis during fixed simulation.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[component(summary_tick)]
#[require(RigidBody3d = RigidBody3d::Dynamic, VehicleInput3d)]
#[schema(
    id = "nara.RaycastVehicle3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct RaycastVehicle3d {
    pub enabled: bool,
    /// Maximum center steering angle, in radians. Inner wheels may steer farther.
    #[schema(range(min_inclusive = 0.0))]
    pub max_steering_angle: f32,
    /// Load transferred across each axle per scene unit of left/right compression difference.
    #[schema(range(min_inclusive = 0.0))]
    pub anti_roll_stiffness: f32,
    /// Solid collision layers accepted by the suspension rays.
    pub ground_layers: CollisionLayerMask,
}

impl Default for RaycastVehicle3d {
    fn default() -> Self {
        Self {
            enabled: true,
            max_steering_angle: 0.52,
            anti_roll_stiffness: 8_000.0,
            ground_layers: CollisionLayerMask::ALL,
        }
    }
}

impl RaycastVehicle3d {
    pub(crate) fn is_valid(self) -> bool {
        (0.0..FRAC_PI_2).contains(&self.max_steering_angle)
            && nonnegative_finite(self.anti_roll_stiffness)
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.is_valid() {
            return Err(ComponentCodecError::Message(
                "vehicle steering must be in [0, pi/2) with finite nonnegative anti-roll stiffness"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Suspension and tire configuration on one visual-only, direct child of a chassis.
///
/// Positions and lengths use unscaled chassis coordinates. The solver aligns the wheel center,
/// the `+X` axle, and the projected `+Y` spoke in world space. The mesh still inherits the chassis
/// scale, so non-uniform scale can shear it. Put mesh-specific orientation on a child mesh.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[component(summary_tick, on_remove = reset_wheel_state)]
#[require(Transform, VehicleWheelState3d)]
#[schema(
    id = "nara.VehicleWheel3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct VehicleWheel3d {
    /// Origin of the suspension ray in chassis-local coordinates.
    pub mount: Vec3,
    /// Wheels on opposite sides with the same axle ID share anti-roll load.
    pub axle: u16,
    /// Steer around the mean longitudinal position of the non-steering wheels. Wheels behind
    /// the pivot steer in the opposite direction to achieve the same chassis turn.
    /// Layouts with no non-steering wheels use parallel steering.
    pub steerable: bool,
    #[schema(range(min_exclusive = 0.0))]
    pub radius: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub rest_length: f32,
    /// Travel inward from rest, at most `rest_length`.
    #[schema(range(min_inclusive = 0.0))]
    pub max_compression: f32,
    /// Travel outward from rest.
    #[schema(range(min_inclusive = 0.0))]
    pub max_droop: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub spring_stiffness: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub compression_damping: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub rebound_damping: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub max_suspension_force: f32,
    /// Longitudinal force request at full throttle. Zero leaves the wheel undriven.
    #[schema(range(min_inclusive = 0.0))]
    pub drive_force: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub brake_force: f32,
    /// Additional brake force at full handbrake. Zero leaves the wheel off the handbrake circuit.
    #[schema(range(min_inclusive = 0.0))]
    pub handbrake_force: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub longitudinal_grip: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub lateral_grip: f32,
    /// Slip angle at which lateral grip peaks, in radians.
    #[schema(range(min_exclusive = 0.0))]
    pub peak_slip_angle: f32,
    /// Fraction of peak lateral grip at a 90-degree slide.
    #[schema(range = 0.0..=1.0)]
    pub sliding_grip: f32,
}

impl Default for VehicleWheel3d {
    fn default() -> Self {
        Self {
            mount: Vec3::ZERO,
            axle: 0,
            steerable: false,
            radius: 0.32,
            rest_length: 0.42,
            max_compression: 0.26,
            max_droop: 0.2,
            spring_stiffness: 32_000.0,
            compression_damping: 3_600.0,
            rebound_damping: 4_000.0,
            max_suspension_force: 20_000.0,
            drive_force: 0.0,
            brake_force: 4_000.0,
            handbrake_force: 0.0,
            longitudinal_grip: 1.1,
            lateral_grip: 1.0,
            peak_slip_angle: 0.24,
            sliding_grip: 0.65,
        }
    }
}

impl VehicleWheel3d {
    pub(crate) fn is_valid(self) -> bool {
        self.mount.is_finite()
            && positive_finite(self.radius)
            && positive_finite(self.rest_length)
            && (self.rest_length + self.max_droop + self.radius).is_finite()
            && self.max_compression <= self.rest_length
            && positive_finite(self.peak_slip_angle)
            && self.peak_slip_angle < FRAC_PI_2
            && (0.0..=1.0).contains(&self.sliding_grip)
            && [
                self.max_compression,
                self.max_droop,
                self.spring_stiffness,
                self.compression_damping,
                self.rebound_damping,
                self.max_suspension_force,
                self.drive_force,
                self.brake_force,
                self.handbrake_force,
                self.longitudinal_grip,
                self.lateral_grip,
            ]
            .into_iter()
            .all(nonnegative_finite)
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.is_valid() {
            return Err(ComponentCodecError::Message(
                "invalid vehicle wheel mount, suspension travel, force, or grip settings".into(),
            ));
        }
        Ok(())
    }
}

fn reset_wheel_state(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(mut state) = world.get_mut::<VehicleWheelState3d>(context.entity) {
        state.set_if_neq(VehicleWheelState3d::default());
    }
}

/// Controls for the next fixed step. Inputs outside the documented ranges are clamped at runtime.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.VehicleInput3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct VehicleInput3d {
    /// Positive drives forward and negative drives in reverse.
    #[schema(range = -1.0..=1.0)]
    pub throttle: f32,
    /// Positive turns left and negative turns right.
    #[schema(range = -1.0..=1.0)]
    pub steering: f32,
    #[schema(range = 0.0..=1.0)]
    pub brake: f32,
    #[schema(range = 0.0..=1.0)]
    pub handbrake: f32,
}

/// Wheel readback from the most recent fixed step. Inactive wheels have their default state.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Schema)]
#[component(summary_tick)]
#[schema(
    id = "nara.VehicleWheelState3d",
    version = 1,
    group = "Physics",
    default,
    component_capabilities(inspect),
    field_capabilities(inspect)
)]
pub struct VehicleWheelState3d {
    pub active: bool,
    /// Mount-to-wheel-center distance in scene units.
    pub suspension_length: f32,
    /// Normal contact force including anti-roll load transfer.
    pub normal_load: f32,
    /// Local steering yaw about `+Y`, in radians.
    pub steering_angle: f32,
    /// Local spin about the steered `+X` axle, in radians.
    pub spin_angle: f32,
    /// Angular speed about the steered `+X` axle, in radians per second.
    pub angular_speed: f32,
    /// Latest suspension ground hit. The runtime entity is scoped to this world.
    #[schema(skip)]
    pub contact: Option<RayHit3d>,
}

#[test]
fn removing_a_wheel_clears_its_contact_without_a_physics_world() {
    let mut world = nara_ecs::World::new();
    let ground = world.spawn_empty().id();
    let mut wheel = world.spawn(VehicleWheel3d::default());
    wheel.get_mut::<VehicleWheelState3d>().unwrap().contact = Some(RayHit3d {
        entity: ground,
        distance: 0.5,
        point: Vec3::ZERO,
        normal: Vec3::Y,
    });
    wheel.remove::<VehicleWheel3d>();
    assert_eq!(
        wheel.get::<VehicleWheelState3d>(),
        Some(&VehicleWheelState3d::default())
    );
}
