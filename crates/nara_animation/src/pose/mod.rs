//! Procedural presentation poses evaluated after animation and spatial propagation.
//!
//! All 3D IK, look-at, node constraint, motion warping, hit reaction, and spring bone
//! solvers delegate to `afterpose 0.4.0`'s deterministic solvers.

mod chain;
mod fabrik;
mod hit_reaction;
mod look_at;
mod motion_warp;
mod node_constraint;
mod order;
mod socket;
mod space;
mod spring;
mod topology;
mod two_bone;

use std::collections::{BTreeMap, BTreeSet};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{
    Component, Disabled, Entity, IntoScheduleConfigs, Resource, SystemSet, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader},
    error::BevyError,
    query_including_disabled,
};
use nara_scene::spatial::hierarchy_into;
use nara_scene::spatial::{
    ChildOf, GlobalTransform, OriginRebaseHandlerSet, OriginRebaseRefreshAttachments,
    SPATIAL_PLUGIN_ID, SpatialFixedSet, SpatialRestoreSet, SpatialSet, Transform, is_origin_exempt,
    propagate_spatial,
};
use nara_scene::{WorldOriginRebase, WorldOriginRebaseEvent};

use crate::{
    BoneSocket, FabrikIk3d, HitReaction3d, IkPole3d, LookAtIk3d, MotionWarp3d, NodeConstraint3d,
    SpringBone3d, SpringCollider3d, TwoBoneIk3d,
};

/// Presentation pose stages in `CoreStage::PostUpdate`, before render extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum PosePostProcessSet {
    /// Restores the animation inputs before other pose producers restore their layers.
    Restore,
    /// Captures the unmodified joint references after pose restoration.
    CaptureRest,
    /// Resolve sockets and validate the live joint hierarchies.
    Prepare,
    /// Evaluate constraints and their socket producers in dependency order.
    SolveIk,
    /// Layer secondary motion over the completed animated and IK pose.
    SecondaryMotion,
    /// Publish exact socket world affines and attached hierarchies.
    SyncSockets,
}

/// Last presentation result for an entity's IK or socket constraint. The pipeline writes this
/// component only when the status changes. If an entity hosts several constraints, it reports
/// the first issue in the pipeline's deterministic order.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(clone_behavior = Ignore)]
pub enum PoseConstraintStatus {
    #[default]
    Ready,
    MissingJoint,
    InvalidChain,
    UnresolvedTarget,
    WriteConflict,
    DependencyCycle,
    Disabled,
}

pub const POSE_POST_PROCESS_PLUGIN_ID: PluginId = PluginId::new("nara.render.pose-3d");

/// Installs the 3D pose pipeline without requiring assets, a window, or a GPU. Automatically
/// installed by the facade’s `DefaultPlugins` when 3D rendering is enabled. Requires `SpatialPlugin`.
#[derive(Debug, Default)]
pub struct PosePostProcessPlugin;

impl Plugin for PosePostProcessPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(POSE_POST_PROCESS_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install(app)?;
        register_schemas(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_schemas(app)
    }
}

fn register_schemas(app: &mut App) -> Result<(), PluginError> {
    use nara_scene::register_builtin_scene_component as register;
    let error = |error: Box<nara_scene::SceneError>| PluginError::SetupFailed {
        plugin: POSE_POST_PROCESS_PLUGIN_ID,
        message: error.to_string(),
    };
    register::<TwoBoneIk3d>(app).map_err(error)?;
    register::<LookAtIk3d>(app).map_err(error)?;
    register::<BoneSocket>(app).map_err(error)?;
    register::<FabrikIk3d>(app).map_err(error)?;
    register::<SpringBone3d>(app).map_err(error)?;
    register::<SpringCollider3d>(app).map_err(error)?;
    register::<NodeConstraint3d>(app).map_err(error)?;
    register::<MotionWarp3d>(app).map_err(error)?;
    register::<HitReaction3d>(app).map_err(error)
}

fn install(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<PoseState>() {
        return Ok(());
    }
    topology::observe(app.world_mut()?);
    // Model hydration runs in TaskUpdate, fixed animation in FixedUpdate, and virtual animation
    // in Update. PostUpdate therefore sees their completed poses before Extract and Render.
    app.init_resource::<PoseState>()?
        .add_systems(
            CoreStage::PreUpdate,
            (
                restore_procedural_pose.in_set(PosePostProcessSet::Restore),
                capture_references.in_set(PosePostProcessSet::CaptureRest),
            )
                .chain(),
        )?
        .add_systems(
            WorldOriginRebase,
            (
                refresh_rebased_sockets.in_set(OriginRebaseRefreshAttachments),
                rebase_ik.in_set(OriginRebaseHandlerSet::Animation),
            ),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                restore_procedural_pose
                    .in_set(SpatialFixedSet::RestoreProceduralPose)
                    .in_set(PosePostProcessSet::Restore),
                capture_references
                    .in_set(SpatialFixedSet::CaptureReferences)
                    .in_set(PosePostProcessSet::CaptureRest),
            ),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            (
                PosePostProcessSet::Prepare,
                PosePostProcessSet::SolveIk,
                PosePostProcessSet::SecondaryMotion,
            )
                .chain()
                .in_set(SpatialSet::PosePostProcess),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            PosePostProcessSet::SyncSockets.in_set(SpatialSet::PublishSockets),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                restore_procedural_pose
                    .in_set(PosePostProcessSet::Restore)
                    .in_set(SpatialRestoreSet::ProceduralPose),
                prepare.in_set(PosePostProcessSet::Prepare),
                solve_ik.in_set(PosePostProcessSet::SolveIk),
                (hit_reaction::solve_all, spring::solve)
                    .chain()
                    .in_set(PosePostProcessSet::SecondaryMotion),
                publish_sockets.in_set(PosePostProcessSet::SyncSockets),
            ),
        )?
        .add_systems(
            CoreStage::Extract,
            clear_invalid_sockets
                .after(nara_scene::spatial::SpatialExtractSet::PrepareCamera)
                .before(SpatialSet::ExtractPropagate),
        )?;
    Ok(())
}

pub(crate) fn rebase_ik(world: &mut World) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta;
    let rebase_pole = |pole| match pole {
        Some(IkPole3d::WorldPosition(position)) => Some(IkPole3d::WorldPosition(position - delta)),
        _ => None,
    };
    let two_bone_entities: Vec<Entity> =
        query_including_disabled::<(Entity, &TwoBoneIk3d), ()>(world)
            .iter(world)
            .filter(|&(entity, settings)| {
                !is_origin_exempt(world, entity)
                    && !settings
                        .root
                        .resolve(world, entity)
                        .is_some_and(|root| is_origin_exempt(world, root))
            })
            .map(|(entity, _)| entity)
            .collect();
    for entity in two_bone_entities {
        if let Some(mut settings) = world.get_mut::<TwoBoneIk3d>(entity) {
            if settings.target_entity.is_none() {
                settings.target -= delta;
            }
            if let Some(pole) = rebase_pole(settings.pole) {
                settings.pole = Some(pole);
            }
        }
    }
    let fabrik_entities: Vec<Entity> = query_including_disabled::<(Entity, &FabrikIk3d), ()>(world)
        .iter(world)
        .filter(|&(entity, settings)| {
            !is_origin_exempt(world, entity)
                && !settings
                    .joints
                    .first()
                    .and_then(|root| root.resolve(world, entity))
                    .is_some_and(|root| is_origin_exempt(world, root))
        })
        .map(|(entity, _)| entity)
        .collect();
    for entity in fabrik_entities {
        if let Some(mut settings) = world.get_mut::<FabrikIk3d>(entity) {
            if settings.target_entity.is_none() {
                settings.target -= delta;
            }
            if let Some(pole) = rebase_pole(settings.pole) {
                settings.pole = Some(pole);
            }
        }
    }
    let look_at_entities: Vec<Entity> =
        query_including_disabled::<Entity, nara_ecs::With<LookAtIk3d>>(world)
            .iter(world)
            .filter(|&entity| !is_origin_exempt(world, entity))
            .collect();
    for entity in look_at_entities {
        if let Some(mut settings) = world.get_mut::<LookAtIk3d>(entity)
            && settings.target_entity.is_none()
        {
            settings.target -= delta;
        }
    }
    let warp_entities: Vec<Entity> =
        query_including_disabled::<Entity, nara_ecs::With<MotionWarp3d>>(world)
            .iter(world)
            .filter(|&entity| !is_origin_exempt(world, entity))
            .collect();
    for entity in warp_entities {
        if let Some(mut warp) = world.get_mut::<MotionWarp3d>(entity)
            && warp.warp_root
        {
            warp.target_position -= delta;
            warp.authored_end_translation -= delta;
        }
    }
    let root_entities: Vec<Entity> = world
        .get_resource::<PoseState>()
        .map(|state| {
            state
                .translations
                .keys()
                .copied()
                .filter(|&entity| {
                    world.get::<ChildOf>(entity).is_none() && !is_origin_exempt(world, entity)
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(mut state) = world.get_resource_mut::<PoseState>() {
        for entity in root_entities {
            if let Some(saved) = state.translations.get_mut(&entity) {
                saved.base -= delta;
                saved.output -= delta;
            }
        }
    }
}

#[derive(Resource, Default)]
struct PoseState {
    last_restore_generation: u64,
    rotations: EntityHashMap<SavedRotation>,
    translations: EntityHashMap<SavedTranslation>,
    look_at: BTreeMap<Entity, look_at::ReferencePose>,
    removed_transforms: RemovedComponentReader<Transform>,
    removed_two_bone: RemovedComponentReader<TwoBoneIk3d>,
    removed_look_at: RemovedComponentReader<LookAtIk3d>,
    bends: BTreeMap<Entity, two_bone::BendFrame>,
    node_constraint_rests: BTreeMap<Entity, node_constraint::NodeConstraintRest>,
    removed_node_constraint: RemovedComponentReader<NodeConstraint3d>,
    hit_reactions: BTreeMap<Entity, hit_reaction::HitReactionEntry>,
    removed_hit_reaction: RemovedComponentReader<HitReaction3d>,
    operations: Vec<order::PreparedOperation>,
    topology_statuses: order::Statuses,
    evaluated_statuses: EntityHashMap<PoseConstraintStatus>,
    early_sockets: BTreeSet<Entity>,
    fabrik: fabrik::FabrikScratch,
    #[cfg(test)]
    topology_builds: usize,
    springs_changed: bool,
    socket_poses: socket::SocketPoses,
    hidden_sockets: BTreeMap<Entity, socket::HiddenSocket>,
}

struct SavedRotation {
    base: Quat,
    output: Quat,
}

struct SavedTranslation {
    base: Vec3,
    output: Vec3,
}

impl PoseState {
    fn socket_status(&self, entity: Entity) -> PoseConstraintStatus {
        if self.socket_poses.resolved(entity) {
            PoseConstraintStatus::Ready
        } else {
            PoseConstraintStatus::UnresolvedTarget
        }
    }

    fn remember_rotation(&mut self, entity: Entity, base: Quat, output: Quat) {
        if base != output {
            self.rotations
                .entry(entity)
                .and_modify(|saved| saved.output = output)
                .or_insert(SavedRotation { base, output });
        }
    }

    fn remember_translation(&mut self, entity: Entity, base: Vec3, output: Vec3) {
        if base != output {
            self.translations
                .entry(entity)
                .and_modify(|saved| saved.output = output)
                .or_insert(SavedTranslation { base, output });
        }
    }

    // Discard stale presentation undo/damping caches ONLY when `App::restore_fixed_timeline`
    // actually rewound the world (tracked by `FixedRestoreGeneration`), so forward
    // `step_fixed_simulation` ticks after a presentation frame still restore `base` cleanly.
    fn sync_restore_generation(&mut self, current: u64) -> bool {
        if current == self.last_restore_generation {
            return false;
        }
        self.last_restore_generation = current;
        self.rotations.clear();
        self.translations.clear();
        self.look_at.clear();
        self.bends.clear();
        self.node_constraint_rests.clear();
        self.hit_reactions.clear();
        self.socket_poses = socket::SocketPoses::default();
        self.hidden_sockets.clear();
        true
    }

    // Replacement can happen entirely between two frames. Invalidate before
    // restoring any saved output so a new Transform never inherits the old base.
    fn invalidate_removed(&mut self, world: &World) {
        if let Some(events) = world
            .component_id::<TwoBoneIk3d>()
            .and_then(|id| world.removed_components().get(id))
        {
            if self.removed_two_bone.missed_messages(events) != 0 {
                self.bends.clear();
            }
            for removal in self.removed_two_bone.read(events).cloned() {
                self.bends.remove(&Entity::from(removal));
            }
        }
        if let Some(events) = world
            .component_id::<Transform>()
            .and_then(|id| world.removed_components().get(id))
        {
            if self.removed_transforms.missed_messages(events) != 0 {
                self.bends.clear();
                self.look_at.clear();
                self.hit_reactions.clear();
                self.node_constraint_rests.clear();
                self.rotations.clear();
                self.translations.clear();
            }
            let removed: nara_ecs::bevy_ecs::entity::EntityHashSet = self
                .removed_transforms
                .read(events)
                .cloned()
                .map(Entity::from)
                .collect();
            if removed.is_empty() {
                return;
            }
            self.rotations.retain(|e, _| !removed.contains(e));
            self.translations.retain(|e, _| !removed.contains(e));
            self.bends
                .retain(|_, b| !b.chain.path.iter().any(|e| removed.contains(e)));
            self.look_at
                .retain(|_, r| !r.path.iter().any(|e| removed.contains(e)));
            self.node_constraint_rests.retain(|_, r| {
                !r.src_path
                    .iter()
                    .chain(&r.dst_path)
                    .any(|e| removed.contains(e))
            });
            self.hit_reactions.retain(|_, r| !r.uses_any(&removed));
        }
    }

    // Restore only rotations and motion-warped translations still owned by the previous pose
    // pass. Game and animation writes between frames survive cleanly.
    fn restore_rotations(&mut self, world: &mut World) -> bool {
        let mut changed = false;
        for (entity, saved) in self.rotations.drain() {
            if let Some(mut local) = world.get_mut::<Transform>(entity)
                && local.rotation == saved.output
            {
                local.rotation = saved.base;
                changed = true;
            }
        }
        for (entity, saved) in self.translations.drain() {
            if let Some(mut local) = world.get_mut::<Transform>(entity)
                && local.translation == saved.output
            {
                local.translation = saved.base;
                changed = true;
            }
        }
        changed
    }
}

fn restore_procedural_pose(world: &mut World) {
    let restore_gen = world
        .get_resource::<nara_app::FixedRestoreGeneration>()
        .map_or(0, |g| g.get());
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.invalidate_removed(world);
        if state.sync_restore_generation(restore_gen) {
            return;
        }
        state.restore_rotations(world);
    });
}

fn capture_references(world: &mut World) {
    if world.contains_resource::<nara_app::FixedSimulation>() {
        return;
    }
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        look_at::capture_references(world, &mut state);
        node_constraint::capture_references(world, &mut state);
    });
}

fn prepare(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.invalidate_removed(world);
        // Invalidate last frame's socket overrides so unresolved bindings use the ECS hierarchy.
        let mut changed = state.socket_poses.reset(world);
        let mut hidden = std::mem::take(&mut state.hidden_sockets);
        hidden.retain(|&entity, _| world.get_entity(entity).is_ok());
        let removed: Vec<_> = hidden
            .keys()
            .copied()
            .filter(|&entity| world.get::<BoneSocket>(entity).is_none())
            .collect();
        for entity in removed {
            changed |= socket::update_visibility(world, &mut hidden, entity, false);
        }
        state.hidden_sockets = hidden;
        if changed {
            propagate(world)?;
        }
        look_at::capture_references(world, &mut state);
        node_constraint::capture_references(world, &mut state);
        state.springs_changed = false;
        state.bends.retain(|&entity, _| {
            world.get::<Disabled>(entity).is_none()
                && world
                    .get::<TwoBoneIk3d>(entity)
                    .is_some_and(|solver| solver.enabled && solver.weight > 0.0)
        });
        state.node_constraint_rests.retain(|&entity, _| {
            world.get::<Disabled>(entity).is_none()
                && world.get::<NodeConstraint3d>(entity).is_some()
        });
        refresh_topology(world, &mut state)
    })
}

fn refresh_topology(world: &mut World, state: &mut PoseState) -> Result<(), BevyError> {
    if world.run_system_cached(topology::changed)? {
        #[cfg(test)]
        {
            state.topology_builds += 1;
        }
        let (operations, statuses) = order::prepare(world);
        for &entity in state.topology_statuses.keys() {
            if !statuses.contains_key(&entity)
                && let Ok(mut owner) = world.get_entity_mut(entity)
            {
                owner.remove::<PoseConstraintStatus>();
            }
        }
        state.topology_statuses = statuses;
        state.operations = operations;
        let active_bends: BTreeSet<_> = state
            .operations
            .iter()
            .filter_map(|p| matches!(p.operation, order::Operation::TwoBone(_)).then_some(p.entity))
            .collect();
        state.bends.retain(|e, _| active_bends.contains(e));
        let active_look_at: BTreeSet<_> = state
            .operations
            .iter()
            .filter_map(|prepared| {
                matches!(prepared.operation, order::Operation::LookAt(_)).then_some(prepared.entity)
            })
            .collect();
        for (entity, reference) in &mut state.look_at {
            if !active_look_at.contains(entity) {
                reference.reset_damping();
            }
        }
    }
    Ok(())
}

fn solve_ik(world: &mut World) -> Result<(), BevyError> {
    use order::Operation;

    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        let operations = std::mem::take(&mut state.operations);
        let mut early_sockets = std::mem::take(&mut state.early_sockets);
        early_sockets.clear();
        if operations
            .iter()
            .any(|prepared| matches!(prepared.operation, Operation::Socket(_)))
        {
            spring::collect_socket_dependencies(world, &mut early_sockets);
        }
        for prepared in operations
            .iter()
            .rev()
            .filter(|operation| !operation.cyclic)
        {
            // Publish the transitive socket producers needed by IK and secondary motion.
            if !matches!(prepared.operation, Operation::Socket(_))
                || early_sockets.contains(&prepared.entity)
            {
                early_sockets.extend(prepared.socket_dependencies.iter().copied());
            }
        }
        state.evaluated_statuses.clear();
        let result = (|| {
            for prepared in &operations {
                let entity = prepared.entity;
                if matches!(prepared.operation, Operation::Socket(_))
                    && !early_sockets.contains(&entity)
                {
                    continue;
                }
                let ready = prepared.ready(&state.socket_poses);
                if !ready && !prepared.cyclic {
                    state
                        .evaluated_statuses
                        .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                }
                match &prepared.operation {
                    Operation::LookAt(solver) if ready => {
                        if solver.target_entity.is_some_and(|target| {
                            target
                                .resolve(world, entity)
                                .is_none_or(|target| world.get::<GlobalTransform>(target).is_none())
                        }) {
                            state
                                .evaluated_statuses
                                .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                        }
                        look_at::solve(world, &mut state, entity, solver)?
                    }
                    Operation::LookAt(_) => {
                        if let Some(reference) = state.look_at.get_mut(&entity) {
                            reference.reset_damping();
                        }
                    }
                    Operation::TwoBone(solver) if ready => {
                        if solver
                            .target_entity
                            .is_some_and(|target| world.get::<GlobalTransform>(target).is_none())
                        {
                            state
                                .evaluated_statuses
                                .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                        }
                        two_bone::solve(world, &mut state, entity, solver)?
                    }
                    Operation::TwoBone(_) => {
                        state.bends.remove(&entity);
                    }
                    Operation::Fabrik(solver) if ready => {
                        if solver
                            .target_entity
                            .is_some_and(|target| world.get::<GlobalTransform>(target).is_none())
                        {
                            state
                                .evaluated_statuses
                                .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                        }
                        fabrik::solve(world, &mut state, entity, solver)?
                    }
                    Operation::Fabrik(_) => {}
                    Operation::NodeConstraint(constraint) if ready => {
                        node_constraint::solve(world, &mut state, entity, constraint)?
                    }
                    Operation::NodeConstraint(_) => {}
                    Operation::MotionWarp(warp) if ready => {
                        motion_warp::solve(world, &mut state, warp)?
                    }
                    Operation::MotionWarp(_) => {}
                    Operation::Socket(joint) => {
                        socket::sync_socket(world, &mut state, entity, joint.filter(|_| ready))?;
                    }
                }
            }
            for (&entity, &baseline) in &state.topology_statuses {
                let status = if baseline != PoseConstraintStatus::Ready {
                    baseline
                } else if world.get::<BoneSocket>(entity).is_some() {
                    if !early_sockets.contains(&entity) {
                        continue;
                    }
                    state.socket_status(entity)
                } else {
                    state
                        .evaluated_statuses
                        .get(&entity)
                        .copied()
                        .unwrap_or(baseline)
                };
                publish_status(world, entity, status);
            }
            Ok(())
        })();
        state.operations = operations;
        state.early_sockets = early_sockets;
        result
    })
}

fn publish_status(world: &mut World, entity: Entity, status: PoseConstraintStatus) {
    if world.get::<PoseConstraintStatus>(entity) != Some(&status)
        && let Ok(mut owner) = world.get_entity_mut(entity)
    {
        owner.insert(status);
    }
}

fn publish_sockets(world: &mut World) -> Result<(), BevyError> {
    sync_sockets(world, false)
}

fn refresh_rebased_sockets(world: &mut World) -> Result<(), BevyError> {
    sync_sockets(world, true)
}

fn sync_sockets(world: &mut World, rebased: bool) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        if rebased {
            refresh_topology(world, &mut state)?;
            if state.socket_poses.reset(world) {
                propagate(world)?;
            }
        }
        let operations = std::mem::take(&mut state.operations);
        let result = operations.iter().try_for_each(|prepared| {
            if let order::Operation::Socket(joint) = prepared.operation
                && (rebased
                    || state.springs_changed
                    || !state.early_sockets.contains(&prepared.entity))
            {
                let joint = joint.filter(|_| prepared.ready(&state.socket_poses));
                let entity = prepared.entity;
                socket::sync_socket(world, &mut state, entity, joint)?;
                if state.topology_statuses.get(&entity) == Some(&PoseConstraintStatus::Ready) {
                    publish_status(world, entity, state.socket_status(entity));
                }
            }
            Ok(())
        });
        state.operations = operations;
        result
    })
}

fn clear_invalid_sockets(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        if state.socket_poses.entities().next().is_none() && state.hidden_sockets.is_empty() {
            return Ok(());
        }
        refresh_topology(world, &mut state)?;
        let mut valid = BTreeSet::new();
        for prepared in &state.operations {
            if let order::Operation::Socket(joint) = prepared.operation
                && state.socket_poses.resolved(prepared.entity)
                && !prepared.cyclic
                && prepared
                    .socket_dependencies
                    .iter()
                    .all(|entity| valid.contains(entity))
                && joint.is_some_and(|joint| socket::valid_inputs(world, prepared.entity, joint))
            {
                valid.insert(prepared.entity);
            }
        }
        let stale: Vec<_> = state
            .socket_poses
            .entities()
            .filter(|entity| !valid.contains(entity))
            .collect();
        for entity in stale {
            state.socket_poses.clear(world, entity);
        }
        let removed: Vec<_> = state
            .hidden_sockets
            .keys()
            .copied()
            .filter(|&entity| !socket::owns_pose(world, entity))
            .collect();
        for entity in removed {
            socket::update_visibility(world, &mut state.hidden_sockets, entity, false);
        }
        Ok(())
    })
}

fn propagate_pose(
    world: &mut World,
    state: &mut PoseState,
    changed: Entity,
) -> Result<(), BevyError> {
    let _ = state;
    nara_scene::spatial::propagate_dirty_entities(world, &[changed])
}

/// The entity and its ancestors, including transformless hierarchy relays. A broken or cyclic
/// path cannot be used for a world-space constraint.
fn hierarchy_path(world: &World, entity: Entity) -> Option<Vec<Entity>> {
    let mut path = Vec::new();
    hierarchy_into(world, entity, &mut path).then_some(path)
}

fn joint(world: &World, entity: Entity) -> Option<(Transform, Affine3A)> {
    let local = *world.get::<Transform>(entity)?;
    let global = world.get::<GlobalTransform>(entity)?.affine();
    (local.rotation.is_finite() && local.affine().is_finite() && global.is_finite())
        .then_some((local, global))
}

fn parent_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    for parent in hierarchy_path(world, entity)?.into_iter().skip(1) {
        if let Some(global) = world.get::<GlobalTransform>(parent) {
            return Some(global.affine());
        }
        if world.get::<Transform>(parent).is_some() {
            return None;
        }
    }
    Some(Affine3A::IDENTITY)
}

fn set_rotation(world: &mut World, entity: Entity, rotation: Quat) {
    if let Some(mut local) = world.get_mut::<Transform>(entity)
        && local.rotation != rotation
    {
        local.rotation = rotation;
    }
}

fn propagate(world: &mut World) -> Result<(), BevyError> {
    // Use the scene's dirty-branch propagation, including its shared change cursor, exact
    // affine composition, visibility inheritance and cycle handling.
    world.run_system_cached(propagate_spatial)?;
    Ok(())
}

#[cfg(test)]
mod topology_tests {
    use std::time::Duration;

    use nara_core::Vec3;
    use nara_ecs::DetectChanges;
    use nara_scene::spatial::SpatialPlugin;

    use super::*;

    #[test]
    fn scene_plugin_reuses_static_topology_and_tracks_scene_membership() {
        use nara_scene::{SceneInstanceId, SceneMember, ScenePlugin};
        let mut app = App::new();
        app.add_plugins((
            nara_reflect::ComponentRegistryPlugin,
            nara_asset::AssetPlugin,
            ScenePlugin,
            SpatialPlugin,
            PosePostProcessPlugin,
        ))
        .unwrap();
        let owner = app
            .world_mut()
            .unwrap()
            .spawn((Transform::IDENTITY, LookAtIk3d::new(Vec3::X)))
            .id();
        let step = |app: &mut App| {
            app.update_with_delta(Duration::from_millis(16)).unwrap();
            app.world().resource::<PoseState>().topology_builds
        };
        let initial = step(&mut app);
        assert!(initial > 0);
        for _ in 0..5 {
            assert_eq!(step(&mut app), initial);
        }
        for id in 1..=2 {
            app.world_mut()
                .unwrap()
                .entity_mut(owner)
                .insert(SceneMember(SceneInstanceId::from_raw(id)));
            assert_eq!(step(&mut app), initial + id as usize);
        }
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .remove::<SceneMember>();
        assert_eq!(step(&mut app), initial + 3);
        assert_eq!(step(&mut app), initial + 3);
    }

    #[test]
    fn regular_chained_sockets_report_the_published_pose() {
        use crate::BoneSocketTarget;
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let bone = world.spawn(Transform::from_xyz(2.0, 1.0, 0.0)).id();
        let socket = |target: Entity| BoneSocket::new(BoneSocketTarget::Entity(target.into()));
        let first = world.spawn(socket(bone)).id();
        let second = world.spawn(socket(first)).id();
        for _ in 0..2 {
            app.update_with_delta(Duration::from_millis(16)).unwrap();
            for entity in [first, second] {
                assert!(
                    app.world()
                        .resource::<PoseState>()
                        .socket_poses
                        .resolved(entity)
                );
                assert_eq!(
                    app.world().get::<PoseConstraintStatus>(entity),
                    Some(&PoseConstraintStatus::Ready)
                );
            }
        }
        app.world_mut()
            .unwrap()
            .entity_mut(first)
            .insert(socket(second));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert_eq!(
            app.world().get::<PoseConstraintStatus>(second),
            Some(&PoseConstraintStatus::DependencyCycle)
        );
    }

    #[test]
    fn ik_topology_is_reused_and_diagnostics_change_only_when_the_problem_changes() {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let root = world.spawn(Transform::IDENTITY).id();
        let target = world.spawn(Transform::from_xyz(1.0, 2.0, 0.0)).id();
        let mut solver = LookAtIk3d::new(Vec3::ZERO);
        solver.target_entity = Some(target.into());
        world.entity_mut(root).insert(solver);
        let step = |app: &mut App| app.update_with_delta(Duration::from_millis(16)).unwrap();
        let status = |app: &App, owner| *app.world().get::<PoseConstraintStatus>(owner).unwrap();
        let changed = |app: &App| {
            app.world()
                .entity(root)
                .get_ref::<PoseConstraintStatus>()
                .unwrap()
                .last_changed()
        };
        let builds = |app: &App| app.world().resource::<PoseState>().topology_builds;
        step(&mut app);
        assert_eq!(status(&app, root), PoseConstraintStatus::Ready);
        let initial_builds = builds(&app);
        let initial_change = changed(&app);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(target)
            .unwrap()
            .translation = Vec3::X * 2.0;
        step(&mut app);
        assert_eq!(builds(&app), initial_builds);
        assert_eq!(changed(&app), initial_change);

        solver.target_entity = Some(root.into());
        app.world_mut().unwrap().entity_mut(target).insert(solver);
        step(&mut app);
        assert_eq!(builds(&app), initial_builds + 1);
        assert_eq!(status(&app, root), PoseConstraintStatus::DependencyCycle);
        assert_eq!(status(&app, target), PoseConstraintStatus::DependencyCycle);
        let cyclic_change = changed(&app);
        step(&mut app);
        assert_eq!(changed(&app), cyclic_change);

        app.world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(target)
            .unwrap()
            .enabled = false;
        step(&mut app);
        assert_eq!(builds(&app), initial_builds + 2);
        assert_eq!(status(&app, target), PoseConstraintStatus::Disabled);
        assert_eq!(status(&app, root), PoseConstraintStatus::Ready);
    }

    #[test]
    fn pose_post_process_is_presentation_only_and_never_corrupts_rollback_transforms() {
        assert_eq!(
            PosePostProcessPlugin::declaration().rollback_compatibility,
            nara_app::RollbackCompatibility::PresentationOnly
        );

        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let base_rot = Quat::IDENTITY;
        let base_pos = Vec3::new(0.0, 0.0, 0.0);
        let warp = MotionWarp3d {
            window_start: 0.0,
            window_end: 1.0,
            current_time: 0.5,
            authored_end_translation: Vec3::new(1.0, 0.0, 0.0),
            authored_end_rotation: Quat::IDENTITY,
            target_position: Vec3::new(5.0, 0.0, 0.0),
            target_yaw_rad: 0.0,
            warp_root: true,
            ..MotionWarp3d::default()
        };
        let look_entity = world
            .spawn((
                Transform::from_translation(base_pos).with_rotation(base_rot),
                LookAtIk3d::new(Vec3::new(3.0, 1.0, -2.0)),
            ))
            .id();
        let warp_entity = world
            .spawn((
                Transform::from_translation(base_pos).with_rotation(base_rot),
                warp,
            ))
            .id();

        // 1. Presentation frame populates PoseState::{rotations, translations} with PostUpdate outputs.
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let post_look_tf = *app.world().get::<Transform>(look_entity).unwrap();
        let post_warp_tf = *app.world().get::<Transform>(warp_entity).unwrap();
        assert_ne!(post_look_tf.rotation, base_rot);
        assert_ne!(post_warp_tf.translation, base_pos);
        assert!(!app.world().resource::<PoseState>().rotations.is_empty());
        assert!(!app.world().resource::<PoseState>().translations.is_empty());

        // 2. A forward `step_fixed_simulation` tick (NO checkpoint restore) MUST restore `base`
        // so gameplay and forward checkpoints never leak presentation `post` transforms!
        app.step_fixed_simulation(Duration::from_millis(16))
            .unwrap();
        assert_eq!(
            app.world().get::<Transform>(look_entity).unwrap().rotation,
            base_rot
        );
        assert_eq!(
            app.world()
                .get::<Transform>(warp_entity)
                .unwrap()
                .translation,
            base_pos
        );

        // 3. Re-run presentation to repopulate PoseState, capture a timeline snapshot whose
        // restored Transform happens to match old PostUpdate output, restore the timeline
        // (bumping FixedRestoreGeneration), and step replay: restored gameplay Transforms survive!
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(!app.world().resource::<PoseState>().rotations.is_empty());
        assert!(!app.world().resource::<PoseState>().translations.is_empty());
        let snapshot = app.capture_fixed_timeline().unwrap();
        app.restore_fixed_timeline(&snapshot).unwrap();
        {
            let world = app.world_mut().unwrap();
            *world.get_mut::<Transform>(look_entity).unwrap() = post_look_tf;
            *world.get_mut::<Transform>(warp_entity).unwrap() = post_warp_tf;
        }
        app.step_fixed_simulation(Duration::from_millis(16))
            .unwrap();
        assert_eq!(
            *app.world().get::<Transform>(look_entity).unwrap(),
            post_look_tf
        );
        assert_eq!(
            *app.world().get::<Transform>(warp_entity).unwrap(),
            post_warp_tf
        );
        assert!(app.world().resource::<PoseState>().rotations.is_empty());
        assert!(app.world().resource::<PoseState>().translations.is_empty());

        // Disable procedural constraints before the next presentation frame so we observe PreUpdate
        // directly without re-solving IK/MotionWarp.
        let world = app.world_mut().unwrap();
        world.get_mut::<LookAtIk3d>(look_entity).unwrap().enabled = false;
        world.get_mut::<MotionWarp3d>(warp_entity).unwrap().enabled = false;
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert_eq!(
            *app.world().get::<Transform>(look_entity).unwrap(),
            post_look_tf
        );
        assert_eq!(
            *app.world().get::<Transform>(warp_entity).unwrap(),
            post_warp_tf
        );
    }

    #[test]
    fn origin_exempt_ik_motion_warp_and_springs_are_not_corrupted_by_origin_rebase() {
        use nara_scene::spatial::{FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt};

        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(FloatingOriginSettings3d {
            enabled: true,
            rebase_threshold: 100.0,
            ..FloatingOriginSettings3d::default()
        });
        let anchor = world
            .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 0.0)))
            .id();

        let exempt_root = world
            .spawn((OriginExempt, Transform::from_xyz(1.0, 0.0, 0.0)))
            .id();
        let exempt_mid = world
            .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(exempt_root)))
            .id();
        let exempt_tip = world
            .spawn((Transform::from_xyz(0.0, 1.0, 0.0), ChildOf(exempt_mid)))
            .id();
        let exempt_two_bone_target = Vec3::new(2.0, 1.5, 0.0);
        let exempt_pole = IkPole3d::WorldPosition(Vec3::new(0.0, 1.0, 2.0));
        let exempt_look_target = Vec3::new(5.0, 2.0, -3.0);
        let exempt_warp_target = Vec3::new(6.0, 0.0, 0.0);
        let exempt_warp_end = Vec3::new(2.0, 0.0, 0.0);
        let exempt_ik_owner = world
            .spawn((
                OriginExempt,
                Transform::from_xyz(0.5, 0.0, 0.0),
                TwoBoneIk3d::new(exempt_root, exempt_mid, exempt_tip, exempt_two_bone_target)
                    .with_pole(exempt_pole),
                FabrikIk3d {
                    pole: Some(exempt_pole),
                    ..FabrikIk3d::new(
                        [exempt_root, exempt_mid, exempt_tip],
                        exempt_two_bone_target,
                    )
                },
                LookAtIk3d::new(exempt_look_target),
                MotionWarp3d {
                    window_start: 0.0,
                    window_end: 1.0,
                    current_time: 0.5,
                    authored_end_translation: exempt_warp_end,
                    authored_end_rotation: Quat::IDENTITY,
                    target_position: exempt_warp_target,
                    target_yaw_rad: 0.0,
                    warp_root: true,
                    ..MotionWarp3d::default()
                },
            ))
            .id();

        // Exempt spring chain driven by gravity.
        let spring_root = world
            .spawn((OriginExempt, Transform::from_xyz(0.0, 2.0, 0.0)))
            .id();
        let spring_tip = world
            .spawn((Transform::from_xyz(0.0, 0.0, 1.0), ChildOf(spring_root)))
            .id();
        let mut spring = SpringBone3d::new([spring_root, spring_tip]);
        spring.gravity = Vec3::new(0.0, -9.81, 0.0);
        spring.stiffness = 1.0;
        spring.drag = 0.05;
        spring.teleport_distance = 5.0;
        world.entity_mut(spring_root).insert(spring);

        // Non-exempt LookAt control to verify normal entities still shift by -delta.
        let shifted_look = world
            .spawn((
                Transform::from_xyz(50.0, 0.0, 0.0),
                LookAtIk3d::new(Vec3::new(60.0, 0.0, 0.0)),
            ))
            .id();

        // Step several frames so the spring builds noticeable droop/momentum and motion warp caches translation.
        for _ in 0..8 {
            app.update_with_delta(Duration::from_millis(16)).unwrap();
        }
        let spring_rot_before = app.world().get::<Transform>(spring_root).unwrap().rotation;
        assert!(
            spring_rot_before.angle_between(Quat::IDENTITY) > 0.02,
            "spring should have non-trivial gravity droop before rebase"
        );

        // Trigger a large world origin rebase (+1000 X).
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation = Vec3::new(1000.0, 0.0, 0.0);
        app.update_with_delta(Duration::from_millis(16)).unwrap();

        let world = app.world();
        let tb = world.get::<TwoBoneIk3d>(exempt_ik_owner).unwrap();
        assert_eq!(tb.target, exempt_two_bone_target);
        assert_eq!(tb.pole, Some(exempt_pole));
        let fk = world.get::<FabrikIk3d>(exempt_ik_owner).unwrap();
        assert_eq!(fk.target, exempt_two_bone_target);
        assert_eq!(fk.pole, Some(exempt_pole));
        assert_eq!(
            world.get::<LookAtIk3d>(exempt_ik_owner).unwrap().target,
            exempt_look_target
        );
        let mw = world.get::<MotionWarp3d>(exempt_ik_owner).unwrap();
        assert_eq!(mw.target_position, exempt_warp_target);
        assert_eq!(mw.authored_end_translation, exempt_warp_end);

        // Shifted entity's world target must still rebase by -delta.
        assert!(
            (world.get::<LookAtIk3d>(shifted_look).unwrap().target.x - (60.0 - 1000.0)).abs()
                < 1e-3
        );

        // Exempt spring must NOT have teleport-reset back to Quat::IDENTITY on rebase.
        let spring_rot_after = world.get::<Transform>(spring_root).unwrap().rotation;
        assert!(
            spring_rot_after.angle_between(Quat::IDENTITY) > 0.02,
            "exempt spring momentum should survive WorldOriginRebase without false teleport reset"
        );

        // Disabling exempt MotionWarp next frame must cleanly restore base translation (0.5, 0, 0).
        app.world_mut()
            .unwrap()
            .get_mut::<MotionWarp3d>(exempt_ik_owner)
            .unwrap()
            .enabled = false;
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            (app.world()
                .get::<Transform>(exempt_ik_owner)
                .unwrap()
                .translation
                - Vec3::new(0.5, 0.0, 0.0))
            .length()
                < 1e-4
        );
    }

    #[test]
    fn afterpose_caches_evict_disabled_same_frame_reinserts_and_invalid_hit_chains() {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();

        // 1. NodeConstraint3d same-frame remove + reinsert refreshes captured rest pose.
        let src = world
            .spawn(Transform::from_rotation(Quat::from_rotation_y(0.4)))
            .id();
        let dst = world.spawn(Transform::IDENTITY).id();
        let constraint_owner = world.spawn(NodeConstraint3d::rotation(src, dst, 1.0)).id();

        // 2. HitReaction3d Disabled eviction + same-frame remove/reinsert + invalid chain eviction.
        let hit_bone = world.spawn(Transform::IDENTITY).id();
        let hit_owner = world.spawn(HitReaction3d::new([hit_bone])).id();

        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            app.world()
                .resource::<PoseState>()
                .node_constraint_rests
                .contains_key(&constraint_owner)
        );

        // Disable constraint_owner -> cache entry must be evicted!
        app.world_mut()
            .unwrap()
            .entity_mut(constraint_owner)
            .insert(Disabled);
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            !app.world()
                .resource::<PoseState>()
                .node_constraint_rests
                .contains_key(&constraint_owner)
        );

        // Re-enable, rotate src, and perform same-frame remove + reinsert of NodeConstraint3d.
        {
            let world = app.world_mut().unwrap();
            world.entity_mut(constraint_owner).remove::<Disabled>();
        }
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let new_src_rot = Quat::from_rotation_y(1.1);
        {
            let world = app.world_mut().unwrap();
            world.get_mut::<Transform>(src).unwrap().rotation = new_src_rot;
            let mut e = world.entity_mut(constraint_owner);
            e.remove::<NodeConstraint3d>();
            e.insert(NodeConstraint3d::rotation(src, dst, 1.0));
        }
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        // Because src_rest was recaptured at new_src_rot, delta rotation is ~0 so dst stays near IDENTITY.
        assert!(
            app.world()
                .get::<Transform>(dst)
                .unwrap()
                .rotation
                .angle_between(Quat::IDENTITY)
                < 1e-3
        );

        // Apply impulse to hit_owner, verify cache populated, then disable -> evicted.
        app.world_mut()
            .unwrap()
            .get_mut::<HitReaction3d>(hit_owner)
            .unwrap()
            .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            app.world()
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&hit_owner)
        );
        app.world_mut()
            .unwrap()
            .entity_mut(hit_owner)
            .insert(Disabled);
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            !app.world()
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&hit_owner)
        );

        // Re-enable, trigger impulse, then same-frame remove+reinsert -> stale angular velocity cleared!
        app.world_mut()
            .unwrap()
            .entity_mut(hit_owner)
            .remove::<Disabled>();
        app.world_mut()
            .unwrap()
            .get_mut::<HitReaction3d>(hit_owner)
            .unwrap()
            .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            app.world()
                .get::<Transform>(hit_bone)
                .unwrap()
                .rotation
                .angle_between(Quat::IDENTITY)
                > 1e-2
        );
        {
            let world = app.world_mut().unwrap();
            let mut e = world.entity_mut(hit_owner);
            e.remove::<HitReaction3d>();
            e.insert(HitReaction3d::new([hit_bone]));
        }
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            app.world()
                .get::<Transform>(hit_bone)
                .unwrap()
                .rotation
                .angle_between(Quat::IDENTITY)
                < 1e-4
        );

        // Trigger impulse again, then break the chain with an invalid joint -> cache entry evicted!
        app.world_mut()
            .unwrap()
            .get_mut::<HitReaction3d>(hit_owner)
            .unwrap()
            .apply_impulse(hit_bone, Vec3::new(0.0, 8.0, 0.0));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            app.world()
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&hit_owner)
        );
        app.world_mut()
            .unwrap()
            .get_mut::<HitReaction3d>(hit_owner)
            .unwrap()
            .joints = vec![crate::PoseEntity3d::default()];
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert!(
            !app.world()
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&hit_owner)
        );
    }
}

#[cfg(test)]
#[path = "../../tests/unit/pose/bounded_topology.rs"]
mod bounded_topology;
