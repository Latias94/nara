use nara_core::Vec3;
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

#[cfg(any(feature = "rapier", feature = "baryx"))]
use crate::nonnegative_finite;
use crate::{CollisionLayerMask, PhysicsAreaOverrideMode, Sensor3d};

/// Radial acceleration centered at an offset in the area collider's local space.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct PointGravity3d {
    pub center_offset: Vec3,
    /// Acceleration toward the center at `unit_distance`. Negative values repel.
    pub strength: f32,
    /// Reference distance for inverse-square falloff. Zero gives constant acceleration.
    pub unit_distance: f32,
    /// Positive distance floor for the inverse-square falloff.
    pub min_distance: f32,
}

impl Default for PointGravity3d {
    fn default() -> Self {
        Self {
            center_offset: Vec3::ZERO,
            strength: 0.0,
            unit_distance: 0.0,
            min_distance: 0.01,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PointGravity3d {
    fn is_valid(self) -> bool {
        self.center_offset.is_finite()
            && self.strength.is_finite()
            && nonnegative_finite(self.unit_distance)
            && crate::positive_finite(self.min_distance)
    }
}

/// Buoyancy and damping for the submerged fraction of a body's world bounds.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct Buoyancy3d {
    /// Mass per unit volume. Density `1.0` matches a default-density body.
    pub fluid_density: f32,
    /// Absolute fluid height, independent of floating-origin rebases.
    /// `None` uses the area collider's world AABB maximum Y.
    pub surface_y: Option<f32>,
    /// Extra linear damping at full submersion, in inverse seconds.
    pub linear_drag: f32,
    /// Extra angular damping at full submersion, in inverse seconds.
    pub angular_drag: f32,
}

impl Default for Buoyancy3d {
    fn default() -> Self {
        Self {
            fluid_density: 1.0,
            surface_y: None,
            linear_drag: 0.0,
            angular_drag: 0.0,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Buoyancy3d {
    fn is_valid(self) -> bool {
        nonnegative_finite(self.fluid_density)
            && self.surface_y.is_none_or(f32::is_finite)
            && nonnegative_finite(self.linear_drag)
            && nonnegative_finite(self.angular_drag)
    }
}

/// Applies local effects to dynamic bodies overlapping this entity's sensor collider.
///
/// Bilateral collision groups and `affected_layers` both apply. Gravity and damping resolve
/// independently against the body's authored settings. Wind, buoyancy, and fluid drag add
/// across all overlapping areas. Invalid areas report through `PhysicsWorld3d::body_error`.
/// Spawning an area supplies [`Sensor3d`]. Also give the entity a collider shape.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[require(Sensor3d)]
#[schema(
    id = "nara.PhysicsArea3d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct PhysicsArea3d {
    /// Higher values apply first. Ties follow ascending entity identity order.
    pub priority: i32,
    pub affected_layers: CollisionLayerMask,
    pub gravity_mode: PhysicsAreaOverrideMode,
    /// World-space acceleration in scene units per second squared.
    pub gravity: Option<Vec3>,
    /// Adds radial acceleration to this area's directional gravity contribution.
    pub point_gravity: Option<PointGravity3d>,
    pub linear_damping_mode: PhysicsAreaOverrideMode,
    /// Linear velocity damping, in inverse seconds.
    pub linear_damping: Option<f32>,
    pub angular_damping_mode: PhysicsAreaOverrideMode,
    /// Angular velocity damping, in inverse seconds.
    pub angular_damping: Option<f32>,
    /// World-space acceleration, in scene units per second squared, independent of body mass.
    pub wind_acceleration: Vec3,
    pub buoyancy: Option<Buoyancy3d>,
    pub enabled: bool,
}

impl Default for PhysicsArea3d {
    fn default() -> Self {
        Self {
            priority: 0,
            affected_layers: CollisionLayerMask::ALL,
            gravity_mode: PhysicsAreaOverrideMode::Combine,
            gravity: None,
            point_gravity: None,
            linear_damping_mode: PhysicsAreaOverrideMode::Combine,
            linear_damping: None,
            angular_damping_mode: PhysicsAreaOverrideMode::Combine,
            angular_damping: None,
            wind_acceleration: Vec3::ZERO,
            buoyancy: None,
            enabled: true,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PhysicsArea3d {
    pub(crate) fn is_valid(self) -> bool {
        self.gravity.is_none_or(Vec3::is_finite)
            && self.point_gravity.is_none_or(PointGravity3d::is_valid)
            && self.linear_damping.is_none_or(nonnegative_finite)
            && self.angular_damping.is_none_or(nonnegative_finite)
            && self.wind_acceleration.is_finite()
            && self.buoyancy.is_none_or(Buoyancy3d::is_valid)
    }
}
