//! Fixed-step 3D physics for Nara's ECS. Distances and velocities use scene units and seconds.
//! Disable the default `rapier` feature (without enabling `baryx`) to use the component schemas
//! without any solver backend.
#![cfg_attr(
    any(feature = "rapier", feature = "baryx"),
    doc = r#"
Install [`Physics3dPlugin`] (or [`Physics3dPlugin::baryx()`]) and spawn a [`Collider3d`] or
[`CompoundCollider3d`] for fixed geometry. Add a [`RigidBody3d`] to select motion. Read committed
poses, collisions, and queries after [`Physics3dSet::Step`].
Add [`CharacterMotor3d`] alongside a [`Collider3d`] to drive a root kinematic body
from ECS and read its latest movement in [`CharacterState3d`]. Use [`PhysicsInterpolation`]
to smooth local transforms for rendering. Fixed gameplay can read committed poses through
[`PhysicsWorld3d::body_pose`] or author motion after [`Physics3dSet::RestoreTransforms`].
"#
)]

mod area;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod authored;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod backend;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod character;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod collider;
#[cfg(all(feature = "debug-draw", any(feature = "rapier", feature = "baryx")))]
mod debug_draw;
#[cfg(all(test, any(feature = "rapier", feature = "baryx")))]
mod determinism_tests;
mod dynamics;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod events;
mod hit;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod joint;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod motor;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod query;
#[cfg(any(feature = "rapier", feature = "baryx"))]
mod simulation;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub mod stateless;
pub mod vehicle;

#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_app::{
    App, CoreStage, FixedSimSet, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_core::{Quat, Vec3, Vec4};
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, SystemSet,
    bevy_ecs::system::{ParamBuilder, SystemParamBuilder},
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_physics::{PhysicsStep, install_physics_schedule};
use nara_reflect::Schema;
#[cfg(any(feature = "rapier", feature = "baryx"))]
use nara_scene::spatial::{
    OriginRebaseHandlerSet, SpatialFixedSet, SpatialPropagation, SpatialRestoreSet, SpatialSet,
    WorldOriginRebase, propagate_spatial, register_spatial,
};
#[cfg(feature = "rapier")]
use rapier3d::math::{Pose, Rotation, Vector};
#[cfg(any(feature = "rapier", feature = "baryx"))]
use thiserror::Error;

pub use area::{Buoyancy3d, PhysicsArea3d, PointGravity3d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use authored::{
    AuthoredCollider, HeadlessModelNode3d, ModelColliderFailure3d, ModelColliderProvider,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use character::{
    CharacterAutostep3d, CharacterConfig3d, CharacterController3d, CharacterMovement3d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use collider::{Collider3d, ColliderMesh3d, ColliderOffset3d, CompoundCollider3d};
#[cfg(all(feature = "debug-draw", any(feature = "rapier", feature = "baryx")))]
pub use debug_draw::{PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin, draw_physics_world_3d};
pub use dynamics::{
    Ccd3d, ColliderMass3d, Damping3d, Dominance3d, GravityScale3d, LockedAxes3d, MassProperties3d,
    Velocity3d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use dynamics::{
    ExternalForce3d, ExternalForceAtPoint3d, ExternalImpulse3d, ExternalImpulseAtPoint3d,
    Sleeping3d, StepForce3d,
};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use events::{
    CollisionEvent3d, ContactEvent3d, ContactForceEvent3d, ImpactEvent3d, PhysicsAreaEvent3d,
    SensorEvent3d,
};
pub use hit::RayHit3d;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use joint::{Joint3d, JointKind3d, JointMotor3d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use motor::{CharacterMotor3d, CharacterState3d};
pub use nara_physics::{
    CharacterPosture, CharacterPush, CollisionGroups3d, CollisionLayerMask, ContactManifold,
    ContactPair, ContactPoint, CoyoteTimer, JumpBuffer, JumpTimers, PhysicsAreaOverrideMode,
    PhysicsBackend, PhysicsInterpolation, PhysicsInterpolationSettings, PhysicsMaterial,
    RigidBodyMode,
};
pub use nara_scene::components::{RigidBody3d, Sensor3d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use query::{PhysicsQueryFilter3d, PointProjection3d, PreparedShape3d, ShapeHit3d};
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) use simulation::ColliderSpec;
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub use simulation::{
    ColliderGeometry3d, ColliderSpec as CommittedCollider3d, CompoundColliderGeometry3d,
    PhysicsCheckpoint3d, PhysicsWorld3d,
};
pub use vehicle::{RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d};

/// Common components, queries, and events for fixed-step 3D physics.
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub mod prelude {
    #[cfg(feature = "ragdoll")]
    pub use crate::ragdoll::{
        PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin,
        Ragdoll3dSet, RagdollBodies3d, RagdollMode,
    };
    pub use crate::{
        Buoyancy3d, Ccd3d, CharacterAutostep3d, CharacterConfig3d, CharacterController3d,
        CharacterMotor3d, CharacterMovement3d, CharacterPosture, CharacterPush, CharacterState3d,
        Collider3d, ColliderGeometry3d, ColliderMass3d, ColliderMesh3d, ColliderOffset3d,
        CollisionEvent3d, CollisionGroups3d, CollisionLayerMask, CompoundCollider3d,
        CompoundColliderGeometry3d, ContactEvent3d, ContactForceEvent3d, ContactManifold,
        ContactPair, ContactPoint, CoyoteTimer, Damping3d, Dominance3d, ExternalForce3d,
        ExternalForceAtPoint3d, ExternalImpulse3d, ExternalImpulseAtPoint3d, GravityScale3d,
        ImpactEvent3d, Joint3d, JointKind3d, JointMotor3d, JumpBuffer, JumpTimers, LockedAxes3d,
        MassProperties3d, ModelColliderFailure3d, ModelColliderProvider, Physics3dBackendPlugin,
        Physics3dPlugin, Physics3dSet, PhysicsArea3d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode,
        PhysicsBackend, PhysicsBodyOwner3d, PhysicsError3d, PhysicsInterpolation,
        PhysicsInterpolationSettings, PhysicsMaterial, PhysicsPose3d, PhysicsQueryFilter3d,
        PhysicsWorld3d, PointGravity3d, PointProjection3d, PreparedShape3d, RayHit3d,
        RaycastVehicle3d, RigidBody3d, RigidBodyMode, Sensor3d, SensorEvent3d, ShapeHit3d,
        Sleeping3d, StepForce3d, Teleport3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d,
        Velocity3d,
    };
    #[cfg(feature = "debug-draw")]
    pub use crate::{PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin};
}

/// Stable registration key available to adapters before a solver backend is selected.
pub const PHYSICS_3D_PLUGIN_KEY: &str = "nara.physics3d";

/// Stable ID for this plugin in Nara plugin groups.
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub const PHYSICS_3D_PLUGIN_ID: PluginId = PluginId::new(PHYSICS_3D_PLUGIN_KEY);
#[cfg(feature = "rapier")]
pub const RAPIER_PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::rapier("rapier3d", rapier3d::VERSION, "dim3");
#[cfg(feature = "baryx")]
pub const BARYX_PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::baryx("baryx-3d", "0.7.0", "dim3");
#[cfg(feature = "rapier")]
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance = RAPIER_PHYSICS_PROVENANCE;
#[cfg(all(not(feature = "rapier"), feature = "baryx"))]
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance = BARYX_PHYSICS_PROVENANCE;
#[cfg(feature = "rapier")]
const _: () = assert!(rapier3d::math::SIMD_WIDTH == 4);
#[cfg(any(feature = "rapier", feature = "baryx"))]
const PHYSICS_3D_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PHYSICS_3D_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);

/// System sets for preparing and stepping 3D physics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub enum Physics3dSet {
    /// Restores authoritative local poses before fixed-step gameplay prepares motion.
    RestoreTransforms,
    /// Drive, synchronize, simulate, and publish fixed-step results.
    Step,
    /// Commits the character motors' root transforms using the latest committed colliders.
    DriveCharacters,
    /// Synchronizes ECS bodies, steps the active physics backend, and publishes results.
    SimulateBodies,
}

/// Installs [`PhysicsWorld3d`] and [`CollisionEvent3d`] messages for fixed simulation using the
/// default compiled backend (`rapier` when enabled, otherwise `baryx`).
///
/// Use [`Physics3dPlugin::baryx()`], [`Physics3dPlugin::rapier()`], or
/// [`Physics3dPlugin::with_backend()`] to select a backend explicitly when multiple backends are
/// compiled in.
#[derive(Clone, Copy, Debug, Default)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Physics3dPlugin;

/// Installs [`PhysicsWorld3d`] backed by a specific [`PhysicsBackend`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Physics3dBackendPlugin {
    pub backend: PhysicsBackend,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Default for Physics3dBackendPlugin {
    fn default() -> Self {
        Self {
            backend: backend::default_compiled_backend(),
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Physics3dPlugin {
    /// Returns the default compiled [`PhysicsBackend`] for this build (`Rapier` when enabled,
    /// otherwise `Baryx`).
    #[must_use]
    pub const fn default_backend() -> PhysicsBackend {
        backend::default_compiled_backend()
    }

    /// Selects a specific [`PhysicsBackend`] when installing the plugin.
    #[must_use]
    pub const fn with_backend(backend: PhysicsBackend) -> Physics3dBackendPlugin {
        Physics3dBackendPlugin { backend }
    }

    /// Installs 3D physics backed by `baryx-3d`.
    #[cfg(feature = "baryx")]
    #[must_use]
    pub const fn baryx() -> Physics3dBackendPlugin {
        Physics3dBackendPlugin {
            backend: PhysicsBackend::Baryx,
        }
    }

    /// Installs 3D physics backed by `rapier3d`.
    #[cfg(feature = "rapier")]
    #[must_use]
    pub const fn rapier() -> Physics3dBackendPlugin {
        Physics3dBackendPlugin {
            backend: PhysicsBackend::Rapier,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn build_physics3d_plugin(
    app: &mut App,
    explicit_backend: Option<PhysicsBackend>,
) -> Result<(), PluginError> {
    events::install_messages(app)?;
    install_physics_schedule(app)?;
    match explicit_backend {
        Some(requested) => {
            if let Some(existing) = app.world().get_resource::<PhysicsWorld3d>() {
                if existing.backend() != requested {
                    return Err(setup_error(format!(
                        "PhysicsWorld3d already exists with backend {:?}, conflicting with explicit {:?} plugin",
                        existing.backend(),
                        requested
                    )));
                }
            } else {
                let world = PhysicsWorld3d::try_with_backend(requested).map_err(setup_error)?;
                app.insert_resource(world)?;
            }
        }
        None => {
            if !app.world().contains_resource::<PhysicsWorld3d>() {
                let world = PhysicsWorld3d::try_with_backend(backend::default_compiled_backend())
                    .map_err(setup_error)?;
                app.insert_resource(world)?;
            }
        }
    }
    app.init_resource::<ModelColliderProvider>()?
        .add_systems(
            WorldOriginRebase,
            simulation::rebase_physics.in_set(OriginRebaseHandlerSet::Physics3d),
        )?
        .configure_sets(
            CoreStage::FixedUpdate,
            (
                Physics3dSet::RestoreTransforms
                    .in_set(SpatialFixedSet::RestorePhysics3d)
                    .after(SpatialFixedSet::RestorePhysics2d)
                    .before(FixedUpdateSet::Prepare),
                Physics3dSet::Step.in_set(FixedUpdateSet::Simulate),
                Physics3dSet::DriveCharacters
                    .in_set(Physics3dSet::Step)
                    .in_set(FixedSimSet::CharacterMotor)
                    .in_set(SpatialFixedSet::DriveCharacters3d)
                    .after(SpatialFixedSet::DriveCharacters2d),
                Physics3dSet::SimulateBodies
                    .in_set(Physics3dSet::Step)
                    .in_set(SpatialFixedSet::Physics3d)
                    .in_set(PhysicsStep::ThreeD),
            ),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            simulation::restore_physics_transforms.in_set(Physics3dSet::RestoreTransforms),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            simulation::interpolate_physics_transforms
                .in_set(SpatialSet::Restore)
                .in_set(SpatialRestoreSet::Interpolate3d)
                .after(SpatialRestoreSet::Interpolate2d),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                motor::drive_characters.in_set(Physics3dSet::DriveCharacters),
                (
                    authored::hydrate_model_mesh_colliders,
                    propagate_physics_spatial,
                    (
                        ParamBuilder,
                        ParamBuilder,
                        ParamBuilder,
                        simulation::spatial_ancestors(),
                        ParamBuilder,
                    )
                        .build_system(authored::hydrate_colliders),
                    simulation::collect_body_edits,
                    (
                        ParamBuilder,
                        ParamBuilder,
                        simulation::spatial_ancestors(),
                        ParamBuilder,
                        ParamBuilder,
                        ParamBuilder,
                        ParamBuilder,
                    )
                        .build_system(simulation::step_physics),
                    simulation::write_back_dynamic_state,
                    vehicle::write_wheel_visuals,
                    propagate_physics_spatial,
                )
                    .chain()
                    .in_set(Physics3dSet::SimulateBodies),
            ),
        )?;
    #[cfg(feature = "scene-runtime")]
    app.add_systems(
        CoreStage::TaskUpdate,
        authored::hydrate_model_mesh_colliders
            .in_set(nara_scene::spatial::SpatialTaskSet::Colliders)
            .after(nara_asset::AssetLoadSet::Publish)
            .after(nara_scene::SceneUpdateSet),
    )?;
    #[cfg(not(feature = "scene-runtime"))]
    app.add_systems(
        CoreStage::TaskUpdate,
        authored::hydrate_model_mesh_colliders.after(nara_asset::AssetLoadSet::Publish),
    )?;
    let world = app.world_mut()?;
    register_spatial(world);
    simulation::register_structural_edits(world);
    authored::register_asset_loaders(app)?;
    #[cfg(feature = "scene-runtime")]
    {
        use nara_scene::{components::SceneAssetLinks, register_scene_dependency_kinds};
        register_scene_dependency_kinds(
            app,
            nara_scene::components::Collider3dSource::visit_asset_links,
        )?;
        register_scene_dependency_kinds(
            app,
            nara_scene::components::ModelScene3dSource::visit_asset_links,
        )?;
    }
    register_schemas(app)
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn finish_physics3d_plugin(app: &mut App) -> Result<(), PluginError> {
    authored::register_asset_loaders(app)?;
    register_schemas(app)?;
    if app
        .world()
        .contains_resource::<nara_scene::ModelSceneColliderAuthority>()
    {
        app.insert_resource(ModelColliderProvider::External)?;
    }
    Ok(())
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Plugin for Physics3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_3D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        build_physics3d_plugin(app, None)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        finish_physics3d_plugin(app)
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Plugin for Physics3dBackendPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_3D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        build_physics3d_plugin(app, Some(self.backend))
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        finish_physics3d_plugin(app)
    }
}

macro_rules! physics_components {
    ($visit:ident) => {
        $visit!(
            PhysicsArea3d,
            CollisionGroups3d,
            PhysicsMaterial,
            Damping3d,
            GravityScale3d,
            LockedAxes3d,
            Ccd3d,
            Dominance3d,
            MassProperties3d,
            Velocity3d,
            RaycastVehicle3d,
            VehicleInput3d,
            VehicleWheel3d,
            VehicleWheelState3d,
        )
    };
}

/// Returns the built-in physics authoring catalog.
pub fn builtin_physics3d_schemas()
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
        plugin: PHYSICS_3D_PLUGIN_ID,
        message: error.to_string(),
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
fn propagate_physics_spatial(spatial: SpatialPropagation) {
    propagate_spatial(spatial);
}

/// Associates a separate body entity with the character or rig that owns it.
/// The automatic character motor excludes bodies tagged with its own entity.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct PhysicsBodyOwner3d(pub Entity);

/// Use the authored [`nara_scene::spatial::Transform`] as an immediate pose once, before the next physics step.
///
/// Insert alongside a transform edit. Physics removes the marker when it accepts the pose.
/// A pending teleport skips motor movement and posture changes for this tick.
/// A teleported dynamic body keeps its velocities and can move again during that step.
#[derive(Component, Clone, Copy, Debug, Default)]
#[component(summary_tick)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct Teleport3d;

/// A rigid translation and quaternion orientation. Spatial queries use world space.
///
/// Physics normalizes finite orientations and treats a zero quaternion as identity.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct PhysicsPose3d {
    pub translation: Vec3,
    pub rotation: Quat,
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PhysicsPose3d {
    pub const IDENTITY: Self = Self::new(Vec3::ZERO, Quat::IDENTITY);

    #[must_use]
    pub const fn new(translation: Vec3, rotation: Quat) -> Self {
        Self {
            translation,
            rotation,
        }
    }

    pub(crate) fn validated(self) -> Result<Self, PhysicsError3d> {
        if !self.translation.is_finite() || !self.rotation.is_finite() {
            return Err(PhysicsError3d::InvalidPose);
        }
        Ok(Self::new(
            self.translation,
            normalize_rotation(self.rotation),
        ))
    }

    pub(crate) fn compose(self, local: Self) -> Result<Self, PhysicsError3d> {
        let a = self.validated()?;
        let b = local.validated()?;
        let translation = a.translation + a.rotation * b.translation;
        let rotation = normalize_rotation(a.rotation * b.rotation);
        if !translation.is_finite() || !rotation.is_finite() {
            return Err(PhysicsError3d::InvalidPose);
        }
        Ok(Self::new(translation, rotation))
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native(self) -> Result<Pose, PhysicsError3d> {
        let valid = self.validated()?;
        Ok(Pose::from_parts(
            native_vector(valid.translation),
            Rotation::from_array(valid.rotation.to_array()),
        ))
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn from_native(pose: &Pose) -> Self {
        Self::new(
            scene_vector(pose.translation),
            Quat::from_array(pose.rotation.to_array()),
        )
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Default for PhysicsPose3d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// An invalid simulation input or spatial query.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub enum PhysicsError3d {
    #[cfg(feature = "baryx")]
    #[error("Baryx simulation failed: {0:?}")]
    SimulationFailed(baryx_3d::PhysicsError),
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
    NetworkNative(baryx_3d::PhysicsError),
    #[error("a dynamic rigid body must be a scene root")]
    ParentedDynamic,
    #[error("a velocity-driven kinematic body must be a scene root")]
    ParentedVelocityKinematic,
    #[error("the pose must have a finite translation and representable orientation")]
    InvalidPose,
    #[error("the collider must have valid dimensions, geometry, and representable bounds")]
    InvalidCollider,
    #[error("a dynamic body's collider must be convex")]
    ConcaveDynamicCollider,
    #[error("an entity can have either a single or a compound collider")]
    ConflictingColliders,
    #[error("mass, density, center of mass, and resulting inertia must be representable")]
    InvalidMassProperties,
    #[error("a mesh-generated collider must use a static or kinematic body")]
    DynamicMeshCollider,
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
    JointBodyUnavailable(nara_ecs::Entity),
    #[error("joint frames, axes, limits, and motor parameters must be valid and finite")]
    InvalidJoint,
    #[error("the query point must be finite")]
    InvalidQueryPoint,
    #[error("query bounds must be finite and ordered on every axis")]
    InvalidQueryBounds,
    #[error(
        "a ray needs a finite origin, direction, and endpoint, a nonzero direction, and a nonnegative range"
    )]
    InvalidRay,
    #[error("the shape displacement must have a finite length and endpoint")]
    InvalidDisplacement,
    #[error("character and spatial query shapes must be convex")]
    ConcaveQueryShape,
    #[error("an ECS character needs a root position-based kinematic body")]
    InvalidCharacterBody,
    #[error("a character motor needs a collider or an explicit character controller")]
    MissingCharacterCollider,
    #[error("character mass must be finite and positive")]
    InvalidCharacterMass,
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
    #[error("physics backend {0:?} is not compiled into nara_physics3d")]
    BackendUnavailable(PhysicsBackend),
    #[error("cannot restore a {checkpoint:?} physics checkpoint into a {world:?} world")]
    CheckpointBackendMismatch {
        world: PhysicsBackend,
        checkpoint: PhysicsBackend,
    },
    #[cfg(feature = "baryx")]
    #[error("the Baryx query view is not synchronized")]
    QueryUnavailable,
    #[error("failed to encode or restore physics checkpoint state")]
    CheckpointFailed,
    #[error("non-zero Dominance3d is not supported by the active physics backend")]
    UnsupportedDominance,
    #[error("restitution above 1.0 is not supported by the active physics backend")]
    UnsupportedRestitution,
}

fn positive_finite(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

fn nonnegative_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) fn unit_vector(vector: Vec3) -> Option<Vec3> {
    if !vector.is_finite() {
        return None;
    }
    let maximum = vector.abs().max_element();
    (maximum > 0.0).then(|| (vector / maximum).normalize())
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) fn normalize_rotation(rotation: Quat) -> Quat {
    if rotation.is_normalized() {
        return rotation;
    }
    let channels = Vec4::from(rotation);
    let maximum = channels.abs().max_element();
    if maximum > 0.0 {
        Quat::from_array((channels / maximum).normalize().to_array())
    } else {
        Quat::IDENTITY
    }
}

#[cfg(feature = "rapier")]
pub(crate) fn native_vector(vector: Vec3) -> Vector {
    Vector::new(vector.x, vector.y, vector.z)
}

#[cfg(feature = "rapier")]
pub(crate) fn scene_vector(vector: Vector) -> Vec3 {
    Vec3::new(vector.x, vector.y, vector.z)
}

#[cfg(all(feature = "ragdoll", any(feature = "rapier", feature = "baryx")))]
pub mod ragdoll;
#[cfg(all(feature = "ragdoll", any(feature = "rapier", feature = "baryx")))]
pub use ragdoll::{
    PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, RAGDOLL_3D_PLUGIN_ID, Ragdoll3d,
    Ragdoll3dPlugin, Ragdoll3dSet, RagdollBodies3d, RagdollMode,
};

/// Query the relationship between an animated rig, its joints and simulated proxy bodies.
/// Consumers can use this without enabling any particular proxy producer.
#[derive(nara_ecs::SystemParam)]
#[cfg(any(feature = "rapier", feature = "baryx"))]
pub struct PhysicsProxyLookup3d<'w, 's> {
    #[cfg(feature = "ragdoll")]
    bodies: Option<nara_ecs::Res<'w, RagdollBodies3d>>,
    #[cfg(feature = "ragdoll")]
    rigs: nara_ecs::Query<'w, 's, &'static Ragdoll3d>,
    #[cfg(not(feature = "ragdoll"))]
    marker: std::marker::PhantomData<(&'w (), &'s ())>,
}
#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PhysicsProxyLookup3d<'_, '_> {
    pub fn body(&self, joint: Entity) -> Option<Entity> {
        #[cfg(feature = "ragdoll")]
        {
            self.bodies.as_ref()?.body(joint)
        }
        #[cfg(not(feature = "ragdoll"))]
        {
            let _ = joint;
            None
        }
    }
    pub fn is_root(&self, entity: Entity) -> bool {
        #[cfg(feature = "ragdoll")]
        {
            self.rigs.get(entity).is_ok_and(|rig| rig.enabled)
        }
        #[cfg(not(feature = "ragdoll"))]
        {
            let _ = entity;
            false
        }
    }
}

#[test]
fn builtin_schemas_include_all_physics_components() {
    let schemas = builtin_physics3d_schemas().unwrap();
    let ids: Vec<_> = schemas.iter().map(|schema| schema.id().as_str()).collect();
    assert_eq!(
        ids,
        [
            "nara.PhysicsArea3d",
            "nara.CollisionGroups3d",
            "nara.PhysicsMaterial",
            "nara.Damping3d",
            "nara.GravityScale3d",
            "nara.LockedAxes3d",
            "nara.Ccd3d",
            "nara.Dominance3d",
            "nara.MassProperties3d",
            "nara.Velocity3d",
            "nara.RaycastVehicle3d",
            "nara.VehicleInput3d",
            "nara.VehicleWheel3d",
            "nara.VehicleWheelState3d",
        ]
    );
}

#[cfg(feature = "reelback")]
pub use backend::baryx::network::*;
