use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, ResMut, Resource};
use nara_nav::{
    Nav3dPlugin, NavAgent3d, NavAreaId, NavAreaMask, NavMesh3dAsset, NavMesh3dQuery, NavMeshTile3d,
    NavObstacle3d, NavObstacleShape3d, NavQueryFilter, NavTileBakeError, NavTileBakeRequest,
    NavTileBaker, NavTileBounds, NavTileConfig, NavTileCoord, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats, TiledNavRaycastOutcome,
};
use nara_scene::spatial::{ChildOf, Transform};

fn point(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0.0, z)
}

fn rectangle(min: Vec3, max: Vec3) -> NavMesh3dAsset {
    NavMesh3dAsset::new(
        vec![min, point(max.x, min.z), max, point(min.x, max.z)],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}

fn flat_rectangle(y: f32, min: Vec2, max: Vec2) -> NavMesh3dAsset {
    NavMesh3dAsset::new(
        vec![
            Vec3::new(min.x, y, min.y),
            Vec3::new(max.x, y, min.y),
            Vec3::new(max.x, y, max.y),
            Vec3::new(min.x, y, max.y),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}

fn config() -> NavTileConfig {
    NavTileConfig {
        tile_size: 4.0,
        tile_border: 0.0,
        origin: Vec2::splat(-4.0),
        ..Default::default()
    }
}

fn grid(app: &App) -> &TiledNavMesh3d {
    app.world().resource::<TiledNavMesh3d>()
}

#[test]
fn removing_and_republishing_a_bridge_tile_only_interrupts_its_crossers() {
    use nara_nav::{NavPathStatus, NavStepMetrics3d};

    let mut app = App::new();
    let mesh = rectangle(point(0., 0.), point(12., 4.));
    app.insert_resource(TiledNavMesh3d::from_mesh(config(), &mesh).unwrap())
        .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let mut group = |goal| {
        (0..64)
            .map(|_| {
                app.world_mut()
                    .unwrap()
                    .spawn((
                        Transform::from_translation(point(0.5, 2.)),
                        NavAgent3d::autonomous(goal).with_radius(0.).with_speed(1.),
                    ))
                    .id()
            })
            .collect::<Vec<_>>()
    };
    let locals = group(point(3.5, 2.));
    let crossers = group(point(11., 2.));
    for _ in 0..4 {
        step(&mut app);
    }
    let following = |app: &App, ids: &[Entity]| {
        for &id in ids {
            let agent = app.world().get::<NavAgent3d>(id).unwrap();
            assert_eq!(agent.path_status(), NavPathStatus::Following);
            assert!(agent.velocity().x > 0.);
        }
    };
    following(&app, &crossers);
    let neighbor = NavTileCoord::new(1, 2);
    for height in [Some(0.), Some(1.), None] {
        let mut nav = app.world_mut().unwrap().resource_mut::<TiledNavMesh3d>();
        if let Some(height) = height {
            let mesh = flat_rectangle(height, Vec2::new(0., 4.), Vec2::new(4., 8.));
            nav.insert_tile(neighbor, NavMeshTile3d::new(mesh)).unwrap();
        } else {
            nav.remove_tile(neighbor).unwrap();
        }
        step(&mut app);
        following(&app, &locals);
        following(&app, &crossers);
        let metrics = app.world().resource::<NavStepMetrics3d>();
        assert_eq!(metrics.searches_performed, 0);
    }
    let coord = NavTileCoord::new(2, 1);
    let tile = app
        .world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .remove_tile(coord)
        .unwrap();
    for _ in 0..2 {
        step(&mut app);
        following(&app, &locals);
        for &id in &crossers {
            assert!(!app.world().get::<NavAgent3d>(id).unwrap().has_path());
        }
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .insert_tile(coord, tile)
        .unwrap();
    for _ in 0..2 {
        step(&mut app);
        following(&app, &locals);
    }
    following(&app, &crossers);
}

#[test]
fn path_search_budget_recovers_an_agent_after_it_enters_a_tile() {
    let mut app = App::new();
    let mesh = rectangle(point(0.0, 0.0), point(8.0, 4.0));
    app.insert_resource(TiledNavMesh3d::from_mesh(config(), &mesh).unwrap())
        .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let start = point(-4.0, 2.0);
    let goal = point(7.0, 2.0);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal).with_auto_repath(false),
        ))
        .id();
    step(&mut app);
    let waiting = app.world().get::<NavAgent3d>(entity).unwrap();
    assert!(waiting.is_unreachable());
    assert!(!waiting.has_path());
    let entry = point(1.0, 2.0);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap()
        .translation = entry;
    step(&mut app);
    let recovered = app.world().get::<NavAgent3d>(entity).unwrap();
    assert!(!recovered.is_unreachable());
    assert!(recovered.has_path());
    assert!(recovered.velocity().x > 0.0);
    assert!(app.world().get::<Transform>(entity).unwrap().translation.x > entry.x);
}

#[test]
fn path_searches_are_allocated_per_tick_at_every_frame_rate() {
    #[derive(Component)]
    struct AlternateArchetype;

    #[derive(Default, Resource, Debug, PartialEq)]
    struct Trace(Vec<Vec<(Entity, bool, Vec3, Vec3)>>);

    fn build(step: Duration) -> App {
        let mut app = App::new();
        let mesh = rectangle(point(0.0, 0.0), point(8.0, 4.0));
        app.insert_resource(TiledNavMesh3d::from_mesh(config(), &mesh).unwrap())
            .unwrap();
        app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
        app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
        app.init_resource::<Trace>().unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|mut trace: ResMut<Trace>, agents: Query<(Entity, &NavAgent3d, &Transform)>| {
                let mut tick = agents
                    .iter()
                    .map(|(entity, agent, pose)| {
                        (entity, agent.has_path(), pose.translation, agent.velocity())
                    })
                    .collect::<Vec<_>>();
                tick.sort_unstable_by_key(|(entity, _, _, _)| *entity);
                trace.0.push(tick);
            })
            .in_set(FixedSimSet::TransformCommit),
        )
        .unwrap();
        for index in 0..70 {
            let mut entity = app.world_mut().unwrap().spawn((
                Transform::from_translation(point(1.0, 2.0)),
                NavAgent3d::autonomous(point(7.0, 2.0)).with_radius(0.0),
            ));
            if index % 2 == 0 {
                entity.insert(AlternateArchetype);
            }
        }
        app
    }

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut exact = build(step);
    for _ in 0..6 {
        exact.step_fixed(step).unwrap();
    }
    let expected = exact.world().resource::<Trace>();
    for (tick, count) in expected.0.iter().zip([32, 64, 70, 70, 70, 70]) {
        assert_eq!(
            tick.iter().filter(|(_, planned, _, _)| *planned).count(),
            count
        );
        assert!(tick[..count].iter().all(|(_, planned, _, _)| *planned));
    }
    for hz in [30, 60, 144] {
        let mut app = build(step);
        let frame = Duration::from_secs_f64(1.0 / f64::from(hz));
        let mut remaining = 6 * step;
        while remaining > Duration::ZERO {
            let delta = remaining.min(frame);
            app.update_with_delta(delta).unwrap();
            remaining -= delta;
        }
        assert_eq!(app.world().resource::<Trace>(), expected, "{hz} Hz");
    }
}

#[test]
fn split_three_by_three_surface_has_a_straight_corridor_through_tile_corners() {
    let mesh = rectangle(point(-4.0, -4.0), point(8.0, 8.0));
    let tiled = TiledNavMesh3d::from_mesh(config(), &mesh).unwrap();
    let (start, goal) = (point(-3.0, -3.0), point(7.0, 7.0));
    let path = tiled.find_path(start, goal, 0.0).unwrap();
    assert_eq!(tiled.tile_count(), 9);
    assert_eq!(path.points(), &[start, goal]);
    let visited: Vec<_> = path
        .tile_corridor()
        .iter()
        .map(|stamp| stamp.coord)
        .collect();
    for coord in [
        NavTileCoord::new(0, 0),
        NavTileCoord::new(1, 1),
        NavTileCoord::new(2, 2),
    ] {
        assert!(visited.contains(&coord));
    }
    assert_eq!(tiled.raycast(start, goal), TiledNavRaycastOutcome::Clear);
    assert_eq!(tiled.find_nearest_point(goal + Vec3::Y, 1.0), Some(goal));
}

#[test]
fn split_and_offset_edges_stitch_only_the_overlapping_elevation_interval() {
    let origin = NavTileConfig {
        origin: Vec2::ZERO,
        portal_height_tolerance: 0.2,
        ..config()
    };
    let mut grid = TiledNavMesh3d::new(origin).unwrap();
    let (left, right) = (NavTileCoord::new(0, 0), NavTileCoord::new(1, 0));
    grid.insert_tile(
        left,
        NavMeshTile3d::new(rectangle(point(0.0, 0.0), point(4.0, 4.0))),
    )
    .unwrap();
    let east = |x, z| Vec3::new(x, 0.125, z);
    let east_tile = NavMesh3dAsset::new(
        vec![
            east(4.0005, 1.0),
            east(8.0, 1.0),
            east(8.0, 3.0),
            east(4.0005, 3.0),
            east(4.0005, 2.0),
        ],
        vec![[0, 1, 4], [1, 2, 4], [2, 3, 4]],
    )
    .unwrap();
    grid.insert_tile(right, NavMeshTile3d::new(east_tile))
        .unwrap();
    let (start, goal) = (point(2.0, 1.5), east(6.0, 1.5));
    let (outgoing, incoming) = (point(4.0, 1.5), east(4.0, 1.5));
    let path = grid.find_path(start, goal, 0.01).unwrap();
    assert_eq!(path.points(), &[start, outgoing, incoming, goal]);
    let seam_start = grid.find_path(outgoing, goal, 0.01).unwrap();
    assert_eq!(seam_start.points(), &[outgoing, incoming, goal]);
    assert_eq!(grid.raycast(start, goal), TiledNavRaycastOutcome::Clear);
    assert_eq!(
        grid.raycast(east(6.0, 2.75), point(2.0, 2.75)),
        TiledNavRaycastOutcome::Clear
    );
    let TiledNavRaycastOutcome::Hit(hit) = grid.raycast(point(2.0, 0.5), point(6.0, 0.5)) else {
        panic!("ray outside the portal interval should hit the seam");
    };
    assert_eq!((hit.tile, hit.point, hit.t), (left, point(4.0, 0.5), 0.5));
    let left_generation = grid.tile_generation(left);
    grid.remove_tile(right).unwrap();
    assert!(!grid.is_path_current(&path));
    assert!(grid.find_path(start, goal, 0.01).is_none());
    assert_eq!(grid.tile_generation(left), left_generation);
}

#[test]
fn area_masks_route_through_the_stitched_component_and_reject_closed_routes() {
    let mut grid =
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(-4.0, -4.0), point(8.0, 8.0)))
            .unwrap();
    let (start, goal) = (point(-3.0, 2.0), point(7.0, 2.0));
    let direct = grid.find_path(start, goal, 0.0).unwrap();
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask::NONE;
    assert!(
        grid.find_path_with_filter(start, goal, 0.0, &filter)
            .is_none()
    );
    assert_eq!(
        grid.find_nearest_point_with_filter(start, 0.0, &filter),
        None
    );
    assert!(grid.is_path_current(&direct));
    grid.set_filter(filter);
    assert!(grid.find_path(start, goal, 0.0).is_none());
    grid.set_filter(NavQueryFilter::default());
    assert!(grid.find_path(start, goal, 0.0).is_some());
}

#[test]
fn weighted_area_costs_choose_the_shortest_smooth_cross_tile_corridor() {
    let width = 12_u32;
    let depth = 12_u32;
    let vertices = (0..=depth)
        .flat_map(|z| (0..=width).map(move |x| point(x as f32, z as f32)))
        .collect();
    let mut triangles = Vec::new();
    let mut areas = Vec::new();
    for z in 0..depth {
        for x in 0..width {
            let lower_left = z * (width + 1) + x;
            let lower_right = lower_left + 1;
            let upper_left = lower_left + width + 1;
            let upper_right = upper_left + 1;
            triangles.extend([
                [lower_left, lower_right, upper_right],
                [lower_left, upper_right, upper_left],
            ]);
            let area = if z == 5 { 1 } else { 0 };
            areas.extend([nara_nav::NavAreaId(area), nara_nav::NavAreaId(area)]);
        }
    }
    let mut costs = [1.0; 64];
    costs[1] = 50.0;
    let mesh = NavMesh3dAsset::new(vertices, triangles)
        .unwrap()
        .with_areas(areas, costs)
        .unwrap();
    let grid = TiledNavMesh3d::from_mesh(
        NavTileConfig {
            tile_size: 4.0,
            tile_border: 0.0,
            origin: Vec2::ZERO,
            ..Default::default()
        },
        &mesh,
    )
    .unwrap();
    let start = point(1.0, 5.5);
    let goal = point(11.0, 5.5);
    let detour = grid.find_path(start, goal, 0.0).unwrap();
    assert!(detour.points().len() > 2);
    assert_eq!(
        detour.points(),
        &[start, point(1.0, 5.0), point(10.0, 5.0), goal]
    );
    assert!(
        detour
            .tile_corridor()
            .iter()
            .any(|stamp| stamp.coord == NavTileCoord::new(1, 1))
    );

    let mut cheap_lane = NavQueryFilter::default();
    cheap_lane
        .set_area_cost(nara_nav::NavAreaId(1), 0.01)
        .unwrap();
    let direct = grid
        .find_path_with_filter(start, goal, 0.0, &cheap_lane)
        .unwrap();
    assert_eq!(direct.points(), &[start, goal]);
}

#[derive(Clone)]
struct OrderedBake(Arc<Mutex<Vec<NavTileCoord>>>);

impl NavTileBaker for OrderedBake {
    fn bake(
        &self,
        coord: NavTileCoord,
        _request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        self.0.lock().unwrap().push(coord);
        Ok(None)
    }
}

#[test]
fn tiled_bake_settings_respect_preinsertion_and_update_at_runtime() {
    let mut app = App::new();
    let bakes = Arc::new(Mutex::new(Vec::new()));
    let settings = TiledNavMeshBakeSettings {
        max_concurrent_bakes: 3,
        max_dispatches_per_frame: 0,
        deterministic: true,
        obstacle_change_epsilon: 0.1,
    };
    app.insert_resource(settings).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_baker(OrderedBake(Arc::clone(&bakes))))
        .unwrap();
    assert_eq!(
        *app.world().resource::<TiledNavMeshBakeSettings>(),
        settings
    );
    {
        let mut grid = app.world_mut().unwrap().resource_mut::<TiledNavMesh3d>();
        for x in 0..3 {
            grid.mark_dirty(NavTileCoord::new(x, 0)).unwrap();
        }
    }
    let step = Duration::from_millis(16);
    app.step_fixed(step).unwrap();
    assert!(bakes.lock().unwrap().is_empty());
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMeshBakeSettings>()
        .max_dispatches_per_frame = 1;
    app.step_fixed(step).unwrap();
    assert_eq!(bakes.lock().unwrap().len(), 1);
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMeshBakeSettings>()
        .max_dispatches_per_frame = 2;
    app.step_fixed(step).unwrap();
    assert_eq!(bakes.lock().unwrap().len(), 3);
}

#[test]
fn deterministic_dispatch_respects_focus_fifo_and_per_tick_limit() {
    let left = NavTileCoord::new(0, 0);
    let right = NavTileCoord::new(2, 0);
    let middle = NavTileCoord::new(1, 0);
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut app = App::new();
    app.insert_resource(TiledNavMesh3d::new(config()).unwrap())
        .unwrap();
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(OrderedBake(Arc::clone(&order)))
            .with_limits(3, 1)
            .with_deterministic_bakes(true),
    )
    .unwrap();
    {
        let world = app.world_mut().unwrap();
        let mut grid = world.resource_mut::<TiledNavMesh3d>();
        grid.mark_dirty(left).unwrap();
        grid.mark_dirty(right).unwrap();
        grid.mark_dirty(middle).unwrap();
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_nav::NavTileBakeFocus>()
        .0 = Some(point(2.0, -2.0));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(order.lock().unwrap().is_empty());
    frame(&mut app);
    assert_eq!(&*order.lock().unwrap(), &[middle]);
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().completed_swaps,
        1
    );
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().dirty_queue_len,
        2
    );
    app.step_fixed_batch(
        Duration::from_millis(16),
        std::num::NonZeroU32::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(&*order.lock().unwrap(), &[middle, left, right]);
}

#[derive(Default)]
struct FailOnceBake(AtomicUsize);

impl NavTileBaker for FailOnceBake {
    fn bake(
        &self,
        _coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        assert_eq!(request.obstacles.len(), 1);
        if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(NavTileBakeError::Retryable("temporary bake failure".into()));
        }
        let NavTileBounds { min, max } = request.bounds;
        Ok(Some(NavMeshTile3d::new(rectangle(
            point(min.x, min.y),
            point(max.x, max.y),
        ))))
    }
}

#[test]
fn a_failed_bake_keeps_the_published_tile_and_requeues_its_footprint_for_the_next_frame() {
    let coord = NavTileCoord::new(0, 0);
    let original = rectangle(point(-4.0, -4.0), point(0.0, 0.0));
    let mut app = App::new();
    app.insert_resource(TiledNavMesh3d::from_mesh(config(), &original).unwrap())
        .unwrap();
    let original_version = grid(&app).tile_generation(coord).unwrap();
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(FailOnceBake::default())
            .with_limits(2, 2)
            .with_deterministic_bakes(true),
    )
    .unwrap();
    app.world_mut().unwrap().spawn((
        Transform::from_translation(point(-2.0, -2.0)),
        NavObstacle3d {
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::splat(0.5),
            },
            padding: 0.25,
            carve: true,
            ..Default::default()
        },
    ));

    frame(&mut app);
    let dirty = grid(&app).dirty_tiles();
    let ticket = dirty.desired_generation(coord).unwrap();
    assert!(ticket > original_version);
    assert_eq!(
        dirty.footprint(coord),
        &[NavTileBounds {
            min: Vec2::splat(-2.75),
            max: Vec2::splat(-1.25),
        }]
    );
    let stats = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(stats.dirty_queue_len, 1);
    assert_eq!(stats.completed_swaps, 0);
    assert_eq!(stats.failed_bakes, 1);
    assert!(matches!(
        &stats.last_failure,
        Some((tile, generation, NavTileBakeError::Retryable(_))) if *tile == coord && *generation == ticket
    ));
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(coord),
        Some(original_version)
    );

    frame(&mut app);
    let dirty = grid(&app).dirty_tiles();
    assert_eq!(dirty.desired_generation(coord), None);
    assert!(dirty.footprint(coord).is_empty());
    let stats = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(stats.dirty_queue_len, 0);
    assert_eq!(stats.in_flight_bakes, 0);
    assert_eq!(stats.completed_swaps, 1);
    assert_eq!(stats.failed_bakes, 1);
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(coord),
        Some(ticket)
    );
}

#[test]
fn obstacle_without_an_authored_transform_gets_tracked_at_its_required_default_pose() {
    let mut app = App::new();
    app.insert_resource(
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(-4.0, -4.0), point(4.0, 4.0)))
            .unwrap(),
    )
    .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(NavObstacle3d {
            carve: true,
            ..Default::default()
        })
        .id();
    assert!(app.world().get::<Transform>(entity).is_some());
    step(&mut app);
    assert_eq!(grid(&app).dirty_tiles().queued(), 4);
    for coord in [
        NavTileCoord::new(0, 0),
        NavTileCoord::new(0, 1),
        NavTileCoord::new(1, 0),
        NavTileCoord::new(1, 1),
    ] {
        assert!(
            grid(&app).dirty_tiles().desired_generation(coord).unwrap()
                > grid(&app).tile_generation(coord).unwrap()
        );
    }
}

#[test]
fn an_agent_crosses_an_offset_height_seam_without_stalling_on_vertical_waypoints() {
    let mut grid = TiledNavMesh3d::new(NavTileConfig {
        origin: Vec2::ZERO,
        portal_height_tolerance: 0.2,
        ..config()
    })
    .unwrap();
    let west = NavTileCoord::new(0, 0);
    let east = NavTileCoord::new(1, 0);
    grid.insert_tile(
        west,
        NavMeshTile3d::new(rectangle(point(0.0, 0.0), point(4.0, 4.0))),
    )
    .unwrap();
    grid.insert_tile(
        east,
        NavMeshTile3d::new(flat_rectangle(
            0.125,
            Vec2::new(4.0, 0.0),
            Vec2::new(8.0, 4.0),
        )),
    )
    .unwrap();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let start = point(2.0, 1.5);
    let goal = Vec3::new(6.0, 0.125, 1.5);
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal)
                .with_speed(3.0)
                .with_stopping_distance(0.05),
        ))
        .id();
    for _ in 0..500 {
        step(&mut app);
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(
        position.x > 5.9 && state.is_finished(),
        "agent stopped at {position:?}; route: {:?}; velocity: {:?}; desired: {:?}; unreachable: {}",
        state.remaining(),
        state.velocity(),
        state.desired_velocity(),
        state.is_unreachable()
    );
    assert!(
        position.y > 0.1,
        "agent did not follow the raised seam: {position:?}"
    );
}

#[test]
fn moving_rotating_scaling_and_removing_an_obstacle_marks_only_its_two_footprints() {
    let mut app = App::new();
    app.insert_resource(
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(-4.0, -4.0), point(8.0, 8.0)))
            .unwrap(),
    )
    .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let parent = app
        .world_mut()
        .unwrap()
        .spawn(Transform::from_xyz(-2.0, 0.0, -2.0))
        .id();
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(parent),
            Transform::IDENTITY,
            NavObstacle3d {
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.4, 0.5, 1.2),
                },
                carve: true,
                padding: 0.1,
                ..Default::default()
            },
        ))
        .id();
    let a = NavTileCoord::new(0, 0);
    let b = NavTileCoord::new(2, 2);
    let bridge = NavTileCoord::new(1, 1);
    step(&mut app);
    assert_dirty(&app, &[a], &[b, bridge]);
    let first = grid(&app).dirty_tiles().desired_generation(a);
    let footprint = grid(&app).dirty_tiles().footprint(a);
    let bounds = footprint[0];
    assert!(bounds.min.abs_diff_eq(Vec2::new(-2.5, -3.3), 1.0e-6));
    assert!(bounds.max.abs_diff_eq(Vec2::new(-1.5, -0.7), 1.0e-6));
    set_pose(&mut app, parent, Transform::from_xyz(-1.9995, 0.0, -2.0));
    step(&mut app);
    assert_dirty(&app, &[a], &[b, bridge]);
    assert_eq!(grid(&app).dirty_tiles().desired_generation(a), first);
    set_pose(&mut app, parent, Transform::from_xyz(6.0, 0.0, 6.0));
    step(&mut app);
    assert_dirty(&app, &[a, b], &[bridge]);
    assert!(grid(&app).dirty_tiles().desired_generation(a) > first);
    let mut last = grid(&app).dirty_tiles().desired_generation(b);
    set_pose(
        &mut app,
        parent,
        Transform::from_xyz(6.0, 0.0, 6.0)
            .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::new(0.5, 1.0, 1.25)),
    );
    step(&mut app);
    assert!(grid(&app).dirty_tiles().desired_generation(b) > last);
    last = grid(&app).dirty_tiles().desired_generation(b);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .shape = NavObstacleShape3d::Sphere { radius: 0.6 };
    step(&mut app);
    assert!(grid(&app).dirty_tiles().desired_generation(b) > last);
    last = grid(&app).dirty_tiles().desired_generation(b);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .enabled = false;
    step(&mut app);
    assert!(grid(&app).dirty_tiles().desired_generation(b) > last);
    last = grid(&app).dirty_tiles().desired_generation(b);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .enabled = true;
    step(&mut app);
    assert!(grid(&app).dirty_tiles().desired_generation(b) > last);
    last = grid(&app).dirty_tiles().desired_generation(b);
    app.world_mut().unwrap().despawn(obstacle);
    step(&mut app);
    assert_dirty(&app, &[a, b], &[bridge]);
    assert!(grid(&app).dirty_tiles().desired_generation(b) > last);
}

#[test]
fn a_blocked_agent_retries_when_a_new_revision_restores_its_tiles() {
    let grid =
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(-4.0, 0.0), point(8.0, 4.0))).unwrap();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let (start, goal) = (point(-3.0, 2.0), point(7.0, 2.0));
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal),
        ))
        .id();
    step(&mut app);
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().has_path());
    let bridge = NavTileCoord::new(1, 1);
    let removed = app
        .world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .remove_tile(bridge)
        .unwrap();
    step(&mut app);
    let after = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(after.is_unreachable());
    assert_eq!(after.velocity(), Vec3::ZERO);
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .insert_tile(bridge, removed)
        .unwrap();
    step(&mut app);
    let after = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(after.has_path());
    assert!(!after.is_unreachable());
    assert!(after.velocity().x > 0.0);
}

fn step(app: &mut App) {
    app.step_fixed(Duration::from_millis(25)).unwrap();
}

fn frame(app: &mut App) {
    if app
        .world()
        .resource::<TiledNavMeshBakeSettings>()
        .deterministic
    {
        app.step_fixed(Duration::from_millis(16)).unwrap();
    } else {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
}

fn set_pose(app: &mut App, entity: Entity, pose: Transform) {
    *app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap() = pose;
}

fn assert_dirty(app: &App, changed: &[NavTileCoord], untouched: &[NavTileCoord]) {
    let dirty = grid(app).dirty_tiles();
    assert_eq!(dirty.queued(), changed.len());
    for &coord in changed {
        assert!(
            dirty.desired_generation(coord) > grid(app).tile_generation(coord),
            "{coord:?}"
        );
        assert!(!dirty.footprint(coord).is_empty());
    }
    for &coord in untouched {
        assert_eq!(dirty.desired_generation(coord), None, "{coord:?}");
    }
}

#[test]
fn splitting_preserves_coincident_but_unlinked_source_edges() {
    for seam in [4.0, 16.0] {
        let mesh = NavMesh3dAsset::new(
            vec![
                point(seam - 2.0, 1.0),
                point(seam, 0.0),
                point(seam, 3.0),
                point(seam + 2.0, 1.0),
                point(seam, 3.0),
                point(seam, 0.0),
            ],
            vec![[0, 1, 2], [3, 4, 5]],
        )
        .unwrap();
        let tiled = TiledNavMesh3d::from_mesh(Default::default(), &mesh).unwrap();
        let (start, goal) = (point(seam - 1.0, 1.0), point(seam + 1.0, 1.0));
        assert!(tiled.find_path(start, goal, 0.0).is_none());
        assert!(matches!(
            tiled.raycast(start, goal),
            TiledNavRaycastOutcome::Hit(_)
        ));
    }
}

#[test]
fn clipping_keeps_a_thin_walkable_sliver_beyond_the_seam() {
    let mesh = NavMesh3dAsset::new(
        vec![point(14.0, 1.0), point(16.0005, 2.0), point(14.0, 3.0)],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let grid = TiledNavMesh3d::from_mesh(Default::default(), &mesh).unwrap();
    let goal = point(16.00025, 2.0);
    assert_eq!(grid.tile_count(), 2);
    assert!(grid.find_path(point(15.0, 2.0), goal, 0.0).is_some());
}

#[test]
fn a_long_raised_seam_is_crossed_at_the_pulled_route_position() {
    let mut grid = TiledNavMesh3d::default();
    grid.insert_tile(
        NavTileCoord::new(0, 0),
        NavMeshTile3d::new(rectangle(point(0.0, 0.0), point(16.0, 16.0))),
    )
    .unwrap();
    grid.insert_tile(
        NavTileCoord::new(1, 0),
        NavMeshTile3d::new(flat_rectangle(
            0.125,
            Vec2::new(16.0, 0.0),
            Vec2::new(32.0, 16.0),
        )),
    )
    .unwrap();
    let start = point(15.0, 1.0);
    let goal = Vec3::new(17.0, 0.125, 1.0);
    let path = grid.find_path(start, goal, 0.0).unwrap();
    assert_eq!(
        path.points(),
        &[start, point(16.0, 1.0), Vec3::new(16.0, 0.125, 1.0), goal]
    );
}

#[test]
fn a_goal_on_a_shared_vertex_accepts_either_incident_region() {
    let shared = point(4.0, 4.0);
    let mesh = NavMesh3dAsset::new(
        vec![
            shared,
            point(2.0, 4.0),
            point(4.0, 2.0),
            point(6.0, 4.0),
            point(4.0, 6.0),
        ],
        vec![[0, 1, 2], [0, 3, 4]],
    )
    .unwrap();
    let grid = TiledNavMesh3d::from_mesh(Default::default(), &mesh).unwrap();
    let (a, b) = (point(3.5, 3.5), point(4.5, 4.5));
    for start in [a, b] {
        assert_eq!(
            grid.find_path(start, shared, 0.0).unwrap().points(),
            &[start, shared]
        );
    }
    assert!(grid.find_path(a, b, 0.0).is_none());
}

#[test]
fn raycast_at_large_x_rejects_off_surface_z_for_both_queries() {
    let mesh = rectangle(point(10_000_000.0, 4.0), point(10_000_008.0, 12.0));
    let grid = TiledNavMesh3d::from_mesh(Default::default(), &mesh).unwrap();
    let standalone = nara_nav::NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let end = point(10_000_006.0, 5.0);
    for start in [point(10_000_002.0, 3.5), point(9_999_999.0, 6.0)] {
        assert_eq!(grid.raycast(start, end), TiledNavRaycastOutcome::NoSurface);
        assert_eq!(
            standalone.raycast_outcome(start, end),
            nara_nav::NavRaycastOutcome3d::NoSurface
        );
    }
}

#[test]
fn tiled_agent_follows_the_planned_raised_branch_to_the_goal_surface() {
    let mut grid = TiledNavMesh3d::default();
    grid.insert_tile(
        NavTileCoord::new(0, 0),
        NavMeshTile3d::new(rectangle(point(0.0, 0.0), point(16.0, 16.0))),
    )
    .unwrap();
    let east = NavMesh3dAsset::new(
        vec![
            point(16.0, 0.0),
            point(32.0, 0.0),
            point(32.0, 16.0),
            point(16.0, 16.0),
            Vec3::new(16.0, 0.125, 0.0),
            Vec3::new(32.0, 4.125, 0.0),
            Vec3::new(32.0, 4.125, 16.0),
            Vec3::new(16.0, 0.125, 16.0),
        ],
        vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]],
    )
    .unwrap();
    grid.insert_tile(NavTileCoord::new(1, 0), NavMeshTile3d::new(east))
        .unwrap();
    let start = point(15.0, 8.0);
    let goal = Vec3::new(20.0, 1.125, 8.0);
    let route = grid.find_path(start, goal, 0.0).unwrap();
    assert_eq!(route.points().first(), Some(&start));
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal),
        ))
        .id();
    for _ in 0..500 {
        step(&mut app);
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(
        state.is_finished(),
        "agent at {position:?}, remaining {:?}, velocity {:?}",
        state.remaining(),
        state.velocity()
    );
    assert!(
        position.distance(goal) < 0.001,
        "agent finished at {position:?}"
    );
}

#[test]
fn splitting_a_thin_diagonal_only_populates_tiles_along_the_triangle() {
    let mesh = NavMesh3dAsset::new(
        vec![
            point(1.0, 1.0),
            point(10_003.0, 10_002.5),
            point(10_003.0, 10_003.5),
        ],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let grid = TiledNavMesh3d::from_mesh(NavTileConfig::default(), &mesh).unwrap();
    assert!((626..=1_876).contains(&grid.tile_count()));
    assert_eq!(grid.tiles().count(), grid.tile_count());
    assert!(
        grid.tiles()
            .all(|(coord, tile)| coord.x.abs_diff(coord.z) <= 1
                && !tile.mesh().triangles().is_empty())
    );
    assert!(
        grid.find_path(point(2.0, 2.0), point(10_002.0, 10_002.0), 0.0)
            .is_some()
    );
}

fn tiled_agent_app(nav: TiledNavMesh3d, start: Vec3, agent: NavAgent3d) -> (App, Entity) {
    let mut app = App::new();
    app.insert_resource(nav).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::from_translation(start), agent))
        .id();
    (app, entity)
}

#[test]
fn default_tiled_plugin_uses_single_mesh_until_tiles_are_available() {
    let mesh = rectangle(point(0.0, 0.0), point(8.0, 4.0));
    let tiled = TiledNavMesh3d::from_mesh(config(), &mesh).unwrap();
    let start = point(1.0, 2.0);
    let first_goal = point(3.0, 2.0);
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin, TiledNavMesh3dPlugin::default()))
        .unwrap();
    app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
        .unwrap();
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(first_goal),
        ))
        .id();
    assert_eq!(grid(&app).tile_count(), 0);
    for _ in 0..150 {
        step(&mut app);
    }
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(state.is_finished() && state.tile_corridor().is_empty());
    assert!(position.distance(first_goal) < 0.001, "{position:?}");

    app.insert_resource(tiled).unwrap();
    let goal = point(7.0, 2.0);
    app.world_mut()
        .unwrap()
        .get_mut::<NavAgent3d>(agent)
        .unwrap()
        .set_destination(goal);
    step(&mut app);
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(state.has_path() && !state.tile_corridor().is_empty());
    for _ in 0..150 {
        step(&mut app);
    }
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    assert!(position.distance(goal) < 0.001, "{position:?}");
}

#[test]
fn unloading_a_passed_tile_keeps_the_remaining_corridor_without_replanning() {
    let nav =
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(-4.0, 0.0), point(8.0, 4.0))).unwrap();
    let start = point(-3.0, 2.0);
    let goal = point(7.0, 2.0);
    let (mut app, agent) = tiled_agent_app(
        nav,
        start,
        NavAgent3d::autonomous(goal).with_auto_repath(false),
    );
    for _ in 0..150 {
        step(&mut app);
        if app.world().get::<Transform>(agent).unwrap().translation.x > 1.0 {
            break;
        }
    }
    assert!(app.world().get::<Transform>(agent).unwrap().translation.x > 1.0);
    let passed = NavTileCoord::new(0, 1);
    assert_eq!(
        app.world()
            .get::<NavAgent3d>(agent)
            .unwrap()
            .tile_corridor()[0]
            .coord,
        passed
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .remove_tile(passed)
        .unwrap();
    step(&mut app);
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().has_path());
    for _ in 0..150 {
        step(&mut app);
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().is_finished());
    assert!(
        app.world()
            .get::<Transform>(agent)
            .unwrap()
            .translation
            .distance(goal)
            < 0.001
    );
}

#[test]
fn changing_the_filter_invalidates_an_existing_route_even_with_replanning_disabled() {
    let mut nav = TiledNavMesh3d::default();
    let west = rectangle(point(0.0, 0.0), point(16.0, 16.0));
    let east = rectangle(point(16.0, 0.0), point(32.0, 16.0))
        .with_areas(vec![NavAreaId(1); 2], [1.0; 64])
        .unwrap();
    nav.insert_tile(NavTileCoord::new(0, 0), NavMeshTile3d::new(west))
        .unwrap();
    nav.insert_tile(NavTileCoord::new(1, 0), NavMeshTile3d::new(east))
        .unwrap();
    let (mut app, agent) = tiled_agent_app(
        nav,
        point(12.0, 8.0),
        NavAgent3d::autonomous(point(20.0, 8.0)).with_auto_repath(false),
    );
    step(&mut app);
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().has_path());
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    app.world_mut()
        .unwrap()
        .resource_mut::<TiledNavMesh3d>()
        .set_filter(filter);
    step(&mut app);
    let stopped = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(!stopped.has_path());
    assert!(!stopped.is_unreachable());
    assert!(!stopped.is_finished());
    assert_eq!(stopped.velocity(), Vec3::ZERO);
}

#[test]
fn the_initial_vertical_approach_reaches_the_surface_before_arrival() {
    let nav =
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(0.0, 0.0), point(4.0, 4.0))).unwrap();
    let goal = point(2.0, 2.0);
    let start = goal + Vec3::Y * 0.4;
    let (mut app, agent) =
        tiled_agent_app(nav, start, NavAgent3d::autonomous(goal).with_speed(1.0));
    step(&mut app);
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    assert!(position.y > 0.0 && position.y < start.y);
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().has_path());
    for _ in 0..100 {
        step(&mut app);
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().is_finished());
    assert!(
        app.world()
            .get::<Transform>(agent)
            .unwrap()
            .translation
            .distance(goal)
            < 0.001
    );
}

#[test]
fn a_45_degree_ramp_keeps_the_world_speed_budget() {
    let ramp = NavMesh3dAsset::new(
        vec![
            Vec3::ZERO,
            Vec3::new(16.0, 16.0, 0.0),
            Vec3::new(16.0, 16.0, 4.0),
            Vec3::Z * 4.0,
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let nav = TiledNavMesh3d::from_mesh(Default::default(), &ramp).unwrap();
    let mut position = Vec3::new(2.0, 2.0, 2.0);
    let goal = Vec3::new(14.0, 14.0, 2.0);
    let speed = 2.0;
    let (mut app, agent) = tiled_agent_app(
        nav,
        position,
        NavAgent3d::autonomous(goal)
            .with_speed(speed)
            .with_acceleration(100.0)
            .with_stopping_distance(0.0),
    );
    for _ in 0..60 {
        step(&mut app);
        let next = app.world().get::<Transform>(agent).unwrap().translation;
        assert!(
            (next.distance(position) - speed * 0.025).abs() < 0.0001,
            "{position:?} -> {next:?}"
        );
        assert!((next.x - next.y).abs() < 0.0001);
        position = next;
    }
}

#[test]
fn external_vertical_displacement_limits_rebinding_to_the_old_floor() {
    let nav =
        TiledNavMesh3d::from_mesh(config(), &rectangle(point(0.0, 0.0), point(8.0, 4.0))).unwrap();
    let start = point(2.0, 2.0);
    let goal = point(6.0, 2.0);
    let (mut app, agent) = tiled_agent_app(
        nav,
        start,
        NavAgent3d::autonomous(goal)
            .with_auto_repath(false)
            .with_max_snap_distance(0.5),
    );
    step(&mut app);
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().has_path());
    let raised = app
        .world()
        .get::<Transform>(agent)
        .unwrap()
        .translation
        .with_y(0.2);
    set_pose(&mut app, agent, Transform::from_translation(raised));
    step(&mut app);
    let landed_toward = app.world().get::<Transform>(agent).unwrap().translation;
    assert!(landed_toward.y < raised.y && landed_toward.y > 0.0);
    let displaced = landed_toward.with_y(3.0);
    set_pose(&mut app, agent, Transform::from_translation(displaced));
    step(&mut app);
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(!state.has_path());
    assert!(!state.is_finished());
    assert_eq!(state.velocity(), Vec3::ZERO);
    assert_eq!(
        app.world().get::<Transform>(agent).unwrap().translation,
        displaced
    );
}

#[test]
fn standalone_carves_remain_active_alongside_tiled_steering() {
    let source = rectangle(point(0.0, 0.0), point(4.0, 4.0));
    let nav = TiledNavMesh3d::from_mesh(config(), &source).unwrap();
    let query = NavMesh3dQuery::new(Arc::new(source)).unwrap();
    let (start, goal) = (point(1.0, 1.0), point(3.0, 3.0));
    assert!(query.find_path(start, goal, 0.0).is_some());
    let mut app = App::new();
    app.insert_resource(query).unwrap();
    app.insert_resource(nav).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let door = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(point(2.0, 2.0)),
            NavObstacle3d {
                carve: true,
                ..Default::default()
            },
        ))
        .id();
    step(&mut app);
    assert!(
        app.world()
            .resource::<NavMesh3dQuery>()
            .find_path(start, goal, 0.0)
            .is_none()
    );
    app.world_mut().unwrap().despawn(door);
    step(&mut app);
    assert!(
        app.world()
            .resource::<NavMesh3dQuery>()
            .find_path(start, goal, 0.0)
            .is_some()
    );
}

#[test]
fn tiled_steering_can_pass_a_noncarving_obstacle_centered_on_the_route() {
    let nav = TiledNavMesh3d::from_mesh(
        NavTileConfig::default(),
        &rectangle(point(0.0, 0.0), point(16.0, 16.0)),
    )
    .unwrap();
    let start = point(2.0, 8.0);
    let goal = point(14.0, 8.0);
    let (mut app, agent) = tiled_agent_app(nav, start, NavAgent3d::autonomous(goal));
    app.world_mut().unwrap().spawn((
        Transform::from_xyz(8.0, 0.5, 8.0),
        NavObstacle3d {
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::new(0.25, 0.5, 0.75),
            },
            ..Default::default()
        },
    ));
    for _ in 0..500 {
        step(&mut app);
        let feet = app.world().get::<Transform>(agent).unwrap().translation;
        let clearance = ((feet.x - 8.0).abs() - 0.25)
            .max(0.0)
            .hypot(((feet.z - 8.0).abs() - 0.75).max(0.0));
        assert!(clearance > 0.28, "agent overlapped the box at {feet:?}");
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    let position = app.world().get::<Transform>(agent).unwrap().translation;
    assert!(
        position.distance(goal) < 0.001,
        "agent stopped at {position:?}"
    );
}

#[test]
fn multi_rebase_keeps_resident_corridors_obstacles_and_arrival() {
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d, spatial::SpatialPlugin};

    struct CountingBaker {
        mesh: NavMesh3dAsset,
        calls: Arc<AtomicUsize>,
    }
    impl NavTileBaker for CountingBaker {
        fn bake(
            &self,
            coord: NavTileCoord,
            request: NavTileBakeRequest,
        ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(coord, NavTileCoord::new(1, 0));
            assert_eq!(request.bounds.min, Vec2::new(50_004.0, 0.0));
            assert_eq!(request.obstacles.len(), 1);
            Ok(Some(NavMeshTile3d::new(self.mesh.clone())))
        }
    }

    let base = 50_000.0;
    let nav_config = NavTileConfig {
        origin: Vec2::new(base, 0.0),
        ..config()
    };
    let mesh = rectangle(point(base, 0.0), point(base + 12.0, 4.0));
    let nav = TiledNavMesh3d::from_mesh(nav_config, &mesh).unwrap();
    let from = point(base + 1.0, 1.0);
    let to = point(base + 10.0, 1.0);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut app = App::new();
    app.insert_resource(nav).unwrap();
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_deterministic_bakes(true)
            .with_baker(CountingBaker {
                mesh: rectangle(point(base + 4.0, 0.0), point(base + 8.0, 4.0)),
                calls: Arc::clone(&calls),
            }),
    )
    .unwrap();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap());
    let anchor = world.spawn(FloatingOrigin3d).id();
    world.spawn((
        NavObstacle3d {
            carve: true,
            shape: NavObstacleShape3d::Sphere { radius: 0.25 },
            ..Default::default()
        },
        Transform::from_translation(point(base + 5.0, 3.0)),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    step(&mut app);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(from),
            NavAgent3d::autonomous(to).with_auto_repath(false),
        ))
        .id();
    step(&mut app);
    let initial = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(initial.has_path());
    let corridor = initial.tile_corridor().to_vec();
    let swaps = app.world().resource::<TiledNavMeshStats>().completed_swaps;
    let mut accumulated = 0.0;
    for delta in [10_000.0, 15_000.0, 25_000.0] {
        accumulated += delta;
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation
            .x = delta;
        app.update_with_delta(Duration::ZERO).unwrap();
        let agent = app.world().get::<NavAgent3d>(agent).unwrap();
        let goal = to - Vec3::X * accumulated;
        assert_eq!(agent.destination(), Some(goal));
        assert_eq!(agent.tile_corridor(), corridor);
        assert_eq!(agent.remaining().last(), Some(&goal));
        let start = from - Vec3::X * accumulated;
        assert_eq!(
            grid(&app).raycast(start, goal),
            TiledNavRaycastOutcome::Clear
        );
        assert_eq!(
            app.world().resource::<NavMesh3dQuery>().project(goal, 0.01),
            Some(goal)
        );
    }
    for _ in 0..300 {
        step(&mut app);
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
    }
    let world = app.world();
    let position = world.get::<Transform>(agent).unwrap().translation;
    assert!(
        position.distance(point(10.0, 1.0)) < 0.25,
        "arrival at {position:?}"
    );
    assert!(world.get::<NavAgent3d>(agent).unwrap().is_finished());
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
    let stats = world.resource::<TiledNavMeshStats>();
    assert_eq!(stats.dirty_queue_len, 0);
    assert_eq!(stats.completed_swaps, swaps);
    assert_eq!(stats.failed_bakes, 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn sloped_seams_admit_partial_and_crossing_intervals_on_independent_layers() {
    for (low, high, layers) in [(0., 0.4, 1), (-0.4, 0.4, 1), (-0.4, 0.4, 2)] {
        let mut grid = TiledNavMesh3d::new(NavTileConfig {
            origin: Vec2::ZERO,
            portal_height_tolerance: 0.2,
            ..config()
        })
        .unwrap();
        for x in 0..2 {
            let mut vertices = Vec::new();
            let mut triangles = Vec::new();
            for layer in 0..layers {
                let y = layer as f32 * 4.;
                let i = layer * 4;
                for (dx, z) in [(0., 0.), (4., 0.), (4., 4.), (0., 4.)] {
                    let dy = if x == 0 {
                        0.
                    } else if z == 0. {
                        low
                    } else {
                        high
                    };
                    vertices.push(Vec3::new(x as f32 * 4. + dx, y + dy, z));
                }
                triangles.extend([[i, i + 1, i + 2], [i, i + 2, i + 3]]);
            }
            grid.insert_tile(
                NavTileCoord::new(x, 0),
                NavMeshTile3d::new(NavMesh3dAsset::new(vertices, triangles).unwrap()),
            )
            .unwrap();
        }
        for layer in 0..layers {
            let y = layer as f32 * 4.;
            let z = if low == 0. { 1. } else { 2. };
            let a = Vec3::new(2., y, z);
            let b = Vec3::new(6., y + low + (high - low) * z / 4., z);
            assert!(grid.find_path(a, b, 0.02).is_some());
            assert!(grid.find_path(b, a, 0.02).is_some());
            if layer == 0 && layers > 1 {
                assert!(grid.find_path(a, b + Vec3::Y * 4., 0.02).is_none());
            }
        }
    }
}

#[test]
fn procedural_river_bridge_stitches_and_withdraws_portals_atomically() {
    use hodox::{
        TileOwner,
        identity::{AgentProfile, WallClearanceConvention},
    };
    let profile = AgentProfile::humanoid_default();
    let tile = |x: i32| {
        let min = (x - 1) as f32 * 4.;
        let max = min + 4.;
        let mesh = NavMesh3dAsset::new_with_profile(
            vec![
                point(min, 0.),
                point(max, 0.),
                point(max, 4.),
                point(min, 4.),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
            hodox_cook::ProfileProduct {
                profile,
                wall_clearance: WallClearanceConvention::ErodedAgentCenter,
            },
        )
        .unwrap();
        (NavTileCoord::new(x, 1), NavMeshTile3d::new(mesh))
    };
    let mut grid = TiledNavMesh3d::new_with_profile(config(), profile).unwrap();
    let owner = TileOwner {
        region: 1,
        instance: 1,
        generation: 1,
    };
    let bridge = NavTileCoord::new(2, 1);
    let crosses = |g: &TiledNavMesh3d| g.find_path(point(2., 2.), point(10., 2.), 0.).is_some();
    grid.prepare_batch([tile(1), tile(3)], owner).unwrap();
    grid.decide_batch(true).unwrap();
    assert!(!crosses(&grid));
    grid.prepare_tile_replacement([tile(2)], owner, []).unwrap();
    assert!(!crosses(&grid));
    grid.decide_batch(true).unwrap();
    assert!(crosses(&grid));

    // Replace one bank and remove the bridge in the same transaction.
    let next = TileOwner {
        generation: 2,
        ..owner
    };
    for accept in [false, true] {
        grid.prepare_tile_replacement([tile(1)], next, [(bridge, owner)])
            .unwrap();
        assert!(crosses(&grid));
        grid.decide_batch(accept).unwrap();
        assert_eq!(crosses(&grid), !accept);
        assert_eq!(grid.tile(bridge).is_some(), !accept);
    }
    for x in [2., 10.] {
        assert!(
            grid.find_path(point(x, 2.), point(x + 1., 2.), 0.)
                .is_some()
        );
    }
}

#[test]
fn zero_portal_height_tolerance_stitches_coplanar_seams_only() {
    let tile_at = |x: i32, y: f32| {
        let min = x as f32 * 4.;
        let max = min + 4.;
        let mesh = NavMesh3dAsset::new(
            vec![
                Vec3::new(min, y, 0.),
                Vec3::new(max, y, 0.),
                Vec3::new(max, y, 4.),
                Vec3::new(min, y, 4.),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap();
        NavMeshTile3d::new(mesh)
    };

    for tolerance in [0.0_f32, -0.0_f32] {
        let cfg = NavTileConfig {
            origin: Vec2::ZERO,
            portal_height_tolerance: tolerance,
            ..config()
        };
        let mut coplanar = TiledNavMesh3d::new(cfg).unwrap();
        coplanar
            .insert_tile(NavTileCoord::new(0, 0), tile_at(0, 0.0))
            .unwrap();
        coplanar
            .insert_tile(NavTileCoord::new(1, 0), tile_at(1, 0.0))
            .unwrap();
        assert!(
            coplanar
                .find_path(Vec3::new(2., 0., 2.), Vec3::new(6., 0., 2.), 0.02)
                .is_some()
        );

        let mut offset = TiledNavMesh3d::new(cfg).unwrap();
        offset
            .insert_tile(NavTileCoord::new(0, 0), tile_at(0, 0.0))
            .unwrap();
        offset
            .insert_tile(NavTileCoord::new(1, 0), tile_at(1, 1e-4))
            .unwrap();
        assert!(
            offset
                .find_path(Vec3::new(2., 0., 2.), Vec3::new(6., 1e-4, 2.), 0.02)
                .is_none()
        );
    }
}

#[test]
fn tiled_avoidance_steers_only_for_boxes_overlapping_the_agents_floor() {
    let detour = |y| {
        let mut app = App::new();
        let surface = rectangle(Vec3::ZERO, point(12., 8.));
        app.insert_resource(TiledNavMesh3d::from_mesh(Default::default(), &surface).unwrap())
            .unwrap();
        app.add_plugins(TiledNavMesh3dPlugin::default()).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            Transform::from_xyz(5., y, 4.),
            NavObstacle3d {
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.5, 1., 0.5),
                },
                padding: 0.,
                carve: false,
                ..Default::default()
            },
        ));
        let walker = world
            .spawn((
                Transform::from_translation(point(1., 4.)),
                NavAgent3d::autonomous(point(10., 4.))
                    .with_height(2.)
                    .with_radius(0.3)
                    .with_speed(2.4),
            ))
            .id();
        let mut lateral = 0_f32;
        for _ in 0..140 {
            app.step_fixed(Duration::from_millis(50)).unwrap();
            let at = app.world().get::<Transform>(walker).unwrap().translation;
            lateral = lateral.max((at.z - 4.).abs());
        }
        assert!(app.world().get::<Transform>(walker).unwrap().translation.x > 6.);
        lateral
    };
    assert_eq!(detour(5.), 0.);
    assert_eq!(detour(3.), 0.);
    assert!(detour(1.) > 0.5);
}

#[test]
fn ecs_obstacle_spawn_order_produces_bit_identical_3d_simulation_and_checkpoint() {
    use nara_core::EntityUuid;
    use nara_scene::EntityIdentity;

    struct DeterministicSurfaceBaker {
        base: NavMesh3dAsset,
    }
    impl NavTileBaker for DeterministicSurfaceBaker {
        fn bake(
            &self,
            coord: NavTileCoord,
            request: NavTileBakeRequest,
        ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
            let tile_grid = TiledNavMesh3d::from_mesh(request.grid, &self.base)
                .map_err(|e| NavTileBakeError::Failed(e.to_string()))?;
            let Some(tile) = tile_grid.tile(coord) else {
                return Ok(None);
            };
            Ok(Some(NavMeshTile3d::new(tile.mesh().clone())))
        }
    }

    let surface = rectangle(point(0.0, 0.0), point(16.0, 12.0));
    let standalone_surface = NavMesh3dAsset::new_tiled(
        vec![
            point(0.0, 0.0),
            point(16.0, 0.0),
            point(16.0, 12.0),
            point(0.0, 12.0),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
        Vec2::ZERO,
        4.0,
    )
    .unwrap();
    let obstacle_specs = [
        (
            101_u128,
            Transform::from_xyz(6.0, 0.5, 5.5)
                .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_4)),
            NavObstacle3d {
                carve: true,
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.5, 0.8, 0.5),
                },
                ..Default::default()
            },
        ),
        (
            102_u128,
            Transform::from_xyz(10.0, 0.5, 6.5),
            NavObstacle3d {
                carve: true,
                ..NavObstacle3d::cylinder(0.5, 1.8)
            },
        ),
        (
            103_u128,
            Transform::from_xyz(10.0, 0.5, 2.0)
                .with_rotation(Quat::from_rotation_y(-std::f32::consts::FRAC_PI_4)),
            NavObstacle3d {
                carve: true,
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.5, 0.8, 0.5),
                },
                ..Default::default()
            },
        ),
        (
            104_u128,
            Transform::from_xyz(5.0, 0.875, 6.1),
            NavObstacle3d::cylinder(0.55, 1.75),
        ),
        (
            105_u128,
            Transform::from_xyz(7.2, 0.875, 5.7),
            NavObstacle3d {
                carve: false,
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(0.45, 0.875, 0.45),
                },
                ..Default::default()
            },
        ),
        (
            106_u128,
            Transform::from_xyz(9.4, 0.875, 6.2),
            NavObstacle3d::cylinder(0.5, 1.75),
        ),
    ];
    let agent_specs = [
        (201_u128, point(1.5, 5.5), point(14.5, 6.5)),
        (202_u128, point(1.5, 6.5), point(14.5, 5.5)),
    ];

    let run = |tiled: bool, reverse: bool| {
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        if tiled {
            let cfg = NavTileConfig {
                tile_size: 4.0,
                tile_border: 0.25,
                origin: Vec2::ZERO,
                ..Default::default()
            };
            let grid = TiledNavMesh3d::from_mesh(cfg, &surface)
                .unwrap()
                .with_baker(DeterministicSurfaceBaker {
                    base: surface.clone(),
                });
            app.insert_resource(grid).unwrap();
            app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
                .unwrap();
        } else {
            app.add_plugin(Nav3dPlugin).unwrap();
            app.insert_resource(NavMesh3dQuery::new(Arc::new(standalone_surface.clone())).unwrap())
                .unwrap();
        }

        let world = app.world_mut().unwrap();
        if reverse {
            // Shift ECS entity indices and archetype slots so spawn order differs structurally.
            for _ in 0..7 {
                world.spawn_empty();
            }
        }
        let mut obs_indices: Vec<_> = (0..obstacle_specs.len()).collect();
        let mut ag_indices: Vec<_> = (0..agent_specs.len()).collect();
        if reverse {
            obs_indices.reverse();
            ag_indices.reverse();
        }
        let mut obstacle_entities = vec![Entity::PLACEHOLDER; obstacle_specs.len()];
        for idx in obs_indices {
            let (id, transform, obstacle) = obstacle_specs[idx];
            obstacle_entities[idx] = world
                .spawn((
                    EntityIdentity(EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap()),
                    transform,
                    obstacle,
                ))
                .id();
            if reverse {
                world.spawn_empty();
            }
        }
        let mut agent_entities = vec![Entity::PLACEHOLDER; agent_specs.len()];
        for idx in ag_indices {
            let (id, start, goal) = agent_specs[idx];
            agent_entities[idx] = world
                .spawn((
                    EntityIdentity(EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap()),
                    Transform::from_translation(start),
                    NavAgent3d::autonomous(goal)
                        .with_speed(2.6)
                        .with_acceleration(10.0)
                        .with_radius(0.35),
                ))
                .id();
        }

        let dt = Duration::from_millis(50);
        for tick in 0..20 {
            if tick == 6 {
                // Move both a carving obstacle and a dynamic avoidance obstacle mid-simulation.
                let world = app.world_mut().unwrap();
                world
                    .get_mut::<Transform>(obstacle_entities[1])
                    .unwrap()
                    .translation += Vec3::new(0.25, 0.0, -0.3);
                world
                    .get_mut::<Transform>(obstacle_entities[3])
                    .unwrap()
                    .translation += Vec3::new(0.0, 0.0, 0.35);
            }
            app.step_fixed(dt).unwrap();
        }

        let world = app.world();
        let states: Vec<[u32; 6]> = agent_entities
            .iter()
            .map(|&entity| {
                let p = world.get::<Transform>(entity).unwrap().translation;
                let a = world.get::<NavAgent3d>(entity).unwrap();
                let v = a.velocity();
                let nav_q = world.get_resource::<NavMesh3dQuery>();
                assert!(
                    p.x > 2.5,
                    "agent should make forward progress (tiled={tiled}, reverse={reverse}): p={p:?} status={:?} rem={:?} proj={:?} dirty={:?}",
                    a.path_status(),
                    a.remaining(),
                    nav_q.map(|q| q.project(p, 0.5)),
                    nav_q.map(|q| q.view().dirty_tile_count()),
                );
                [p.x, p.y, p.z, v.x, v.y, v.z].map(f32::to_bits)
            })
            .collect();

        #[cfg(feature = "rollback")]
        let checkpoint_digest = {
            use nara_input::replay::CanonicalDigest;
            use nara_nav::rollback::NavCheckpoint3d;

            let mut digest = CanonicalDigest::new("spawn-order-3d");
            NavCheckpoint3d::write_digest(
                world,
                |entity| {
                    world
                        .get::<EntityIdentity>(entity)
                        .map(|id| id.0.as_uuid().as_u128() as u64)
                },
                &mut digest,
            )
            .unwrap();
            digest.finish()
        };
        #[cfg(not(feature = "rollback"))]
        let checkpoint_digest = [0_u8; 32];

        (states, checkpoint_digest)
    };

    for tiled in [false, true] {
        let forward = run(tiled, false);
        let reverse = run(tiled, true);
        assert_eq!(
            forward.0, reverse.0,
            "agent pose/velocity diverged under tiled={tiled}"
        );
        assert_eq!(
            forward.1, reverse.1,
            "NavCheckpoint3d digest diverged under tiled={tiled}"
        );
    }
}

#[test]
fn tiled_obstacle_despawn_produces_bit_identical_simulation_and_checkpoint() {
    use nara_core::EntityUuid;
    use nara_scene::EntityIdentity;

    struct DeterministicSurfaceBaker {
        base: NavMesh3dAsset,
    }
    impl NavTileBaker for DeterministicSurfaceBaker {
        fn bake(
            &self,
            coord: NavTileCoord,
            request: NavTileBakeRequest,
        ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
            let tile_grid = TiledNavMesh3d::from_mesh(request.grid, &self.base)
                .map_err(|e| NavTileBakeError::Failed(e.to_string()))?;
            let Some(tile) = tile_grid.tile(coord) else {
                return Ok(None);
            };
            Ok(Some(NavMeshTile3d::new(tile.mesh().clone())))
        }
    }

    let surface = rectangle(point(0.0, 0.0), point(16.0, 12.0));
    // Spawn 12 carving obstacles (> rstar node capacity) so simultaneous despawns exercise
    // R-Tree underflow and reinsertion across forward vs reverse ECS spawn orders.
    let obstacle_specs: Vec<(u128, Transform, NavObstacle3d)> = (0..12_u32)
        .map(|i| {
            let col = (i % 4) as f32;
            let row = (i / 4) as f32;
            let x = 4.25 + col * 2.5;
            let z = 2.0 + row * 4.0;
            (
                500_u128 + u128::from(i),
                Transform::from_xyz(x, 0.5, z),
                NavObstacle3d {
                    carve: true,
                    shape: NavObstacleShape3d::Box {
                        half_extents: Vec3::new(0.45, 0.8, 0.45),
                    },
                    ..Default::default()
                },
            )
        })
        .collect();
    let agent_specs = [
        (601_u128, point(1.0, 2.0), point(15.0, 10.0)),
        (602_u128, point(1.0, 10.0), point(15.0, 2.0)),
    ];

    let run = |reverse: bool| {
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        let cfg = NavTileConfig {
            tile_size: 4.0,
            tile_border: 0.25,
            origin: Vec2::ZERO,
            ..Default::default()
        };
        let grid = TiledNavMesh3d::from_mesh(cfg, &surface)
            .unwrap()
            .with_baker(DeterministicSurfaceBaker {
                base: surface.clone(),
            });
        app.insert_resource(grid).unwrap();
        app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
            .unwrap();

        let world = app.world_mut().unwrap();
        if reverse {
            for _ in 0..11 {
                world.spawn_empty();
            }
        }
        let mut obs_indices: Vec<_> = (0..obstacle_specs.len()).collect();
        let mut ag_indices: Vec<_> = (0..agent_specs.len()).collect();
        if reverse {
            obs_indices.reverse();
            ag_indices.reverse();
        }
        let mut obstacle_entities = vec![Entity::PLACEHOLDER; obstacle_specs.len()];
        for idx in obs_indices {
            let (id, transform, obstacle) = obstacle_specs[idx];
            obstacle_entities[idx] = world
                .spawn((
                    EntityIdentity(EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap()),
                    transform,
                    obstacle,
                ))
                .id();
            if reverse {
                world.spawn_empty();
            }
        }
        let mut agent_entities = vec![Entity::PLACEHOLDER; agent_specs.len()];
        for idx in ag_indices {
            let (id, start, goal) = agent_specs[idx];
            agent_entities[idx] = world
                .spawn((
                    EntityIdentity(EntityUuid::try_from_bytes(id.to_be_bytes()).unwrap()),
                    Transform::from_translation(start),
                    NavAgent3d::autonomous(goal)
                        .with_speed(2.8)
                        .with_acceleration(10.0)
                        .with_radius(0.3),
                ))
                .id();
        }

        let dt = Duration::from_millis(50);
        for tick in 0..24 {
            if tick == 6 {
                // Despawn 6 carving obstacles simultaneously on the same tick.
                let world = app.world_mut().unwrap();
                for &idx in &[1_usize, 3, 4, 7, 8, 10] {
                    world.despawn(obstacle_entities[idx]);
                }
            } else if tick == 12 {
                // Despawn 3 more and move a surviving obstacle.
                let world = app.world_mut().unwrap();
                for &idx in &[0_usize, 5, 11] {
                    world.despawn(obstacle_entities[idx]);
                }
                world
                    .get_mut::<Transform>(obstacle_entities[2])
                    .unwrap()
                    .translation += Vec3::new(0.4, 0.0, -0.35);
            }
            app.step_fixed(dt).unwrap();
        }

        let world = app.world();
        let states: Vec<[u32; 6]> = agent_entities
            .iter()
            .map(|&entity| {
                let p = world.get::<Transform>(entity).unwrap().translation;
                let v = world.get::<NavAgent3d>(entity).unwrap().velocity();
                assert!(p.x > 2.5, "agent should progress forward: p={p:?}");
                [p.x, p.y, p.z, v.x, v.y, v.z].map(f32::to_bits)
            })
            .collect();

        #[cfg(feature = "rollback")]
        let checkpoint_digest = {
            use nara_input::replay::CanonicalDigest;
            use nara_nav::rollback::NavCheckpoint3d;

            let mut digest = CanonicalDigest::new("tiled-despawn-determinism");
            NavCheckpoint3d::write_digest(
                world,
                |entity| {
                    world
                        .get::<EntityIdentity>(entity)
                        .map(|id| id.0.as_uuid().as_u128() as u64)
                },
                &mut digest,
            )
            .unwrap();
            digest.finish()
        };
        #[cfg(not(feature = "rollback"))]
        let checkpoint_digest = [0_u8; 32];

        (states, checkpoint_digest)
    };

    let forward = run(false);
    let reverse = run(true);
    assert_eq!(
        forward.0, reverse.0,
        "agent pose/velocity diverged after despawn"
    );
    assert_eq!(
        forward.1, reverse.1,
        "checkpoint digest diverged after despawn"
    );
}
