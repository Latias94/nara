//! Fixed-step 2D physics for Nara's ECS. Distances and velocities use scene units and seconds.
//! Disable the `rapier` and `baryx` backend features to use the component schemas without a solver.
#![cfg_attr(
    any(feature = "rapier", feature = "baryx"),
    doc = r#"
Install [`Physics2dPlugin`] and spawn [`RigidBody2d`] with [`Collider2d`]
or [`CompoundCollider2d`]. Systems before [`Physics2dSet::Step`] can author kinematic
targets and dynamic inputs. Systems after it can read collision messages, queries, scene
transforms, and dynamic velocities from the latest step.
[`Joint2d`] connects simulated bodies. [`Ccd2d`] enables continuous collision detection for
fast dynamic bodies.
Add [`CharacterMotor2d`] and a [`Collider2d`] to drive a root kinematic body. Read the
result in [`CharacterState2d`]. Read fixed messages after [`nara_app::FixedSimSet::PhysicsStep`].
Use [`PhysicsInterpolation`] to smooth local transforms for rendering. Fixed gameplay can read
committed poses through [`PhysicsWorld2d::body_pose`] or author motion in fixed preparation,
after [`Physics2dSet::RestoreTransforms`].

```
use std::time::Duration;

use nara_app::App;
use nara_core::Vec2;
use nara_physics2d::{Collider2d, Physics2dPlugin, RigidBody2d};
use nara_scene::spatial::Transform;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let mut app = App::new();
app.add_plugins(Physics2dPlugin)?;
app.world_mut()?.spawn((
    Transform::from_xy(0.0, -0.5),
    Collider2d::rect(Vec2::new(16.0, 1.0)),
));
let ball = app.world_mut()?.spawn((
    Transform::from_xy(0.0, 3.0),
    RigidBody2d::Dynamic,
    Collider2d::circle(0.5),
)).id();
app.step_fixed(Duration::from_millis(16))?;
assert!(app.world().get::<Transform>(ball).unwrap().translation.y < 3.0);
# Ok(())
# }
```
"#
)]

mod area;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod backend;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod character;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod compound;
#[cfg(all(feature = "debug-draw", any(feature = "rapier", feature = "baryx")))]
mod debug_draw;
#[cfg(all(test, any(feature = "rapier", feature = "baryx")))]
mod determinism_tests;
mod dynamics;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod events;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod joint;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod motor;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod one_way;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod platformer;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod query;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod shape;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod simulation;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod tilemap;

#[cfg(all(test, any(feature = "rapier", feature = "baryx")))]
mod ergonomics_tests;

#[cfg(any(feature = "rapier", feature = "baryx"))]
pub mod stateless;

#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_app::{
    App, CoreStage, FixedSimSet, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_core::Vec2;
use nara_ecs::Component;
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_ecs::{Entity, IntoScheduleConfigs, SystemSet};
use nara_reflect::Schema;
use nara_scene::spatial::Transform;
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_scene::spatial::{
    OriginRebaseHandlerSet, SpatialFixedSet, SpatialPropagation, SpatialRestoreSet, SpatialSet,
    WorldOriginRebase, propagate_spatial, register_spatial,
};
#[cfg(feature = "rapier")]
use rapier2d::{
    math::{Pose, Vector},
    prelude::{Group, InteractionGroups, InteractionTestMode, SharedShape},
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
use thiserror::Error;

pub use area::{Buoyancy2d, PhysicsArea2d, PointGravity2d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use character::CharacterMovement;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use compound::{
    CompoundBox2d, CompoundCollider2d, CompoundPart2d, GridRect, merge_solid_grid_rects,
};
#[cfg(all(feature = "debug-draw", any(feature = "rapier", feature = "baryx")))]
pub use debug_draw::{
    PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin, draw_physics_world_2d, merged_tiles_2d,
};
pub use dynamics::{
    Ccd2d, ColliderMass2d, Damping2d, Dominance2d, GravityScale2d, LockedAxes2d, MassProperties2d,
    Velocity2d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use dynamics::{
    ExternalForce2d, ExternalForceAtPoint2d, ExternalImpulse2d, ExternalImpulseAtPoint2d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use events::{
    CollisionEvent2d, ContactEvent2d, ContactForceEvent2d, ImpactEvent2d, PhysicsAreaEvent2d,
    SensorEvent2d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use joint::{Joint2d, JointKind2d, JointMotor2d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use motor::{CharacterMotor2d, CharacterMotorMode2d, CharacterMovement2d, CharacterState2d};
pub use nara_physics::{
    CharacterPosture, CharacterPush, CollisionGroups2d, CollisionLayerMask, ContactManifold,
    ContactPair, ContactPoint, CoyoteTimer, JumpBuffer, JumpTimers, PhysicsAreaOverrideMode,
    PhysicsBackend, PhysicsInterpolation, PhysicsInterpolationSettings, PhysicsMaterial,
    RigidBodyMode,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use one_way::OneWayPassThrough2d;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use platformer::{
    PlatformerAutostep, PlatformerCharacter, PlatformerConfig, PlatformerMovement,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use query::{
    PhysicsQueryFilter2d, PointProjection2d, PreparedShape2d, RayHit2d, ShapeHit2d,
    TopDownCharacter,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use shape::{Collider2d, resolve_authored_collider, resolve_authored_shape};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use simulation::{
    ColliderGeometry2d, ColliderSpec as CommittedCollider2d, CompoundColliderGeometry2d,
    Physics2dConfig, PhysicsCheckpoint2d, PhysicsWorld2d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use tilemap::{
    TILEMAP_ONE_WAY_GROUP, TILEMAP_SOLID_GROUP, TileCollision2d, TilemapColliderCheckpoint2d,
    TilemapColliderGrid2d, TilemapColliders2d,
};

/// Bodies, colliders, controllers, and queries for fixed-step 2D gameplay.
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub mod prelude {
    pub use crate::{
        Buoyancy2d, Ccd2d, CharacterMotor2d, CharacterMotorMode2d, CharacterMovement,
        CharacterMovement2d, CharacterPosture, CharacterPush, CharacterState2d, Collider2d,
        CollisionEvent2d, CollisionGroups2d, CollisionLayerMask, CompoundBox2d, CompoundCollider2d,
        CompoundPart2d, ContactEvent2d, ContactForceEvent2d, ContactManifold, ContactPair,
        ContactPoint, CoyoteTimer, Damping2d, Dominance2d, ExternalForce2d, ExternalForceAtPoint2d,
        ExternalImpulse2d, ExternalImpulseAtPoint2d, GravityScale2d, ImpactEvent2d, Joint2d,
        JointKind2d, JointMotor2d, JumpBuffer, JumpTimers, LockedAxes2d, MassProperties2d,
        OneWayCollider2d, OneWayPassThrough2d, Physics2dBackendPlugin, Physics2dConfig,
        Physics2dPlugin, Physics2dSet, PhysicsArea2d, PhysicsAreaEvent2d, PhysicsAreaOverrideMode,
        PhysicsBackend, PhysicsDisablePolicy2d, PhysicsError2d, PhysicsInterpolation,
        PhysicsInterpolationSettings, PhysicsMaterial, PhysicsPose2d, PhysicsQueryFilter2d,
        PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter, PlatformerConfig,
        PlatformerMovement, PointGravity2d, PointProjection2d, PreparedShape2d, RayHit2d,
        RigidBody2d, RigidBodyMode, Sensor2d, SensorEvent2d, ShapeHit2d, TILEMAP_ONE_WAY_GROUP,
        TILEMAP_SOLID_GROUP, Teleport2d, TileCollision2d, TilemapColliderGrid2d,
        TilemapColliders2d, TopDownCharacter, Velocity2d,
    };
    #[cfg(feature = "debug-draw")]
    pub use crate::{PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin};
}

/// Stable ID for this plugin in Nara plugin groups.
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub const PHYSICS_2D_PLUGIN_ID: PluginId = PluginId::new("nara.physics2d");
#[cfg(feature = "rapier")]
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::rapier("rapier2d", rapier2d::VERSION, "dim2");
#[cfg(all(not(feature = "rapier"), feature = "baryx"))]
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance = BARYX_PHYSICS_PROVENANCE;
#[cfg(feature = "baryx")]
pub const BARYX_PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::baryx("baryx-2d", "0.7.0", "dim2");
#[cfg(feature = "rapier")]
const _: () = assert!(rapier2d::math::SIMD_WIDTH == 4);
#[cfg(any(feature = "rapier", feature = "baryx"))]
const PHYSICS_2D_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PHYSICS_2D_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);

/// System sets for preparing and stepping 2D physics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub enum Physics2dSet {
    /// Restores authoritative local poses before fixed-step gameplay prepares motion.
    RestoreTransforms,
    /// Drives characters, steps physics, and publishes results.
    Step,
    /// Sweeps against refreshed static colliders and committed moving bodies.
    /// Networked Baryx uses only the last committed world.
    DriveCharacters,
    /// Synchronizes ECS inputs, steps the active physics solver, and publishes poses, velocities, and messages.
    SimulateBodies,
}

/// Installs fixed-step 2D physics with an explicitly selected [`PhysicsBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Physics2dBackendPlugin {
    pub backend: PhysicsBackend,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Default for Physics2dBackendPlugin {
    fn default() -> Self {
        Self {
            backend: backend::default_compiled_backend(),
        }
    }
}

/// Installs fixed-step physics and the [`CollisionEvent2d`] message stream using the default
/// compiled backend (`Rapier` when `rapier` is enabled, or `Baryx` in `baryx`-only builds).
///
/// The plugin handles spatial propagation before and after its fixed step. Games that change
/// transforms in frame schedules can also run [`propagate_spatial`] in `PostUpdate`.
#[derive(Clone, Copy, Debug, Default)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Physics2dPlugin;

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Physics2dPlugin {
    /// Returns the default compiled [`PhysicsBackend`] for this build (`Rapier` when enabled,
    /// otherwise `Baryx`).
    #[must_use]
    pub const fn default_backend() -> PhysicsBackend {
        backend::default_compiled_backend()
    }

    /// Returns a plugin configured to initialize [`PhysicsWorld2d`] with `backend`.
    #[must_use]
    pub const fn with_backend(backend: PhysicsBackend) -> Physics2dBackendPlugin {
        Physics2dBackendPlugin { backend }
    }

    /// Returns a plugin configured to initialize [`PhysicsWorld2d`] with the `baryx-2d` solver.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub const fn baryx() -> Physics2dBackendPlugin {
        Physics2dBackendPlugin {
            backend: PhysicsBackend::Baryx,
        }
    }

    /// Returns a plugin configured to initialize [`PhysicsWorld2d`] with the `rapier2d` solver.
    #[cfg(feature = "rapier")]
    #[must_use]
    pub const fn rapier() -> Physics2dBackendPlugin {
        Physics2dBackendPlugin {
            backend: PhysicsBackend::Rapier,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn build_physics2d_plugin(
    app: &mut App,
    backend: PhysicsBackend,
    explicit: bool,
) -> Result<(), PluginError> {
    events::install_messages(app)?;
    app.register_fixed_checkpoint::<PhysicsDisablePolicy2d>()?;
    app.register_fixed_checkpoint::<JointMotor2d>()?;
    app.register_fixed_checkpoint::<CompoundCollider2d>()?;
    nara_physics::install_physics_schedule(app)?;
    #[cfg(feature = "scene-runtime")]
    nara_scene::install_tilemap_resolution(app)?;
    let hydrate_grids = || {
        let hydrate = tilemap::hydrate_live_tilemap_colliders;
        #[cfg(feature = "scene-runtime")]
        let hydrate = (hydrate, tilemap::hydrate_scene_tilemap_colliders).chain();
        hydrate
    };
    app.init_resource::<Physics2dConfig>()?;
    if let Some(existing) = app.world().get_resource::<PhysicsWorld2d>() {
        if explicit && existing.backend() != backend {
            return Err(setup_error(format!(
                "Physics2dPlugin requested backend {backend:?}, but PhysicsWorld2d already uses {:?}",
                existing.backend()
            )));
        }
    } else {
        let physics = PhysicsWorld2d::try_with_backend(backend).map_err(setup_error)?;
        app.insert_resource(physics)?;
    }
    app.init_resource::<simulation::Membership>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            (
                Physics2dSet::RestoreTransforms
                    .in_set(SpatialFixedSet::RestorePhysics2d)
                    .before(SpatialFixedSet::RestorePhysics3d)
                    .before(FixedUpdateSet::Prepare),
                Physics2dSet::Step.in_set(FixedUpdateSet::Simulate),
                Physics2dSet::DriveCharacters
                    .in_set(Physics2dSet::Step)
                    .in_set(FixedSimSet::CharacterMotor)
                    .in_set(SpatialFixedSet::DriveCharacters2d)
                    .before(SpatialFixedSet::DriveCharacters3d),
                Physics2dSet::SimulateBodies
                    .in_set(Physics2dSet::Step)
                    .in_set(SpatialFixedSet::Physics2d)
                    .in_set(nara_physics::PhysicsStep::TwoD),
            ),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                shape::hydrate_shapes,
                simulation::configure_world,
                simulation::restore_physics_transforms,
            )
                .chain()
                .in_set(Physics2dSet::RestoreTransforms),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            simulation::interpolate_physics_transforms
                .in_set(SpatialSet::Restore)
                .in_set(SpatialRestoreSet::Interpolate2d)
                .before(SpatialRestoreSet::Interpolate3d),
        )?
        .add_systems(
            WorldOriginRebase,
            simulation::rebase_physics.in_set(OriginRebaseHandlerSet::Physics2d),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                propagate_physics_spatial,
                tilemap::reclaim_retired_tilemap_colliders,
                tilemap::retire_disabled_tilemap_colliders,
                hydrate_grids(),
                propagate_physics_spatial,
                simulation::refresh_membership::<true>,
                simulation::sync_static_queries,
            )
                .chain()
                .in_set(Physics2dSet::Step)
                .in_set(FixedSimSet::CharacterMotor)
                .before(Physics2dSet::DriveCharacters),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            motor::drive_characters.in_set(Physics2dSet::DriveCharacters),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                propagate_physics_spatial,
                tilemap::reclaim_retired_tilemap_colliders,
                tilemap::retire_disabled_tilemap_colliders,
                hydrate_grids(),
                propagate_physics_spatial,
                simulation::refresh_membership::<false>,
                simulation::step_physics,
                simulation::write_back_dynamic_state,
                propagate_physics_spatial,
            )
                .chain()
                .in_set(Physics2dSet::SimulateBodies),
        )?;
    register_spatial(app.world_mut()?);
    register_schemas(app)
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Plugin for Physics2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_2D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        build_physics2d_plugin(app, backend::default_compiled_backend(), false)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_schemas(app)
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Plugin for Physics2dBackendPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_2D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        build_physics2d_plugin(app, self.backend, true)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_schemas(app)
    }
}

macro_rules! physics_components {
    ($visit:ident) => {
        $visit!(
            PhysicsArea2d,
            OneWayCollider2d,
            CollisionGroups2d,
            PhysicsMaterial,
            Damping2d,
            GravityScale2d,
            LockedAxes2d,
            Ccd2d,
            Dominance2d,
            MassProperties2d,
            Velocity2d,
            Sensor2d,
            RigidBody2d,
        )
    };
}

/// Returns the built-in physics authoring catalog.
pub fn builtin_physics2d_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    macro_rules! schemas {
        ($($component:ty,)*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    physics_components!(schemas)
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn register_schemas(app: &mut App) -> Result<(), PluginError> {
    #[cfg(not(feature = "scene-runtime"))]
    use nara_reflect::RegisterSchema as _;

    macro_rules! register {
        ($($component:ty,)*) => {{ $(
            #[cfg(feature = "scene-runtime")]
            nara_scene::register_builtin_scene_component::<$component>(app).map_err(setup_error)?;
            #[cfg(not(feature = "scene-runtime"))]
            if nara_reflect::component_registry(app.world()).is_some() {
                app.ensure_schema::<$component>().map_err(setup_error)?;
            }
        )* }};
    }
    physics_components!(register);
    Ok(())
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: PHYSICS_2D_PLUGIN_ID,
        message: error.to_string(),
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn propagate_physics_spatial(spatial: SpatialPropagation) {
    propagate_spatial(spatial);
}

/// Controls the fixed-step lifetime of a body when [`nara_ecs::Disabled`] is added.
/// Despawning or removing a pooled physics component always releases its native handles.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub enum PhysicsDisablePolicy2d {
    /// Remove the body and recreate it when enabled. This is also the default when absent.
    #[default]
    Retire,
    /// Keep the body and collider out of simulation and queries. Reuse both handles on
    /// activation, starting at the current ECS pose with the current ECS dynamics inputs.
    Sleep,
}

/// The motion authority of a planar body. Use the same component in scenes and ECS.
/// Position kinematics read `Transform` as their target. Velocity kinematics and dynamics
/// write back the solver pose. Use `Teleport2d` to reposition a dynamic body explicitly.
/// With interpolation enabled, external pose edits also reposition dynamics and reset history.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[require(Transform)]
#[schema(
    id = "nara.RigidBody2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial,
    alias = "Rigid Body 2D"
)]
#[component(summary_tick)]
pub struct RigidBody2d {
    pub mode: RigidBodyMode,
}

#[allow(non_upper_case_globals)]
impl RigidBody2d {
    pub const Static: Self = Self::new(RigidBodyMode::Static);
    pub const Dynamic: Self = Self::new(RigidBodyMode::Dynamic);
    pub const KinematicPosition: Self = Self::new(RigidBodyMode::KinematicPosition);
    pub const KinematicVelocity: Self = Self::new(RigidBodyMode::KinematicVelocity);

    #[must_use]
    pub const fn new(mode: RigidBodyMode) -> Self {
        Self { mode }
    }
}

#[cfg(feature = "rapier")]
fn native_groups(groups: CollisionGroups2d) -> InteractionGroups {
    InteractionGroups::new(
        Group::from_bits_retain(groups.memberships.0),
        Group::from_bits_retain(groups.filters.0),
        InteractionTestMode::And,
    )
}

/// Makes an entity's collider detect intersections without applying contact forces.
#[derive(Component, Clone, Copy, Debug, Default, Schema)]
#[schema(
    id = "nara.Sensor2d",
    version = 1,
    group = "Physics",
    authoring_initial
)]
#[component(summary_tick)]
pub struct Sensor2d;

/// A collider with a single supporting face direction for rigid bodies and character sweeps.
/// A body can pass through the back and sides, and land on the front while approaching it.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.OneWayCollider2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct OneWayCollider2d {
    /// Local-space outward direction of the supporting face. Physics normalizes this vector.
    pub normal: Vec2,
    /// Contact slop in scene units for bodies resting on the supporting face.
    pub surface_tolerance: f32,
}

impl Default for OneWayCollider2d {
    fn default() -> Self {
        Self::for_pixels_per_meter(1.0)
    }
}

impl OneWayCollider2d {
    /// Uses the default normal and expresses the default 2 cm contact slop in scene units.
    #[must_use]
    pub const fn for_pixels_per_meter(pixels_per_meter: f32) -> Self {
        Self {
            normal: Vec2::Y,
            surface_tolerance: 0.02 * pixels_per_meter,
        }
    }
}

/// Use the authored [`Transform`] as an immediate pose once, before the next physics step.
///
/// Insert alongside a transform edit. Physics removes the marker when it accepts the pose.
/// Dynamic velocity is preserved, and the object can move again during the same step.
#[derive(Component, Clone, Copy, Debug, Default)]
#[component(summary_tick)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Teleport2d;

/// World-space translation and counterclockwise angle in radians.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct PhysicsPose2d {
    pub translation: Vec2,
    pub rotation: f32,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PhysicsPose2d {
    pub const IDENTITY: Self = Self::new(Vec2::ZERO, 0.0);

    #[must_use]
    pub const fn new(translation: Vec2, rotation: f32) -> Self {
        Self {
            translation,
            rotation,
        }
    }

    #[must_use]
    pub fn is_finite(self) -> bool {
        self.translation.is_finite() && self.rotation.is_finite()
    }

    pub(crate) fn validate(self) -> Result<Self, PhysicsError2d> {
        if !self.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        Ok(self)
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native(self) -> Result<Pose, PhysicsError2d> {
        if !self.translation.is_finite() || !self.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        Ok(Pose::new(native_vector(self.translation), self.rotation))
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn from_native(pose: &Pose) -> Self {
        Self::new(scene_vector(pose.translation), pose.rotation.angle())
    }
}

/// An invalid simulation input or spatial query.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub enum PhysicsError2d {
    #[cfg(feature = "baryx")]
    #[error("Baryx simulation failed: {0:?}")]
    SimulationFailed(baryx_2d::PhysicsError),
    #[cfg(feature = "reelback")]
    #[error("networked Baryx requires a unique, registered entity incarnation")]
    NetworkIdentity,
    #[cfg(feature = "reelback")]
    #[error("networked Baryx frame or fixed timestep mismatch")]
    NetworkClock,
    #[cfg(feature = "reelback")]
    #[error("networked Baryx cannot rebuild a body in the same incarnation")]
    NetworkRebuild,
    #[cfg(feature = "reelback")]
    #[error("networked Baryx operation failed: {0:?}")]
    NetworkNative(baryx_2d::PhysicsError),
    #[error("2D physics cannot write the pose of an entity with active 3D motion authority")]
    ConflictingPoseWriters,
    #[error("a dynamic rigid body must be a scene root")]
    ParentedDynamic,
    #[error("a velocity-driven kinematic body must be a scene root")]
    ParentedVelocityKinematic,
    #[error("the planar pose must have a finite translation and rotation")]
    InvalidPose,
    #[error("a simulated body requires Transform and GlobalTransform")]
    MissingBodyTransform,
    #[error("the collider must have positive, representable dimensions and bounds")]
    InvalidCollider,
    #[error("an entity can have either a single shape or a compound collider")]
    ConflictingColliders,
    #[error("a line collider requires a static or kinematic body")]
    MasslessDynamicCollider,
    #[error("mass, density, center of mass, and resulting inertia must be representable")]
    InvalidMassProperties,
    #[error("the query point must be finite")]
    InvalidQueryPoint,
    #[error("query bounds must be finite and ordered on every axis")]
    InvalidQueryBounds,
    #[error(
        "an ECS character needs a transform, motor state, and a root position-based kinematic body, with at most one explicit controller"
    )]
    InvalidCharacterBody,
    #[error("a character motor needs a collider or an explicit character controller")]
    MissingCharacterCollider,
    #[error("a one-way collider needs a finite nonzero normal and finite nonnegative tolerance")]
    InvalidOneWayCollider,
    #[error("a drop-through timer must be finite")]
    InvalidOneWayPassThrough,
    #[error("a physics area requires a sensor collider")]
    AreaRequiresSensor,
    #[error(
        "physics area parameters must be finite, with nonnegative damping, density, and reference distance and a positive minimum distance"
    )]
    InvalidPhysicsArea,
    #[error("the combined physics area effect must be representable")]
    InvalidAreaEffect,
    #[error("gravity must be finite")]
    InvalidGravity,
    #[error("pixels per meter must be positive and finite and yield finite default gravity")]
    InvalidPixelsPerMeter,
    #[error("linear and angular velocity must be finite")]
    InvalidVelocity,
    #[error("external force and torque must be finite")]
    InvalidForce,
    #[error("external impulse and angular impulse must be finite")]
    InvalidImpulse,
    #[error("friction and restitution must be finite and nonnegative")]
    InvalidMaterial,
    #[error("linear and angular damping must be finite and nonnegative")]
    InvalidDamping,
    #[error("gravity scale must be finite")]
    InvalidGravityScale,
    #[error("a joint needs two different bodies")]
    JointSameBody,
    #[error("joint body {0:?} is absent from the physics world")]
    JointBodyUnavailable(Entity),
    #[error(
        "a joint needs finite frames, valid limits and coefficients, and a supported motor axis"
    )]
    InvalidJoint,
    #[error(
        "a ray needs a finite origin, direction, and endpoint, a nonzero direction, and a nonnegative range"
    )]
    InvalidRay,
    #[error("the shape displacement must have a finite length and endpoint")]
    InvalidDisplacement,
    #[error("the character's separation margin must be finite and positive")]
    InvalidMargin,
    #[error("the character's up vector must be finite and nonzero")]
    InvalidCharacterUp,
    #[error("posture requires a valid height range and an upright box or Y capsule")]
    InvalidCharacterPosture,
    #[error("slope angles must be finite and in [0, pi/2] radians")]
    InvalidSlopeAngle,
    #[error(
        "ground snap and autostep distances must be finite and nonnegative, with positive step height"
    )]
    InvalidCharacterDistance,
    #[error("physics backend {0:?} is not compiled into nara_physics2d")]
    BackendUnavailable(PhysicsBackend),
    #[error("checkpoint backend {checkpoint:?} does not match world backend {world:?}")]
    BackendMismatch {
        world: PhysicsBackend,
        checkpoint: PhysicsBackend,
    },
    #[error("failed to capture or verify physics checkpoint")]
    CheckpointFailed,
    #[error("dominance group {0} is not supported by the active 2D physics backend")]
    UnsupportedDominance(i8),
    #[error("restitution above 1.0 is not supported by the active 2D physics backend")]
    UnsupportedRestitution,
}

pub(crate) fn positive_finite(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) fn nonnegative_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

#[cfg(feature = "rapier")]
pub(crate) fn validate_local_shape(shape: &SharedShape) -> Result<(), PhysicsError2d> {
    validate_shape_pose(shape, &Pose::IDENTITY)?;
    if shape.as_segment().is_some() || shape.as_polyline().is_some() {
        return Ok(());
    }
    let mass = shape.mass_properties(1.0);
    if positive_finite(mass.mass())
        && mass.local_com.is_finite()
        && positive_finite(mass.principal_inertia())
    {
        Ok(())
    } else {
        Err(PhysicsError2d::InvalidCollider)
    }
}

#[cfg(feature = "rapier")]
pub(crate) fn validate_shape_pose(shape: &SharedShape, pose: &Pose) -> Result<(), PhysicsError2d> {
    let bounds = shape.compute_aabb(pose);
    let extents = bounds.extents();
    let line = || {
        shape.as_segment().is_some()
            || shape.as_polyline().is_some()
            || shape.as_compound().is_some_and(|compound| {
                compound
                    .shapes()
                    .iter()
                    .all(|(_, part)| part.as_segment().is_some())
            })
    };
    if bounds.mins.is_finite()
        && bounds.maxs.is_finite()
        && bounds.center().is_finite()
        && nara_physics::has_finite_squared_length(extents.to_array())
        && (extents.min_element() > 0.0 || (line() && extents.max_element() > 0.0))
    {
        Ok(())
    } else {
        Err(PhysicsError2d::InvalidCollider)
    }
}

#[cfg(feature = "rapier")]
pub(crate) fn native_vector(vector: Vec2) -> Vector {
    Vector::new(vector.x, vector.y)
}

#[cfg(feature = "rapier")]
pub(crate) fn scene_vector(vector: Vector) -> Vec2 {
    Vec2::new(vector.x, vector.y)
}

#[test]
fn builtin_schemas_include_all_physics_components() {
    let schemas = builtin_physics2d_schemas().unwrap();
    let ids: Vec<_> = schemas.iter().map(|schema| schema.id().as_str()).collect();
    assert_eq!(
        ids,
        [
            "nara.PhysicsArea2d",
            "nara.OneWayCollider2d",
            "nara.CollisionGroups2d",
            "nara.PhysicsMaterial",
            "nara.Damping2d",
            "nara.GravityScale2d",
            "nara.LockedAxes2d",
            "nara.Ccd2d",
            "nara.Dominance2d",
            "nara.MassProperties2d",
            "nara.Velocity2d",
            "nara.Sensor2d",
            "nara.RigidBody2d",
        ]
    );
}

#[cfg(feature = "reelback")]
pub use backend::baryx::network::*;
