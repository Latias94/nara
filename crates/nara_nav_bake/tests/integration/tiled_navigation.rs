use std::time::Duration;

use glam::Vec3Swizzles;
use nara_app::App;
use nara_core::{Vec2, Vec3};
use nara_nav::{
    NavAgent3d, NavMeshTile3d, NavObstacle3d, NavObstacleShape3d, NavTileBakeError,
    NavTileBakeRequest, NavTileBaker, NavTileConfig, NavTileCoord, TiledNavMesh3d,
    TiledNavMesh3dPlugin, TiledNavMeshBakeSettings, TiledNavMeshStats,
};
use nara_nav_bake::{NavBake3dGeometry, RerecastTileBaker};
use nara_scene::spatial::Transform3d;

fn point(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0.0, z)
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

fn arena() -> NavBake3dGeometry {
    let mut geometry = NavBake3dGeometry::default();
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

fn baked_config() -> NavTileConfig {
    NavTileConfig {
        tile_border: 0.75,
        tile_size: 4.0,
        origin: Vec2::splat(-4.0),
        ..Default::default()
    }
}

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

#[test]
fn rerecast_obstacle_rebakes_only_overlapping_tiles_and_agents_replan_around_it() {
    use std::{sync::mpsc, time::Instant};

    struct ReportingBaker(RerecastTileBaker, mpsc::Sender<()>);

    impl NavTileBaker for ReportingBaker {
        fn bake(
            &self,
            coord: NavTileCoord,
            request: NavTileBakeRequest,
        ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
            let result = self.0.bake(coord, request);
            let _ = self.1.send(());
            result
        }
    }

    let baker = RerecastTileBaker::new(arena(), Default::default()).unwrap();
    let (baked, completed) = mpsc::channel();
    let grid = baker
        .bake_initial(baked_config())
        .unwrap()
        .with_baker(ReportingBaker(baker, baked));
    let originals: Vec<_> = (-1..=2)
        .flat_map(|x| (-1..=2).map(move |z| NavTileCoord::new(x, z)))
        .filter_map(|coord| {
            grid.tile_generation(coord)
                .map(|generation| (coord, generation))
        })
        .collect();
    let mut app = App::new();
    app.insert_resource(grid).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_limits(2, 2))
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
        let dirty = app.world().resource::<TiledNavMesh3d>().dirty_tiles();
        for coord in [NavTileCoord::new(1, 0), NavTileCoord::new(1, 1)] {
            assert!(
                dirty.desired_generation(coord)
                    > app
                        .world()
                        .resource::<TiledNavMesh3d>()
                        .tile_generation(coord),
                "{coord:?}"
            );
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
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reported = 0;
    loop {
        frame(&mut app);
        let stats = app.world().resource::<TiledNavMeshStats>();
        if stats.dirty_queue_len == 0 && stats.in_flight_bakes == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "tile swaps did not publish");
        if reported <= stats.completed_swaps {
            completed
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("the background tile bake did not complete");
            reported += 1;
        } else {
            // The notification precedes the task returning its result to the dispatcher.
            std::thread::yield_now();
        }
    }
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
    let current = app.world().resource::<TiledNavMesh3d>();
    assert!(
        replanned
            .tile_corridor()
            .iter()
            .all(|stamp| { current.tile_generation(stamp.coord) == Some(stamp.generation) })
    );
    assert!(replanned.tile_corridor().iter().any(|stamp| {
        originals
            .iter()
            .any(|(coord, generation)| *coord == stamp.coord && stamp.generation > *generation)
    }));
    for _ in 0..500 {
        if app.world().get::<NavAgent3d>(agent).unwrap().is_finished() {
            break;
        }
        step(&mut app);
    }
    let final_position = app.world().get::<Transform3d>(agent).unwrap().translation;
    let state = app.world().get::<NavAgent3d>(agent).unwrap();
    assert!(
        final_position.xz().distance(goal.xz()) < 0.25,
        "agent stopped at {final_position:?}, remaining {:?}, velocity {:?}",
        state.remaining(),
        state.velocity(),
    );
    assert!(state.is_finished());
}
