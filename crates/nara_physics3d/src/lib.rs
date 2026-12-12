//! Fixed-step 3D physics for Nara's ECS. Distances and velocities use scene units and seconds.
//!
//! Install [`Physics3dPlugin`] and spawn a [`Collider3d`] or [`CompoundCollider3d`] for fixed
//! geometry. Add a [`RigidBody3d`] to select motion. Read committed poses, collisions, and queries
//! after [`Physics3dSet::Step`].
//! Add [`CharacterMotor3d`] alongside a [`Collider3d`] to drive a root kinematic body
//! from ECS and read its latest movement in [`CharacterState3d`]. Use [`PhysicsInterpolation`]
//! to smooth local transforms for rendering. Fixed gameplay can read committed poses through
//! [`PhysicsWorld3d::body_pose`] or author motion after [`Physics3dSet::RestoreTransforms`].

mod area;
mod authored;
mod character;
mod collider;
#[cfg(feature = "debug-draw")]
mod debug_draw;
#[cfg(test)]
mod determinism_tests;
mod dynamics;
mod joint;
mod motor;
mod query;
mod simulation;
pub mod stateless;
pub mod vehicle;

use bevy_ecs::{
    prelude::{Component, Entity, IntoScheduleConfigs, SystemSet},
    system::{ParamBuilder, SystemParamBuilder},
};
use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Quat, Vec3, Vec4};
use nara_physics::{PhysicsStep, install_collision_events};
use nara_reflect::Schema;
use nara_scene::{
    SpatialSet, WorldOriginRebase, WorldOriginRebaseSet,
    spatial::{SpatialPropagation3d, Transform3d, propagate_spatial_3d, register_spatial_3d},
};
use rapier3d::math::{Pose, Rotation, Vector};
use thiserror::Error;

pub use area::{Buoyancy3d, PhysicsArea3d, PointGravity3d};
pub use character::{
    CharacterAutostep3d, CharacterConfig3d, CharacterController3d, CharacterJumpTimers3d,
    CharacterMovement3d,
};
pub use collider::{
    Collider3d, ColliderMesh3d, ColliderOffset3d, CollisionGroups3d, CompoundCollider3d,
    PhysicsMaterial3d,
};
#[cfg(feature = "debug-draw")]
pub use debug_draw::{PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin, draw_physics_world_3d};
pub use dynamics::{
    Ccd3d, ColliderMass3d, Damping3d, Dominance3d, ExternalForce3d, ExternalForceAtPoint3d,
    ExternalImpulse3d, ExternalImpulseAtPoint3d, GravityScale3d, LockedAxes3d, MassProperties3d,
    Sleeping3d, StepForce3d, Velocity3d,
};
pub use joint::{Joint3d, JointKind3d, JointMotor3d};
pub use motor::{CharacterMotor3d, CharacterState3d};
pub use nara_physics::{
    CollisionEvent, CollisionLayerMask, PhysicsAreaEvent3d, PhysicsAreaOverrideMode,
    PhysicsInterpolation, PhysicsInterpolationSettings, SensorEvent,
};
pub use nara_scene::components::Sensor3d;
pub use query::{PhysicsQueryFilter3d, PointProjection3d, RayHit3d, ShapeHit3d};
pub use simulation::{
    ColliderGeometry3d, CompoundColliderGeometry3d, ContactEvent3d, ContactForceEvent3d,
    ContactPair3d, PhysicsWorld3d,
};
pub use vehicle::{RaycastVehicle3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d};

/// Common components, queries, and events for fixed-step 3D physics.
pub mod prelude {
    pub use crate::{
        Buoyancy3d, Ccd3d, CharacterAutostep3d, CharacterConfig3d, CharacterController3d,
        CharacterJumpTimers3d, CharacterMotor3d, CharacterMovement3d, CharacterState3d, Collider3d,
        ColliderGeometry3d, ColliderMass3d, ColliderMesh3d, ColliderOffset3d, CollisionEvent,
        CollisionGroups3d, CollisionLayerMask, CompoundCollider3d, CompoundColliderGeometry3d,
        ContactEvent3d, ContactForceEvent3d, ContactPair3d, Damping3d, Dominance3d,
        ExternalForce3d, ExternalForceAtPoint3d, ExternalImpulse3d, ExternalImpulseAtPoint3d,
        GravityScale3d, Joint3d, JointKind3d, JointMotor3d, LockedAxes3d, MassProperties3d,
        Physics3dPlugin, Physics3dSet, PhysicsArea3d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode,
        PhysicsBodyOwner3d, PhysicsInterpolation, PhysicsInterpolationSettings, PhysicsMaterial3d,
        PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, PointGravity3d, PointProjection3d,
        RayHit3d, RaycastVehicle3d, RigidBody3d, Sensor3d, SensorEvent, ShapeHit3d, Sleeping3d,
        StepForce3d, Teleport3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d, Velocity3d,
    };
    #[cfg(feature = "debug-draw")]
    pub use crate::{PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin};
}

/// Stable ID for this plugin in Nara plugin groups.
pub const PHYSICS_3D_PLUGIN_ID: PluginId = PluginId::new("nara.physics3d");
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::rapier("rapier3d", rapier3d::VERSION, "dim3");
const _: () = assert!(rapier3d::math::SIMD_WIDTH == 4);
const PHYSICS_3D_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PHYSICS_3D_PLUGIN_ID, PluginCategory::Runtime);

/// System sets for preparing and stepping 3D physics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Physics3dSet {
    /// Restores authoritative local poses before fixed-step gameplay prepares motion.
    RestoreTransforms,
    /// Drive, synchronize, simulate, and publish fixed-step results.
    Step,
    /// Commits the character motors' root transforms using the latest committed colliders.
    DriveCharacters,
    /// Synchronizes ECS bodies, steps Rapier, and publishes poses, velocities, and events.
    SimulateBodies,
}

/// Installs [`PhysicsWorld3d`] and shared [`CollisionEvent`] messages for fixed simulation.
///
/// Author kinematic targets and dynamic inputs before [`Physics3dSet::Step`]. Read physics
/// results after it. Install the scene's 3D spatial plugin for propagation in frame schedules.
#[derive(Clone, Copy, Debug, Default)]
pub struct Physics3dPlugin;

impl Plugin for Physics3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_3D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install_collision_events(app)?;
        app.init_resource::<PhysicsWorld3d>()?
            .add_systems(
                WorldOriginRebase,
                simulation::rebase_physics.in_set(WorldOriginRebaseSet),
            )?
            .init_resource::<bevy_ecs::message::Messages<ContactEvent3d>>()?
            .init_resource::<bevy_ecs::message::Messages<ContactForceEvent3d>>()?
            .init_resource::<bevy_ecs::message::Messages<PhysicsAreaEvent3d>>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                (
                    Physics3dSet::RestoreTransforms.before(FixedUpdateSet::Prepare),
                    Physics3dSet::Step.in_set(PhysicsStep::ThreeD),
                    (Physics3dSet::DriveCharacters, Physics3dSet::SimulateBodies)
                        .chain()
                        .in_set(Physics3dSet::Step),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    simulation::restore_physics_transforms.in_set(Physics3dSet::RestoreTransforms),
                    simulation::advance_contact_events
                        .in_set(nara_physics::PhysicsStep::ThreeD)
                        .before(Physics3dSet::Step),
                ),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                simulation::interpolate_physics_transforms.before(SpatialSet::PostUpdate),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    (authored::hydrate_bodies, motor::drive_characters)
                        .chain()
                        .in_set(Physics3dSet::DriveCharacters),
                    (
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
        let world = app.world_mut()?;
        register_spatial_3d(world);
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

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        authored::register_asset_loaders(app)?;
        register_schemas(app)
    }
}

macro_rules! physics_components {
    ($visit:ident) => {
        $visit!(
            PhysicsArea3d,
            CollisionGroups3d,
            PhysicsMaterial3d,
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

fn setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: PHYSICS_3D_PLUGIN_ID,
        message: error.to_string(),
    }
}

fn propagate_physics_spatial(spatial: SpatialPropagation3d) {
    propagate_spatial_3d(spatial);
}

/// Determines which system controls an entity's position and orientation.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
#[require(Transform3d)]
pub enum RigidBody3d {
    /// The scene supplies the pose at the start of each step. A lone collider is also static.
    #[default]
    Static,
    /// The scene supplies the target pose each tick. Use a sweep to constrain authored motion.
    Kinematic,
    /// Physics integrates the root body's world-space [`Velocity3d`] each tick.
    KinematicVelocity,
    /// The scene supplies the initial pose. Physics writes subsequent poses on this scene root.
    /// An attached convex collider supplies its mass.
    /// Use [`Teleport3d`] for immediate placement with any interpolation mode. When smoothing is
    /// enabled, edits to the local pose also request immediate placement.
    Dynamic,
}

/// Associates a separate body entity with the character or rig that owns it.
/// The automatic character motor excludes bodies tagged with its own entity.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysicsBodyOwner3d(pub Entity);

/// Use the authored [`Transform3d`] as an immediate pose once, before the next physics step.
///
/// Insert alongside a transform edit. Physics removes the marker when it accepts the pose.
/// A teleported dynamic body keeps its velocities and can move again during that step.
#[derive(Component, Clone, Copy, Debug, Default)]
#[component(summary_tick)]
pub struct Teleport3d;

/// A rigid translation and quaternion orientation. Spatial queries use world space.
///
/// Physics normalizes finite orientations and treats a zero quaternion as identity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicsPose3d {
    pub translation: Vec3,
    pub rotation: Quat,
}

impl PhysicsPose3d {
    pub const IDENTITY: Self = Self::new(Vec3::ZERO, Quat::IDENTITY);

    #[must_use]
    pub const fn new(translation: Vec3, rotation: Quat) -> Self {
        Self {
            translation,
            rotation,
        }
    }

    fn native(self) -> Result<Pose, PhysicsError> {
        if !self.translation.is_finite() || !self.rotation.is_finite() {
            return Err(PhysicsError::InvalidPose);
        }
        let rotation = normalize_rotation(self.rotation);
        Ok(Pose::from_parts(
            native_vector(self.translation),
            Rotation::from_array(rotation.to_array()),
        ))
    }

    fn from_native(pose: &Pose) -> Self {
        Self::new(
            scene_vector(pose.translation),
            Quat::from_array(pose.rotation.to_array()),
        )
    }
}

impl Default for PhysicsPose3d {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// An invalid simulation input or spatial query.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum PhysicsError {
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
    JointBodyUnavailable(bevy_ecs::entity::Entity),
    #[error("joint frames, axes, limits, and motor parameters must be valid and finite")]
    InvalidJoint,
    #[error("the query point must be finite")]
    InvalidQueryPoint,
    #[error(
        "a ray needs a finite origin, direction, and endpoint, a nonzero direction, and a nonnegative range"
    )]
    InvalidRay,
    #[error("the shape displacement must have a finite length and endpoint")]
    InvalidDisplacement,
    #[error("a character's shape must be convex")]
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
    #[error("slope angles must be finite and in [0, pi/2] radians")]
    InvalidSlopeAngle,
    #[error(
        "ground snap and autostep distances must be finite and nonnegative, with positive step height"
    )]
    InvalidCharacterDistance,
}

fn positive_finite(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

fn nonnegative_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn unit_vector(vector: Vec3) -> Option<Vec3> {
    if !vector.is_finite() {
        return None;
    }
    let maximum = vector.abs().max_element();
    (maximum > 0.0).then(|| (vector / maximum).normalize())
}

fn normalize_rotation(rotation: Quat) -> Quat {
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

fn native_vector(vector: Vec3) -> Vector {
    Vector::new(vector.x, vector.y, vector.z)
}

fn scene_vector(vector: Vector) -> Vec3 {
    Vec3::new(vector.x, vector.y, vector.z)
}
