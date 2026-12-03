//! Fixed-step 3D physics for Nara's ECS. Distances and velocities use scene units and seconds.
//!
//! Install [`Physics3dPlugin`] and spawn a [`Collider3d`] for fixed geometry or add a
//! [`RigidBody3d`] to select motion. Read committed poses, collisions, and spatial queries
//! after [`Physics3dSet::Step`].

mod authored;
mod character;
mod collider;
mod dynamics;
mod joint;
mod query;
mod simulation;

use bevy_ecs::prelude::{Component, IntoScheduleConfigs, SystemSet};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Quat, Vec3, Vec4};
use nara_physics::{PhysicsStep, install_collision_events};
use nara_scene::spatial::{
    SpatialPropagation3d, Transform3d, propagate_spatial_3d, register_spatial_3d,
};
use rapier3d::math::{Pose, Rotation, Vector};
use thiserror::Error;

pub use character::{
    CharacterAutostep3d, CharacterConfig3d, CharacterController3d, CharacterMovement3d,
};
pub use collider::{Collider3d, ColliderMesh3d, CollisionGroups3d, PhysicsMaterial3d};
pub use dynamics::{
    Ccd3d, Damping3d, ExternalForce3d, ExternalImpulse3d, GravityScale3d, LockedAxes3d, Velocity3d,
};
pub use joint::{Joint3d, JointKind3d};
pub use nara_physics::CollisionEvent;
pub use nara_scene::components::Sensor3d;
pub use query::{PhysicsQueryFilter3d, RayHit3d, ShapeHit3d};
pub use simulation::{ColliderGeometry3d, PhysicsWorld3d};

/// Stable ID for this plugin in Nara plugin groups.
pub const PHYSICS_3D_PLUGIN_ID: PluginId = PluginId::new("nara.physics3d");
const PHYSICS_3D_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PHYSICS_3D_PLUGIN_ID, PluginCategory::Runtime);

/// The complete 3D physics boundary within [`PhysicsStep::ThreeD`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Physics3dSet {
    /// Synchronizes ECS inputs, steps physics, and publishes poses, velocities, and events.
    Step,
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
            .configure_sets(
                CoreStage::FixedUpdate,
                Physics3dSet::Step.in_set(PhysicsStep::ThreeD),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    authored::hydrate_bodies,
                    authored::hydrate_colliders,
                    propagate_physics_spatial,
                    simulation::collect_body_edits,
                    simulation::step_physics,
                    simulation::write_back_dynamic_state,
                    propagate_physics_spatial,
                )
                    .chain()
                    .in_set(Physics3dSet::Step),
            )?;
        let world = app.world_mut()?;
        register_spatial_3d(world);
        simulation::register_structural_edits(world);
        Ok(())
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
    /// The scene supplies the initial pose. Physics writes subsequent poses on this scene root.
    /// An attached convex collider supplies its mass.
    Dynamic,
}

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
    #[error("the pose must have a finite translation and representable orientation")]
    InvalidPose,
    #[error("the collider must have valid dimensions, geometry, and representable bounds")]
    InvalidCollider,
    #[error("a dynamic body's collider must be convex")]
    ConcaveDynamicCollider,
    #[error("a mesh-generated collider must use a static or kinematic body")]
    DynamicMeshCollider,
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
    #[error("joint frames must have valid poses and joint limits must be finite and ordered")]
    InvalidJoint,
    #[error(
        "a ray needs a finite origin, direction, and endpoint, a nonzero direction, and a nonnegative range"
    )]
    InvalidRay,
    #[error("the shape displacement must have a finite length and endpoint")]
    InvalidDisplacement,
    #[error("a character's shape must be convex")]
    ConcaveQueryShape,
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
