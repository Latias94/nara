use std::collections::{HashMap, HashSet};

use glam::DVec3;
use nara_ecs::{
    DetectChangesMut, Entity, Local, Mut, Query, Res, ResMut, Resource, With, World,
    bevy_ecs::{lifecycle::HookContext, query::QueryBuilder, world::DeferredWorld},
};
use nara_scene::{
    SpatialRoots, WorldOriginOffset3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
};

use crate::{
    NavAgent3d, NavMesh3dQuery, NavObstacle3d, NavSteeringState3d, NavTileBakeFocus,
    TiledNavMesh3d,
    pose::{PoseCache, PoseQuery, WorldPose},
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
    mut spatial_roots: SpatialRoots,
    mut cache: Local<PoseCache>,
    mut origins: ResMut<ObstacleOrigins>,
) {
    cache.clear();
    let roots: HashSet<_> = obstacles
        .iter()
        .filter_map(|entity| cache.resolve(entity, &poses)?.root)
        .filter(|&root| {
            spatial_roots.contains(root)
                && poses.get(root).is_ok_and(|(_, _, exact)| exact.is_none())
        })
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

pub(crate) fn sync_navigation(world: &mut World) {
    // Both the root check and override lookup must bypass every disabling filter.
    // SpatialRoots' system query only allows the built-in Disabled marker here.
    if !world.resource::<ObstacleOrigins>().0.is_empty() {
        world.resource_scope(|world, mut origins: Mut<ObstacleOrigins>| {
            let count = origins.0.len();
            origins.bypass_change_detection().0.retain(|&root, _| {
                SpatialRoots::contains_in(world, root)
                    && world
                        .get::<nara_scene::spatial::SpatialAffineOverride>(root)
                        .is_none()
            });
            if count != origins.0.len() {
                origins.set_changed();
            }
        });
    }
    let Some(origin) = world.get_resource::<WorldOriginOffset3d>() else {
        return;
    };
    let translation = -DVec3::from_array(origin.accumulated_offset);
    let mut query = world.resource_mut::<NavMesh3dQuery>();
    if query
        .bypass_change_detection()
        .set_source_to_local(translation)
    {
        query.set_changed();
    }
    if let Some(mut tiled) = world.get_resource_mut::<TiledNavMesh3d>()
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
    let mut agents = QueryBuilder::<(Entity, &mut NavAgent3d)>::new(world);
    crate::runtime::include_disabled(&mut agents);
    let entities: Vec<_> = agents
        .build()
        .iter(world)
        .map(|(entity, _)| entity)
        .collect();
    for entity in entities {
        let shift = world
            .resource::<WorldOriginRebasePoses3d>()
            .translate_position(entity, nara_core::Vec3::ZERO, delta);
        if shift != nara_core::Vec3::ZERO {
            world
                .get_mut::<NavAgent3d>(entity)
                .unwrap()
                .translate_origin(shift);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_app::App;
    use nara_asset::AssetPlugin;
    use nara_core::Vec3;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin, Transform,
    };
    use std::time::Duration;

    #[test]
    fn disabled_obstacle_keeps_root_rounding_until_reenabled() {
        use nara_ecs::{Disabled, bevy_ecs::system::RunSystemOnce};
        #[derive(nara_ecs::Component)]
        struct Hidden;
        let mut app = App::new();
        app.world_mut()
            .unwrap()
            .register_disabling_component::<Hidden>();
        app.add_plugins((AssetPlugin, SpatialPlugin, crate::Nav3dPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 0.5;
        settings.grid_snap = 1.;
        let source = Vec3::X * 16_777_216.;
        let hidden = world
            .spawn((
                Hidden,
                NavObstacle3d::default(),
                Transform::from_translation(source),
            ))
            .id();
        let root = world
            .spawn((
                Disabled,
                NavObstacle3d::default(),
                Transform::from_translation(source),
            ))
            .id();
        world.spawn((FloatingOrigin3d, Transform::from_xy(-1., 0.)));
        app.update_with_delta(Duration::ZERO).unwrap();
        for _ in 0..3 {
            app.step_fixed(Duration::from_millis(16)).unwrap();
            for entity in [root, hidden] {
                assert_eq!(
                    app.world().resource::<ObstacleOrigins>().0.get(&entity),
                    Some(&DVec3::X)
                );
            }
        }
        let world = app.world_mut().unwrap();
        world.entity_mut(root).remove::<Disabled>();
        let position = world
            .run_system_once(
                move |poses: PoseQuery, origins: Res<ObstacleOrigins>, nav: Res<NavMesh3dQuery>| {
                    let pose = PoseCache::default().resolve(root, &poses).unwrap();
                    origins.source_position(pose, nav.source_to_local())
                },
            )
            .unwrap();
        assert_eq!(position, source.as_dvec3());
    }

    #[test]
    fn obstacle_rounding_is_discarded_on_domain_change_and_never_added_for_exempt_roots() {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, SpatialPlugin, crate::Nav3dPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 0.5;
        settings.grid_snap = 1.0;
        let obstacle = world
            .spawn((
                NavObstacle3d::default(),
                Transform::from_xyz(16_777_216.0, 0.0, 0.0),
            ))
            .id();
        let anchor = world
            .spawn((FloatingOrigin3d, Transform::from_xy(-1.0, 0.0)))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<ObstacleOrigins>().0.get(&obstacle),
            Some(&DVec3::X)
        );

        app.world_mut()
            .unwrap()
            .entity_mut(obstacle)
            .insert((OriginExempt, Transform::from_xy(8.0, 0.0)));
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(
            !app.world()
                .resource::<ObstacleOrigins>()
                .0
                .contains_key(&obstacle)
        );
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xy(33.0, 0.0));
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let offset = world.resource::<WorldOriginOffset3d>();
        assert_eq!(offset.accumulated_offset, [32.0, 0.0, 0.0]);
        let origins = world.resource::<ObstacleOrigins>();
        assert!(!origins.0.contains_key(&obstacle));
        let pose = WorldPose {
            root: Some(obstacle),
            precise_translation: world
                .get::<Transform>(obstacle)
                .unwrap()
                .translation
                .as_dvec3(),
            ..Default::default()
        };
        assert_eq!(
            origins
                .source_position(pose, -DVec3::from_array(offset.accumulated_offset))
                .as_vec3(),
            Vec3::X * 40.0
        );
    }
}
