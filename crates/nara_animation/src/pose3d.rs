//! Authored pose constraints. Stable references are resolved within their scene instance.
use nara_core::{EntityUuid, Quat, Vec3};
use nara_ecs::{Component, Entity};
use nara_reflect::{
    __macro_support::PreparedValueWrite, ComponentCodecError, ComponentFieldPathSegment,
    ComponentValue, ComponentValueRef, ComponentValueShape, Schema, SchemaValue,
};
use nara_scene_data::spatial::Transform3d;
use std::f32::consts::{FRAC_PI_2, PI};
#[cfg(feature = "runtime")]
use {
    nara_ecs::World,
    nara_scene::{LiveEntityAddress, SceneManager},
};

/// A scene-local UUID or an explicitly bound live ECS entity.
/// Bound references require a stable scene UUID for persistence. The default is unbound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoseEntity3d {
    pub scene: Option<EntityUuid>,
    live: Option<Entity>,
}

#[derive(SchemaValue)]
struct PoseEntityValue {
    scene: Option<EntityUuid>,
}

impl From<Entity> for PoseEntity3d {
    fn from(entity: Entity) -> Self {
        Self {
            scene: None,
            live: Some(entity),
        }
    }
}

impl From<EntityUuid> for PoseEntity3d {
    fn from(uuid: EntityUuid) -> Self {
        Self {
            scene: Some(uuid),
            live: None,
        }
    }
}

impl PoseEntity3d {
    /// Returns a directly bound entity when the reference has no scene UUID.
    #[must_use]
    pub fn live_entity(self) -> Option<Entity> {
        self.live.filter(|_| self.scene.is_none())
    }

    fn missing_scene_uuid() -> ComponentCodecError {
        ComponentCodecError::invalid_field("scene", "a stable scene UUID for a live pose entity")
    }

    fn persistent_value(&self) -> Result<PoseEntityValue, ComponentCodecError> {
        if self.scene.is_none() && self.live.is_some() {
            return Err(Self::missing_scene_uuid());
        }
        Ok(PoseEntityValue { scene: self.scene })
    }

    /// Converts a live reference to its UUID within the owner's scene before encoding.
    #[cfg(feature = "runtime")]
    pub fn for_persistence(
        self,
        world: &World,
        owner: Entity,
    ) -> Result<Self, ComponentCodecError> {
        let Some(live) = self.live.filter(|_| self.scene.is_none()) else {
            return Ok(self);
        };
        let manager = world
            .get_resource::<SceneManager>()
            .ok_or_else(Self::missing_scene_uuid)?;
        let owner = manager
            .address_of(world, owner)
            .ok_or_else(Self::missing_scene_uuid)?;
        let target = manager
            .address_of(world, live)
            .filter(|target| target.instance == owner.instance)
            .ok_or_else(Self::missing_scene_uuid)?;
        Ok(target.entity.into())
    }

    #[cfg(feature = "runtime")]
    pub fn resolve(self, world: &World, owner: Entity) -> Option<Entity> {
        if let Some(uuid) = self.scene {
            let manager = world.get_resource::<SceneManager>()?;
            let instance = manager.address_of(world, owner)?.instance;
            manager.resolve_live_entity(
                world,
                LiveEntityAddress {
                    instance,
                    entity: uuid,
                },
            )
        } else {
            self.live.filter(|entity| world.get_entity(*entity).is_ok())
        }
    }
}

impl From<PoseEntityValue> for PoseEntity3d {
    fn from(value: PoseEntityValue) -> Self {
        Self {
            scene: value.scene,
            live: None,
        }
    }
}

impl SchemaValue for PoseEntity3d {
    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        PoseEntityValue::value_shape()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        PoseEntityValue::decode(value, field).map(Into::into)
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.persistent_value()?.encode()
    }

    fn prepare_update_path(
        value: &ComponentValue,
        path: &[ComponentFieldPathSegment],
        field: &str,
    ) -> Result<PreparedValueWrite<Self>, ComponentCodecError> {
        // Preserve the explicit live binding when editing the scene field alone.
        if let [ComponentFieldPathSegment::Field(name), ..] = path
            && name == "scene"
        {
            let update = PoseEntityValue::prepare_update_path(value, path, field)?;
            return Ok(Box::new(move |target| {
                let mut value = PoseEntityValue {
                    scene: target.scene,
                };
                update(&mut value);
                target.scene = value.scene;
            }));
        }
        let replacement = Self::decode(value.into(), field)?;
        Ok(Box::new(move |target| *target = replacement))
    }
}

nara_reflect::__schema_postcard_methods! {
    use nara_reflect::{
        PostcardElementBudget, PostcardField, PostcardReference,
        __macro_support::postcard_serde::{Deserializer, Serializer, ser::Error as _},
    };

    impl PostcardField for PoseEntity3d {
        const HAS_REFERENCES: bool = PoseEntityValue::HAS_REFERENCES;

        fn write<S: Serializer>(
            &self,
            serializer: S,
            depth: usize,
            budget: &mut PostcardElementBudget,
        ) -> Result<S::Ok, S::Error> {
            let value = self.persistent_value().map_err(S::Error::custom)?;
            value.write(serializer, depth, budget)
        }

        fn read<'de, D: Deserializer<'de>>(
            deserializer: D,
            depth: usize,
            budget: &mut PostcardElementBudget,
        ) -> Result<Self, D::Error> {
            PoseEntityValue::read(deserializer, depth, budget).map(Into::into)
        }

        fn visit_references(
            &self,
            visit: &mut dyn FnMut(PostcardReference),
        ) -> Result<(), ComponentCodecError> {
            self.persistent_value()?.visit_references(visit)
        }
    }
}

/// A preferred bend direction for a two-link joint chain.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum IkPole3d {
    #[schema(discriminant = 0)]
    WorldPosition(Vec3),
    #[schema(discriminant = 1)]
    Entity(PoseEntity3d),
    /// Direction in the root joint's pre-IK local space.
    #[schema(discriminant = 2)]
    LocalHint(Vec3),
}

/// Solves two segments by rotating `root` and `mid`. Fixed intermediary nodes, including
/// transformless hierarchy relays, are supported. Authored translations and scales are preserved.
/// The solver operates in the root's parent affine space, where the ancestor scale does not
/// change the link lengths. Each frame uses the unprocessed animation/base rotations.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.TwoBoneIk3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct TwoBoneIk3d {
    pub root: PoseEntity3d,
    pub mid: PoseEntity3d,
    pub tip: PoseEntity3d,
    /// Target in world space when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<PoseEntity3d>,
    /// Point in the target entity's local space.
    pub target_offset: Vec3,
    pub pole: Option<IkPole3d>,
    pub weight: f32,
    /// Maximum reach as a fraction of the farthest reachable distance.
    pub max_stretch: f32,
    /// Minimum reach as a fraction of the farthest reachable distance, bounded by chain geometry.
    pub min_stretch: f32,
    /// An optional world-space tip orientation, blended with its pre-IK world orientation.
    pub align_tip_rotation: Option<Quat>,
    pub enabled: bool,
}

impl TwoBoneIk3d {
    #[must_use]
    pub const fn with_pole(mut self, pole: IkPole3d) -> Self {
        self.pole = Some(pole);
        self
    }

    #[must_use]
    pub const fn with_weight(mut self, weight: f32) -> Self {
        self.weight = weight;
        self
    }

    #[must_use]
    pub fn with_target_entity(mut self, target: impl Into<PoseEntity3d>) -> Self {
        self.target_entity = Some(target.into());
        self
    }
    #[must_use]
    pub fn new(root: Entity, mid: Entity, tip: Entity, target: Vec3) -> Self {
        Self {
            root: root.into(),
            mid: mid.into(),
            tip: tip.into(),
            target,
            ..Self::default()
        }
    }
}

impl Default for TwoBoneIk3d {
    fn default() -> Self {
        Self {
            root: PoseEntity3d::default(),
            mid: PoseEntity3d::default(),
            tip: PoseEntity3d::default(),
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            pole: None,
            weight: 1.0,
            max_stretch: 0.999,
            min_stretch: 0.001,
            align_tip_rotation: None,
            enabled: true,
        }
    }
}

/// Rotates a chain of joints toward a target using FABRIK. The final joint is the endpoint.
/// Fixed hierarchy relays and authored translations and scales are preserved.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.FabrikIk3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct FabrikIk3d {
    /// Ordered joints, from the root through the tip.
    pub joints: Vec<PoseEntity3d>,
    /// World-space target when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<PoseEntity3d>,
    /// Point relative to `target_entity`.
    pub target_offset: Vec3,
    pub pole: Option<IkPole3d>,
    /// Local swing limits in radians relative to the incoming pose, one per rotating joint.
    /// Missing entries and `None` leave swing unrestricted.
    pub swing_limits: Vec<Option<f32>>,
    pub weight: f32,
    /// Iteration budget, capped at 128 per solve.
    pub max_iterations: u32,
    /// Reach tolerance in the root joint's parent coordinates.
    pub epsilon: f32,
    pub enabled: bool,
}

impl FabrikIk3d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>, target: Vec3) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            target,
            ..Self::default()
        }
    }
}

impl Default for FabrikIk3d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            pole: None,
            swing_limits: Vec::new(),
            weight: 1.0,
            max_iterations: 64,
            epsilon: 1e-5,
            enabled: true,
        }
    }
}

/// A look-at constraint on the entity's own bone. The first unprocessed local orientation is
/// its reference pose, captured before animation when possible. It stays fixed until the
/// component is removed or the bone is reparented. Yaw and pitch are relative to that pose.
/// Each frame blends the clamped orientation with the current animation/base pose.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.LookAtIk3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
#[require(Transform3d)]
pub struct LookAtIk3d {
    /// Target in world space when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<PoseEntity3d>,
    /// Point in the target entity's local space.
    pub target_offset: Vec3,
    pub forward_axis: Vec3,
    pub up_axis: Vec3,
    pub max_yaw_rad: f32,
    pub max_pitch_rad: f32,
    pub weight: f32,
    /// Maximum local angular displacement per second of virtual time.
    pub max_angular_speed_rad_per_sec: Option<f32>,
    pub enabled: bool,
}

impl LookAtIk3d {
    #[must_use]
    pub fn new(target: Vec3) -> Self {
        Self {
            target,
            ..Self::default()
        }
    }
}

impl Default for LookAtIk3d {
    fn default() -> Self {
        Self {
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            forward_axis: Vec3::NEG_Z,
            up_axis: Vec3::Y,
            max_yaw_rad: PI,
            max_pitch_rad: FRAC_PI_2,
            weight: 1.0,
            max_angular_speed_rad_per_sec: None,
            enabled: true,
        }
    }
}

/// A direct joint handle, or a name scoped to a live skin or model instance.
#[derive(Clone, Debug, PartialEq, Eq, SchemaValue)]
pub enum BoneSocketTarget {
    #[schema(discriminant = 0)]
    Entity(PoseEntity3d),
    #[schema(discriminant = 1)]
    Named {
        skeleton_entity: PoseEntity3d,
        bone_name: String,
    },
}

/// Attaches this entity and its hierarchy to a solved joint. Named bindings are resolved against
/// the current skin hierarchy every frame, including after model replacement. The local TRS may
/// approximate a sheared parent-space matrix. The published world pose keeps the exact affine.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.BoneSocket",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
#[require(Transform3d)]
pub struct BoneSocket {
    pub target: BoneSocketTarget,
    pub local_offset: Transform3d,
    /// Include the bone's affine scale and shear. When false, use an orthonormal bone basis.
    pub inherit_scale: bool,
    /// Temporarily override local visibility while the binding is invalid. The previous policy
    /// is restored on resolution, disabling this option, or removing the socket.
    pub hide_when_unresolved: bool,
}

impl BoneSocket {
    #[must_use]
    pub fn new(target: BoneSocketTarget) -> Self {
        Self {
            target,
            local_offset: Transform3d::IDENTITY,
            inherit_scale: false,
            hide_when_unresolved: true,
        }
    }
}

impl Default for BoneSocket {
    fn default() -> Self {
        Self::new(BoneSocketTarget::Entity(PoseEntity3d::default()))
    }
}

/// World-space Verlet secondary motion layered over the post-IK pose.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.SpringBone3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct SpringBone3d {
    /// Ordered joints from root through the endpoint. The endpoint is not rotated.
    pub joints: Vec<PoseEntity3d>,
    /// Collision partners. An empty list uses every active spring collider.
    pub colliders: Vec<PoseEntity3d>,
    /// Return-to-pose stiffness, in inverse seconds squared.
    pub stiffness: f32,
    /// Velocity damping rate, in inverse seconds.
    pub drag: f32,
    pub gravity: Vec3,
    /// Collision radius of each simulated link endpoint, in world units.
    pub radius: f32,
    /// Converts sampled wind speed to world-space acceleration.
    pub wind_sensitivity: f32,
    /// Maximum local swing away from the incoming animation and IK pose, in radians.
    pub max_angle: f32,
    /// Reset the simulation after the animated root or an endpoint jumps this many world units.
    pub teleport_distance: f32,
    pub enabled: bool,
}

impl SpringBone3d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}

impl Default for SpringBone3d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            colliders: Vec::new(),
            stiffness: 45.0,
            drag: 8.0,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            radius: 0.02,
            wind_sensitivity: 0.0,
            max_angle: FRAC_PI_2,
            teleport_distance: 2.0,
            enabled: true,
        }
    }
}

/// A solid shape in the collider entity's local space. Parent scale and shear expand the
/// radius conservatively. Colliders are sampled from the animated pose before springs run.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(id = "nara.SpringCollider3d", version = 1, group = "Gameplay")]
#[require(Transform3d)]
pub enum SpringCollider3d {
    #[schema(discriminant = 0)]
    Sphere { offset: Vec3, radius: f32 },
    #[schema(discriminant = 1)]
    Capsule { start: Vec3, end: Vec3, radius: f32 },
}
