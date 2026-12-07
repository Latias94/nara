//! Procedural presentation poses evaluated after animation and spatial propagation.

mod look_at;
mod math;
mod socket;
mod two_bone;

use std::collections::{BTreeMap, BTreeSet};

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Resource, SystemSet, World, bevy_ecs::error::BevyError,
};
use nara_scene::animation::{AnimationHydrationSet, AnimationSet};
use nara_scene::spatial::{
    ChildOf, GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, SpatialSet, Transform3d, Visibility,
    propagate_spatial_3d,
};

pub use look_at::LookAtIk3d;
pub use socket::{BoneSocket, BoneSocketTarget};
pub use two_bone::{IkPole3d, TwoBoneIk3d};

/// Presentation pose stages in `CoreStage::PostUpdate`, before render extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum PosePostProcessSet {
    /// Resolve sockets and validate the live joint hierarchies.
    Prepare,
    /// Solve constraints in hierarchy order, publishing each changed joint immediately.
    SolveIk,
    /// Publish completed skeleton transforms, including writes by other pose systems.
    Propagate,
    /// Compose socket offsets and publish attached hierarchies.
    SyncSockets,
}

pub const POSE_POST_PROCESS_PLUGIN_ID: PluginId = PluginId::new("nara.render.pose-3d");

/// Installs the 3D pose pipeline without requiring assets, a window, or a GPU. Automatically
/// installed by [`crate::Render3dPlugin`]. Requires `Spatial3dPlugin`.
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

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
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
                .after(SpatialSet::PostUpdate),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                prepare.in_set(PosePostProcessSet::Prepare),
                solve_ik.in_set(PosePostProcessSet::SolveIk),
                propagate_spatial_3d.in_set(PosePostProcessSet::Propagate),
                socket::sync_sockets.in_set(PosePostProcessSet::SyncSockets),
            ),
        )?;
    Ok(())
}

#[derive(Resource, Default)]
struct PoseState {
    rotations: BTreeMap<Entity, SavedRotation>,
    look_at: BTreeMap<Entity, look_at::ReferencePose>,
    solvers: Vec<(usize, Entity, Solver)>,
    sockets: Vec<socket::PreparedSocket>,
    hidden_sockets: BTreeMap<Entity, Option<Visibility>>,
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

enum Solver {
    LookAt(LookAtIk3d),
    TwoBone(TwoBoneIk3d),
}

fn begin_pose_frame(world: &mut World) {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        state.restore_rotations(world);
        look_at::capture_references(world, &mut state.look_at);
    });
}

fn prepare(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        // Also support driving PostUpdate directly in headless schedules.
        if state.restore_rotations(world) {
            propagate(world)?;
        }
        look_at::capture_references(world, &mut state.look_at);
        state.solvers.clear();
        for (entity, &solver) in world.query::<(Entity, &LookAtIk3d)>().iter(world) {
            if solver.enabled
                && solver.weight.is_finite()
                && solver.weight > 0.0
                && let Some(path) = hierarchy_path(world, entity)
                && joint(world, entity).is_some()
            {
                state
                    .solvers
                    .push((path.len(), entity, Solver::LookAt(solver)));
            } else if let Some(reference) = state.look_at.get_mut(&entity) {
                reference.reset_damping();
            }
        }
        for (entity, &solver) in world.query::<(Entity, &TwoBoneIk3d)>().iter(world) {
            if solver.enabled
                && solver.weight.is_finite()
                && solver.weight > 0.0
                && let Some(depth) = two_bone::validate_chain(world, &solver)
            {
                state.solvers.push((depth, entity, Solver::TwoBone(solver)));
            }
        }
        // Stable sorting gives LookAt precedence when both constraints share the same owner
        // and joint depth. Otherwise the shallower joint and then the solver entity win.
        state
            .solvers
            .sort_by_key(|(depth, entity, _)| (*depth, *entity));
        state.sockets = socket::prepare_sockets(world);
        Ok(())
    })
}

fn solve_ik(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        for (_, entity, solver) in std::mem::take(&mut state.solvers) {
            match solver {
                Solver::LookAt(solver) => look_at::solve(world, &mut state, entity, &solver)?,
                Solver::TwoBone(solver) => two_bone::solve(world, &mut state, &solver)?,
            }
        }
        Ok(())
    })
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
