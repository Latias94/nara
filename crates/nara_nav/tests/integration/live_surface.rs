use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Affine2, Quat, Vec2, Vec3};
use nara_nav::{
    hodox::{
        IslandPose2d, IslandPose3d,
        identity::{IslandId, TileCoord},
        verim::{DVec2, DVec3},
    },
    prelude::*,
};
use nara_scene::spatial::Transform;
use std::{sync::Arc, time::Duration};

fn grid(width: u32, depth: u32) -> (NavMesh2dQuery, NavMesh3dQuery) {
    let vertices: Vec<_> = (0..=depth)
        .flat_map(|y| (0..=width).map(move |x| Vec2::new(x as f32, y as f32)))
        .collect();
    let mut faces = vec![];
    for y in 0..depth {
        for x in 0..width {
            let i = y * (width + 1) + x;
            let k = i + width + 1;
            faces.extend([[i, i + 1, k + 1], [i, k + 1, k]]);
        }
    }
    let spatial = vertices.iter().map(|v| Vec3::new(v.x, 0., v.y)).collect();
    (
        NavMesh2dQuery::new(Arc::new(
            NavMesh2dAsset::new(vertices, faces.clone()).unwrap(),
        ))
        .unwrap(),
        NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(spatial, faces).unwrap())).unwrap(),
    )
}
fn xy(x: f32, y: f32) -> Vec2 {
    Vec2::new(x, y)
}
fn xz(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0., z)
}

#[test]
fn local_queries_keep_sheet_radius_and_original_goal_indices() {
    let (planar, spatial) = grid(8, 5);
    macro_rules! check {
        ($q:expr,$p:ident) => {{
            let q = $q;
            let start = $p(0.25, 1.5);
            let goals = [$p(-30., 0.), $p(7., 1.), $p(1., 1.)];
            let (i, path) = q.find_path_to_any(start, &goals, 0.).unwrap();
            assert_eq!(i, 2);
            assert_eq!(path.points().last(), Some(&goals[i]));
            assert!(q.find_path_to_any(start, &[], 0.).is_none());
            let wall = q.distance_to_wall(start, 1.).unwrap();
            assert_eq!(wall.distance, 0.25);
            assert_eq!(wall.point, $p(0., 1.5));
            assert_eq!(wall.normal, $p(-1., 0.));
            assert!(q.distance_to_wall(start, 0.2).is_none());
            let stop = q
                .move_along_surface(start, $p(-1., 1.), SurfaceMotionMode::Stop)
                .unwrap();
            assert_eq!(stop.outcome, SurfaceMotionOutcome::StoppedAtWall);
            assert_eq!(stop.wall_normal, Some(wall.normal));
            assert!(stop.hit_wall.is_some());
            assert!(stop.position.abs_diff_eq($p(0., 1.75), 1e-5));
            let slide = q
                .move_along_surface(start, $p(-1., 1.), SurfaceMotionMode::Slide)
                .unwrap();
            assert!(slide.position.abs_diff_eq($p(0., 2.5), 1e-5), "{slide:?}");
            assert!(slide.visited.len() > 1 && slide.visited[1].entered_via.is_some());
            let mut output = slide;
            let storage = output.visited.as_ptr();
            let walk = q
                .move_along_surface_into(
                    start,
                    $p(-1., 1.),
                    SurfaceMotionMode::Stop,
                    q.filter(),
                    &mut output,
                )
                .unwrap();
            assert_eq!(walk, &stop);
            assert_eq!(walk.visited.as_ptr(), storage);
            assert!(
                q.move_along_surface_into(
                    goals[0],
                    start,
                    SurfaceMotionMode::Slide,
                    q.filter(),
                    &mut output,
                )
                .is_none()
            );
            assert_eq!(output, stop);
            let mut distinct = false;
            for seed in 0..32 {
                let sample = q.random_reachable_point(start, 0.025, seed).unwrap();
                assert_eq!(
                    Some(sample),
                    q.random_reachable_point_with_filter(start, 0.025, seed, q.filter())
                );
                assert!(sample.distance(start) <= 0.025);
                distinct |= sample != start;
            }
            assert!(distinct);
            assert_eq!(q.random_reachable_point(start, 0., 3), Some(start));
        }};
    }
    check!(planar, xy);
    check!(spatial, xz);
}

#[test]
fn folded_surface_consumes_lifted_length_across_the_crease() {
    let vertices = vec![
        xz(0., 0.),
        xz(1., 0.),
        xz(1., 2.),
        xz(0., 2.),
        Vec3::new(3., 2., 0.),
        Vec3::new(3., 2., 2.),
    ];
    let nav = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [1, 4, 5], [1, 5, 2]]).unwrap(),
    ))
    .unwrap();
    let result = nav
        .move_along_surface(xz(0.5, 0.75), Vec3::X * 1.5, SurfaceMotionMode::Stop)
        .unwrap();
    let rise = std::f32::consts::FRAC_1_SQRT_2;
    assert!(
        result
            .position
            .abs_diff_eq(Vec3::new(1. + rise, rise, 0.75), 1e-5)
    );
    assert!(result.visited.len() >= 2);
}

#[test]
fn area_batches_reprice_routes_and_portals_without_replacing_products() {
    let (mut planar, mut spatial) = grid(7, 5);
    planar
        .add_off_mesh_link(OffMeshLink2d {
            start: xy(3.25, 2.5),
            end: xy(6., 1.),
            bidirectional: false,
            cost_multiplier: 100.,
            area: NavAreaId(0),
            tag: 7,
            max_snap_distance: 0.,
        })
        .unwrap();
    spatial
        .add_off_mesh_link(
            OffMeshLink3d {
                start: xz(3.25, 2.5),
                end: xz(6., 1.),
                bidirectional: false,
                cost_multiplier: 100.,
                area: NavAreaId(0),
                tag: 7,
            },
            0.,
        )
        .unwrap();
    macro_rules! check {
        ($q:ident,$p:ident) => {{
            let mut filter = NavQueryFilter::default();
            filter.set_area_cost(NavAreaId(4), 30.).unwrap();
            $q.set_filter(filter);
            let start = $p(0.5, 2.5);
            let goal = $p(6.5, 2.5);
            let old = $q.find_path_to_any(start, &[goal], 0.).unwrap().1;
            assert_eq!(old.points(), [start, goal]);
            let digest = $q.mesh().unwrap().digest();
            let before = $q.view();
            let key = (IslandId(0), TileCoord(0, 0));
            let count = $q.publications().len();
            let bounds = ($p(2.1, 2.1), $p(4.9, 2.9));
            $q.begin_tick(22);
            assert_eq!(
                $q.set_area_in_bounds(bounds.0, bounds.1, NavAreaId(4)),
                Ok(6)
            );
            assert_eq!(
                $q.set_area_in_bounds(bounds.0, bounds.1, NavAreaId(4)),
                Ok(0)
            );
            assert_eq!($q.publications().len(), count + 1);
            let (tick, _, changes, delta) = $q.publications().back().unwrap();
            assert_eq!(*tick, 22);
            assert_eq!(changes.tile_keys, [key]);
            assert!(!delta.portals.is_empty());
            assert_eq!(changes.topology, before.topology_revision());
            assert_eq!(changes.admission.0, before.admission_revision().0 + 1);
            assert!(Arc::ptr_eq(
                before.selected_product(key).unwrap(),
                $q.view().selected_product(key).unwrap()
            ));
            assert!(!$q.is_path_current(&old));
            assert!(
                $q.find_path_to_any(start, &[goal], 0.)
                    .unwrap()
                    .1
                    .points()
                    .len()
                    > 2
            );
            assert_eq!($q.clear_area_overrides(), Ok(6));
            assert_eq!($q.clear_area_overrides(), Ok(0));
            assert_eq!($q.view().topology_revision(), before.topology_revision());
            assert_eq!(
                $q.view().admission_revision().0,
                before.admission_revision().0 + 2
            );
            assert_eq!($q.mesh().unwrap().digest(), digest);
            assert_eq!(
                $q.find_path_to_any(start, &[goal], 0.).unwrap().1.points(),
                [start, goal]
            );
        }};
    }
    check!(planar, xy);
    check!(spatial, xz);
}

#[test]
fn rotated_boxes_cut_diagonals_in_their_own_deck_frame() {
    const DECK: IslandId = IslandId(3);
    const TILE: TileCoord = TileCoord(0, 0);
    let v = vec![xy(0., 0.), xy(12., 0.), xy(12., 12.), xy(0., 12.)];
    let faces = vec![[0, 1, 2], [0, 2, 3]];
    let mut spatial = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::new(v.iter().map(|p| xz(p.x, p.y)).collect(), faces.clone()).unwrap(),
    ))
    .unwrap();
    let mut planar = NavMesh2dQuery::new(Arc::new(NavMesh2dAsset::new(v, faces).unwrap())).unwrap();
    let pose = |x| IslandPose3d::new(DVec3::X * x, 0.).unwrap();
    let tile = spatial.view().tile(TILE).unwrap().clone();
    spatial.mount_island(DECK, pose(20.)).unwrap();
    spatial.mount_tile_on_island(DECK, TILE, tile).unwrap();
    let tile = planar.view().tile(TILE).unwrap().clone();
    planar
        .mount_island(DECK, IslandPose2d::new(DVec2::X * 20., 0.).unwrap())
        .unwrap();
    planar.mount_tile_on_island(DECK, TILE, tile).unwrap();
    let yaw = std::f32::consts::FRAC_PI_4;
    let rect = NavObstacle2d::rectangle(xy(3., 0.25)).with_carve(true);
    assert!(planar.update_obstacles_on_island(
        DECK,
        [(&rect, Affine2::from_angle_translation(-yaw, xy(26., 6.)))]
    ));
    assert!(!planar.contains_point(xy(26., 6.), planar.filter()));
    assert!(planar.contains_point(xy(27.5, 7.5), planar.filter()));
    assert!(planar.contains_point(xy(6., 6.), planar.filter()));
    planar
        .set_island_pose(DECK, IslandPose2d::new(DVec2::X * 30., 0.).unwrap())
        .unwrap();
    assert!(!planar.contains_point(xy(36., 6.), planar.filter()));
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.insert_resource(spatial).unwrap();
    let [ground, _deck] = [(6., IslandId(0)), (26., DECK)].map(|(x, island)| {
        let shape = NavObstacle3d {
            carve: true,
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::new(3., 0.5, 0.25),
            },
            ..Default::default()
        };
        app.world_mut()
            .unwrap()
            .spawn((
                Transform::from_xyz(x, 0.5, 6.).with_rotation(Quat::from_rotation_y(yaw)),
                shape.on_island(island),
            ))
            .id()
    });
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(nav.view().dirty_tile_count(), 0);
    for x in [6., 26.] {
        assert!(nav.project(xz(x, 6.), 0.).is_none());
        assert!(nav.project(xz(x + 1.5, 4.5), 0.).is_none());
        assert!(nav.find_path(xz(x + 1., 8.), xz(x + 2., 7.), 0.).is_some());
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh3dQuery>()
        .set_island_pose(DECK, pose(30.))
        .unwrap();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert!(nav.project(xz(36., 6.), 0.).is_none());
    assert!(nav.project(xz(37.5, 7.5), 0.).is_some());
    // Removing the first input changes the deck obstacle's ordinal, while
    // its unchanged world input still refers to the original deck attachment.
    app.world_mut().unwrap().despawn(ground);
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
    assert!(nav.project(xz(6., 6.), 0.).is_some());
    assert!(nav.project(xz(36., 6.), 0.).is_none());
    let tile = nav.view().tile(TILE).unwrap().clone();
    nav.unmount_island(DECK).unwrap();
    nav.mount_island(DECK, pose(20.)).unwrap();
    nav.mount_tile_on_island(DECK, TILE, tile).unwrap();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert!(nav.project(xz(26., 6.), 0.).is_none());
    assert!(nav.project(xz(27.5, 7.5), 0.).is_some());
}

#[test]
fn orca_splices_one_face_without_search_and_rollback_resumes_the_same_walk() {
    let (planar, spatial) = grid(11, 7);
    macro_rules! exercise {
        ($plugin:ident,$nav:ident,$agent:ident,$metrics:ident,$obstacle:expr,$start:expr,$goal:expr,$wall:expr,$export:ident,$import:ident,$query:ty) => {{
            let mut app = App::new();
            app.add_plugins((AssetPlugin, $plugin)).unwrap();
            app.insert_resource($nav).unwrap();
            let w = app.world_mut().unwrap();
            let id = w
                .spawn((
                    $start,
                    $agent::autonomous($goal)
                        .with_radius(0.3)
                        .with_acceleration(12.)
                        .with_speed(2.4),
                ))
                .id();
            let _obstacle = w.spawn(($wall, $obstacle)).id();
            let faces = |app: &App| {
                app.world()
                    .get::<$agent>(id)
                    .unwrap()
                    .corridor_surfaces()
                    .collect::<Vec<_>>()
            };
            let tick = |app: &mut App| {
                app.step_fixed(Duration::from_millis(50)).unwrap();
                app.world().resource::<$metrics>().searches_performed
            };
            assert_eq!(tick(&mut app), 1);
            let mut spliced = false;
            for _ in 0..125 {
                let before = faces(&app);
                assert_eq!(
                    tick(&mut app),
                    0,
                    "before splice at {:?}",
                    app.world().get::<Transform>(id).unwrap().translation
                );
                let after = faces(&app);
                if after.len() == before.len() + 1
                    && after[1..] == before
                    && !before.contains(&after[0])
                {
                    spliced = true;
                    #[cfg(feature = "rollback")]
                    {
                        use nara_nav::portable;
                        let ids = [id, _obstacle];
                        let bytes = portable::$export(app.world(), &ids).unwrap();
                        let state = *app.world().get::<Transform>(id).unwrap();
                        assert_eq!(
                            tick(&mut app),
                            0,
                            "after splice at {:?}",
                            app.world().get::<Transform>(id).unwrap().translation
                        );
                        let expected = (*app.world().get::<Transform>(id).unwrap(), faces(&app));
                        let world = app.world_mut().unwrap();
                        world
                            .resource_mut::<$query>()
                            .set_area_in_bounds($goal, $goal, NavAreaId(3))
                            .unwrap();
                        world.get_mut::<$agent>(id).unwrap().stop();
                        *world.get_mut::<Transform>(id).unwrap() = state;
                        portable::$import(world, &ids, &bytes, Default::default()).unwrap();
                        assert_eq!(faces(&app), after);
                        assert_eq!(portable::$export(app.world(), &ids).unwrap(), bytes);
                        assert_eq!(
                            tick(&mut app),
                            0,
                            "after restore at {:?}",
                            app.world().get::<Transform>(id).unwrap().translation
                        );
                        assert_eq!(
                            (*app.world().get::<Transform>(id).unwrap(), faces(&app)),
                            expected
                        );
                    }
                    break;
                }
            }
            assert!(
                spliced,
                "{} never left its planned corridor",
                stringify!($agent)
            );
            for _ in 0..180 {
                assert_eq!(
                    tick(&mut app),
                    0,
                    "finishing at {:?}",
                    app.world().get::<Transform>(id).unwrap().translation
                );
            }
            assert!(app.world().get::<$agent>(id).unwrap().is_finished());
        }};
    }
    exercise!(
        Nav2dPlugin,
        planar,
        NavAgent2d,
        NavStepMetrics2d,
        NavObstacle2d::circle(0.55),
        Transform::from_xy(1., 3.5),
        xy(10., 3.5),
        Transform::from_xy(5.5, 3.5),
        export_2d,
        import_2d,
        NavMesh2dQuery
    );
    exercise!(
        Nav3dPlugin,
        spatial,
        NavAgent3d,
        NavStepMetrics3d,
        NavObstacle3d::cylinder(0.55, 1.75),
        Transform::from_xyz(1., 0., 3.5),
        xz(10., 3.5),
        Transform::from_xyz(5.5, 0.875, 3.5),
        export_3d,
        import_3d,
        NavMesh3dQuery
    );
}

#[test]
fn repricing_keeps_agents_moving_and_respects_auto_repath() {
    let (mut planar, mut spatial) = grid(7, 5);
    let area = NavAreaId(4);
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(area, 30.).unwrap();
    planar.set_filter(filter.clone());
    spatial.set_filter(filter);
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(planar);
    world.insert_resource(spatial);
    let agents = [false, true].map(|auto| {
        let a = world
            .spawn((
                Transform::from_xy(0.5, 2.5),
                NavAgent2d::autonomous(xy(6.5, 2.5))
                    .with_radius(0.)
                    .with_speed(1.)
                    .with_auto_repath(auto),
            ))
            .id();
        let b = world
            .spawn((
                Transform::from_xyz(0.5, 0., 2.5),
                NavAgent3d::autonomous(xz(6.5, 2.5))
                    .with_radius(0.)
                    .with_speed(1.)
                    .with_auto_repath(auto),
            ))
            .id();
        (a, b)
    });
    let dt = Duration::from_millis(50);
    app.step_fixed(dt).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<NavMesh2dQuery>()
        .set_area_in_bounds(xy(2.1, 2.1), xy(4.9, 2.9), area)
        .unwrap();
    world
        .resource_mut::<NavMesh3dQuery>()
        .set_area_in_bounds(xz(2.1, 2.1), xz(4.9, 2.9), area)
        .unwrap();
    app.step_fixed(dt).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<NavStepMetrics2d>().searches_performed, 1);
    assert_eq!(world.resource::<NavStepMetrics3d>().searches_performed, 1);
    for (i, (a, b)) in agents.iter().copied().enumerate() {
        assert_eq!(
            world.get::<NavAgent2d>(a).unwrap().remaining().len() > 1,
            i == 1
        );
        assert_eq!(
            world.get::<NavAgent3d>(b).unwrap().remaining().len() > 1,
            i == 1
        );
    }
    for _ in 0..175 {
        app.step_fixed(dt).unwrap();
    }
    for (a, b) in agents {
        assert!(app.world().get::<NavAgent2d>(a).unwrap().is_finished());
        assert!(app.world().get::<NavAgent3d>(b).unwrap().is_finished());
    }
}
