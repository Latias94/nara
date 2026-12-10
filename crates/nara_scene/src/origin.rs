use bevy_ecs::{
    entity_disabling::Disabled,
    prelude::{Entity, Message, Query, Res, Resource, World},
    query::{Allow, QueryState, With},
    schedule::{IntoScheduleConfigs, ScheduleLabel, SystemSet},
    system::{Local, SystemParam},
};
use nara_app::{App, CoreStage, FixedUpdateSet, Plugin, PluginDeclaration, PluginError};
use nara_core::Vec3;

use crate::spatial::{
    ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform3d, Spatial3dPass,
    SpatialSet, Transform3d, WorldOriginOffset3d, propagate_spatial_3d,
};

/// Runs only on an origin change. Subsystems join [`WorldOriginRebaseSet`] in this schedule
/// and read [`WorldOriginRebaseEvent`] as a resource. ECS global poses have already committed.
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

/// Installs 3D propagation and the floating origin barrier. Add [`FloatingOrigin3d`] to an
/// anchor entity to opt into rebasing.
#[derive(Default)]
pub struct Spatial3dPlugin;

impl Plugin for Spatial3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        nara_scene_data::spatial::Spatial3dPlugin::declaration()
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene_data::spatial::Spatial3dPlugin.build(app)?;
        app.init_resource::<WorldOriginOffset3d>()?
            .init_resource::<FloatingOriginSettings3d>()?
            .add_message::<WorldOriginRebaseEvent>()?
            .add_systems(
                WorldOriginRebase,
                (shift_roots, propagate_spatial_3d)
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
    world.run_schedule(WorldOriginRebase);
    world.remove_resource::<WorldOriginRebaseEvent>();
    world.write_message(event);
}

/// Resolves which local transforms carry the origin translation through the hierarchy.
#[derive(SystemParam)]
pub struct SpatialRoots3d<'w, 's> {
    hierarchy: Query<
        'w,
        's,
        (Option<&'static ChildOf>, bevy_ecs::query::Has<Transform3d>),
        Allow<Disabled>,
    >,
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
    mut transforms: Query<(Entity, &mut Transform3d), Allow<Disabled>>,
    mut roots: SpatialRoots3d,
) {
    for (entity, mut transform) in &mut transforms {
        if roots.contains(entity) {
            transform.translation -= event.delta;
        }
    }
}
