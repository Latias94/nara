//! Procedural presentation poses evaluated after animation and spatial propagation.

mod look_at;
mod math;
mod order;
mod reach;
mod socket;
mod two_bone;

use std::collections::{BTreeMap, BTreeSet};

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Resource, SystemSet, World,
    bevy_ecs::{error::BevyError, lifecycle::RemovedComponentReader},
};
use nara_scene::animation::{AnimationHydrationSet, AnimationSet};
use nara_scene::spatial::{
    ChildOf, GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, SpatialSet, Transform3d, propagate_spatial_3d,
};

pub use look_at::LookAtIk3d;
pub use socket::{BoneSocket, BoneSocketTarget};
pub use two_bone::{IkPole3d, TwoBoneIk3d};

/// Presentation pose stages in `CoreStage::PostUpdate`, before render extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum PosePostProcessSet {
    /// Resolve sockets and validate the live joint hierarchies.
    Prepare,
    /// Evaluate constraints and their socket producers in dependency order.
    SolveIk,
    /// Publish completed skeleton transforms, including writes by other pose systems.
    Propagate,
    /// Publish exact socket world affines and attached hierarchies.
    SyncSockets,
}

pub const POSE_POST_PROCESS_PLUGIN_ID: PluginId = PluginId::new("nara.render.pose-3d");

/// Installs the 3D pose pipeline without requiring assets, a window, or a GPU. Automatically
/// installed by the facade’s `DefaultPlugins` when 3D rendering is enabled. Requires `Spatial3dPlugin`.
#[derive(Debug, Default)]
pub struct PosePostProcessPlugin;

impl Plugin for PosePostProcessPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(POSE_POST_PROCESS_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[SPATIAL_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install(app)
    }
}

fn install(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<PoseState>() {
        return Ok(());
    }
    // Model hydration runs in TaskUpdate, fixed animation in FixedUpdate, and virtual animation
    // in Update. PostUpdate therefore sees their completed poses before Extract and Render.
    app.init_resource::<PoseState>()?
        .add_systems(CoreStage::PreUpdate, begin_pose_frame)?
        .add_systems(
            CoreStage::FixedUpdate,
            begin_pose_frame
                .in_set(FixedUpdateSet::Prepare)
                .before(AnimationHydrationSet)
                .before(AnimationSet::Fixed),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            (
                PosePostProcessSet::Prepare,
                PosePostProcessSet::SolveIk,
                PosePostProcessSet::Propagate,
                PosePostProcessSet::SyncSockets,
            )
                .chain()
                .after(SpatialSet::PostUpdate)
                .before(nara_render_3d::vfx::VfxSimulationSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                prepare.in_set(PosePostProcessSet::Prepare),
                solve_ik.in_set(PosePostProcessSet::SolveIk),
                propagate_spatial_3d.in_set(PosePostProcessSet::Propagate),
                publish_sockets.in_set(PosePostProcessSet::SyncSockets),
            ),
        )?;
    Ok(())
}

#[derive(Resource, Default)]
struct PoseState {
    rotations: BTreeMap<Entity, SavedRotation>,
    look_at: BTreeMap<Entity, look_at::ReferencePose>,
    removed_look_at: RemovedComponentReader<LookAtIk3d>,
    bends: BTreeMap<Entity, two_bone::BendFrame>,
    operations: Vec<order::PreparedOperation>,
    late_sockets: Vec<order::PreparedOperation>,
    socket_poses: socket::SocketPoses,
    hidden_sockets: BTreeMap<Entity, socket::HiddenSocket>,
}

struct SavedRotation {
    base: Quat,
    output: Quat,
}

impl PoseState {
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
        for (entity, saved) in std::mem::take(&mut self.rotations) {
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

fn begin_pose_frame(world: &mut World) {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.restore_rotations(world);
        look_at::capture_references(world, &mut state);
    });
}

fn prepare(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        // Direct PostUpdate schedules also restore the base pose. Invalidate last frame's
        // socket overrides so a removed or unresolved binding falls back to the ECS hierarchy.
        let mut changed = state.restore_rotations(world) | state.socket_poses.reset(world);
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
        state.bends.retain(|&entity, _| {
            world
                .get::<TwoBoneIk3d>(entity)
                .is_some_and(|solver| solver.enabled && solver.weight > 0.0)
        });
        state.operations = order::prepare(world);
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
        Ok(())
    })
}

fn solve_ik(world: &mut World) -> Result<(), BevyError> {
    use order::Operation;

    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        let operations = std::mem::take(&mut state.operations);
        let mut early_sockets = BTreeSet::new();
        for prepared in operations
            .iter()
            .rev()
            .filter(|operation| !operation.cyclic)
        {
            // Only sockets feeding an IK operation need to publish ahead of SyncSockets.
            if !matches!(prepared.operation, Operation::Socket(_))
                || early_sockets.contains(&prepared.entity)
            {
                early_sockets.extend(prepared.socket_dependencies.iter().copied());
            }
        }
        state.late_sockets.clear();
        for prepared in operations {
            let entity = prepared.entity;
            let ready = prepared.ready(&state.socket_poses);
            match prepared.operation {
                Operation::LookAt(solver) if ready => {
                    look_at::solve(world, &mut state, entity, &solver)?
                }
                Operation::LookAt(_) => {
                    if let Some(reference) = state.look_at.get_mut(&entity) {
                        reference.reset_damping();
                    }
                }
                Operation::TwoBone(solver) if ready => {
                    two_bone::solve(world, &mut state, entity, &solver)?
                }
                Operation::TwoBone(_) => {}
                Operation::Socket(joint) if early_sockets.contains(&entity) => {
                    socket::sync_socket(world, &mut state, entity, joint.filter(|_| ready))?;
                }
                Operation::Socket(_) => state.late_sockets.push(prepared),
            }
        }
        Ok(())
    })
}

fn publish_sockets(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        // The spatial pass between SolveIk and SyncSockets may have refreshed the local TRS
        // branches. Restore exact early socket affines before resolving late socket consumers.
        state.socket_poses.publish(world, None)?;
        for prepared in std::mem::take(&mut state.late_sockets) {
            if let order::Operation::Socket(joint) = prepared.operation {
                let joint = joint.filter(|_| prepared.ready(&state.socket_poses));
                socket::sync_socket(world, &mut state, prepared.entity, joint)?;
            }
        }
        Ok(())
    })
}

fn propagate_pose(
    world: &mut World,
    state: &mut PoseState,
    changed: Entity,
) -> Result<(), BevyError> {
    propagate(world)?;
    state.socket_poses.republish_ancestor(world, changed)
}

/// The entity and its ancestors, including transformless hierarchy relays. A broken or cyclic
/// path cannot be used for a world-space constraint.
fn hierarchy_path(world: &World, entity: Entity) -> Option<Vec<Entity>> {
    let mut path = Vec::new();
    let mut visited = BTreeSet::new();
    let mut cursor = Some(entity);
    while let Some(entity) = cursor {
        if !visited.insert(entity) || world.get_entity(entity).is_err() {
            return None;
        }
        path.push(entity);
        cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
    }
    Some(path)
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

fn target_position(
    world: &World,
    target: Vec3,
    entity: Option<Entity>,
    offset: Vec3,
) -> Option<Vec3> {
    let position = match entity {
        Some(entity) => {
            let global = world.get::<GlobalTransform3d>(entity)?;
            global.transform_point(offset)
        }
        None => target,
    };
    position.is_finite().then_some(position)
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
