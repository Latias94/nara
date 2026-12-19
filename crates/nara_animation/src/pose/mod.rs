//! Procedural presentation poses evaluated after animation and spatial propagation.

mod chain;
mod fabrik;
mod look_at;
mod math;
mod order;
mod reach;
mod socket;
mod spring;
mod topology;
mod two_bone;

use std::collections::{BTreeMap, BTreeSet};

use crate::{AnimationHydrationSet, AnimationSet};
use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Affine3A, Quat};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Resource, SystemSet, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader},
    error::BevyError,
    query_including_disabled,
};
use nara_scene::spatial::hierarchy_into;
use nara_scene::spatial::{
    GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, Spatial3dPass, SpatialSet, Transform3d,
    propagate_spatial, propagate_spatial_3d,
};
use nara_scene::{WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet};

use crate::{BoneSocket, IkPole3d, LookAtIk3d, TwoBoneIk3d};
use crate::{FabrikIk3d, SpringBone3d, SpringCollider3d};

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
    /// Publish completed skeleton transforms, including writes by other pose systems.
    Propagate,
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
/// installed by the facade’s `DefaultPlugins` when 3D rendering is enabled. Requires `Spatial3dPlugin`.
#[derive(Debug, Default)]
pub struct PosePostProcessPlugin;

impl Plugin for PosePostProcessPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(POSE_POST_PROCESS_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[SPATIAL_3D_PLUGIN_ID]);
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
    register::<SpringCollider3d>(app).map_err(error)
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
        .add_systems(WorldOriginRebase, rebase_ik.in_set(WorldOriginRebaseSet))?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                restore_procedural_pose.in_set(PosePostProcessSet::Restore),
                capture_references.in_set(PosePostProcessSet::CaptureRest),
            )
                .chain()
                .in_set(FixedUpdateSet::Prepare)
                .before(AnimationHydrationSet)
                .before(AnimationSet::Fixed),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            (
                PosePostProcessSet::Prepare,
                PosePostProcessSet::SolveIk,
                PosePostProcessSet::SecondaryMotion,
                PosePostProcessSet::Propagate,
                PosePostProcessSet::SyncSockets,
            )
                .chain()
                .in_set(SpatialSet::PostUpdate)
                .after(Spatial3dPass(SpatialSet::PostUpdate))
                .before(WorldOriginRebaseSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                restore_procedural_pose
                    .in_set(PosePostProcessSet::Restore)
                    .in_set(SpatialSet::PostUpdate)
                    .after(propagate_spatial)
                    .before(Spatial3dPass(SpatialSet::PostUpdate)),
                prepare.in_set(PosePostProcessSet::Prepare),
                solve_ik.in_set(PosePostProcessSet::SolveIk),
                spring::solve.in_set(PosePostProcessSet::SecondaryMotion),
                propagate_spatial_3d.in_set(PosePostProcessSet::Propagate),
                publish_sockets.in_set(PosePostProcessSet::SyncSockets),
                refresh_rebased_sockets
                    .in_set(SpatialSet::PostUpdate)
                    .after(WorldOriginRebaseSet),
            ),
        )?;
    Ok(())
}

fn rebase_ik(world: &mut World) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta;
    let mut state = world.resource_mut::<PoseState>();
    state.sockets_rebased = !state.sockets.is_empty();
    let rebase_pole = |pole| match pole {
        Some(IkPole3d::WorldPosition(position)) => Some(IkPole3d::WorldPosition(position - delta)),
        _ => None,
    };
    for mut settings in query_including_disabled::<&mut TwoBoneIk3d, ()>(world).iter_mut(world) {
        if settings.target_entity.is_none() {
            settings.target -= delta;
        }
        if let Some(pole) = rebase_pole(settings.pole) {
            settings.pole = Some(pole);
        }
    }
    for mut settings in query_including_disabled::<&mut FabrikIk3d, ()>(world).iter_mut(world) {
        if settings.target_entity.is_none() {
            settings.target -= delta;
        }
        if let Some(pole) = rebase_pole(settings.pole) {
            settings.pole = Some(pole);
        }
    }
    for mut settings in query_including_disabled::<&mut LookAtIk3d, ()>(world).iter_mut(world) {
        if settings.target_entity.is_none() {
            settings.target -= delta;
        }
    }
}

#[derive(Resource, Default)]
struct PoseState {
    rotations: EntityHashMap<SavedRotation>,
    look_at: BTreeMap<Entity, look_at::ReferencePose>,
    removed_look_at: RemovedComponentReader<LookAtIk3d>,
    bends: BTreeMap<Entity, two_bone::BendFrame>,
    operations: Vec<order::PreparedOperation>,
    topology_statuses: order::Statuses,
    evaluated_statuses: EntityHashMap<PoseConstraintStatus>,
    early_sockets: BTreeSet<Entity>,
    sockets: Vec<(usize, bool)>,
    fabrik: fabrik::FabrikScratch,
    #[cfg(test)]
    topology_builds: usize,
    springs_changed: bool,
    sockets_rebased: bool,
    socket_poses: socket::SocketPoses,
    hidden_sockets: BTreeMap<Entity, socket::HiddenSocket>,
}

struct SavedRotation {
    base: Quat,
    output: Quat,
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

    // Restore only rotations still owned by the previous pose pass. Game writes between frames
    // survive, as do translation and scale changes. Animation receives a clean base every frame.
    fn restore_rotations(&mut self, world: &mut World) -> bool {
        let mut changed = false;
        for (entity, saved) in self.rotations.drain() {
            if let Some(mut local) = world.get_mut::<Transform3d>(entity)
                && local.rotation == saved.output
            {
                local.rotation = saved.base;
                changed = true;
            }
        }
        changed
    }
}

fn restore_procedural_pose(world: &mut World) {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.restore_rotations(world);
    });
}

fn capture_references(world: &mut World) {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        look_at::capture_references(world, &mut state);
    });
}

fn prepare(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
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
        state.springs_changed = false;
        state.bends.retain(|&entity, _| {
            world
                .get::<TwoBoneIk3d>(entity)
                .is_some_and(|solver| solver.enabled && solver.weight > 0.0)
        });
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
            let active_look_at: BTreeSet<_> = state
                .operations
                .iter()
                .filter_map(|prepared| {
                    matches!(prepared.operation, order::Operation::LookAt(_))
                        .then_some(prepared.entity)
                })
                .collect();
            for (entity, reference) in &mut state.look_at {
                if !active_look_at.contains(entity) {
                    reference.reset_damping();
                }
            }
        }
        Ok(())
    })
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
        state.sockets.clear();
        state.evaluated_statuses.clear();
        let result = (|| {
            for (index, prepared) in operations.iter().enumerate() {
                let entity = prepared.entity;
                if matches!(prepared.operation, Operation::Socket(_))
                    && !early_sockets.contains(&entity)
                {
                    // Its producers may also be waiting for the final socket pass.
                    state.sockets.push((index, false));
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
                            target.resolve(world, entity).is_none_or(|target| {
                                world.get::<GlobalTransform3d>(target).is_none()
                            })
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
                            .is_some_and(|target| world.get::<GlobalTransform3d>(target).is_none())
                        {
                            state
                                .evaluated_statuses
                                .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                        }
                        two_bone::solve(world, &mut state, entity, solver)?
                    }
                    Operation::TwoBone(_) => {}
                    Operation::Fabrik(solver) if ready => {
                        if solver
                            .target_entity
                            .is_some_and(|target| world.get::<GlobalTransform3d>(target).is_none())
                        {
                            state
                                .evaluated_statuses
                                .insert(entity, PoseConstraintStatus::UnresolvedTarget);
                        }
                        fabrik::solve(world, &mut state, entity, solver)?
                    }
                    Operation::Fabrik(_) => {}
                    Operation::Socket(joint) => {
                        socket::sync_socket(world, &mut state, entity, joint.filter(|_| ready))?;
                        state.sockets.push((index, true));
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
    if world.resource::<PoseState>().sockets_rebased {
        sync_sockets(world, true)?;
    }
    Ok(())
}

fn sync_sockets(world: &mut World, rebased: bool) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.sockets_rebased = false;
        if rebased {
            // The origin barrier recomposes the local TRS hierarchy. Resolve exact socket
            // affines again in the committed basis before the completed pose is consumed.
            if state.socket_poses.reset(world) {
                propagate(world)?;
            }
        } else {
            state.socket_poses.publish(world, None)?;
        }
        let mut sockets = std::mem::take(&mut state.sockets);
        for (index, early) in sockets.drain(..) {
            let prepared = &state.operations[index];
            if early && !rebased && !state.springs_changed {
                continue;
            }
            if let order::Operation::Socket(joint) = prepared.operation {
                let joint = joint.filter(|_| prepared.ready(&state.socket_poses));
                let entity = prepared.entity;
                socket::sync_socket(world, &mut state, entity, joint)?;
                if state.topology_statuses.get(&entity) == Some(&PoseConstraintStatus::Ready) {
                    publish_status(world, entity, state.socket_status(entity));
                }
            }
        }
        state.sockets = sockets;
        Ok(())
    })
}

fn propagate_pose(
    world: &mut World,
    state: &mut PoseState,
    changed: Entity,
) -> Result<(), BevyError> {
    nara_scene::spatial::propagate_dirty_entities_3d(world, &[changed])?;
    state.socket_poses.republish_ancestor(world, changed)
}

/// The entity and its ancestors, including transformless hierarchy relays. A broken or cyclic
/// path cannot be used for a world-space constraint.
fn hierarchy_path(world: &World, entity: Entity) -> Option<Vec<Entity>> {
    let mut path = Vec::new();
    hierarchy_into(world, entity, &mut path).then_some(path)
}

fn joint(world: &World, entity: Entity) -> Option<(Transform3d, Affine3A)> {
    let local = *world.get::<Transform3d>(entity)?;
    let global = world.get::<GlobalTransform3d>(entity)?.affine();
    (local.rotation.is_finite() && local.affine().is_finite() && global.is_finite())
        .then_some((local, global))
}

fn parent_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    for parent in hierarchy_path(world, entity)?.into_iter().skip(1) {
        if let Some(global) = world.get::<GlobalTransform3d>(parent) {
            return Some(global.affine());
        }
        if world.get::<Transform3d>(parent).is_some() {
            return None;
        }
    }
    Some(Affine3A::IDENTITY)
}

fn set_rotation(world: &mut World, entity: Entity, rotation: Quat) {
    if let Some(mut local) = world.get_mut::<Transform3d>(entity)
        && local.rotation != rotation
    {
        local.rotation = rotation;
    }
}

fn propagate(world: &mut World) -> Result<(), BevyError> {
    // Use the scene's dirty-branch propagation, including its shared change cursor, exact
    // affine composition, visibility inheritance and cycle handling.
    world.run_system_cached(propagate_spatial_3d)?;
    Ok(())
}

#[cfg(test)]
mod topology_tests {
    use std::time::Duration;

    use nara_core::Vec3;
    use nara_ecs::DetectChanges;
    use nara_scene::spatial::Spatial3dPlugin;

    use super::*;

    #[test]
    fn scene_plugin_reuses_static_topology_and_tracks_scene_membership() {
        use nara_scene::{SceneInstanceId, SceneMember, ScenePlugin};
        let mut app = App::new();
        app.add_plugins((
            nara_reflect::ComponentRegistryPlugin,
            nara_asset::AssetPlugin,
            ScenePlugin,
            Spatial3dPlugin,
            PosePostProcessPlugin,
        ))
        .unwrap();
        let owner = app
            .world_mut()
            .unwrap()
            .spawn((Transform3d::IDENTITY, LookAtIk3d::new(Vec3::X)))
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
        app.add_plugins((Spatial3dPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let bone = world.spawn(Transform3d::from_xyz(2.0, 1.0, 0.0)).id();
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
        app.add_plugins((Spatial3dPlugin, PosePostProcessPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let root = world.spawn(Transform3d::IDENTITY).id();
        let target = world.spawn(Transform3d::from_xyz(1.0, 2.0, 0.0)).id();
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
            .get_mut::<Transform3d>(target)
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
}
