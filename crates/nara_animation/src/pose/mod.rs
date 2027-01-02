//! Procedural presentation poses evaluated after animation and spatial propagation.
//!
//! All 3D IK, look-at, node constraint, motion warping, hit reaction, and spring bone
//! solvers delegate to `afterpose`'s deterministic solvers.

mod chain;
mod fabrik;
mod hit_reaction;
mod look_at;
mod motion_warp;
mod node_constraint;
mod order;
mod socket;
mod space;
pub mod spring;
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
        topology::observe(app.world_mut()?);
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
    // Model hydration runs in TaskUpdate, fixed animation in FixedUpdate, and virtual animation
    // in Update. PostUpdate therefore sees their completed poses before Extract and Render.
    app.init_resource::<topology::StructureChanged>()?
        .init_resource::<PoseState>()?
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
                rebase_ik
                    .in_set(crate::player::RebasePoseTargets)
                    .in_set(OriginRebaseHandlerSet::Animation),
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
    let event = *world.resource::<WorldOriginRebaseEvent>();
    let delta = event.delta;
    let adjust = |target: &mut Vec3, bound: bool, pole: &mut Option<IkPole3d>| {
        if !bound {
            *target -= delta;
        }
        if let Some(IkPole3d::WorldPosition(point)) = pole {
            *point -= delta;
        }
    };
    let mut owners = query_including_disabled::<
        (Entity, Option<&TwoBoneIk3d>, Option<&FabrikIk3d>),
        nara_ecs::Or<(nara_ecs::With<TwoBoneIk3d>, nara_ecs::With<FabrikIk3d>)>,
    >(world);
    let mut updates = Vec::new();
    for (e, two, fabrik) in owners.iter(world) {
        if is_origin_exempt(world, e) {
            continue;
        }
        let shift = |root: Option<crate::PoseEntity3d>| {
            !root
                .and_then(|r| r.resolve(world, e))
                .is_some_and(|r| is_origin_exempt(world, r))
        };
        if two.is_some_and(|s| shift(Some(s.root))) {
            updates.push((e, true));
        }
        if fabrik.is_some_and(|s| shift(s.joints.first().copied())) {
            updates.push((e, false));
        }
    }
    for (e, two) in updates {
        if two && let Some(mut s) = world.get_mut::<TwoBoneIk3d>(e) {
            let s = &mut *s;
            adjust(&mut s.target, s.target_entity.is_some(), &mut s.pole);
        } else if !two && let Some(mut s) = world.get_mut::<FabrikIk3d>(e) {
            let s = &mut *s;
            adjust(&mut s.target, s.target_entity.is_some(), &mut s.pole);
        }
    }
    // Volume centers are world points even when attached below a transform relay.
    let volumes: Vec<_> =
        query_including_disabled::<Entity, nara_ecs::With<spring::LocalWindVolume3d>>(world)
            .iter(world)
            .filter(|&entity| !is_origin_exempt(world, entity))
            .collect();
    for entity in volumes {
        if let Some(mut volume) = world.get_mut::<spring::LocalWindVolume3d>(entity) {
            volume.position -= delta;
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
    world.try_resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        for (&entity, saved) in &mut state.translations {
            if let Some(delta) = event.local_delta(world, entity) {
                saved.base -= delta;
                saved.output -= delta;
            }
        }
    });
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
    hit_work: hit_reaction::HitScratch,
    hit_reactions: BTreeMap<Entity, hit_reaction::HitReactionEntry>,
    removed_hit_reaction: RemovedComponentReader<HitReaction3d>,
    operations: Vec<order::PreparedOperation>,
    topology_statuses: order::Statuses,
    evaluated_statuses: EntityHashMap<PoseConstraintStatus>,
    early_sockets: BTreeSet<Entity>,
    fabrik: fabrik::FabrikScratch,
    #[cfg(test)]
    topology_builds: usize,
    secondary_motion_changed: bool,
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
    fn sync_restore_generation(&mut self, world: &mut World, current: u64) -> bool {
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
        self.operations.clear();
        self.evaluated_statuses.clear();
        self.early_sockets.clear();
        if let Some(mut dirty) = world.get_resource_mut::<topology::StructureChanged>() {
            dirty.mark_dirty();
        }
        self.socket_poses.reset(world);
        while let Some(&entity) = self.hidden_sockets.keys().next() {
            socket::update_visibility(world, &mut self.hidden_sockets, entity, false);
        }
        true
    }

    // Replacement can happen entirely between two frames. Invalidate before
    // restoring any saved output so a new Transform never inherits the old base.
    fn invalidate_removed(&mut self, world: &World) {
        if crate::drain_removed(world, &mut self.removed_two_bone, |entity| {
            self.bends.remove(&entity);
        }) {
            self.bends.clear();
        }
        let mut removed = nara_ecs::bevy_ecs::entity::EntityHashSet::default();
        if crate::drain_removed(world, &mut self.removed_transforms, |entity| {
            removed.insert(entity);
        }) {
            self.bends.clear();
            self.look_at.clear();
            self.hit_reactions.clear();
            self.node_constraint_rests.clear();
            self.rotations.clear();
            self.translations.clear();
        }
        if !removed.is_empty() {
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
        if state.sync_restore_generation(world, restore_gen) {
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
        state.secondary_motion_changed = false;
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
        let mut operations = std::mem::take(&mut state.operations);
        let mut early_sockets = std::mem::take(&mut state.early_sockets);
        early_sockets.clear();
        if operations
            .iter()
            .any(|prepared| matches!(prepared.operation, Operation::Socket(_)))
        {
            spring::collect_socket_dependencies(world, &mut early_sockets);
            hit_reaction::collect_socket_dependencies(world, &mut early_sockets);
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
            for prepared in &mut operations {
                let entity = prepared.entity;
                if matches!(prepared.operation, Operation::Socket(_))
                    && !early_sockets.contains(&entity)
                {
                    continue;
                }
                let ready = prepared.ready(&state.socket_poses);
                let missing = |target| world.get::<GlobalTransform>(target).is_none();
                let unresolved = if ready {
                    match &prepared.operation {
                        Operation::LookAt(target) => target.is_some_and(missing),
                        Operation::TwoBone(s) => s.target_entity.is_some_and(missing),
                        Operation::Fabrik(s) => s.target_entity.is_some_and(missing),
                        _ => false,
                    }
                } else {
                    !prepared.cyclic
                };
                if unresolved {
                    state
                        .evaluated_statuses
                        .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                }
                match &mut prepared.operation {
                    Operation::LookAt(target) if ready => {
                        look_at::solve(world, &mut state, entity, *target)?
                    }
                    Operation::LookAt(_) => {
                        if let Some(reference) = state.look_at.get_mut(&entity) {
                            reference.reset_damping();
                        }
                    }
                    Operation::TwoBone(solver) if ready => {
                        two_bone::solve(world, &mut state, entity, solver)?
                    }
                    Operation::TwoBone(_) => {
                        state.bends.remove(&entity);
                    }
                    Operation::Fabrik(solver) if ready => {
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
                    || state.secondary_motion_changed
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

fn parent_affine_in_slice(world: &World, parents: &[Entity]) -> Option<Affine3A> {
    for &parent in parents {
        if let Some(global) = world.get::<GlobalTransform>(parent) {
            return Some(global.affine());
        }
        if world.get::<Transform>(parent).is_some() {
            return None;
        }
    }
    Some(Affine3A::IDENTITY)
}

fn parent_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    let path = hierarchy_path(world, entity)?;
    parent_affine_in_slice(world, &path[1..])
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
#[path = "../../tests/unit/pose/topology.rs"]
mod topology_tests;

#[cfg(test)]
#[path = "../../tests/unit/pose/bounded_topology.rs"]
mod bounded_topology;
