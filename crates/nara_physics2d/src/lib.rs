//! Fixed-step 2D physics for Nara's ECS. Distances and velocities use scene units and seconds.
//!
//! Install [`Physics2dPlugin`] and spawn [`RigidBody2d`] with [`Collider2d`], [`ColliderShape2d`],
//! or [`CompoundCollider2d`]. Systems before [`Physics2dSet::Step`] can author kinematic
//! targets and dynamic inputs. Systems after it can read collision messages, queries, scene
//! transforms, and dynamic velocities from the latest step.
//! [`Joint2d`] connects simulated bodies. [`Ccd2d`] enables continuous collision detection for
//! fast dynamic bodies.
//! Add [`CharacterMotor2d`] alongside a [`TopDownCharacter`] or [`PlatformerCharacter`] to drive
//! a root kinematic body from ECS. Read the result in [`CharacterState2d`].
//! Use [`PhysicsInterpolation`] to smooth local transforms for rendering. Fixed gameplay can read
//! committed poses through [`PhysicsWorld2d::body_pose`] or author motion in fixed preparation,
//! after [`Physics2dSet::RestoreTransforms`].
//!
//! ```
//! use std::time::Duration;
//!
//! use nara_app::App;
//! use nara_core::Vec2;
//! use nara_physics2d::{Collider2d, Physics2dPlugin, RigidBody2d};
//! use nara_scene::spatial::Transform2d;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut app = App::new();
//! app.add_plugins(Physics2dPlugin)?;
//! app.world_mut()?.spawn((
//!     Transform2d::from_xy(0.0, -0.5),
//!     Collider2d::rect(Vec2::new(16.0, 1.0)),
//! ));
//! let ball = app.world_mut()?.spawn((
//!     Transform2d::from_xy(0.0, 3.0),
//!     RigidBody2d::Dynamic,
//!     Collider2d::circle(0.5),
//! )).id();
//! app.step_fixed(Duration::from_millis(16))?;
//! assert!(app.world().get::<Transform2d>(ball).unwrap().translation.y < 3.0);
//! # Ok(())
//! # }
//! ```

mod area;
mod character;
mod compound;
#[cfg(feature = "debug-draw")]
mod debug_draw;
#[cfg(test)]
mod determinism_tests;
mod dynamics;
mod joint;
mod motor;
mod one_way;
mod platformer;
mod query;
mod shape;
mod simulation;
mod tilemap;

#[cfg(test)]
mod ergonomics_tests;

pub mod stateless;

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::Vec2;
#[cfg(feature = "scene-runtime")]
use nara_ecs::resource_exists;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Messages, SystemSet};
use nara_reflect::Schema;
use nara_scene::{
    SpatialSet,
    spatial::{SpatialPropagation, Transform2d, propagate_spatial, register_spatial},
};
use rapier2d::{
    math::{Pose, Vector},
    prelude::{Group, InteractionGroups, InteractionTestMode, SharedShape},
};
use thiserror::Error;

pub use area::{Buoyancy2d, PhysicsArea2d, PointGravity2d};
pub use character::CharacterMovement;
pub use compound::{CompoundBox2d, CompoundCollider2d, GridRect, merge_solid_grid_rects};
#[cfg(feature = "debug-draw")]
pub use debug_draw::{PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin, draw_physics_world_2d};
pub use dynamics::{
    Ccd2d, ColliderMass2d, Damping2d, Dominance2d, ExternalForce2d, ExternalForceAtPoint2d,
    ExternalImpulse2d, ExternalImpulseAtPoint2d, GravityScale2d, LockedAxes2d, MassProperties2d,
    PhysicsMaterial2d, Velocity2d,
};
pub use joint::{Joint2d, JointKind2d};
pub use motor::{CharacterMotor2d, CharacterMovement2d, CharacterState2d};
pub use nara_physics::{
    CollisionEvent, CollisionLayerMask, PhysicsAreaEvent2d, PhysicsAreaOverrideMode,
    PhysicsInterpolation, PhysicsInterpolationSettings, SensorEvent,
};
pub use one_way::{OneWayCollider2d, OneWayPassThrough2d};
pub use platformer::{
    PlatformerAutostep, PlatformerCharacter, PlatformerConfig, PlatformerJumpTimers,
    PlatformerMovement,
};
pub use query::{PhysicsQueryFilter2d, PointProjection2d, RayHit2d, ShapeHit2d, TopDownCharacter};
pub use shape::ColliderShape2d;
pub use simulation::{
    ColliderGeometry2d, CompoundColliderGeometry2d, ContactEvent2d, ContactForceEvent2d,
    ContactPair2d, Physics2dConfig, PhysicsWorld2d,
};
pub use tilemap::{
    TILEMAP_ONE_WAY_GROUP, TILEMAP_SOLID_GROUP, TileCollision2d, TilemapColliderGrid2d,
    TilemapColliders2d,
};

/// Bodies, colliders, controllers, and queries for fixed-step 2D gameplay.
pub mod prelude {
    pub use crate::{
        Buoyancy2d, Ccd2d, CharacterMotor2d, CharacterMovement, CharacterMovement2d,
        CharacterState2d, Collider2d, ColliderShape2d, CollisionEvent, CollisionGroups2d,
        CollisionLayerMask, CompoundBox2d, CompoundCollider2d, ContactEvent2d, ContactForceEvent2d,
        ContactPair2d, Damping2d, Dominance2d, ExternalForce2d, ExternalForceAtPoint2d,
        ExternalImpulse2d, ExternalImpulseAtPoint2d, GravityScale2d, Joint2d, JointKind2d,
        LockedAxes2d, MassProperties2d, OneWayCollider2d, OneWayPassThrough2d, Physics2dConfig,
        Physics2dPlugin, Physics2dSet, PhysicsArea2d, PhysicsAreaEvent2d, PhysicsAreaOverrideMode,
        PhysicsInterpolation, PhysicsInterpolationSettings, PhysicsMaterial2d, PhysicsPose2d,
        PhysicsQueryFilter2d, PhysicsWorld2d, PlatformerAutostep, PlatformerCharacter,
        PlatformerConfig, PlatformerJumpTimers, PlatformerMovement, PointGravity2d,
        PointProjection2d, RayHit2d, RigidBody2d, Sensor2d, SensorEvent, ShapeHit2d,
        TILEMAP_ONE_WAY_GROUP, TILEMAP_SOLID_GROUP, Teleport2d, TileCollision2d,
        TilemapColliderGrid2d, TilemapColliders2d, TopDownCharacter, Velocity2d,
    };
    #[cfg(feature = "debug-draw")]
    pub use crate::{PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin};
}

/// Stable ID for this plugin in Nara plugin groups.
pub const PHYSICS_2D_PLUGIN_ID: PluginId = PluginId::new("nara.physics2d");
pub const PHYSICS_PROVENANCE: nara_physics::PhysicsProvenance =
    nara_physics::PhysicsProvenance::rapier("rapier2d", rapier2d::VERSION, "dim2");
const _: () = assert!(rapier2d::math::SIMD_WIDTH == 4);
const PHYSICS_2D_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PHYSICS_2D_PLUGIN_ID, PluginCategory::Runtime);

/// System sets for preparing and stepping 2D physics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Physics2dSet {
    /// Restores authoritative local poses before fixed-step gameplay prepares motion.
    RestoreTransforms,
    /// Synchronizes ECS inputs, steps physics, and publishes dynamic poses and velocities.
    Step,
}

/// Installs fixed-step physics and the shared [`CollisionEvent`] message stream.
///
/// The plugin handles spatial propagation before and after its fixed step. Games that change
/// transforms in frame schedules can also run [`propagate_spatial`] in `PostUpdate`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Physics2dPlugin;

impl Plugin for Physics2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PHYSICS_2D_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_physics::install_collision_events(app)?;
        #[cfg(feature = "scene-runtime")]
        nara_scene::install_tilemap_resolution(app)?;
        app.init_resource::<Physics2dConfig>()?
            .init_resource::<PhysicsWorld2d>()?
            .init_resource::<Messages<ContactEvent2d>>()?
            .init_resource::<Messages<ContactForceEvent2d>>()?
            .init_resource::<Messages<PhysicsAreaEvent2d>>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                (
                    Physics2dSet::RestoreTransforms.before(FixedUpdateSet::Prepare),
                    Physics2dSet::Step.in_set(nara_physics::PhysicsStep::TwoD),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    (
                        simulation::configure_world,
                        simulation::restore_physics_transforms,
                    )
                        .chain()
                        .in_set(Physics2dSet::RestoreTransforms),
                    simulation::advance_contact_events
                        .in_set(nara_physics::PhysicsStep::TwoD)
                        .before(Physics2dSet::Step),
                ),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                simulation::interpolate_physics_transforms.before(SpatialSet::PostUpdate),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    motor::drive_characters,
                    propagate_physics_spatial,
                    tilemap::retire_disabled_tilemap_colliders,
                    tilemap::hydrate_live_tilemap_colliders,
                    #[cfg(feature = "scene-runtime")]
                    tilemap::hydrate_scene_tilemap_colliders.run_if(
                        resource_exists::<nara_asset::Assets<nara_asset::tilemap::TileSetAsset>>,
                    ),
                    propagate_physics_spatial,
                    simulation::step_physics,
                    simulation::write_back_dynamic_state,
                    propagate_physics_spatial,
                )
                    .chain()
                    .in_set(Physics2dSet::Step),
            )?;
        register_spatial(app.world_mut()?);
        register_schemas(app)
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
            PhysicsMaterial2d,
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
        plugin: PHYSICS_2D_PLUGIN_ID,
        message: error.to_string(),
    }
}

fn propagate_physics_spatial(spatial: SpatialPropagation) {
    propagate_spatial(spatial);
}

/// The authority for an entity's planar position and rotation.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Schema)]
#[require(Transform2d)]
#[schema(
    id = "nara.RigidBody2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub enum RigidBody2d {
    /// The scene supplies the pose. A collider without a body is also static.
    #[default]
    #[schema(discriminant = 0)]
    Static,
    /// The scene supplies the target pose every tick. Use a sweep to constrain authored motion.
    #[schema(discriminant = 1)]
    Kinematic,
    /// The scene supplies the initial pose. Physics then writes back position and rotation.
    /// A dynamic body belongs on a scene root. Its collider supplies its mass.
    /// Use [`Teleport2d`] for immediate placement with any interpolation mode. When smoothing is
    /// enabled, edits to the local pose also request immediate placement.
    #[schema(discriminant = 2)]
    Dynamic,
}

/// One collision shape centered on its entity. Sizes are explicit scene units.
///
/// Visual scale and draw depth do not resize or offset the shape. Parent transforms can move
/// static and kinematic colliders. Their orientation follows the transformed local X axis
/// (or Y if X is collapsed), excluding the collider entity's own visual scale.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(Transform2d)]
pub enum Collider2d {
    Box {
        half_extents: Vec2,
    },
    Circle {
        radius: f32,
    },
    /// `half_height` measures half the length between the two cap centers.
    CapsuleY {
        half_height: f32,
        radius: f32,
    },
    /// `half_height` measures half the horizontal distance between the two cap centers.
    CapsuleX {
        half_height: f32,
        radius: f32,
    },
}

impl Collider2d {
    /// A centered rectangle with the supplied full width and height.
    #[must_use]
    pub fn rect(size: Vec2) -> Self {
        Self::Box {
            half_extents: size * 0.5,
        }
    }

    #[must_use]
    pub const fn circle(radius: f32) -> Self {
        Self::Circle { radius }
    }

    #[must_use]
    pub const fn capsule_y(half_height: f32, radius: f32) -> Self {
        Self::CapsuleY {
            half_height,
            radius,
        }
    }

    #[must_use]
    pub const fn capsule_x(half_height: f32, radius: f32) -> Self {
        Self::CapsuleX {
            half_height,
            radius,
        }
    }

    fn native_shape(self) -> Result<SharedShape, PhysicsError> {
        let shape = match self {
            Self::Box { half_extents }
                if half_extents.is_finite() && half_extents.min_element() > 0.0 =>
            {
                SharedShape::cuboid(half_extents.x, half_extents.y)
            }
            Self::Circle { radius } if positive_finite(radius) => SharedShape::ball(radius),
            Self::CapsuleY {
                half_height,
                radius,
            } if positive_finite(half_height) && positive_finite(radius) => {
                SharedShape::capsule_y(half_height, radius)
            }
            Self::CapsuleX {
                half_height,
                radius,
            } if positive_finite(half_height) && positive_finite(radius) => {
                SharedShape::capsule_x(half_height, radius)
            }
            _ => return Err(PhysicsError::InvalidCollider),
        };
        validate_local_shape(&shape)?;
        Ok(shape)
    }
}

/// Collider layer membership and interaction masks. A pair interacts when both masks agree.
/// A collider without this component uses [`Self::ALL`].
#[derive(Component, Schema, Clone, Copy, Debug, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.CollisionGroups2d",
    version = 1,
    default,
    authoring_initial,
    group = "Physics",
    alias = "Collision Groups 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct CollisionGroups2d {
    /// Layers this collider belongs to, one bit per layer.
    pub memberships: CollisionLayerMask,
    /// Layers this collider accepts, one bit per layer.
    pub filters: CollisionLayerMask,
}

impl CollisionGroups2d {
    /// Participates in and accepts every layer.
    pub const ALL: Self = Self::new(u32::MAX, u32::MAX);

    #[must_use]
    pub const fn new(memberships: u32, filters: u32) -> Self {
        Self {
            memberships: CollisionLayerMask(memberships),
            filters: CollisionLayerMask(filters),
        }
    }

    fn native(self) -> InteractionGroups {
        InteractionGroups::new(
            Group::from_bits_retain(self.memberships.0),
            Group::from_bits_retain(self.filters.0),
            InteractionTestMode::And,
        )
    }
}

impl Default for CollisionGroups2d {
    fn default() -> Self {
        Self::ALL
    }
}

/// Makes an entity's collider detect intersections without applying contact forces.
#[derive(Component, Clone, Copy, Debug, Default, Schema)]
#[schema(
    id = "nara.Sensor2d",
    version = 1,
    group = "Physics",
    authoring_initial
)]
pub struct Sensor2d;

/// Use the authored [`Transform2d`] as an immediate pose once, before the next physics step.
///
/// Insert alongside a transform edit. Physics removes the marker when it accepts the pose.
/// Dynamic velocity is preserved, and the object can move again during the same step.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct Teleport2d;

/// World-space translation and counterclockwise angle in radians.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PhysicsPose2d {
    pub translation: Vec2,
    pub rotation: f32,
}

impl PhysicsPose2d {
    pub const IDENTITY: Self = Self::new(Vec2::ZERO, 0.0);

    #[must_use]
    pub const fn new(translation: Vec2, rotation: f32) -> Self {
        Self {
            translation,
            rotation,
        }
    }

    fn native(self) -> Result<Pose, PhysicsError> {
        if !self.translation.is_finite() || !self.rotation.is_finite() {
            return Err(PhysicsError::InvalidPose);
        }
        Ok(Pose::new(native_vector(self.translation), self.rotation))
    }

    fn from_native(pose: &Pose) -> Self {
        Self::new(scene_vector(pose.translation), pose.rotation.angle())
    }
}

/// An invalid simulation input or spatial query.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum PhysicsError {
    #[error("a dynamic rigid body must be a scene root")]
    ParentedDynamic,
    #[error("the planar pose must have a finite translation and rotation")]
    InvalidPose,
    #[error("a simulated body requires Transform2d and GlobalTransform2d")]
    MissingBodyTransform,
    #[error("the collider must have positive, representable dimensions and bounds")]
    InvalidCollider,
    #[error("an entity can have either a primitive or a compound collider")]
    ConflictingColliders,
    #[error("a line collider requires a static or kinematic body")]
    MasslessDynamicCollider,
    #[error("mass, density, center of mass, and resulting inertia must be representable")]
    InvalidMassProperties,
    #[error("the query point must be finite")]
    InvalidQueryPoint,
    #[error(
        "an ECS character needs a transform, motor state, one controller, and a root position-based kinematic body"
    )]
    InvalidCharacterBody,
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
    #[error("a joint needs finite local frames and valid limits or spring coefficients")]
    InvalidJoint,
    #[error(
        "a ray needs a finite origin, direction, and endpoint, a nonzero direction, and a nonnegative range"
    )]
    InvalidRay,
    #[error("the shape displacement and its endpoint must be finite")]
    InvalidDisplacement,
    #[error("the character's separation margin must be finite and positive")]
    InvalidMargin,
    #[error("a character's shape must be convex")]
    ConcaveQueryShape,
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

fn validate_local_shape(shape: &SharedShape) -> Result<(), PhysicsError> {
    validate_shape_pose(shape, &Pose::IDENTITY)?;
    if shape.as_segment().is_some() || shape.as_polyline().is_some() {
        return Ok(());
    }
    let mass = shape.mass_properties(1.0);
    if positive_finite(mass.mass()) && positive_finite(mass.principal_inertia()) {
        Ok(())
    } else {
        Err(PhysicsError::InvalidCollider)
    }
}

fn validate_shape_pose(shape: &SharedShape, pose: &Pose) -> Result<(), PhysicsError> {
    let bounds = shape.compute_aabb(pose);
    let extents = bounds.extents();
    let line = shape.as_segment().is_some() || shape.as_polyline().is_some();
    if bounds.mins.is_finite()
        && bounds.maxs.is_finite()
        && extents.is_finite()
        && (extents.min_element() > 0.0 || (line && extents.max_element() > 0.0))
    {
        Ok(())
    } else {
        Err(PhysicsError::InvalidCollider)
    }
}

fn native_vector(vector: Vec2) -> Vector {
    Vector::new(vector.x, vector.y)
}

fn scene_vector(vector: Vector) -> Vec2 {
    Vec2::new(vector.x, vector.y)
}
