//! Fixed-step rigid body simulation for the live joint entities of a 3D skeleton.

use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
};

use crate::{
    CharacterController3d, CharacterMotor3d, Collider3d, ColliderOffset3d, CollisionGroups3d,
    Damping3d, Joint3d, JointKind3d, MassProperties3d, PHYSICS_3D_PLUGIN_ID, Physics3dSet,
    PhysicsBodyOwner3d, PhysicsInterpolation, PhysicsMaterial, PhysicsPose3d, PhysicsWorld3d,
    RigidBody3d, Teleport3d, Velocity3d,
};
use nara_animation::{AnimationSet, PosePostProcessSet};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, SpatialDiscontinuity,
};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{
    Component, Entity, EntityWorldMut, IntoScheduleConfigs, Local, Mut, QueryState, Resource,
    SystemSet, World,
    bevy_ecs::entity::{EntityHashMap, EntityHashSet},
    error::BevyError,
};
use nara_scene::spatial::{
    ChildOf, OriginExempt, OriginRebaseHandlerSet, SpatialAffineOverride, SpatialFixedSet,
    SpatialRestoreSet, SpatialSet, Transform, WorldOriginRebase, WorldOriginRebaseEvent,
    WorldOriginRebasePoses3d, WorldOriginRebaseSet, is_origin_exempt, propagate_dirty_entities,
};

/// Chooses how animation and the physics simulation drive the skeleton.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RagdollMode {
    /// The animated joints drive position-based kinematic bodies each fixed step.
    #[default]
    Kinematic,
    /// Dynamic bodies supply the joint translations and rotations.
    Physical,
    /// Dynamic bodies supply a second local pose, blended with the animation.
    /// The weight is clamped to `[0, 1]`. Zero and nonfinite weights select kinematic motion.
    Blended { weight: f32 },
}

impl RagdollMode {
    fn weight(self) -> f32 {
        match self {
            Self::Physical => 1.0,
            Self::Blended { weight } if weight.is_finite() => weight.clamp(0.0, 1.0),
            _ => 0.0,
        }
    }
}

/// Owns the physical bones of a rig. Attach to the armature or the mesh instance.
/// Bind [`PhysicalBone3d`] to the live joint entities from [`nara_animation::MeshSkin3d::joints()`].
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct Ragdoll3d {
    pub enabled: bool,
    pub mode: RagdollMode,
    /// The bodies share these layers. The bridge excludes all membership bits from the filters
    /// so the rig cannot contact itself, including pairs without a joint. The default reserves
    /// layer 31 for ragdolls. Assign distinct layers to rigs that should contact each other.
    pub collision_groups: CollisionGroups3d,
}

impl Default for Ragdoll3d {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: RagdollMode::Kinematic,
            collision_groups: CollisionGroups3d::new(1 << 31, u32::MAX),
        }
    }
}

/// A convex shape with dimensions in scene units, independent of the visual scale of a joint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PhysicalBoneShape3d {
    CapsuleY { half_height: f32, radius: f32 },
    Cuboid { half_extents: Vec3 },
    Sphere { radius: f32 },
}

impl From<PhysicalBoneShape3d> for Collider3d {
    fn from(shape: PhysicalBoneShape3d) -> Self {
        match shape {
            PhysicalBoneShape3d::CapsuleY {
                half_height,
                radius,
            } => Self::CapsuleY {
                half_height,
                radius,
            },
            PhysicalBoneShape3d::Cuboid { half_extents } => Self::Cuboid { half_extents },
            PhysicalBoneShape3d::Sphere { radius } => Self::Sphere { radius },
        }
    }
}

/// Attaches this bone to another live physical bone of the same ragdoll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicalBoneJoint3d {
    pub parent: Entity,
    pub kind: JointKind3d,
    /// Axis in the two local joint frames. See [`Joint3d::local_axis`].
    pub local_axis: Vec3,
    /// Spherical swing limit in radians. See [`Joint3d::cone_limit`].
    pub cone_limit: Option<f32>,
    /// Parent and child joint frames in their respective unscaled body spaces. With `None`,
    /// the bridge captures both frames at the child's animated origin when it creates the joint.
    pub frames: Option<[PhysicsPose3d; 2]>,
}

impl PhysicalBoneJoint3d {
    #[must_use]
    pub const fn new(parent: Entity, kind: JointKind3d) -> Self {
        Self {
            parent,
            kind,
            local_axis: Vec3::X,
            cone_limit: None,
            frames: None,
        }
    }
}

/// Physics specification on a skeleton joint. The bridge uses an owned root entity for its
/// rigid body and leaves the joint in the original ECS hierarchy.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(Transform)]
pub struct PhysicalBone3d {
    pub ragdoll: Entity,
    pub enabled: bool,
    pub shape: PhysicalBoneShape3d,
    /// Collider center and orientation relative to the unscaled rigid bone frame.
    pub collider_offset: PhysicsPose3d,
    pub mass: f32,
    pub damping: Option<Damping3d>,
    pub material: Option<PhysicsMaterial>,
    pub joint: Option<PhysicalBoneJoint3d>,
}

impl PhysicalBone3d {
    #[must_use]
    pub const fn new(ragdoll: Entity, shape: PhysicalBoneShape3d) -> Self {
        Self {
            ragdoll,
            enabled: true,
            shape,
            collider_offset: PhysicsPose3d::IDENTITY,
            mass: 1.0,
            damping: None,
            material: None,
            joint: None,
        }
    }

    #[must_use]
    pub const fn with_damping(mut self, damping: Damping3d) -> Self {
        self.damping = Some(damping);
        self
    }

    #[must_use]
    pub const fn with_material(mut self, material: PhysicsMaterial) -> Self {
        self.material = Some(material);
        self
    }
}

/// Maps skeleton joints to the physics entities owned by [`Ragdoll3dPlugin`].
/// Rollback rejects this resource because the plugin owns the lifecycle of its bone proxies.
#[derive(Resource, Default)]
#[require(nara_app::FixedCheckpointRequirement("RagdollBodies3d"))]
pub struct RagdollBodies3d {
    bones: BTreeMap<Entity, BoneProxy>,
}

impl RagdollBodies3d {
    /// Finds a bone's proxy after [`Ragdoll3dSet::PrepareBodies`]. Use the entity to query the
    /// physics world or add standard dynamics inputs such as `ExternalImpulse3d`. The plugin
    /// owns its body, collider, and joint and retires them together at the next fixed boundary.
    #[must_use]
    pub fn body(&self, bone: Entity) -> Option<Entity> {
        self.bones.get(&bone).map(|proxy| proxy.entity)
    }

    fn restore(&mut self, world: &mut World, mut changed: impl FnMut(Entity)) {
        for (&bone, proxy) in &mut self.bones {
            let Some(saved) = proxy.saved.take() else {
                continue;
            };
            if let Some(mut local) = world.get_mut::<Transform>(bone) {
                // Preserve writes made since the previous pose pass, independently per channel.
                let mut base = *local;
                for axis in 0..3 {
                    if base.translation[axis] == saved.output.translation[axis] {
                        base.translation[axis] = saved.base.translation[axis];
                    }
                }
                if base.rotation == saved.output.rotation {
                    base.rotation = saved.base.rotation;
                }
                if base != *local {
                    *local = base;
                    changed(bone);
                }
            }
        }
    }
}

pub const RAGDOLL_3D_PLUGIN_ID: PluginId = PluginId::new("nara.gameplay.ragdoll-3d");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Ragdoll3dSet {
    /// Restores animation inputs before fixed or virtual animation. Undo later pose constraints first.
    RestorePose,
    /// Reconciles proxies before body synchronization, using current character motion and the
    /// last committed animation pose.
    PrepareBodies,
    /// Publishes physics poses during fixed finalization and again in PostUpdate, before IK.
    ApplyPose,
}

/// Installs the bridge using the standard [`crate::Physics3dPlugin`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Ragdoll3dPlugin;

impl Plugin for Ragdoll3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RAGDOLL_3D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Incompatible {
                    reason: "ragdoll bodies require a custom solver checkpoint",
                })
                .requires_plugins(&[PHYSICS_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<RagdollBodies3d>()?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    restore_pose
                        .in_set(Ragdoll3dSet::RestorePose)
                        .in_set(SpatialFixedSet::RestoreRagdollPose)
                        .in_set(FixedUpdateSet::Prepare)
                        .after(SpatialFixedSet::RestoreProceduralPose)
                        .before(SpatialFixedSet::CaptureReferences),
                    prepare_bodies
                        .in_set(Ragdoll3dSet::PrepareBodies)
                        .in_set(Physics3dSet::Step)
                        .in_set(nara_physics::PhysicsStep::ThreeD)
                        .in_set(SpatialFixedSet::Physics3d)
                        .after(Physics3dSet::DriveCharacters)
                        .before(Physics3dSet::SimulateBodies),
                    apply_pose
                        .in_set(Ragdoll3dSet::ApplyPose)
                        .in_set(FixedUpdateSet::Finalize)
                        .in_set(SpatialFixedSet::ApplyRagdollPose)
                        .after(Physics3dSet::Step)
                        .before(nara_app::FixedSimSet::TransformCommit),
                    sync_proxy_origin_domains
                        .in_set(FixedUpdateSet::Finalize)
                        .after(SpatialFixedSet::CameraSolve)
                        .before(WorldOriginRebaseSet),
                ),
            )?
            .add_systems(
                CoreStage::PreUpdate,
                restore_pose
                    .in_set(Ragdoll3dSet::RestorePose)
                    .after(PosePostProcessSet::Restore)
                    .before(PosePostProcessSet::CaptureRest),
            )?
            .add_systems(
                CoreStage::Update,
                restore_pose
                    .in_set(Ragdoll3dSet::RestorePose)
                    .before(AnimationSet::Frame),
            )?
            .add_systems(
                WorldOriginRebase,
                rebase_ragdoll.in_set(OriginRebaseHandlerSet::Ragdoll),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                (
                    restore_pose
                        .in_set(Ragdoll3dSet::RestorePose)
                        .in_set(SpatialSet::Restore)
                        .in_set(SpatialRestoreSet::RagdollPose)
                        .after(SpatialRestoreSet::ProceduralPose)
                        .before(SpatialRestoreSet::Retarget),
                    apply_pose
                        .in_set(Ragdoll3dSet::ApplyPose)
                        .in_set(SpatialSet::PosePostProcess)
                        .after(PosePostProcessSet::Prepare)
                        .before(PosePostProcessSet::SolveIk),
                    sync_proxy_origin_domains
                        .after(SpatialSet::CameraBrain)
                        .before(WorldOriginRebaseSet),
                ),
            )?;
        Ok(())
    }
}

fn sync_proxy_origin_domains(world: &mut World) {
    world.resource_scope(|world, bodies: Mut<RagdollBodies3d>| {
        for (&bone, proxy) in &bodies.bones {
            let exempt = is_origin_exempt(world, bone);
            if let Ok(mut proxy) = world.get_entity_mut(proxy.entity) {
                set_proxy_origin_domain(&mut proxy, exempt);
            }
        }
    });
}

fn set_proxy_origin_domain(proxy: &mut EntityWorldMut<'_>, exempt: bool) {
    if exempt != proxy.contains::<OriginExempt>() {
        if exempt {
            proxy.insert(OriginExempt);
        } else {
            proxy.remove::<OriginExempt>();
        }
    }
}

fn rebase_ragdoll(world: &mut World, mut hierarchy: Local<Hierarchy>) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta;
    world.resource_scope(|world, mut bodies: Mut<RagdollBodies3d>| {
        let poses = world.resource::<WorldOriginRebasePoses3d>();
        for (&bone, proxy) in &mut bodies.bones {
            if is_origin_exempt(world, bone) || hierarchy.collect(world, bone).is_none() {
                continue;
            }
            let root = hierarchy
                .ancestors
                .iter()
                .rev()
                .copied()
                .find(|&ancestor| world.get::<Transform>(ancestor).is_some());
            proxy.animated.root =
                poses.translate_position(root.unwrap_or(bone), proxy.animated.root, -delta);
            if let Some(saved) = &mut proxy.saved
                && root.is_none()
            {
                saved.base.translation =
                    poses.translate_position(bone, saved.base.translation, -delta);
                saved.output.translation =
                    poses.translate_position(bone, saved.output.translation, -delta);
            }
        }
    });
}

#[derive(Clone, Copy)]
struct SavedPose {
    base: Transform,
    output: Transform,
}

#[derive(Clone, Copy)]
struct AnimatedPose {
    // Keep the descendant offset independent of the root's rounded world translation.
    root: Vec3,
    offset: Vec3,
    rotation: Quat,
}

impl AnimatedPose {
    fn body_pose(self) -> PhysicsPose3d {
        PhysicsPose3d::new(self.root + self.offset, self.rotation)
    }

    fn displacement_from(self, previous: Self) -> Vec3 {
        ((self.root.as_dvec3() - previous.root.as_dvec3())
            + (self.offset.as_dvec3() - previous.offset.as_dvec3()))
        .as_vec3()
    }
}

struct BoneProxy {
    entity: Entity,
    owner: Entity,
    damping: Option<Damping3d>,
    material: Option<PhysicsMaterial>,
    animated: AnimatedPose,
    discontinuity: u64,
    kinematic_velocity: Option<Velocity3d>,
    auto_joint: Option<(Entity, [PhysicsPose3d; 2])>,
    saved: Option<SavedPose>,
}

impl BoneProxy {
    fn spawn(world: &mut World, input: &BodyInput) -> Self {
        let mut proxy = world.spawn((
            input.kind,
            pose_transform(input.animated.body_pose()),
            PhysicsBodyOwner3d(input.body_owner),
            Collider3d::from(input.spec.shape),
            ColliderOffset3d(input.spec.collider_offset),
            input.groups,
            MassProperties3d::mass(input.spec.mass),
            PhysicsInterpolation::None,
            Velocity3d::default(),
        ));
        set_proxy_origin_domain(&mut proxy, input.exempt);
        update_optional_component(&mut proxy, None, input.spec.damping);
        update_optional_component(&mut proxy, None, input.spec.material);
        Self {
            entity: proxy.id(),
            owner: input.spec.ragdoll,
            damping: input.spec.damping,
            material: input.spec.material,
            animated: input.animated,
            discontinuity: input.discontinuity,
            kinematic_velocity: (input.kind == RigidBody3d::KinematicPosition)
                .then(Velocity3d::default),
            auto_joint: None,
            saved: None,
        }
    }

    fn synchronize(&mut self, world: &mut World, input: &BodyInput, dt: f32) {
        let previous = self.animated;
        let Ok(mut proxy) = world.get_entity_mut(self.entity) else {
            return;
        };
        let kinematic = input.kind == RigidBody3d::KinematicPosition;
        let snapped = self.discontinuity != input.discontinuity;
        let continuous = self.kinematic_velocity.filter(|_| !snapped);
        let velocity = continuous.map_or_else(Velocity3d::default, |last| {
            let displacement = input.animated.displacement_from(previous);
            let rotation = input.animated.rotation;
            if !kinematic
                && displacement == Vec3::ZERO
                && (rotation == previous.rotation || rotation == -previous.rotation)
            {
                // A mode change between animation samples inherits the last completed motion.
                last
            } else {
                pose_velocity(
                    displacement,
                    previous.rotation,
                    rotation,
                    input.spec.collider_offset.translation,
                    dt,
                )
            }
        });
        if kinematic || self.kinematic_velocity.is_some() {
            // The dynamic step consumes the current animation delta from the committed pose.
            let start = if !kinematic && continuous.is_some() {
                previous
            } else {
                input.animated
            };
            update_component(&mut proxy, pose_transform(start.body_pose()));
            update_component(&mut proxy, velocity);
            if kinematic && snapped {
                proxy.insert(Teleport3d);
            }
        }
        update_component(&mut proxy, input.kind);
        update_component(&mut proxy, PhysicsBodyOwner3d(input.body_owner));
        update_component(&mut proxy, Collider3d::from(input.spec.shape));
        update_component(&mut proxy, ColliderOffset3d(input.spec.collider_offset));
        update_component(&mut proxy, MassProperties3d::mass(input.spec.mass));
        update_component(&mut proxy, input.groups);
        update_optional_component(&mut proxy, self.damping, input.spec.damping);
        update_optional_component(&mut proxy, self.material, input.spec.material);
        self.damping = input.spec.damping;
        self.material = input.spec.material;
        self.kinematic_velocity = kinematic.then_some(velocity);
        self.animated = input.animated;
        self.discontinuity = input.discontinuity;
    }

    fn synchronize_joint(&mut self, world: &mut World, parent: Option<JointParent>) {
        let Ok(mut proxy) = world.get_entity_mut(self.entity) else {
            return;
        };
        let Some(parent) = parent else {
            self.auto_joint = None;
            if proxy.contains::<Joint3d>() {
                proxy.remove::<Joint3d>();
            }
            return;
        };
        let [first_frame, second_frame] = if let Some(frames) = parent.spec.frames {
            self.auto_joint = None;
            frames
        } else if let Some((bound_parent, frames)) = self.auto_joint
            && bound_parent == parent.entity
        {
            frames
        } else {
            let inverse_rotation = parent.animated.rotation.conjugate();
            let frames = [
                PhysicsPose3d::new(
                    inverse_rotation * self.animated.displacement_from(parent.animated),
                    (inverse_rotation * self.animated.rotation).normalize(),
                ),
                PhysicsPose3d::IDENTITY,
            ];
            self.auto_joint = Some((parent.entity, frames));
            frames
        };
        update_component(
            &mut proxy,
            Joint3d {
                first_frame,
                second_frame,
                local_axis: parent.spec.local_axis,
                cone_limit: parent.spec.cone_limit,
                ..Joint3d::new(parent.entity, self.entity, parent.spec.kind)
            },
        );
    }
}

fn update_component<T: Component + PartialEq>(proxy: &mut EntityWorldMut, value: T) {
    if proxy.get::<T>() != Some(&value) {
        proxy.insert(value);
    }
}

fn update_optional_component<T: Component + PartialEq>(
    proxy: &mut EntityWorldMut,
    previous: Option<T>,
    value: Option<T>,
) {
    if let Some(value) = value {
        update_component(proxy, value);
    } else if previous.is_some() {
        proxy.remove::<T>();
    }
}

fn pose_transform(pose: PhysicsPose3d) -> Transform {
    Transform::from_translation(pose.translation).with_rotation(pose.rotation)
}

fn pose_velocity(
    translation: Vec3,
    previous: Quat,
    current: Quat,
    center: Vec3,
    dt: f32,
) -> Velocity3d {
    // Rapier integrates linear velocity at the collider's center of mass.
    let linear = (translation + (current * center - previous * center)) / dt;
    let delta = (current * previous.conjugate()).normalize();
    let shortest = if delta.w < 0.0 { -delta } else { delta };
    let angular = shortest.to_scaled_axis() / dt;
    if linear.is_finite() && angular.is_finite() {
        Velocity3d { linear, angular }
    } else {
        Velocity3d::default()
    }
}

struct BodyInput {
    bone: Entity,
    exempt: bool,
    spec: PhysicalBone3d,
    animated: AnimatedPose,
    body_owner: Entity,
    discontinuity: u64,
    kind: RigidBody3d,
    groups: CollisionGroups3d,
}

struct JointParent {
    entity: Entity,
    animated: AnimatedPose,
    spec: PhysicalBoneJoint3d,
}

#[derive(Default)]
struct BodyWork {
    inputs: Vec<BodyInput>,
    hierarchy: Hierarchy,
    rig_hierarchy: Hierarchy,
}

type ActiveBones = QueryState<(Entity, &'static PhysicalBone3d, &'static Transform)>;
type ActiveOwners = QueryState<&'static Ragdoll3d>;

fn disabled(world: &World, entity: Entity) -> bool {
    world.get_entity(entity).is_err()
        || world
            .get_resource::<nara_ecs::bevy_ecs::entity_disabling::DefaultQueryFilters>()
            .is_some_and(|filters| {
                filters
                    .disabling_ids()
                    .any(|id| world.entity(entity).contains_id(id))
            })
}

fn prepare_bodies(
    world: &mut World,
    query: &mut ActiveBones,
    owners: &mut ActiveOwners,
    mut work: Local<BodyWork>,
) {
    let work = &mut *work;
    work.inputs.clear();
    let owners = owners.query(world);
    for (bone, &spec, &local) in query.iter(world) {
        let Ok(owner) = owners.get(spec.ragdoll) else {
            continue;
        };
        if !spec.enabled || !owner.enabled || disabled(world, spec.ragdoll) || disabled(world, bone)
        {
            continue;
        }
        if work.hierarchy.collect(world, bone).is_none() {
            continue;
        }
        let Some(animated) = work
            .hierarchy
            .frame(world, |_, entity| world.get::<Transform>(entity).copied())
            .and_then(|parent| parent.world_pose(local, world.get::<SpatialAffineOverride>(bone)))
        else {
            continue;
        };
        let separate_rig = !work.hierarchy.visited.contains(&spec.ragdoll)
            && work.rig_hierarchy.collect(world, spec.ragdoll).is_some();
        let lineage = work
            .rig_hierarchy
            .lineage(spec.ragdoll)
            .filter(|entity| separate_rig && !work.hierarchy.visited.contains(entity))
            .chain(work.hierarchy.lineage(bone));
        let body_owner = lineage
            .clone()
            .find(|&entity| {
                (world.get::<CharacterMotor3d>(entity).is_some()
                    || world.get::<CharacterController3d>(entity).is_some())
                    && world.get::<ChildOf>(entity).is_none()
                    && !disabled(world, entity)
            })
            .unwrap_or(spec.ragdoll);
        let discontinuity = discontinuity_stamp(world, lineage);
        let groups = owner.collision_groups;
        work.inputs.push(BodyInput {
            bone,
            exempt: is_origin_exempt(world, bone),
            spec,
            animated,
            body_owner,
            discontinuity,
            kind: if owner.mode.weight() > 0.0 {
                RigidBody3d::Dynamic
            } else {
                RigidBody3d::KinematicPosition
            },
            groups: CollisionGroups3d::new(
                groups.memberships.0,
                groups.filters.0 & !groups.memberships.0,
            ),
        });
    }
    work.inputs
        .sort_unstable_by_key(|input| bone_order(input.bone));
    let dt = world.resource::<FixedTime>().delta().as_secs_f32();
    world.resource_scope(|world, mut bodies: Mut<RagdollBodies3d>| {
        bodies.bones.retain(|&bone, proxy| {
            let active = work
                .inputs
                .binary_search_by_key(&bone_order(bone), |input| bone_order(input.bone))
                .is_ok_and(|index| work.inputs[index].spec.ragdoll == proxy.owner);
            let live = world.get_entity(proxy.entity).is_ok();
            if live && !active {
                world.despawn(proxy.entity);
            }
            active && live
        });
        for input in &work.inputs {
            use std::collections::btree_map::Entry;
            match bodies.bones.entry(input.bone) {
                Entry::Occupied(mut entry) => entry.get_mut().synchronize(world, input, dt),
                Entry::Vacant(entry) => {
                    entry.insert(BoneProxy::spawn(world, input));
                }
            }
        }
        for input in &work.inputs {
            let parent = input.spec.joint.and_then(|spec| {
                let parent = bodies.bones.get(&spec.parent)?;
                (spec.parent != input.bone && parent.owner == input.spec.ragdoll).then_some(
                    JointParent {
                        entity: parent.entity,
                        animated: parent.animated,
                        spec,
                    },
                )
            });
            if let Some(proxy) = bodies.bones.get_mut(&input.bone) {
                proxy.synchronize_joint(world, parent);
            }
        }
    });
}

fn discontinuity_stamp(world: &World, lineage: impl Iterator<Item = Entity>) -> u64 {
    let mut stamp = DefaultHasher::new();
    for entity in lineage {
        let generation = world
            .get::<SpatialDiscontinuity>(entity)
            .map_or(0, SpatialDiscontinuity::generation);
        // Physics replaces an accepted Teleport3d with one generation increment this tick.
        let pending = u64::from(world.get::<Teleport3d>(entity).is_some());
        let generation = generation.saturating_add(pending);
        if generation != 0 {
            (entity, generation).hash(&mut stamp);
        }
    }
    stamp.finish()
}

fn restore_pose(world: &mut World) {
    world.resource_scope(|world, mut bodies: Mut<RagdollBodies3d>| bodies.restore(world, |_| {}));
}

struct PoseInput {
    bone: Entity,
    owner: Entity,
    depth: usize,
    physical: PhysicsPose3d,
    weight: f32,
}

#[derive(Default)]
struct PoseWork {
    hierarchy: Hierarchy,
    inputs: Vec<PoseInput>,
    physical_locals: EntityHashMap<(Entity, Transform)>,
    changed: Vec<Entity>,
}

fn apply_pose(
    world: &mut World,
    owners: &mut ActiveOwners,
    mut work: Local<PoseWork>,
) -> Result<(), BevyError> {
    let work = &mut *work;
    work.changed.clear();
    world.resource_scope(|world, mut bodies: Mut<RagdollBodies3d>| {
        bodies.restore(world, |bone| work.changed.push(bone));
        let physics = world.resource::<PhysicsWorld3d>();
        let owners = owners.query(world);
        work.inputs.clear();
        for (&bone, proxy) in &bodies.bones {
            let Some(&spec) = world.get::<PhysicalBone3d>(bone) else {
                continue;
            };
            if proxy.kinematic_velocity.is_some() || proxy.owner != spec.ragdoll {
                continue;
            }
            let Ok(owner) = owners.get(spec.ragdoll) else {
                continue;
            };
            if !spec.enabled
                || !owner.enabled
                || disabled(world, spec.ragdoll)
                || disabled(world, bone)
            {
                continue;
            }
            let weight = owner.mode.weight();
            if weight > 0.0
                && let Some(physical) = physics.body_pose(proxy.entity)
                && let Some(depth) = work.hierarchy.collect(world, bone)
            {
                work.inputs.push(PoseInput {
                    bone,
                    owner: proxy.owner,
                    depth,
                    physical,
                    weight,
                });
            }
        }
        work.inputs
            .sort_unstable_by_key(|input| (input.depth, bone_order(input.bone)));
        work.physical_locals.clear();
        for input in &work.inputs {
            let Some(&base) = world.get::<Transform>(input.bone) else {
                continue;
            };
            if work.hierarchy.collect(world, input.bone).is_none() {
                continue;
            }
            // Within one rig, blend between two local skeletons. Across rigs, the other rig's
            // actual output is the frame into which this rig needs to place its bodies.
            let shared_ancestors = work
                .hierarchy
                .ancestors
                .iter()
                .take_while(|entity| {
                    work.physical_locals
                        .get(*entity)
                        .is_none_or(|(owner, _)| *owner == input.owner)
                })
                .count();
            let Some(physical) = work
                .hierarchy
                .frame(world, |depth, ancestor| {
                    if depth < shared_ancestors
                        && let Some((_, pose)) = work.physical_locals.get(&ancestor)
                    {
                        return Some(*pose);
                    }
                    world.get::<Transform>(ancestor).copied()
                })
                .and_then(|parent| parent.local_pose(input.physical, base.scale))
            else {
                continue;
            };
            work.physical_locals
                .insert(input.bone, (input.owner, physical));
            let output = if input.weight == 1.0 {
                physical
            } else {
                Transform {
                    translation: base.translation.lerp(physical.translation, input.weight),
                    rotation: base
                        .orientation()
                        .slerp(physical.rotation, input.weight)
                        .normalize(),
                    scale: base.scale,
                }
            };
            if output != base
                && output.affine().is_finite()
                && let Some(mut local) = world.get_mut::<Transform>(input.bone)
                && let Some(proxy) = bodies.bones.get_mut(&input.bone)
            {
                *local = output;
                proxy.saved = Some(SavedPose { base, output });
                work.changed.push(input.bone);
            }
        }
    });
    if !work.changed.is_empty() {
        propagate_dirty_entities(world, &work.changed)?;
    }
    Ok(())
}

fn bone_order(entity: Entity) -> (u32, u64) {
    (entity.index_u32(), entity.to_bits())
}

#[derive(Default)]
struct Hierarchy {
    ancestors: Vec<Entity>,
    visited: EntityHashSet,
}

impl Hierarchy {
    fn collect(&mut self, world: &World, bone: Entity) -> Option<usize> {
        self.ancestors.clear();
        self.visited.clear();
        self.visited.insert(bone);
        let mut parent = world.get::<ChildOf>(bone).map(ChildOf::parent);
        while let Some(entity) = parent {
            let node = world.get_entity(entity).ok()?;
            if !self.visited.insert(entity) {
                return None;
            }
            self.ancestors.push(entity);
            parent = node.get::<ChildOf>().map(ChildOf::parent);
        }
        Some(self.ancestors.len())
    }

    fn lineage(&self, entity: Entity) -> impl Iterator<Item = Entity> + Clone + '_ {
        std::iter::once(entity).chain(self.ancestors.iter().copied())
    }

    fn frame(
        &self,
        world: &World,
        local: impl Fn(usize, Entity) -> Option<Transform>,
    ) -> Option<ParentFrame> {
        let mut affine = Affine3A::IDENTITY;
        let mut root = None;
        let mut rotation = Quat::IDENTITY;
        for (entity, transform) in self
            .ancestors
            .iter()
            .copied()
            .enumerate()
            .rev()
            .filter_map(|(depth, entity)| local(depth, entity).map(|pose| (entity, pose)))
        {
            if !transform.rotation.is_finite() {
                return None;
            }
            if let Some(exact) = world.get::<SpatialAffineOverride>(entity) {
                let mut local = exact.0;
                if root.is_none() {
                    let translation = local.translation.as_vec3();
                    root = Some(translation);
                    local.translation -= translation.as_dvec3();
                }
                affine = (affine.as_daffine3() * local).as_affine3a();
            } else {
                let mut local = transform.affine();
                if root.is_none() {
                    root = Some(transform.translation);
                    local.translation = Default::default();
                }
                affine *= local;
            }
            rotation = (rotation * transform.orientation()).normalize();
        }
        (affine.is_finite() && root.is_none_or(Vec3::is_finite)).then_some(ParentFrame {
            affine,
            root,
            rotation,
        })
    }
}

struct ParentFrame {
    affine: Affine3A,
    root: Option<Vec3>,
    rotation: Quat,
}

#[cfg(test)]
mod rebase_tests;

impl ParentFrame {
    fn world_pose(
        &self,
        local: Transform,
        exact: Option<&SpatialAffineOverride>,
    ) -> Option<AnimatedPose> {
        let translation =
            exact.map_or_else(|| local.translation.as_dvec3(), |exact| exact.0.translation);
        let (root, offset) = self.root.map_or_else(
            || {
                let root = translation.as_vec3();
                (root, (translation - root.as_dvec3()).as_vec3())
            },
            |root| {
                (
                    root,
                    self.affine
                        .as_daffine3()
                        .transform_point3(translation)
                        .as_vec3(),
                )
            },
        );
        ((root + offset).is_finite() && local.rotation.is_finite() && local.scale.is_finite()).then(
            || AnimatedPose {
                root,
                offset,
                rotation: (self.rotation * local.orientation()).normalize(),
            },
        )
    }

    fn local_pose(&self, physical: PhysicsPose3d, scale: Vec3) -> Option<Transform> {
        let affine = self.affine.as_daffine3();
        if affine.matrix3.determinant() == 0.0 || !physical.rotation.is_finite() {
            return None;
        }
        let local = Transform {
            translation: affine
                .inverse()
                .transform_point3(
                    physical.translation.as_dvec3() - self.root.unwrap_or_default().as_dvec3(),
                )
                .as_vec3(),
            // Match the physics pose convention. Scaled ancestors affect points, while the rigid
            // orientation composes the authored rotations even when the global affine is sheared.
            rotation: (self.rotation.conjugate() * physical.rotation).normalize(),
            scale,
        };
        local.affine().is_finite().then_some(local)
    }
}
