mod chain;
mod contact;
mod ik;
mod spring;

use super::*;
use chain::Chain;
use nara_app::{
    App, CoreStage, FixedRestoreGeneration, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, RollbackCompatibility,
};
use nara_core::{Affine2, Quat};
use nara_ecs::{
    Disabled, IntoScheduleConfigs, Mut, QueryState, Resource, SystemSet, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader},
    query_including_disabled,
};
use nara_scene::spatial::{
    OriginRebaseHandlerSet, SPATIAL_PLUGIN_ID, SpatialFixedSet, SpatialRestoreSet, SpatialSet,
    WorldOriginRebase, WorldOriginRebaseEvent, hierarchy_into, is_origin_exempt,
};
pub use spring::SpringBone2dState;

/// Presentation stages. SolveIk and SecondaryMotion finish before initial spatial publication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub enum Pose2dSet {
    Restore,
    SolveIk,
    SecondaryMotion,
}

pub const POSE_2D_PLUGIN_ID: PluginId = PluginId::new("nara.animation.pose-2d");

/// Installs planar posing independently of asset playback. AnimationPlugin also
/// installs these systems when SpatialPlugin is present.
#[derive(Debug, Default)]
pub struct Pose2dPlugin;

impl Plugin for Pose2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(POSE_2D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install(app)
    }
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register(app)
    }
}

pub(crate) fn install_if_spatial(app: &mut App) -> Result<(), PluginError> {
    if app.has_plugin(SPATIAL_PLUGIN_ID) {
        install(app)?;
    }
    Ok(())
}

fn register(app: &mut App) -> Result<(), PluginError> {
    use nara_scene::register_builtin_scene_component as register;
    let error = |error: Box<nara_scene::SceneError>| PluginError::SetupFailed {
        plugin: POSE_2D_PLUGIN_ID,
        message: error.to_string(),
    };
    register::<TwoBoneIk2d>(app).map_err(error)?;
    register::<FabrikIk2d>(app).map_err(error)?;
    register::<SpringBone2d>(app).map_err(error)?;
    register::<SpringCollider2d>(app).map_err(error)
}

fn install(app: &mut App) -> Result<(), PluginError> {
    register(app)?;
    if app.world().contains_resource::<PoseCache>() {
        return Ok(());
    }
    let rebase_system = rebase.in_set(OriginRebaseHandlerSet::Animation);
    #[cfg(feature = "skeletal-3d")]
    let rebase_system = rebase_system.after(crate::pose::rebase_ik);
    app.init_resource::<PoseCache>()?
        .init_resource::<SpringBone2dState>()?
        .add_systems(CoreStage::PreUpdate, restore.in_set(Pose2dSet::Restore))?
        .add_systems(
            CoreStage::FixedUpdate,
            restore
                .in_set(Pose2dSet::Restore)
                .in_set(SpatialFixedSet::RestoreProceduralPose),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            restore
                .in_set(Pose2dSet::Restore)
                .in_set(SpatialRestoreSet::ProceduralPose),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            (Pose2dSet::SolveIk, Pose2dSet::SecondaryMotion)
                .chain()
                .after(SpatialRestoreSet::Interpolate3d)
                .in_set(SpatialSet::Restore),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                ik::solve.in_set(Pose2dSet::SolveIk),
                spring::solve.in_set(Pose2dSet::SecondaryMotion),
            ),
        )?
        .add_systems(WorldOriginRebase, rebase_system)?;
    // Undo layers in reverse order when both pose pipelines are present.
    #[cfg(feature = "skeletal-3d")]
    {
        use crate::PosePostProcessSet as Three;
        for stage in [
            CoreStage::PreUpdate,
            CoreStage::FixedUpdate,
            CoreStage::PostUpdate,
        ] {
            app.configure_sets(
                stage,
                Pose2dSet::Restore
                    .after(Three::Restore)
                    .before(Three::CaptureRest),
            )?;
        }
    }
    Ok(())
}

#[derive(Default, Resource)]
struct PoseCache {
    generation: u64,
    rotations: EntityHashMap<(Quat, Quat)>,
    removed: RemovedComponentReader<Transform>,
}

impl PoseCache {
    fn apply(&mut self, world: &mut World, chain: &Chain, angles: &[f32], weight: f32) {
        if !weight.is_finite() || weight <= 0. || !angles.iter().all(|a| a.is_finite()) {
            return;
        }
        for (link, &angle) in chain.links.iter().zip(angles) {
            let Some(mut local) = world.get_mut::<Transform>(link.entity) else {
                continue;
            };
            let base = local.rotation;
            let delta = ik::wrap(angle - link.angle);
            let output = Quat::from_rotation_z(link.angle + weight.min(1.) * delta);
            if output != base {
                self.rotations
                    .entry(link.entity)
                    .and_modify(|v| v.1 = output)
                    .or_insert((base, output));
                local.rotation = output;
            }
        }
    }
}

fn restore(world: &mut World) {
    let generation = world
        .get_resource::<FixedRestoreGeneration>()
        .map_or(0, |generation| generation.get());
    world.resource_scope(|world, mut cache: Mut<PoseCache>| {
        let cache = &mut *cache;
        if generation != cache.generation {
            cache.generation = generation;
            cache.rotations.clear();
            world.resource_mut::<SpringBone2dState>().reset_all();
        }
        if let Some(events) = world
            .component_id::<Transform>()
            .and_then(|id| world.removed_components().get(id))
        {
            if cache.removed.missed_messages(events) > 0 {
                cache.rotations.clear();
            }
            for removed in cache.removed.read(events).cloned() {
                cache.rotations.remove(&Entity::from(removed));
            }
        }
        for (entity, (base, output)) in cache.rotations.drain() {
            if let Some(mut local) = world.get_mut::<Transform>(entity)
                && local.rotation == output
            {
                local.rotation = base;
            }
        }
    });
}

fn rebase(world: &mut World) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta.truncate();
    let mut owners = query_including_disabled::<
        (Entity, Option<&TwoBoneIk2d>, Option<&FabrikIk2d>),
        nara_ecs::Or<(nara_ecs::With<TwoBoneIk2d>, nara_ecs::With<FabrikIk2d>)>,
    >(world);
    let mut updates = Vec::new();
    for (entity, two, fabrik) in owners.iter(world) {
        let shift = |root: PoseEntity2d| {
            !is_origin_exempt(world, entity)
                && !root
                    .resolve(world, entity)
                    .is_some_and(|id| is_origin_exempt(world, id))
        };
        if let Some(s) = two
            && matches!(s.target, IkTarget2d::WorldPosition(_))
            && shift(s.root)
        {
            updates.push((entity, true));
        }
        if let Some(s) = fabrik
            && matches!(s.target, IkTarget2d::WorldPosition(_))
            && s.joints.first().copied().is_some_and(shift)
        {
            updates.push((entity, false));
        }
    }
    for (owner, two) in updates {
        let target = if two {
            world
                .get_mut::<TwoBoneIk2d>(owner)
                .map(|s| &mut s.into_inner().target)
        } else {
            world
                .get_mut::<FabrikIk2d>(owner)
                .map(|s| &mut s.into_inner().target)
        };
        if let Some(IkTarget2d::WorldPosition(point)) = target {
            *point -= delta;
        }
    }
    world.resource_scope(|world, mut state: Mut<SpringBone2dState>| state.rebase(world, delta));
}
