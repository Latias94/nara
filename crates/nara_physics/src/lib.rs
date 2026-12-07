//! Fixed-step and stateless query contracts shared by the 2D and 3D physics crates.

mod area;
mod provenance;
mod static_query;

pub use area::{
    AreaOverlaps, AreaProperty, PhysicsAreaEvent2d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode,
    submerged_fraction,
};
pub use provenance::PhysicsProvenance;
pub use static_query::{
    StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact, StaticShapeContacts,
};

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, PluginError};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Res, ResMut, Resource, SystemSet,
    bevy_ecs::{
        self,
        message::{Message, Messages},
    },
};

/// A collider pair began or ended contact or sensor overlap. Pairs use entity order.
/// A stopped pair can refer to a collider that has been despawned. The buffer retains the
/// current and previous frames with fixed steps, including frames that run several ticks.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionEvent {
    Started(Entity, Entity),
    Stopped(Entity, Entity),
}

/// A sensor overlap pair began or ended. Pairs use entity order.
/// Emitted whenever at least one collider in the pair is a sensor.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorEvent {
    Entered(Entity, Entity),
    Exited(Entity, Entity),
}

/// Per-entity visual transform interpolation mode between fixed physics steps.
///
/// Attaching this component overrides [`PhysicsInterpolationSettings::default_mode`].
/// `Default` selects [`Self::Interpolate`] so spawning `(RigidBody, PhysicsInterpolation::default())`
/// enables smooth high-refresh rendering immediately.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PhysicsInterpolation {
    /// Do not smooth visual transforms between fixed physics ticks.
    None,
    /// Smoothly interpolate visual transforms from the previous fixed pose to the current pose
    /// using [`nara_app::RenderTime::interpolation_alpha`].
    #[default]
    Interpolate,
    /// Predict visual transforms ahead of the current fixed pose using the latest step delta
    /// and [`nara_app::RenderTime::interpolation_alpha`].
    Extrapolate,
}

/// World-wide default interpolation mode for physics bodies without an explicit
/// [`PhysicsInterpolation`] component.
///
/// Defaults to [`PhysicsInterpolation::None`] so headless deterministic simulations read exact
/// post-step transforms; interactive games can set [`Self::interpolated()`].
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicsInterpolationSettings {
    pub default_mode: PhysicsInterpolation,
}

impl Default for PhysicsInterpolationSettings {
    fn default() -> Self {
        Self {
            default_mode: PhysicsInterpolation::None,
        }
    }
}

impl PhysicsInterpolationSettings {
    #[must_use]
    pub const fn interpolated() -> Self {
        Self {
            default_mode: PhysicsInterpolation::Interpolate,
        }
    }

    #[must_use]
    pub const fn extrapolated() -> Self {
        Self {
            default_mode: PhysicsInterpolation::Extrapolate,
        }
    }

    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            default_mode: PhysicsInterpolation::None,
        }
    }
}

/// Physics systems run in dimension order within [`FixedUpdateSet::Simulate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum PhysicsStep {
    TwoD,
    ThreeD,
}

#[derive(Resource, Default)]
struct SharedPhysicsInstalled;

/// Installs the shared collision & sensor event lifecycles once when either dimension is enabled.
pub fn install_collision_events(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<SharedPhysicsInstalled>() {
        return Ok(());
    }
    app.init_resource::<Messages<CollisionEvent>>()?
        .init_resource::<Messages<SensorEvent>>()?
        .init_resource::<PhysicsInterpolationSettings>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            (PhysicsStep::TwoD, PhysicsStep::ThreeD)
                .chain()
                .in_set(FixedUpdateSet::Simulate),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            advance_events
                .in_set(FixedUpdateSet::Simulate)
                .before(PhysicsStep::TwoD)
                .before(PhysicsStep::ThreeD),
        )?
        .init_resource::<SharedPhysicsInstalled>()?;
    Ok(())
}

fn advance_events(
    time: Res<FixedTime>,
    mut collisions: ResMut<Messages<CollisionEvent>>,
    mut sensors: ResMut<Messages<SensorEvent>>,
) {
    if time.steps_this_frame() == 1 {
        collisions.update();
        sensors.update();
    }
}

/// The 32 collision layers supported by both physics backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(bitmask(bits = 32, registry = "collision_layers"))]
pub struct CollisionLayerMask(pub u32);

impl CollisionLayerMask {
    pub const ALL: Self = Self(u32::MAX);
}
