use std::collections::{HashMap, HashSet};

use glam::DVec3;
use nara_ecs::{
    DetectChangesMut, Entity, Local, Mut, Query, Res, ResMut, Resource, With, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters,
        lifecycle::HookContext,
        query::{FilteredAccess, QueryBuilder, QueryData, QueryFilter},
        world::DeferredWorld,
    },
};
use nara_scene::{WorldOriginOffset3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

use crate::{
    NavAgent3d, NavMesh3dQuery, NavObstacle3d, NavSteeringState3d, NavTileBakeFocus,
    TiledNavMesh3d,
    steering::pose::{PoseCache, PoseQuery, WorldPose},
};

#[derive(Clone, Default, PartialEq, Resource)]
pub(crate) struct ObstacleOrigins(pub(crate) HashMap<Entity, DVec3>);

impl ObstacleOrigins {
    pub(crate) fn source_position(&self, pose: WorldPose, source_to_local: DVec3) -> DVec3 {
        let correction = pose
            .root
            .and_then(|root| self.0.get(&root))
            .copied()
            .unwrap_or_default();
        pose.precise_translation - source_to_local + correction
    }
}

/// Isolate rounding of spatial roots from the uniform origin shift. Descendant offsets and
/// actual motion stay in the precise hierarchy pose.
pub(crate) fn rebase_obstacle_origins(
    event: Res<WorldOriginRebaseEvent>,
    rebased: Res<WorldOriginRebasePoses3d>,
    poses: PoseQuery<'_, '_>,
    obstacles: Query<Entity, With<NavObstacle3d>>,
    mut cache: Local<PoseCache>,
    mut origins: ResMut<ObstacleOrigins>,
) {
    cache.clear();
    let roots: HashSet<_> = obstacles
        .iter()
        .filter_map(|entity| cache.resolve(entity, &poses)?.root)
        .collect();
    origins.0.retain(|root, _| roots.contains(root));
    for root in roots {
        let rounding = rebased.root_translation_rounding(root, event.delta);
        if rounding != nara_core::Vec3::ZERO {
            *origins.0.entry(root).or_default() -= rounding.as_dvec3();
        }
    }
}

pub(crate) fn sync_inserted_query(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(origin) = world.get_resource::<WorldOriginOffset3d>().copied()
        && let Some(mut query) = world.get_mut::<NavMesh3dQuery>(context.entity)
    {
        query.sync_world_origin(&origin);
    }
}

pub(crate) fn sync_inserted_grid(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(origin) = world.get_resource::<WorldOriginOffset3d>().copied()
        && let Some(mut grid) = world.get_mut::<TiledNavMesh3d>(context.entity)
    {
        grid.sync_world_origin(&origin);
    }
}

pub(crate) fn sync_navigation(
    origin: Option<Res<WorldOriginOffset3d>>,
    mut query: ResMut<NavMesh3dQuery>,
    tiled: Option<ResMut<TiledNavMesh3d>>,
) {
    let Some(origin) = origin else {
        return;
    };
    let translation = -DVec3::from_array(origin.accumulated_offset);
    if query
        .bypass_change_detection()
        .set_source_to_local(translation)
    {
        query.set_changed();
    }
    if let Some(mut tiled) = tiled
        && tiled
            .bypass_change_detection()
            .set_source_to_local(translation)
    {
        tiled.set_changed();
    }
}

pub(crate) fn rebase_navigation(world: &mut World) {
    let event = *world.resource::<WorldOriginRebaseEvent>();
    let translation = -DVec3::from_array(event.accumulated_offset);
    let delta = -event.delta;
    world
        .resource_mut::<NavMesh3dQuery>()
        .set_source_to_local(translation);
    if let Some(mut tiled) = world.get_resource_mut::<TiledNavMesh3d>() {
        tiled.set_source_to_local(translation);
    }
    if let Some(mut focus) = world.get_resource_mut::<NavTileBakeFocus>()
        && let Some(point) = &mut focus.0
    {
        *point += delta;
    }
    world.resource_scope(|world, mut state: Mut<NavSteeringState3d>| {
        state.translate_origin(world.resource::<WorldOriginRebasePoses3d>(), delta);
    });
    let mut agents = QueryBuilder::<&mut NavAgent3d>::new(world);
    include_disabled(&mut agents);
    for mut agent in agents.build().iter_mut(world) {
        agent.translate_origin(delta);
    }
}

pub(crate) fn include_disabled<D: QueryData, F: QueryFilter>(builder: &mut QueryBuilder<D, F>) {
    let mut access = FilteredAccess::default();
    if let Some(filters) = builder.world().get_resource::<DefaultQueryFilters>() {
        for id in filters.disabling_ids() {
            access.access_mut().add_archetypal(id);
        }
    }
    builder.extend_access(access);
}
