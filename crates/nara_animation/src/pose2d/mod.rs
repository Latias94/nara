//! Planar constraints for ordinary Transform hierarchies. Joint references may skip
//! fixed hierarchy nodes. All rotations are local Z angles, in radians.
#![forbid(unsafe_code)]

use crate::PoseEntity2d;
use nara_core::{EntityUuid, Vec2};
use nara_ecs::{Component, Entity};
use nara_reflect::{Schema, SchemaValue};
use nara_scene_data::spatial::Transform;

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub(crate) use runtime::install_if_spatial;
#[cfg(feature = "runtime")]
pub use runtime::{POSE_2D_PLUGIN_ID, Pose2dPlugin, Pose2dSet, SpringBone2dState};

/// The signed turn from the upper to the lower link in world XY.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, SchemaValue)]
pub enum BendDirection2d {
    #[default]
    #[schema(discriminant = 0)]
    CounterClockwise,
    #[schema(discriminant = 1)]
    Clockwise,
}

/// Inclusive signed radians from local zero, bounded to [-pi, pi].
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct AngleLimit2d {
    pub min: f32,
    pub max: f32,
}

/// An absolute position or the current origin of a target Transform.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum IkTarget2d {
    #[schema(discriminant = 0)]
    WorldPosition(Vec2),
    #[schema(discriminant = 1)]
    Entity(PoseEntity2d),
}

impl From<Vec2> for IkTarget2d {
    fn from(value: Vec2) -> Self {
        Self::WorldPosition(value)
    }
}
impl From<Entity> for IkTarget2d {
    fn from(value: Entity) -> Self {
        Self::Entity(value.into())
    }
}
impl From<EntityUuid> for IkTarget2d {
    fn from(value: EntityUuid) -> Self {
        Self::Entity(value.into())
    }
}

/// Analytic two-link reach. Only root and mid rotations are modified.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.TwoBoneIk2d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct TwoBoneIk2d {
    pub root: PoseEntity2d,
    pub mid: PoseEntity2d,
    pub tip: PoseEntity2d,
    pub target: IkTarget2d,
    pub bend: BendDirection2d,
    /// Shortest-arc blend from the incoming pose, in [0, 1].
    pub weight: f32,
    /// Fraction of the reachable interval over which extension eases out.
    pub soften: f32,
    pub root_limit: Option<AngleLimit2d>,
    pub mid_limit: Option<AngleLimit2d>,
    pub enabled: bool,
}

impl TwoBoneIk2d {
    #[must_use]
    pub fn new(root: Entity, mid: Entity, tip: Entity, target: impl Into<IkTarget2d>) -> Self {
        Self {
            root: root.into(),
            mid: mid.into(),
            tip: tip.into(),
            target: target.into(),
            ..Self::default()
        }
    }
}

impl Default for TwoBoneIk2d {
    fn default() -> Self {
        Self {
            root: Default::default(),
            mid: Default::default(),
            tip: Default::default(),
            target: Vec2::ZERO.into(),
            bend: Default::default(),
            weight: 1.,
            soften: 0.,
            root_limit: None,
            mid_limit: None,
            enabled: true,
        }
    }
}

/// FABRIK chain with 2 to 64 joints, including the non-rotating endpoint.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.FabrikIk2d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct FabrikIk2d {
    pub joints: Vec<PoseEntity2d>,
    pub target: IkTarget2d,
    /// Pass budget clamped to 1..=64.
    pub iterations: u8,
    /// Target distance in the root parent's coordinate system.
    pub tolerance: f32,
    pub weight: f32,
    /// Local Z limit at the root, then signed turns from the previous segment
    /// in the root parent's coordinates. Missing entries are unrestricted.
    pub joint_limits: Vec<Option<AngleLimit2d>>,
    pub enabled: bool,
}

impl FabrikIk2d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>, target: impl Into<IkTarget2d>) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            target: target.into(),
            ..Self::default()
        }
    }
}
impl Default for FabrikIk2d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            target: Vec2::ZERO.into(),
            iterations: 32,
            tolerance: 1e-4,
            weight: 1.,
            joint_limits: Vec::new(),
            enabled: true,
        }
    }
}

/// World-space Verlet motion over the animated and IK pose. Like SpringBone3d,
/// this uses virtual presentation time and resets its history on fixed rollback.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.SpringBone2d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct SpringBone2d {
    /// Ordered root through leaf (1 to 64 joints).
    pub joints: Vec<PoseEntity2d>,
    /// Positive lengths add a virtual endpoint along the leaf's local +X axis.
    /// Zero leaves the final joint as an unrotated endpoint.
    pub tip_length: f32,
    /// Restoring acceleration per unit displacement, in inverse seconds squared.
    pub stiffness: f32,
    /// Fraction of velocity lost per 1/120 s substep.
    pub damping: f32,
    pub gravity: Vec2,
    /// Additional acceleration in world units per second squared.
    pub wind: Vec2,
    /// Maximum deflection from each link's incoming direction in radians.
    pub max_angle: Option<f32>,
    /// World-space radius of each endpoint particle.
    pub collider_radius: f32,
    /// An empty list selects all active colliders.
    pub colliders: Vec<PoseEntity2d>,
    /// Reset when the root moves farther than this in one frame.
    pub teleport_distance: f32,
    pub enabled: bool,
}
impl SpringBone2d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}
impl Default for SpringBone2d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            tip_length: 1.,
            stiffness: 45.,
            damping: 0.07,
            gravity: Vec2::new(0., -9.81),
            wind: Vec2::ZERO,
            max_angle: None,
            collider_radius: 0.,
            colliders: Vec::new(),
            teleport_distance: 2.,
            enabled: true,
        }
    }
}

/// Solid shapes in the entity's local XY space, sampled before secondary motion.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(id = "nara.SpringCollider2d", version = 1, group = "Gameplay")]
#[require(Transform)]
pub enum SpringCollider2d {
    #[schema(discriminant = 0)]
    Circle { offset: Vec2, radius: f32 },
    #[schema(discriminant = 1)]
    Capsule { a: Vec2, b: Vec2, radius: f32 },
}
