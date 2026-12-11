use bevy_ecs::{
    entity::EntityHashMap,
    prelude::{Entity, Message, Query, Res, ResMut, Resource, World},
    query::{Has, QueryState, With},
    schedule::{IntoScheduleConfigs, ScheduleLabel, SystemSet},
    system::{Local, SystemParam},
};
use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, run_schedule_respecting_disabled_policy,
};
use nara_core::Vec3;

use crate::spatial::{
    ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform3d, Spatial3dPass,
    SpatialSet, Transform3d, WorldOriginOffset3d, has_valid_spatial_ancestry_3d,
    propagate_spatial_3d,
};

/// Runs only on an origin change. Subsystems join [`WorldOriginRebaseSet`] in this schedule
/// and read [`WorldOriginRebaseEvent`] as a resource. ECS global poses have already committed.
/// Query parameters include disabled entities because their coordinates must stay valid when
/// they resume simulation.
#[derive(ScheduleLabel, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorldOriginRebase;

/// The atomic origin barrier in fixed-step finalization and PostUpdate, and the handler set in
/// [`WorldOriginRebase`]. Order pose consumers after this set in their enclosing schedule.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorldOriginRebaseSet;

/// Coordinates change by `-delta`. Velocities, rotations, and local child transforms are invariant.
/// This is also published as a message after every subsystem has committed the new basis.
#[derive(Message, Resource, Clone, Copy, Debug, PartialEq)]
pub struct WorldOriginRebaseEvent {
    pub delta: Vec3,
    pub accumulated_offset: [f64; 3],
    pub generation: u64,
}

/// The published poses immediately before and after the origin shift. Available to handlers in
/// [`WorldOriginRebase`]. Use this for retained positions derived from an entity's hierarchy.
#[derive(Default, Resource)]
pub struct WorldOriginRebasePoses3d {
    translations: EntityHashMap<(Vec3, Vec3)>,
}

impl WorldOriginRebasePoses3d {
    /// Moves a cached position by the observed change of the entity's world pose. Keeping the
    /// small residual from the old pose preserves earlier motion without subtracting two large
    /// translations in `f32`. Positions without a corresponding pose move by `default_delta`.
    #[must_use]
    pub fn translate_position(&self, entity: Entity, position: Vec3, default_delta: Vec3) -> Vec3 {
        self.translations.get(&entity).map_or_else(
            || position + default_delta,
            |&(before, after)| {
                (position.as_dvec3() - before.as_dvec3() + after.as_dvec3()).as_vec3()
            },
        )
    }

    /// The rounding error of the root's `f32` translation after subtracting `delta`.
    #[must_use]
    pub fn root_translation_rounding(&self, root: Entity, delta: Vec3) -> Vec3 {
        self.translate_position(root, delta, -delta)
    }
}

pub const SPATIAL_3D_PLUGIN_ID: PluginId = PluginId::new("nara.scene.spatial-3d");

/// Installs 3D propagation and the floating origin barrier. Add [`FloatingOrigin3d`] to an
/// anchor entity to opt into rebasing.
#[derive(Default)]
pub struct Spatial3dPlugin;

impl Plugin for Spatial3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(SPATIAL_3D_PLUGIN_ID, PluginCategory::Core);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene_data::spatial::Spatial3dPlugin.build(app)?;
        app.include_disabled_entities_in_schedule(WorldOriginRebase)?
            .init_resource::<WorldOriginOffset3d>()?
            .init_resource::<FloatingOriginSettings3d>()?
            .init_resource::<WorldOriginRebasePoses3d>()?
            .add_message::<WorldOriginRebaseEvent>()?
            .add_systems(
                WorldOriginRebase,
                (shift_roots, propagate_spatial_3d, capture_rebased_positions)
                    .chain()
                    .before(WorldOriginRebaseSet),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                rebase_origin
                    .in_set(WorldOriginRebaseSet)
                    .in_set(SpatialSet::AfterFixed)
                    .in_set(FixedUpdateSet::Finalize)
                    .after(Spatial3dPass(SpatialSet::AfterFixed)),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                rebase_origin
                    .in_set(WorldOriginRebaseSet)
                    .in_set(SpatialSet::PostUpdate)
                    .after(Spatial3dPass(SpatialSet::PostUpdate)),
            )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene_data::spatial::Spatial3dPlugin.finish(app)
    }
}

type Anchors = QueryState<(Entity, &'static GlobalTransform3d), With<FloatingOrigin3d>>;

fn rebase_origin(world: &mut World, anchors: &mut Anchors) {
    let settings = *world.resource::<FloatingOriginSettings3d>();
    if !settings.enabled
        || !settings.rebase_threshold.is_finite()
        || settings.rebase_threshold <= 0.0
    {
        return;
    }
    let Some((_, position)) = anchors
        .iter(world)
        .filter(|(entity, _)| has_valid_spatial_ancestry_3d(world, *entity))
        .map(|(entity, pose)| (entity, pose.translation()))
        .filter(|(_, position)| position.is_finite())
        .min_by_key(|(entity, _)| entity.to_bits())
    else {
        return;
    };
    let masked = position.to_array();
    let masked = Vec3::from_array(std::array::from_fn(|i| {
        if settings.axis_mask[i] {
            masked[i]
        } else {
            0.0
        }
    }));
    if masked.as_dvec3().length() <= f64::from(settings.rebase_threshold) {
        return;
    }
    let snap = f64::from(settings.grid_snap);
    let delta = if snap.is_finite() && snap > 0.0 {
        Vec3::from_array(
            masked
                .to_array()
                .map(|axis| ((f64::from(axis) / snap).round_ties_even() * snap) as f32),
        )
    } else {
        masked
    };
    if delta == Vec3::ZERO || !delta.is_finite() {
        return;
    }
    let mut offset = world.resource_mut::<WorldOriginOffset3d>();
    offset.accumulated_offset = offset.local_to_world_f64(delta);
    offset.generation = offset.generation.wrapping_add(1);
    offset.last_delta = delta;
    let event = WorldOriginRebaseEvent {
        delta,
        accumulated_offset: offset.accumulated_offset,
        generation: offset.generation,
    };
    world.insert_resource(event);
    run_schedule_respecting_disabled_policy(world, WorldOriginRebase);
    world.remove_resource::<WorldOriginRebaseEvent>();
    world.write_message(event);
}

/// Resolves which local transforms carry the origin translation in [`WorldOriginRebase`].
#[derive(SystemParam)]
pub struct SpatialRoots3d<'w, 's> {
    hierarchy: Query<'w, 's, (Option<&'static ChildOf>, Has<Transform3d>)>,
    visited: Local<'s, bevy_ecs::entity::EntityHashSet>,
}

impl SpatialRoots3d<'_, '_> {
    pub fn contains(&mut self, entity: Entity) -> bool {
        // Transform-less intermediates pass the nearest spatial ancestor's pose through.
        let mut parent = self
            .hierarchy
            .get(entity)
            .ok()
            .and_then(|(parent, _)| parent);
        self.visited.clear();
        while let Some(edge) = parent {
            let ancestor = edge.parent();
            let Ok((next, has_transform)) = self.hierarchy.get(ancestor) else {
                return true;
            };
            if has_transform || !self.visited.insert(ancestor) {
                return false;
            }
            parent = next;
        }
        true
    }
}

fn shift_roots(
    event: Res<WorldOriginRebaseEvent>,
    mut poses: ResMut<WorldOriginRebasePoses3d>,
    mut transforms: Query<(Entity, &mut Transform3d, Option<&GlobalTransform3d>)>,
    mut roots: SpatialRoots3d,
) {
    poses.translations.clear();
    for (entity, mut transform, global) in &mut transforms {
        if let Some(global) = global {
            let before = global.translation();
            poses.translations.insert(entity, (before, before));
        }
        if roots.contains(entity) {
            transform.translation -= event.delta;
        }
    }
}

fn capture_rebased_positions(
    globals: Query<&GlobalTransform3d>,
    mut poses: ResMut<WorldOriginRebasePoses3d>,
) {
    poses.translations.retain(|&entity, (before, after)| {
        if let Ok(global) = globals.get(entity) {
            *after = global.translation();
        }
        before.is_finite() && after.is_finite()
    });
}
