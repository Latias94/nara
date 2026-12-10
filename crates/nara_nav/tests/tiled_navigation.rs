use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

#[cfg(feature = "nav-bake")]
use glam::Vec3Swizzles;
use nara_app::App;
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::Entity;
#[cfg(feature = "nav-bake")]
use nara_nav::RerecastTileBaker;
use nara_nav::{
    DirtyNavTiles, NavAgent3d, NavAreaMask, NavMeshAsset, NavMeshTile3d, NavObstacle3d,
    NavObstacleShape3d, NavQueryFilter, NavTileBakeError, NavTileBakeRequest, NavTileBaker,
    NavTileBounds, NavTileConfig, NavTileCoord, TiledNavMesh3d, TiledNavMesh3dPlugin,
    TiledNavMeshStats, TiledNavRaycastOutcome,
};
use nara_scene::spatial::{ChildOf, Transform3d};

fn point(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0.0, z)
}

fn rectangle(min: Vec3, max: Vec3) -> NavMeshAsset {
    NavMeshAsset::new(
        vec![min, point(max.x, min.z), max, point(min.x, max.z)],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}

fn flat_rectangle(y: f32, min: Vec2, max: Vec2) -> NavMeshAsset {
    NavMeshAsset::new(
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
    let east_tile = NavMeshAsset::new(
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
    let mesh = NavMeshAsset::new(vertices, triangles)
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

struct SlowFirstBake {
    started: mpsc::Sender<u64>,
    completed: mpsc::Sender<u64>,
    release_first: Mutex<mpsc::Receiver<()>>,
    active: Arc<AtomicUsize>,
    maximum_active: Arc<AtomicUsize>,
}

impl NavTileBaker for SlowFirstBake {
    fn bake(
        &self,
        _coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.maximum_active.fetch_max(active, Ordering::SeqCst);
        self.started.send(request.generation).unwrap();
        if request.generation == 1 {
            self.release_first
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| NavTileBakeError::Failed(error.to_string()))?;
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.completed.send(request.generation).unwrap();
            Ok(None)
        } else {
            let result = Some(NavMeshTile3d::new(rectangle(
                point(-4.0, -4.0),
                point(0.0, 0.0),
            )));
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.completed.send(request.generation).unwrap();
            Ok(result)
        }
    }
}

#[test]
fn a_bounded_io_bake_discards_stale_results_after_a_newer_generation_starts() {
    let coord = NavTileCoord::new(0, 0);
    let mut app = App::new();
    app.insert_resource(TiledNavMesh3d::new(config()).unwrap())
        .unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (completed_tx, completed_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let active = Arc::new(AtomicUsize::new(0));
    let maximum_active = Arc::new(AtomicUsize::new(0));
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(SlowFirstBake {
                started: started_tx,
                completed: completed_tx,
                release_first: Mutex::new(release_rx),
                active: Arc::clone(&active),
                maximum_active: Arc::clone(&maximum_active),
            })
            .with_limits(2, 2),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<DirtyNavTiles>()
        .mark_dirty(coord);
    frame(&mut app);
    assert_eq!(started_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 1);
    app.world_mut()
        .unwrap()
        .resource_mut::<DirtyNavTiles>()
        .mark_dirty(coord);
    frame(&mut app);
    assert_eq!(started_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2);
    assert_eq!(maximum_active.load(Ordering::SeqCst), 2);
    assert_eq!(
        completed_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        2
    );
    wait_for(&mut app, Duration::from_secs(3), |app| {
        app.world().resource::<TiledNavMeshStats>().completed_swaps == 1
    });
    assert_eq!(
        app.world().resource::<TiledNavMeshStats>().completed_swaps,
        1
    );
    assert_eq!(
        app.world()
            .resource::<DirtyNavTiles>()
            .desired_generation(coord),
        Some(2)
    );
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(coord),
        Some(2)
    );
    release_tx.send(()).unwrap();
    assert_eq!(
        completed_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        1
    );
    wait_for(&mut app, Duration::from_secs(3), |app| {
        app.world()
            .resource::<TiledNavMeshStats>()
            .discarded_stale_bakes
            == 1
    });
    let stats = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(stats.completed_swaps, 1);
    assert_eq!(stats.discarded_stale_bakes, 1);
    assert_eq!(stats.in_flight_bakes, 0);
    assert_eq!(stats.active_tiles, 1);
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(maximum_active.load(Ordering::SeqCst), 2);
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(coord),
        Some(2)
    );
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
fn deterministic_dispatch_respects_focus_fifo_and_per_frame_limit() {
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
        let mut dirty = world.resource_mut::<DirtyNavTiles>();
        dirty.mark_dirty(left);
        dirty.mark_dirty(right);
        dirty.mark_dirty(middle);
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_nav::NavTileBakeFocus>()
        .0 = Some(point(2.0, -2.0));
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
    frame(&mut app);
    assert_eq!(&*order.lock().unwrap(), &[middle, left]);
    frame(&mut app);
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
        assert_eq!(request.generation, 2);
        assert_eq!(request.obstacles.len(), 1);
        if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(NavTileBakeError::Failed("temporary bake failure".into()));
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
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(FailOnceBake::default())
            .with_limits(2, 2)
            .with_deterministic_bakes(true),
    )
    .unwrap();
    app.world_mut().unwrap().spawn((
        Transform3d::from_translation(point(-2.0, -2.0)),
        NavObstacle3d {
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::splat(0.5),
            },
            padding: 0.25,
            ..Default::default()
        },
    ));

    frame(&mut app);
    let dirty = app.world().resource::<DirtyNavTiles>();
    assert_eq!(dirty.desired_generation(coord), Some(2));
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
        Some((tile, 2, NavTileBakeError::Failed(_))) if *tile == coord
    ));
    assert_eq!(
        app.world()
            .resource::<TiledNavMesh3d>()
            .tile_generation(coord),
        Some(1)
    );

    frame(&mut app);
    let dirty = app.world().resource::<DirtyNavTiles>();
    assert_eq!(dirty.desired_generation(coord), Some(2));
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
        Some(2)
    );
}

#[test]
fn obstacle_without_an_authored_transform_gets_tracked_at_its_required_default_pose() {
    let mut app = App::new();
    app.insert_resource(TiledNavMesh3d::new(config()).unwrap())
        .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(NavObstacle3d::default())
        .id();
    assert!(app.world().get::<Transform3d>(entity).is_some());
    step(&mut app);
    assert_eq!(app.world().resource::<DirtyNavTiles>().queued(), 4);
    for coord in [
        NavTileCoord::new(0, 0),
        NavTileCoord::new(0, 1),
        NavTileCoord::new(1, 0),
        NavTileCoord::new(1, 1),
    ] {
        assert_eq!(
            app.world()
                .resource::<DirtyNavTiles>()
                .desired_generation(coord),
            Some(1)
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
            Transform3d::from_translation(start),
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
    let position = app.world().get::<Transform3d>(agent).unwrap().translation;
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
    app.insert_resource(TiledNavMesh3d::new(config()).unwrap())
        .unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default()).unwrap();
    let parent = app
        .world_mut()
        .unwrap()
        .spawn(Transform3d::from_xyz(-2.0, 0.0, -2.0))
        .id();
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(parent),
            Transform3d::IDENTITY,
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
    assert_dirty(&app, &[(a, 1)], &[b, bridge]);
    let footprint = app.world().resource::<DirtyNavTiles>().footprint(a);
    let bounds = footprint[0];
    assert!(bounds.min.abs_diff_eq(Vec2::new(-2.5, -3.3), 1.0e-6));
    assert!(bounds.max.abs_diff_eq(Vec2::new(-1.5, -0.7), 1.0e-6));
    set_pose(&mut app, parent, Transform3d::from_xyz(-1.9995, 0.0, -2.0));
    step(&mut app);
    assert_dirty(&app, &[(a, 1)], &[b, bridge]);
    set_pose(&mut app, parent, Transform3d::from_xyz(6.0, 0.0, 6.0));
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 1)], &[bridge]);
    set_pose(
        &mut app,
        parent,
        Transform3d::from_xyz(6.0, 0.0, 6.0)
            .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::new(0.5, 1.0, 1.25)),
    );
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 2)], &[bridge]);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .shape = NavObstacleShape3d::Sphere { radius: 0.6 };
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 3)], &[bridge]);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .enabled = false;
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 4)], &[bridge]);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(obstacle)
        .unwrap()
        .enabled = true;
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 5)], &[bridge]);
    app.world_mut().unwrap().despawn(obstacle);
    step(&mut app);
    assert_dirty(&app, &[(a, 2), (b, 6)], &[bridge]);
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
            Transform3d::from_translation(start),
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
    app.update_with_delta(Duration::from_millis(1)).unwrap();
}

fn wait_for(app: &mut App, timeout: Duration, mut complete: impl FnMut(&App) -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        frame(app);
        if complete(app) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(complete(app), "condition was not met within {timeout:?}");
}

fn set_pose(app: &mut App, entity: Entity, pose: Transform3d) {
    *app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(entity)
        .unwrap() = pose;
}

#[cfg(feature = "nav-bake")]
fn arena() -> nara_nav::bake::NavBakeGeometry {
    let mut geometry = nara_nav::bake::NavBakeGeometry::default();
    geometry
        .extend_triangles(
            &[
                point(-4.0, -4.0),
                point(8.0, -4.0),
                point(8.0, 8.0),
                point(-4.0, 8.0),
            ],
            &[[0, 2, 1], [0, 3, 2]],
            nara_core::Affine3A::IDENTITY,
        )
        .unwrap();
    geometry
}

#[cfg(feature = "nav-bake")]
fn baked_config() -> NavTileConfig {
    NavTileConfig {
        tile_border: 0.75,
        ..config()
    }
}

#[cfg(feature = "nav-bake")]
#[test]
fn rerecast_bakes_a_three_by_three_grid_with_world_clipped_tile_interiors() {
    let baker = RerecastTileBaker::new(arena(), Default::default()).unwrap();
    let grid = baker.bake_initial(baked_config()).unwrap();
    assert_eq!(grid.tile_count(), 9);
    let start = point(-3.0, -3.0);
    let goal = point(7.0, 7.0);
    let path = grid.find_path(start, goal, 0.2).unwrap();
    assert_eq!(
        path.points().first().map(|point| point.xz()),
        Some(start.xz())
    );
    assert_eq!(
        path.points().last().map(|point| point.xz()),
        Some(goal.xz())
    );
    assert!(
        path.tile_corridor()
            .iter()
            .any(|stamp| stamp.coord == NavTileCoord::new(1, 1))
    );
}

#[cfg(feature = "nav-bake")]
#[test]
fn rerecast_obstacle_rebakes_only_overlapping_tiles_and_agents_replan_around_it() {
    let baker = RerecastTileBaker::new(arena(), Default::default()).unwrap();
    let grid = baker.bake_initial(baked_config()).unwrap();
    let originals: Vec<_> = (-1..=2)
        .flat_map(|x| (-1..=2).map(move |z| NavTileCoord::new(x, z)))
        .filter_map(|coord| {
            grid.tile_generation(coord)
                .map(|generation| (coord, generation))
        })
        .collect();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(
        TiledNavMesh3dPlugin::default()
            .with_baker(baker)
            .with_limits(2, 2),
    )
    .unwrap();
    let start = point(-3.0, 2.0);
    let goal = point(7.0, 2.0);
    let agent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_translation(start),
            NavAgent3d::autonomous(goal),
        ))
        .id();
    step(&mut app);
    let original_route = app
        .world()
        .get::<NavAgent3d>(agent)
        .unwrap()
        .tile_corridor()
        .to_vec();
    assert!(
        original_route
            .iter()
            .any(|stamp| stamp.coord == NavTileCoord::new(1, 1))
    );
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_translation(point(2.0, 2.0)),
            NavObstacle3d {
                shape: NavObstacleShape3d::Box {
                    half_extents: Vec3::new(1.0, 1.0, 1.5),
                },
                carve: true,
                padding: 0.0,
                ..Default::default()
            },
        ))
        .id();
    frame(&mut app);
    {
        let dirty = app.world().resource::<DirtyNavTiles>();
        for coord in [NavTileCoord::new(1, 0), NavTileCoord::new(1, 1)] {
            assert_eq!(dirty.desired_generation(coord), Some(2), "{coord:?}");
        }
        for coord in [
            NavTileCoord::new(0, 0),
            NavTileCoord::new(0, 1),
            NavTileCoord::new(2, 0),
            NavTileCoord::new(2, 1),
        ] {
            assert_eq!(dirty.desired_generation(coord), None, "{coord:?}");
        }
    }
    assert!(app.world().get::<Transform3d>(obstacle).is_some());
    wait_for(&mut app, Duration::from_secs(5), |app| {
        let stats = app.world().resource::<TiledNavMeshStats>();
        stats.dirty_queue_len == 0 && stats.in_flight_bakes == 0
    });
    let after = app.world().resource::<TiledNavMeshStats>();
    assert_eq!(after.completed_swaps, 3);
    assert_eq!(after.dirty_queue_len, 0);
    assert_eq!(after.in_flight_bakes, 0);
    let current = app.world().resource::<TiledNavMesh3d>();
    let touched: Vec<_> = originals
        .iter()
        .filter_map(|(coord, generation)| {
            current
                .tile_generation(*coord)
                .is_some_and(|current| current > *generation)
                .then_some(*coord)
        })
        .collect();
    assert_eq!(
        touched,
        [
            NavTileCoord::new(1, 0),
            NavTileCoord::new(1, 1),
            NavTileCoord::new(1, 2),
        ]
    );
    let old_center_generation = original_route
        .iter()
        .find(|stamp| stamp.coord == NavTileCoord::new(1, 1))
        .unwrap()
        .generation;
    assert!(current.tile_generation(NavTileCoord::new(1, 1)).unwrap() > old_center_generation);
    step(&mut app);
    let replanned = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(replanned.has_path());
    assert!(!replanned.is_unreachable());
    assert!(
        replanned
            .remaining()
            .iter()
            .any(|waypoint| (waypoint.z - 2.0).abs() > 1.0)
    );
    assert!(replanned.tile_corridor().iter().any(|stamp| {
        original_route
            .iter()
            .any(|old| old.coord == stamp.coord && old.generation != stamp.generation)
    }));
    for _ in 0..500 {
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
        step(&mut app);
    }
    let final_position = app.world().get::<Transform3d>(agent).unwrap().translation;
    assert!(
        final_position.xz().distance(goal.xz()) < 0.25,
        "agent stopped at {final_position:?}"
    );
    assert!(app.world().get::<NavAgent3d>(agent).unwrap().is_finished());
}

fn assert_dirty(app: &App, changed: &[(NavTileCoord, u64)], untouched: &[NavTileCoord]) {
    let dirty = app.world().resource::<DirtyNavTiles>();
    assert_eq!(dirty.queued(), changed.len());
    for &(coord, generation) in changed {
        assert_eq!(
            dirty.desired_generation(coord),
            Some(generation),
            "{coord:?}"
        );
        assert!(!dirty.footprint(coord).is_empty());
    }
    for &coord in untouched {
        assert_eq!(dirty.desired_generation(coord), None, "{coord:?}");
    }
}
