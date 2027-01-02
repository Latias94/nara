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
fn tiled_surfaces_cross_seams_and_rebuild_only_the_carved_tile() {
    let vertices = [xy(0., 0.), xy(16., 0.), xy(16., 4.), xy(0., 4.)];
    // Mixed winding exercises the same normalization as a standalone asset.
    let faces = vec![[0, 1, 2], [0, 3, 2]];
    let mesh = NavMesh2dAsset::new_tiled(vertices.into(), faces.clone(), Vec2::ZERO, 4.).unwrap();
    assert_eq!(mesh.bundle().tiles.len(), 4);
    assert!(mesh.triangles().len() > faces.len());
    let mut nav = NavMesh2dQuery::new(Arc::new(mesh)).unwrap();
    let route = |q: &NavMesh2dQuery| q.find_path(xy(1., 2.), xy(15., 2.), q.filter()).unwrap();
    assert_eq!(route(&nav).points().last(), Some(&xy(15., 2.)));
    let before = nav.view();
    let obstacle = NavObstacle2d::rectangle(Vec2::splat(0.5)).with_carve(true);
    nav.update_obstacles([(&obstacle, Affine2::from_translation(xy(6., 2.)))]);
    assert_eq!(nav.view().dirty_tile_count(), 0);
    assert!(!nav.contains_point(xy(6., 2.), nav.filter()));
    assert!(route(&nav).points().len() > 2);
    let after = nav.view();
    for (&key, tile) in before.tiles().iter() {
        assert_eq!(
            Arc::ptr_eq(tile, after.tiles().get(&key).unwrap()),
            key.1 != TileCoord(1, 0)
        );
    }
    let mesh =
        NavMesh3dAsset::new_tiled(vertices.map(|v| xz(v.x, v.y)).into(), faces, Vec2::ZERO, 4.)
            .unwrap();
    assert_eq!(mesh.bundle().tiles.len(), 4);
    let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    assert!(nav.find_path(xz(1., 2.), xz(15., 2.), 0.).is_some());
}

#[test]
fn tiled_grids_reject_invalid_parameters_and_source_geometry() {
    use nara_nav::NavMeshError;
    let points = vec![Vec2::ZERO, Vec2::X, Vec2::Y];
    for (origin, size) in [
        (Vec2::NAN, 1.),
        (Vec2::ZERO, 0.),
        (Vec2::ZERO, -1.),
        (Vec2::ZERO, f32::INFINITY),
        (Vec2::ZERO, f32::NAN),
    ] {
        assert_eq!(
            NavMesh2dAsset::new_tiled(points.clone(), vec![[0, 1, 2]], origin, size).unwrap_err(),
            NavMeshError::InvalidTileGrid
        );
    }
    for face in [[0, 1, 3], [0, 1, 0]] {
        assert_eq!(
            NavMesh2dAsset::new_tiled(points.clone(), vec![face], Vec2::ZERO, 1.).unwrap_err(),
            NavMesh2dAsset::new(points.clone(), vec![face]).unwrap_err()
        );
    }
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

#[test]
fn full_planar_route_depends_on_deck_translation_and_rotation() {
    let (mut nav, _) = grid(6, 4);
    let id = IslandId(2);
    let coord = TileCoord(0, 0);
    let tile = nav.view().tile(coord).unwrap().clone();
    nav.mount_island(id, IslandPose2d::new(DVec2::X * 10., 0.).unwrap())
        .unwrap();
    nav.mount_tile_on_island(id, coord, tile).unwrap();
    let stationary = nav.find_path(xy(1., 1.), xy(4., 1.), nav.filter()).unwrap();
    let mut route = nav
        .find_path(xy(11., 1.), xy(14., 1.), nav.filter())
        .unwrap();
    for yaw in [0., std::f64::consts::FRAC_PI_2] {
        let pose = IslandPose2d::new(DVec2::X * 20., yaw).unwrap();
        nav.set_island_pose(id, pose).unwrap();
        assert!(nav.is_path_current(&stationary));
        assert!(!nav.is_path_current(&route));
        let mut agent = NavAgent2d::default();
        agent.follow_path(route.clone());
        let start = route.points()[0];
        assert_eq!(agent.advance_with_query(&nav, start, 10.), start);
        assert_eq!(agent.path_status(), NavPathStatus::Invalidated);
        route = nav.pull_funnel(&route).unwrap();
        assert!(nav.is_path_current(&route));
        let expected = pose.local_to_world(DVec2::new(4., 1.));
        assert_eq!(
            route.points().last(),
            Some(&xy(expected.x as f32, expected.y as f32))
        );
    }
}

#[cfg(feature = "rollback")]
#[test]
fn planar_deck_checkpoint_remaps_attachments_and_replays_the_next_tick() {
    use nara_nav::portable::{export_2d, import_2d};
    let deck = IslandId(3);
    let pose = |x| IslandPose2d::new(DVec2::X * x, 0.).unwrap();
    let build = |mount: bool| {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
        let vertices = vec![xy(0., 0.), xy(12., 0.), xy(12., 12.), xy(0., 12.)];
        let mut nav = NavMesh2dQuery::new(Arc::new(
            NavMesh2dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3]]).unwrap(),
        ))
        .unwrap();
        if mount {
            let coord = TileCoord(0, 0);
            let tile = nav.view().tile(coord).unwrap().clone();
            nav.mount_island(deck, pose(20.)).unwrap();
            nav.mount_tile_on_island(deck, coord, tile).unwrap();
        }
        app.insert_resource(nav).unwrap();
        let w = app.world_mut().unwrap();
        if !mount {
            w.spawn_empty();
        }
        let e = w
            .spawn((
                Transform::from_xy(26., 6.)
                    .with_rotation(Quat::from_rotation_z(-std::f32::consts::FRAC_PI_4)),
                NavObstacle2d::rectangle(xy(3., 0.25))
                    .with_carve(true)
                    .on_island(deck),
            ))
            .id();
        (app, e)
    };
    let (mut a, e) = build(true);
    let (mut b, f) = build(false);
    let dt = Duration::from_millis(20);
    for app in [&mut a, &mut b] {
        app.step_fixed(dt).unwrap();
    }
    a.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_island_pose(deck, pose(30.))
        .unwrap();
    let bytes = export_2d(a.world(), &[e]).unwrap();
    import_2d(b.world_mut().unwrap(), &[f], &bytes, Default::default()).unwrap();
    assert_eq!(export_2d(b.world(), &[f]).unwrap(), bytes);
    for app in [&mut a, &mut b] {
        app.step_fixed(dt).unwrap();
        let nav = app.world().resource::<NavMesh2dQuery>();
        assert!(!nav.contains_point(xy(36., 6.), nav.filter()));
        assert!(nav.contains_point(xy(37.5, 7.5), nav.filter()));
    }
    assert_eq!(
        export_2d(a.world(), &[e]).unwrap(),
        export_2d(b.world(), &[f]).unwrap()
    );
}

#[test]
fn exact_affine_rejects_route_commit_before_either_cursor_moves() {
    use nara_scene::spatial::SpatialAffineOverride;
    let (planar, spatial) = grid(7, 4);
    macro_rules! check {
        ($plugin:ident,$query:ident,$agent:ident,$p:ident,$t:expr) => {{
            let mut app = App::new();
            app.add_plugins((AssetPlugin, $plugin)).unwrap();
            let path = $query
                .find_path_to_any($p(0.5, 0.5), &[$p(5.5, 0.5)], 0.)
                .unwrap()
                .1;
            let mut agent = $agent::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(50.)
                .with_acceleration(0.)
                .with_radius(0.);
            agent.follow_path(path);
            let faces = agent.corridor_surfaces().collect::<Vec<_>>();
            let points = agent.remaining().to_vec();
            app.insert_resource($query).unwrap();
            let t = $t;
            let e = app
                .world_mut()
                .unwrap()
                .spawn((t, SpatialAffineOverride(t.affine().as_daffine3()), agent))
                .id();
            app.step_fixed(Duration::from_millis(100)).unwrap();
            let agent = app.world().get::<$agent>(e).unwrap();
            assert_eq!(agent.corridor_surfaces().collect::<Vec<_>>(), faces);
            assert_eq!(agent.remaining(), points);
            assert_eq!(app.world().get::<Transform>(e), Some(&t));
        }};
    }
    check!(
        Nav2dPlugin,
        planar,
        NavAgent2d,
        xy,
        Transform::from_xy(0.5, 0.5)
    );
    check!(
        Nav3dPlugin,
        spatial,
        NavAgent3d,
        xz,
        Transform::from_xyz(0.5, 0., 0.5)
    );
}

#[test]
fn retained_stationary_routes_reference_the_new_faces_after_a_distant_cut() {
    let planar = NavMesh2dQuery::new(Arc::new(
        NavMesh2dAsset::new(
            vec![Vec2::ZERO, Vec2::X * 12., Vec2::Y * 12.],
            vec![[0, 1, 2]],
        )
        .unwrap(),
    ))
    .unwrap();
    let spatial = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::new(
            vec![Vec3::ZERO, Vec3::X * 12., Vec3::Z * 12.],
            vec![[0, 1, 2]],
        )
        .unwrap(),
    ))
    .unwrap();
    macro_rules! check {
        ($plugin:ident,$nav:ident,$query:ty,$agent:ident,$goal:expr,$start:expr,$shape:expr,$wall:expr) => {{
            let mut app = App::new();
            app.add_plugins((AssetPlugin, $plugin)).unwrap();
            app.insert_resource($nav).unwrap();
            let entity = app
                .world_mut()
                .unwrap()
                .spawn(($start, $agent::autonomous($goal).with_speed(0.)))
                .id();
            let dt = Duration::from_millis(20);
            app.step_fixed(dt).unwrap();
            let old = app
                .world()
                .get::<$agent>(entity)
                .unwrap()
                .corridor_surfaces()
                .collect::<Vec<_>>();
            app.world_mut().unwrap().spawn(($wall, $shape));
            app.step_fixed(dt).unwrap();
            let view = app.world().resource::<$query>().view();
            let agent = app.world().get::<$agent>(entity).unwrap();
            assert!(agent.has_path());
            let current = agent.corridor_surfaces().collect::<Vec<_>>();
            assert!(!current.is_empty());
            assert!(
                current
                    .iter()
                    .all(|&key| view.resolve_surface(key).is_some_and(|f| !f.masked))
            );
            assert_ne!(old, current);
        }};
    }
    check!(
        Nav2dPlugin,
        planar,
        NavMesh2dQuery,
        NavAgent2d,
        xy(5.5, 0.5),
        Transform::from_xy(0.5, 0.5),
        NavObstacle2d::rectangle(Vec2::splat(0.125)).with_carve(true),
        Transform::from_xy(2.5, 3.5)
    );
    check!(
        Nav3dPlugin,
        spatial,
        NavMesh3dQuery,
        NavAgent3d,
        xz(5.5, 0.5),
        Transform::from_xyz(0.5, 0., 0.5),
        NavObstacle3d {
            carve: true,
            shape: NavObstacleShape3d::Box {
                half_extents: Vec3::splat(0.125)
            },
            ..Default::default()
        },
        Transform::from_xyz(2.5, 0., 3.5)
    );
}

#[cfg(feature = "rollback")]
#[test]
fn shared_portal_carves_round_trip_after_one_update() {
    use nara_nav::portable::{export_2d, export_3d, import_2d, import_3d};
    let vertices = (0..=4)
        .flat_map(|i| [xy(i as f32 * 4., 0.), xy(i as f32 * 4., 4.)])
        .collect::<Vec<_>>();
    let faces = (0..4)
        .flat_map(|i| {
            let j = 2 * i;
            [[j, j + 2, j + 3], [j, j + 3, j + 1]]
        })
        .collect::<Vec<_>>();
    let planar = Arc::new(
        NavMesh2dAsset::new_tiled(vertices.clone(), faces.clone(), Vec2::ZERO, 4.).unwrap(),
    );
    let spatial = Arc::new(
        NavMesh3dAsset::new_tiled(
            vertices.iter().map(|p| xz(p.x, p.y)).collect(),
            faces,
            Vec2::ZERO,
            4.,
        )
        .unwrap(),
    );
    let build = || {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
            .unwrap();
        app.insert_resource(NavMesh2dQuery::new(planar.clone()).unwrap())
            .unwrap();
        app.insert_resource(NavMesh3dQuery::new(spatial.clone()).unwrap())
            .unwrap();
        let world = app.world_mut().unwrap();
        // Each seam yields one coupled publication. Both groups finish in this tick.
        let ids = [4., 12.]
            .into_iter()
            .flat_map(|x| {
                let a = world
                    .spawn((
                        Transform::from_xy(x, 2.),
                        NavObstacle2d::rectangle(Vec2::splat(0.5)).with_carve(true),
                    ))
                    .id();
                let b = world
                    .spawn((
                        Transform::from_xyz(x, 0., 2.),
                        NavObstacle3d {
                            shape: NavObstacleShape3d::Box {
                                half_extents: Vec3::splat(0.5),
                            },
                            carve: true,
                            ..Default::default()
                        },
                    ))
                    .id();
                [a, b]
            })
            .collect::<Vec<_>>();
        (app, ids)
    };
    let (mut source, ids) = build();
    let (mut target, restored) = build();
    source.step_fixed(Duration::from_millis(20)).unwrap();
    let world = source.world();
    let xy_nav = world.resource::<NavMesh2dQuery>();
    let xz_nav = world.resource::<NavMesh3dQuery>();
    assert_eq!(xy_nav.view().dirty_tile_count(), 0);
    assert_eq!(xz_nav.view().dirty_tile_count(), 0);
    for history in [xy_nav.publications(), xz_nav.publications()] {
        let mut last = history.iter().rev();
        let second = last.next().unwrap();
        let first = last.next().unwrap();
        assert_eq!(first.0, second.0);
        for entry in [first, second] {
            assert!(!entry.3.portals.is_empty());
            // Both publications modify the neighborhood of the middle seam.
            for x in [1, 2] {
                assert!(entry.2.static_tiles().any(|tile| tile == TileCoord(x, 0)));
            }
        }
    }
    for x in [3.75, 4.25, 11.75, 12.25] {
        assert!(!xy_nav.contains_point(xy(x, 2.), xy_nav.filter()));
        assert_eq!(xz_nav.project(xz(x, 2.), 0.), None);
    }
    let a = export_2d(world, &ids).unwrap();
    let b = export_3d(world, &ids).unwrap();
    let world = target.world_mut().unwrap();
    import_2d(world, &restored, &a, Default::default()).unwrap();
    import_3d(world, &restored, &b, Default::default()).unwrap();
    assert_eq!(
        xy_nav.publications(),
        world.resource::<NavMesh2dQuery>().publications()
    );
    assert_eq!(
        xz_nav.publications(),
        world.resource::<NavMesh3dQuery>().publications()
    );
    assert_eq!(export_2d(world, &restored).unwrap(), a);
    assert_eq!(export_3d(world, &restored).unwrap(), b);
}

#[test]
fn transform_external_displacement_across_portal_with_tightened_filter_advances_3d_corridor() {
    let vertices = vec![xz(0., 0.), xz(8., 0.), xz(8., 4.), xz(0., 4.)];
    let asset =
        NavMesh3dAsset::new_tiled(vertices, vec![[0, 1, 2], [0, 2, 3]], Vec2::ZERO, 4.).unwrap();
    let mut nav = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
    assert!(
        nav.set_area_in_bounds(xz(0.1, 0.1), xz(3.9, 3.9), NavAreaId(1))
            .unwrap()
            > 0
    );

    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.insert_resource(nav).unwrap();
    let start = xz(1.0, 2.0);
    let goal = xz(7.0, 2.0);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal)
                .with_radius(0.25)
                .with_speed(2.0)
                .with_acceleration(0.0)
                .with_auto_repath(false),
        ))
        .id();
    let dt = Duration::from_millis(50);
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world()
            .resource::<NavStepMetrics3d>()
            .searches_performed,
        1
    );
    let before_faces: Vec<_> = app
        .world()
        .get::<NavAgent3d>(entity)
        .unwrap()
        .corridor_surfaces()
        .collect();
    assert_eq!(before_faces[0].tile, TileCoord(0, 0));
    assert!(before_faces.iter().any(|k| k.tile == TileCoord(1, 0)));

    // Externally move the Transform agent across the tile portal onto Tile(1, 0)
    // and disallow the departed area (NavAreaId(1)) on the very same tick.
    let pushed = xz(5.0, 2.0);
    {
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform>(entity).unwrap().translation = pushed;
        let mut filter = NavQueryFilter::default();
        filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
        world.resource_mut::<NavMesh3dQuery>().set_filter(filter);
    }
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world()
            .resource::<NavStepMetrics3d>()
            .searches_performed,
        0
    );
    let agent = app.world().get::<NavAgent3d>(entity).unwrap();
    assert_eq!(agent.path_status(), NavPathStatus::Following);
    assert!(agent.velocity().x > 0.0);
    let after_faces: Vec<_> = agent.corridor_surfaces().collect();
    assert!(!after_faces.is_empty());
    assert!(after_faces.iter().all(|k| k.tile == TileCoord(1, 0)));
    assert!(app.world().get::<Transform>(entity).unwrap().translation.x > pushed.x);

    for _ in 0..40 {
        app.step_fixed(dt).unwrap();
    }
    let agent = app.world().get::<NavAgent3d>(entity).unwrap();
    let final_pos = app.world().get::<Transform>(entity).unwrap().translation;
    assert!(
        agent.is_finished(),
        "status={:?} pos={final_pos:?} rem={:?}",
        agent.path_status(),
        agent.remaining(),
    );
    assert!(final_pos.abs_diff_eq(goal, 1e-4));
}

#[test]
fn transform_external_displacement_across_multi_sheet_ramp_with_tightened_filter_advances_corridor()
{
    // Two vertically overlapping sheets in Tile(0, 0):
    // - Lower floor (y = 0, x in [0, 2], z in [0, 2]) + 45 deg ramp (x in [2, 5], z in [0, 2])
    // - Upper landing (y = 3, x in [5, 7], z in [0, 4]), upper walkway (z in [2.5, 4]),
    //   and upper balcony (y = 3, x in [0, 2], z in [0, 2.5]) directly above the lower floor.
    let vertices = vec![
        Vec3::new(0.0, 0.0, 0.0), // 0: lower floor
        Vec3::new(2.0, 0.0, 0.0), // 1
        Vec3::new(2.0, 0.0, 2.0), // 2
        Vec3::new(0.0, 0.0, 2.0), // 3
        Vec3::new(5.0, 3.0, 0.0), // 4: ramp top / landing
        Vec3::new(5.0, 3.0, 2.0), // 5
        Vec3::new(7.0, 3.0, 0.0), // 6
        Vec3::new(7.0, 3.0, 2.0), // 7
        Vec3::new(5.0, 3.0, 2.5), // 8: landing / walkway gap
        Vec3::new(7.0, 3.0, 2.5), // 9
        Vec3::new(7.0, 3.0, 4.0), // 10
        Vec3::new(5.0, 3.0, 4.0), // 11
        Vec3::new(2.0, 3.0, 2.5), // 12: upper walkway / balcony
        Vec3::new(2.0, 3.0, 4.0), // 13
        Vec3::new(0.0, 3.0, 4.0), // 14
        Vec3::new(0.0, 3.0, 2.5), // 15
        Vec3::new(0.0, 3.0, 0.0), // 16: upper balcony over lower floor
        Vec3::new(2.0, 3.0, 0.0), // 17
    ];
    let faces: Vec<_> = [
        [0, 1, 2, 3],
        [1, 4, 5, 2],
        [4, 6, 7, 5],
        [5, 7, 9, 8],
        [8, 9, 10, 11],
        [12, 8, 11, 13],
        [15, 12, 13, 14],
        [16, 17, 12, 15],
    ]
    .into_iter()
    .flat_map(|[a, b, c, d]| [[a, b, c], [a, c, d]])
    .collect();
    let asset = NavMesh3dAsset::new_tiled(vertices, faces, Vec2::ZERO, 4.0).unwrap();
    let mut nav = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
    // Mark Tile(0, 0) lower floor + lower ramp (below upper sheet y = 3) as NavAreaId(1).
    assert!(
        nav.set_area_in_bounds(
            Vec3::new(0.1, -0.5, 0.1),
            Vec3::new(3.9, 2.5, 1.9),
            NavAreaId(1),
        )
        .unwrap()
            > 0
    );

    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.insert_resource(nav).unwrap();
    let start = Vec3::new(2.5, 0.5, 1.0);
    let goal = Vec3::new(1.0, 3.0, 1.0);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(start),
            NavAgent3d::autonomous(goal)
                .with_radius(0.25)
                .with_speed(2.0)
                .with_acceleration(0.0)
                .with_auto_repath(false),
        ))
        .id();
    let dt = Duration::from_millis(50);
    app.step_fixed(dt).unwrap();
    let before_faces: Vec<_> = app
        .world()
        .get::<NavAgent3d>(entity)
        .unwrap()
        .corridor_surfaces()
        .collect();
    assert_eq!(before_faces[0].tile, TileCoord(0, 0));
    assert!(before_faces.iter().any(|k| k.tile == TileCoord(1, 0)));

    // Push the Transform agent up the coplanar ramp across the Tile(0, 0) -> Tile(1, 0) portal
    // onto Tile(1, 0) (NavAreaId(0)) while disallowing NavAreaId(1) on the same tick.
    let landing = Vec3::new(4.5, 2.5, 1.0);
    {
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform>(entity).unwrap().translation = landing;
        let mut filter = NavQueryFilter::default();
        filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
        world.resource_mut::<NavMesh3dQuery>().set_filter(filter);
    }
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world()
            .resource::<NavStepMetrics3d>()
            .searches_performed,
        0
    );
    let agent = app.world().get::<NavAgent3d>(entity).unwrap();
    assert_eq!(agent.path_status(), NavPathStatus::Following);
    let after_faces: Vec<_> = agent.corridor_surfaces().collect();
    assert!(!after_faces.is_empty());
    assert_eq!(after_faces[0].tile, TileCoord(1, 0));
    assert!(after_faces.len() < before_faces.len());
    assert!(agent.velocity().length() > 0.0);
    assert!(app.world().get::<Transform>(entity).unwrap().translation.y > landing.y);

    // Continue all the way onto the upper sheet directly above the closed lower floor.
    for _ in 0..100 {
        app.step_fixed(dt).unwrap();
        if app.world().get::<NavAgent3d>(entity).unwrap().is_finished() {
            break;
        }
    }
    assert_eq!(
        app.world()
            .resource::<NavStepMetrics3d>()
            .searches_performed,
        0
    );
    let agent = app.world().get::<NavAgent3d>(entity).unwrap();
    let final_pos = app.world().get::<Transform>(entity).unwrap().translation;
    assert!(
        agent.is_finished(),
        "status={:?} pos={final_pos:?} rem={:?}",
        agent.path_status(),
        agent.remaining(),
    );
    assert!(final_pos.abs_diff_eq(goal, 1e-4));
}

#[test]
fn moving_island_external_push_advances_corridor_in_transform_and_velocity_modes() {
    const DECK: IslandId = IslandId(3);
    // Multi-cell single-tile deck so all internal portals stay live when mounted on the island.
    let (_, deck_mesh) = grid(8, 4);
    let deck_tile = deck_mesh.view().tile(TileCoord(0, 0)).unwrap().clone();
    let initial_pose = IslandPose3d::new(DVec3::new(20., 0., 0.), 0.).unwrap();
    let moved_pose =
        IslandPose3d::new(DVec3::new(30., 0., 5.), std::f64::consts::FRAC_PI_2).unwrap();
    let to_vec3 = |p: DVec3| Vec3::new(p.x as f32, p.y as f32, p.z as f32);

    for mode in [MotionMode::Transform, MotionMode::Velocity] {
        let (_, mut nav) = grid(4, 4);
        nav.mount_island(DECK, initial_pose).unwrap();
        nav.mount_tile_on_island(DECK, TileCoord(0, 0), deck_tile.clone())
            .unwrap();

        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
        app.insert_resource(nav).unwrap();
        let start = to_vec3(initial_pose.local_to_world(DVec3::new(0.5, 0.0, 2.0)));
        let goal = to_vec3(initial_pose.local_to_world(DVec3::new(7.5, 0.0, 2.0)));
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_translation(start),
                NavAgent3d::autonomous(goal)
                    .with_motion_mode(mode)
                    .with_radius(0.0)
                    .with_speed(2.0)
                    .with_acceleration(0.0)
                    .with_auto_repath(false),
            ))
            .id();
        let dt = Duration::from_millis(50);
        app.step_fixed(dt).unwrap();
        let before: Vec<_> = app
            .world()
            .get::<NavAgent3d>(entity)
            .unwrap()
            .corridor_surfaces()
            .collect();
        assert_eq!(before[0].island, DECK);
        assert!(
            before.len() >= 8,
            "expected multi-face deck corridor: {before:?}"
        );

        // Move and rotate the deck while pushing the agent across several internal
        // portals from local x = 0.5 to local x = 5.5.
        let pushed_local = DVec3::new(5.5, 0.0, 2.0);
        let expected_after_push = to_vec3(moved_pose.local_to_world(pushed_local));
        let expected_goal = to_vec3(moved_pose.local_to_world(DVec3::new(7.5, 0.0, 2.0)));
        {
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<NavMesh3dQuery>()
                .set_island_pose(DECK, moved_pose)
                .unwrap();
            world.get_mut::<Transform>(entity).unwrap().translation = match mode {
                // Transform mode receives impulses in the prior deck frame before carry().
                MotionMode::Transform => to_vec3(initial_pose.local_to_world(pushed_local)),
                // Velocity mode's external controller owns the world pose in the new deck frame.
                MotionMode::Velocity => expected_after_push,
                MotionMode::Manual => unreachable!(),
            };
        }

        app.step_fixed(dt).unwrap();
        assert_eq!(
            app.world()
                .resource::<NavStepMetrics3d>()
                .searches_performed,
            0,
            "mode={mode:?}"
        );
        let agent = app.world().get::<NavAgent3d>(entity).unwrap();
        assert_eq!(
            agent.path_status(),
            NavPathStatus::Following,
            "mode={mode:?}"
        );
        let after: Vec<_> = agent.corridor_surfaces().collect();
        assert!(!after.is_empty(), "mode={mode:?}");
        assert!(
            after.len() < before.len() && after[0].island == DECK && after[0] != before[0],
            "mode={mode:?} before_len={} after={after:?}",
            before.len()
        );
        let expected_dir = (expected_goal - expected_after_push).normalize();
        if mode == MotionMode::Transform {
            let moved_pos = app.world().get::<Transform>(entity).unwrap().translation;
            let step = moved_pos - expected_after_push;
            assert!(
                step.dot(expected_dir) > 0.05,
                "expected forward step along rotated deck, got {step:?} vs {expected_dir:?}"
            );
        } else {
            assert!(
                agent.desired_velocity().length() > 0.0,
                "Velocity mode should publish steering velocity after moving-deck Observe"
            );
        }
    }
}

#[test]
fn forbidden_zone_external_knockback_never_splices_forbidden_area_and_replans_cleanly() {
    // Zone A: x in [0, 2], Zone B (Area 1, forbidden): x in [2, 5] & z/y in [0, 3],
    // Detour D (Area 0): x in [2, 5] & z/y in [3, 5], Zone C (Area 0): x in [5, 7].
    let (mut planar, mut spatial) = grid(7, 5);
    let lava = NavAreaId(1);
    assert!(
        planar
            .set_area_in_bounds(xy(2.1, 0.1), xy(4.9, 2.9), lava)
            .unwrap()
            > 0
    );
    assert!(
        spatial
            .set_area_in_bounds(xz(2.1, 0.1), xz(4.9, 2.9), lava)
            .unwrap()
            > 0
    );
    let mut allowed_only = NavQueryFilter::default();
    allowed_only.area_mask = NavAreaMask::from_area(NavAreaId(0));
    planar.set_filter(allowed_only.clone());
    spatial.set_filter(allowed_only.clone());

    macro_rules! check_knockback {
        ($plugin:ident, $query_ty:ty, $agent_ty:ident, $nav:expr, $p:ident, $tf:expr, $pos_of:expr, $set_pos:expr, $in_lava:expr) => {{
            let mut app = App::new();
            app.add_plugins((AssetPlugin, $plugin)).unwrap();
            app.insert_resource($nav).unwrap();
            let dt = Duration::from_millis(50);

            // Agent 1 plans a short route inside Zone A; Agent 2 plans the detour A -> D -> C.
            let a_start = $p(1.5, 1.5);
            let a_goal = $p(0.5, 1.5);
            let c_start = $p(1.5, 0.5);
            let c_goal = $p(6.5, 1.5);
            let knock_to_c_1 = $p(6.0, 1.5);
            let knock_to_c_2 = $p(6.0, 0.5);
            let (e1, e2) = {
                let w = app.world_mut().unwrap();
                let e1 = w
                    .spawn((
                        $tf(a_start),
                        $agent_ty::autonomous(a_goal)
                            .with_radius(0.25)
                            .with_speed(2.0)
                            .with_acceleration(0.0)
                            .with_auto_repath(true),
                    ))
                    .id();
                let e2 = w
                    .spawn((
                        $tf(c_start),
                        $agent_ty::autonomous(c_goal)
                            .with_radius(0.25)
                            .with_speed(2.0)
                            .with_acceleration(0.0)
                            .with_auto_repath(true),
                    ))
                    .id();
                (e1, e2)
            };
            app.step_fixed(dt).unwrap();

            // Externally knock both agents from allowed Zone A straight across forbidden Zone B into Zone C.
            {
                let w = app.world_mut().unwrap();
                $set_pos(w.get_mut::<Transform>(e1).unwrap().as_mut(), knock_to_c_1);
                $set_pos(w.get_mut::<Transform>(e2).unwrap().as_mut(), knock_to_c_2);
            }
            app.step_fixed(dt).unwrap();

            // Neither corridor may ever contain a forbidden Zone B (Area 1) face.
            {
                let view = app.world().resource::<$query_ty>().view();
                for e in [e1, e2] {
                    let agent = app.world().get::<$agent_ty>(e).unwrap();
                    for key in agent.corridor_surfaces() {
                        let face = view.resolve_surface(key).unwrap();
                        assert_ne!(
                            face.area.index() as u8,
                            lava.0,
                            "forbidden area was spliced into {} corridor",
                            stringify!($agent_ty)
                        );
                    }
                }
            }

            // Both agents must replan cleanly via detour D (never entering lava) and finish.
            for _ in 0..240 {
                app.step_fixed(dt).unwrap();
                let view = app.world().resource::<$query_ty>().view();
                for e in [e1, e2] {
                    let p = $pos_of(app.world().get::<Transform>(e).unwrap());
                    assert!(
                        !$in_lava(p),
                        "{} entered forbidden Zone B at {p:?}",
                        stringify!($agent_ty)
                    );
                    let agent = app.world().get::<$agent_ty>(e).unwrap();
                    for key in agent.corridor_surfaces() {
                        assert_ne!(view.resolve_surface(key).unwrap().area.index() as u8, lava.0);
                    }
                }
                if app.world().get::<$agent_ty>(e1).unwrap().is_finished()
                    && app.world().get::<$agent_ty>(e2).unwrap().is_finished()
                {
                    break;
                }
            }
            for (e, goal) in [(e1, a_goal), (e2, c_goal)] {
                let agent = app.world().get::<$agent_ty>(e).unwrap();
                let p = $pos_of(app.world().get::<Transform>(e).unwrap());
                let nav = app.world().resource::<$query_ty>();
                assert!(
                    agent.is_finished(),
                    "{} stuck after knockback: status={:?} pos={p:?} vel={:?} desired={:?} rem={:?} corridor={:?} walk={:?}",
                    stringify!($agent_ty),
                    agent.path_status(),
                    agent.velocity(),
                    agent.desired_velocity(),
                    agent.remaining(),
                    agent.corridor_surfaces().collect::<Vec<_>>(),
                    nav.move_along_surface(p, goal - p, SurfaceMotionMode::Stop)
                );
                assert!(
                    p.distance(goal) <= 0.55,
                    "{} finished far from goal: pos={p:?} vs goal={goal:?}",
                    stringify!($agent_ty)
                );
            }
        }};
    }

    check_knockback!(
        Nav2dPlugin,
        NavMesh2dQuery,
        NavAgent2d,
        planar,
        xy,
        |p: Vec2| Transform::from_xy(p.x, p.y),
        |t: &Transform| t.translation.truncate(),
        |t: &mut Transform, p: Vec2| t.set_xy(p),
        |p: Vec2| p.x > 2.15 && p.x < 4.85 && p.y < 2.85
    );
    check_knockback!(
        Nav3dPlugin,
        NavMesh3dQuery,
        NavAgent3d,
        spatial,
        xz,
        |p: Vec3| Transform::from_translation(p),
        |t: &Transform| t.translation,
        |t: &mut Transform, p: Vec3| t.translation = p,
        |p: Vec3| p.x > 2.15 && p.x < 4.85 && p.z < 2.85
    );
}

#[test]
fn departure_fallback_rejects_blocked_splice_without_corrupting_explicit_path() {
    // Strip x in [0, 9]: left Zone L (Area 0, x in [0, 3]), middle Zone M (Area 1, x in [3, 6]),
    // right Zone R (Area 0, x in [6, 9]).
    // Agent starts in M heading right to R. On tick 2, Area 1 is closed AND agent is pushed LEFT
    // into L (off-corridor), so splicing L -> M -> R would keep forbidden M inside the corridor.
    let (mut planar, mut spatial) = grid(9, 3);
    let mid = NavAreaId(1);
    assert!(
        planar
            .set_area_in_bounds(xy(3.1, 0.1), xy(5.9, 2.9), mid)
            .unwrap()
            > 0
    );
    assert!(
        spatial
            .set_area_in_bounds(xz(3.1, 0.1), xz(5.9, 2.9), mid)
            .unwrap()
            > 0
    );

    macro_rules! check_departure_reject {
        ($plugin:ident, $query_ty:ty, $agent_ty:ident, $nav:expr, $p:ident, $tf:expr, $set_pos:expr) => {{
            let mut app = App::new();
            app.add_plugins((AssetPlugin, $plugin)).unwrap();
            let start = $p(4.5, 1.5);
            let goal = $p(8.5, 1.5);
            let off_corridor_left = $p(1.5, 1.5);
            let explicit_path = $nav.find_path_to_any(start, &[goal], 0.0).unwrap().1;
            app.insert_resource($nav).unwrap();
            let dt = Duration::from_millis(50);

            let (explicit_e, auto_e) = {
                let w = app.world_mut().unwrap();
                let mut explicit = $agent_ty::default()
                    .with_motion_mode(MotionMode::Transform)
                    .with_radius(0.0)
                    .with_speed(1.0)
                    .with_acceleration(0.0);
                explicit.follow_path(explicit_path);
                let explicit_e = w.spawn(($tf(start), explicit)).id();
                let auto_e = w
                    .spawn((
                        $tf(start),
                        $agent_ty::autonomous(goal)
                            .with_radius(0.0)
                            .with_speed(1.0)
                            .with_acceleration(0.0)
                            .with_auto_repath(true),
                    ))
                    .id();
                (explicit_e, auto_e)
            };
            app.step_fixed(dt).unwrap();
            let expected_explicit_remaining = app
                .world()
                .get::<$agent_ty>(explicit_e)
                .unwrap()
                .remaining()
                .to_vec();

            // Close Area 1 and push both agents off-corridor left into L (Area 0).
            {
                let w = app.world_mut().unwrap();
                let mut filter = NavQueryFilter::default();
                filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
                w.resource_mut::<$query_ty>().set_filter(filter);
                for e in [explicit_e, auto_e] {
                    $set_pos(
                        w.get_mut::<Transform>(e).unwrap().as_mut(),
                        off_corridor_left,
                    );
                }
            }
            app.step_fixed(dt).unwrap();

            // Explicit follow_path must be invalidated without overwriting or clearing its path.
            let explicit_agent = app.world().get::<$agent_ty>(explicit_e).unwrap();
            assert_eq!(explicit_agent.path_status(), NavPathStatus::Invalidated);
            assert_eq!(explicit_agent.remaining(), expected_explicit_remaining);

            // Autonomous agent must NOT have forbidden Area 1 spliced into its corridor.
            let view = app.world().resource::<$query_ty>().view();
            let auto_agent = app.world().get::<$agent_ty>(auto_e).unwrap();
            for key in auto_agent.corridor_surfaces() {
                assert_ne!(
                    view.resolve_surface(key).unwrap().area.index() as u8,
                    mid.0,
                    "blocked departure splice leaked forbidden area into {}",
                    stringify!($agent_ty)
                );
            }
        }};
    }

    check_departure_reject!(
        Nav2dPlugin,
        NavMesh2dQuery,
        NavAgent2d,
        planar,
        xy,
        |p: Vec2| Transform::from_xy(p.x, p.y),
        |t: &mut Transform, p: Vec2| t.set_xy(p)
    );
    check_departure_reject!(
        Nav3dPlugin,
        NavMesh3dQuery,
        NavAgent3d,
        spatial,
        xz,
        |p: Vec3| Transform::from_translation(p),
        |t: &mut Transform, p: Vec3| t.translation = p
    );
}

#[test]
fn off_deck_teleport_on_moving_island_preserves_static_ground_and_detaches_cleanly() {
    const DECK: IslandId = IslandId(3);
    let (_, deck_mesh) = grid(6, 4);
    let deck_tile = deck_mesh.view().tile(TileCoord(0, 0)).unwrap().clone();
    let initial_pose = IslandPose3d::new(DVec3::new(20., 0., 0.), 0.).unwrap();
    let moved_pose =
        IslandPose3d::new(DVec3::new(30., 0., 5.), std::f64::consts::FRAC_PI_2).unwrap();
    let later_pose = IslandPose3d::new(DVec3::new(40., 0., 12.), std::f64::consts::PI).unwrap();
    let ground = xz(1.5, 1.5);
    let deck_start = xz(21.0, 2.0);
    let dt = Duration::from_millis(50);

    let make_app = || {
        let (_, mut nav) = grid(4, 4);
        nav.mount_island(DECK, initial_pose).unwrap();
        nav.mount_tile_on_island(DECK, TileCoord(0, 0), deck_tile.clone())
            .unwrap();
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
        app.insert_resource(nav).unwrap();
        app
    };

    // 1. Arrived idle passenger teleported off a MOVING/ROTATING deck AND off a STATIONARY deck.
    for move_on_teleport_tick in [true, false] {
        let mut app = make_app();
        let deck_end = xz(21.1, 2.0);
        let path = app
            .world()
            .resource::<NavMesh3dQuery>()
            .find_path(deck_start, deck_end, 0.0)
            .unwrap();
        let mut passenger = NavAgent3d::default()
            .with_motion_mode(MotionMode::Transform)
            .with_speed(5.0)
            .with_acceleration(0.0)
            .with_radius(0.0);
        passenger.follow_path(path);
        let e = app
            .world_mut()
            .unwrap()
            .spawn((Transform::from_translation(deck_start), passenger))
            .id();
        app.step_fixed(dt).unwrap();
        assert!(app.world().get::<NavAgent3d>(e).unwrap().is_finished());
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            deck_end
        );

        // Teleport off-deck onto static ground (with or without deck motion on this tick).
        {
            let w = app.world_mut().unwrap();
            if move_on_teleport_tick {
                w.resource_mut::<NavMesh3dQuery>()
                    .set_island_pose(DECK, moved_pose)
                    .unwrap();
            }
            w.get_mut::<Transform>(e).unwrap().translation = ground;
        }
        app.step_fixed(dt).unwrap();
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            ground,
            "idle passenger must stay at teleported static ground (move={move_on_teleport_tick})"
        );
        assert_eq!(
            app.world().get::<NavAgent3d>(e).unwrap().velocity(),
            Vec3::ZERO
        );

        // Moving the deck on a later tick must NOT drag the detached entity.
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .set_island_pose(DECK, later_pose)
            .unwrap();
        app.step_fixed(dt).unwrap();
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            ground,
            "detached passenger must ignore subsequent deck motion (move={move_on_teleport_tick})"
        );
    }

    // 2. Moving Transform agent (explicit follow_path + autonomous auto_repath=false/true)
    //    teleported off-deck on the exact tick the deck moves and rotates.
    {
        let mut app = make_app();
        let deck_goal = xz(25.5, 2.0);
        let path = app
            .world()
            .resource::<NavMesh3dQuery>()
            .find_path(deck_start, deck_goal, 0.0)
            .unwrap();
        let (explicit_e, static_auto_e, repath_e) = {
            let w = app.world_mut().unwrap();
            let mut explicit = NavAgent3d::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(2.0)
                .with_acceleration(0.0)
                .with_radius(0.0);
            explicit.follow_path(path);
            let explicit_e = w
                .spawn((Transform::from_translation(deck_start), explicit))
                .id();
            let static_auto_e = w
                .spawn((
                    Transform::from_translation(deck_start),
                    NavAgent3d::autonomous(deck_goal)
                        .with_speed(2.0)
                        .with_acceleration(0.0)
                        .with_radius(0.0)
                        .with_auto_repath(false),
                ))
                .id();
            let repath_e = w
                .spawn((
                    Transform::from_translation(deck_start),
                    NavAgent3d::autonomous(deck_goal)
                        .with_speed(2.0)
                        .with_acceleration(0.0)
                        .with_radius(0.0)
                        .with_auto_repath(true),
                ))
                .id();
            (explicit_e, static_auto_e, repath_e)
        };
        app.step_fixed(dt).unwrap();

        {
            let w = app.world_mut().unwrap();
            w.resource_mut::<NavMesh3dQuery>()
                .set_island_pose(DECK, moved_pose)
                .unwrap();
            for e in [explicit_e, static_auto_e, repath_e] {
                w.get_mut::<Transform>(e).unwrap().translation = ground;
            }
            w.get_mut::<NavAgent3d>(repath_e)
                .unwrap()
                .set_destination(xz(3.5, 1.5));
        }
        app.step_fixed(dt).unwrap();
        assert_eq!(
            app.world()
                .get::<Transform>(explicit_e)
                .unwrap()
                .translation,
            ground
        );
        assert_eq!(
            app.world()
                .get::<Transform>(static_auto_e)
                .unwrap()
                .translation,
            ground
        );
        let repath_pos = app.world().get::<Transform>(repath_e).unwrap().translation;
        assert!(
            repath_pos.x >= ground.x
                && repath_pos.x <= 3.5
                && (repath_pos.z - ground.z).abs() < 1e-4,
            "repathing Transform agent should step along static ground, got {repath_pos:?}"
        );
        assert!(
            app.world()
                .get::<NavAgent3d>(repath_e)
                .unwrap()
                .corridor_surfaces()
                .all(|k| k.island == IslandId(0))
        );
    }

    // 3. Velocity mode: teleporting off-deck OR resetting route in prepare() must never
    //    inject stale old-deck linear/angular transport velocity.
    {
        let mut app = make_app();
        let deck_goal = xz(25.5, 2.0);
        let (teleported_e, retarget_e, invalidated_e) = {
            let w = app.world_mut().unwrap();
            let teleported_e = w
                .spawn((
                    Transform::from_translation(deck_start),
                    NavAgent3d::autonomous(deck_goal)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_speed(2.0)
                        .with_acceleration(0.0)
                        .with_radius(0.0)
                        .with_auto_repath(false),
                ))
                .id();
            let retarget_e = w
                .spawn((
                    Transform::from_translation(deck_start),
                    NavAgent3d::autonomous(deck_goal)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_speed(2.0)
                        .with_acceleration(0.0)
                        .with_radius(0.0)
                        .with_auto_repath(true),
                ))
                .id();
            let invalidated_e = w
                .spawn((
                    Transform::from_translation(deck_start),
                    NavAgent3d::autonomous(deck_goal)
                        .with_motion_mode(MotionMode::Velocity)
                        .with_speed(2.0)
                        .with_acceleration(0.0)
                        .with_radius(0.0)
                        .with_auto_repath(false),
                ))
                .id();
            (teleported_e, retarget_e, invalidated_e)
        };
        app.step_fixed(dt).unwrap();

        {
            let w = app.world_mut().unwrap();
            w.resource_mut::<NavMesh3dQuery>()
                .set_island_pose(DECK, moved_pose)
                .unwrap();
            w.get_mut::<Transform>(teleported_e).unwrap().translation = ground;
            w.get_mut::<Transform>(retarget_e).unwrap().translation = ground;
            w.get_mut::<NavAgent3d>(retarget_e)
                .unwrap()
                .set_destination(xz(3.5, 1.5));
            // Trigger prepare() -> reset_route() on invalidated_e by forbidding Area 0.
            w.get_mut::<NavAgent3d>(invalidated_e).unwrap().area_mask =
                NavAreaMask::from_area(NavAreaId(7));
        }
        app.step_fixed(dt).unwrap();

        let teleported = app.world().get::<NavAgent3d>(teleported_e).unwrap();
        assert_eq!(teleported.velocity(), Vec3::ZERO);
        assert_eq!(teleported.desired_velocity(), Vec3::ZERO);

        let retargeted = app.world().get::<NavAgent3d>(retarget_e).unwrap();
        assert!(
            retargeted.velocity().x > 0.5
                && retargeted.velocity().z.abs() < 1e-4
                && retargeted.velocity().length() <= 2.01,
            "Velocity mode after off-deck teleport must not include old deck transport: {:?}",
            retargeted.velocity()
        );
        assert!(
            retargeted.desired_velocity().length() <= 2.01,
            "desired_velocity must not include old deck transport: {:?}",
            retargeted.desired_velocity()
        );

        let invalidated = app.world().get::<NavAgent3d>(invalidated_e).unwrap();
        assert_eq!(invalidated.velocity(), Vec3::ZERO);
        assert_eq!(invalidated.desired_velocity(), Vec3::ZERO);
    }
}

#[test]
fn explicit_follow_path_resumed_off_mesh_link_over_walkable_ground_finishes_cleanly() {
    let dt = Duration::from_millis(50);

    for kind in [NavTraversalKind::Jump, NavTraversalKind::MovingPlatform] {
        // 3D check
        {
            let (_, mut nav) = grid(12, 4);
            let link_start = xz(2.5, 2.0);
            let link_end = xz(6.5, 2.0);
            let link_id = nav
                .add_off_mesh_link(
                    OffMeshLink3d {
                        start: link_start,
                        end: link_end,
                        bidirectional: false,
                        cost_multiplier: 0.01,
                        area: NavAreaId(0),
                        tag: 11,
                    },
                    0.0,
                )
                .unwrap();
            assert!(nav.set_off_mesh_link_kind(link_id, kind));
            let start = xz(0.5, 2.0);
            let goal = xz(11.5, 2.0);
            let path = nav.find_path(start, goal, 0.0).unwrap();
            assert_eq!(path.links().len(), 1);
            assert!(path.points().len() >= 4);

            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
            app.insert_resource(nav).unwrap();
            let mut agent = NavAgent3d::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(4.0)
                .with_acceleration(0.0)
                .with_radius(0.0);
            agent.follow_path(path);
            let e = app
                .world_mut()
                .unwrap()
                .spawn((Transform::from_translation(start), agent))
                .id();

            for _ in 0..40 {
                app.step_fixed(dt).unwrap();
                if app
                    .world()
                    .get::<NavAgent3d>(e)
                    .unwrap()
                    .traversal_request()
                    .is_some_and(|r| r.kind == kind)
                {
                    break;
                }
            }
            let req = app
                .world()
                .get::<NavAgent3d>(e)
                .unwrap()
                .traversal_request()
                .expect("expected traversal request at off-mesh link");
            assert_eq!(req.link, link_id);

            // Submit mid-link poses directly over walkable ground (y = 0) across multiple ticks.
            for progress in [0.25_f32, 0.5, 0.75] {
                let pose = link_start.lerp(link_end, progress);
                app.world_mut().unwrap().resource_scope(
                    |world, nav: nara_ecs::Mut<NavMesh3dQuery>| {
                        let applied = world
                            .get_mut::<NavAgent3d>(e)
                            .unwrap()
                            .submit_traversal_progress(&nav, link_id, progress, pose)
                            .unwrap();
                        world.get_mut::<Transform>(e).unwrap().translation = applied;
                    },
                );
                app.step_fixed(dt).unwrap();
                let a = app.world().get::<NavAgent3d>(e).unwrap();
                assert_ne!(
                    a.path_status(),
                    NavPathStatus::Invalidated,
                    "3D {kind:?} invalidated at progress {progress}"
                );
                assert_eq!(a.traversal_request().unwrap().progress, progress);
            }

            // Land at progress = 1.0 and continue along the rest of the explicit path.
            app.world_mut()
                .unwrap()
                .resource_scope(|world, nav: nara_ecs::Mut<NavMesh3dQuery>| {
                    let landed = world
                        .get_mut::<NavAgent3d>(e)
                        .unwrap()
                        .submit_traversal_progress(&nav, link_id, 1.0, link_end)
                        .unwrap();
                    world.get_mut::<Transform>(e).unwrap().translation = landed;
                });
            assert!(
                app.world()
                    .get::<NavAgent3d>(e)
                    .unwrap()
                    .traversal_request()
                    .is_none()
            );
            assert_eq!(
                app.world().get::<NavAgent3d>(e).unwrap().path_status(),
                NavPathStatus::Following
            );

            for _ in 0..80 {
                app.step_fixed(dt).unwrap();
                if app.world().get::<NavAgent3d>(e).unwrap().is_finished() {
                    break;
                }
            }
            let a = app.world().get::<NavAgent3d>(e).unwrap();
            let final_pos = app.world().get::<Transform>(e).unwrap().translation;
            assert_eq!(
                a.path_status(),
                NavPathStatus::Arrived,
                "3D {kind:?} failed to finish explicit path: pos={final_pos:?} rem={:?}",
                a.remaining()
            );
            assert!(final_pos.abs_diff_eq(goal, 1e-4));
        }

        // 2D check
        {
            let (mut nav, _) = grid(12, 4);
            let link_start = xy(2.5, 2.0);
            let link_end = xy(6.5, 2.0);
            let link_id = nav
                .add_off_mesh_link(OffMeshLink2d {
                    start: link_start,
                    end: link_end,
                    bidirectional: false,
                    cost_multiplier: 0.01,
                    area: NavAreaId(0),
                    tag: 11,
                    max_snap_distance: 0.0,
                })
                .unwrap();
            assert!(nav.set_off_mesh_link_kind(link_id, kind));
            let start = xy(0.5, 2.0);
            let goal = xy(11.5, 2.0);
            let path = nav.find_path(start, goal, nav.filter()).unwrap();
            assert_eq!(path.links().len(), 1);
            assert!(path.points().len() >= 4);

            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
            app.insert_resource(nav).unwrap();
            let mut agent = NavAgent2d::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(4.0)
                .with_acceleration(0.0)
                .with_arrival_distance(0.01)
                .with_radius(0.0);
            agent.follow_path(path);
            let e = app
                .world_mut()
                .unwrap()
                .spawn((Transform::from_xy(start.x, start.y), agent))
                .id();

            for _ in 0..40 {
                app.step_fixed(dt).unwrap();
                if app
                    .world()
                    .get::<NavAgent2d>(e)
                    .unwrap()
                    .traversal_request()
                    .is_some_and(|r| r.kind == kind)
                {
                    break;
                }
            }
            let req = app
                .world()
                .get::<NavAgent2d>(e)
                .unwrap()
                .traversal_request()
                .expect("expected 2D traversal request at off-mesh link");
            assert_eq!(req.link, link_id);

            for progress in [0.25_f32, 0.5, 0.75] {
                let pose = link_start.lerp(link_end, progress);
                app.world_mut().unwrap().resource_scope(
                    |world, nav: nara_ecs::Mut<NavMesh2dQuery>| {
                        let applied = world
                            .get_mut::<NavAgent2d>(e)
                            .unwrap()
                            .submit_traversal_progress(&nav, link_id, progress, pose)
                            .unwrap();
                        world.get_mut::<Transform>(e).unwrap().set_xy(applied);
                    },
                );
                app.step_fixed(dt).unwrap();
                let a = app.world().get::<NavAgent2d>(e).unwrap();
                assert_ne!(
                    a.path_status(),
                    NavPathStatus::Invalidated,
                    "2D {kind:?} invalidated at progress {progress}"
                );
                assert_eq!(a.traversal_request().unwrap().progress, progress);
            }

            app.world_mut()
                .unwrap()
                .resource_scope(|world, nav: nara_ecs::Mut<NavMesh2dQuery>| {
                    let landed = world
                        .get_mut::<NavAgent2d>(e)
                        .unwrap()
                        .submit_traversal_progress(&nav, link_id, 1.0, link_end)
                        .unwrap();
                    world.get_mut::<Transform>(e).unwrap().set_xy(landed);
                });
            assert!(
                app.world()
                    .get::<NavAgent2d>(e)
                    .unwrap()
                    .traversal_request()
                    .is_none()
            );
            assert_eq!(
                app.world().get::<NavAgent2d>(e).unwrap().path_status(),
                NavPathStatus::Following
            );

            for _ in 0..80 {
                app.step_fixed(dt).unwrap();
                if app.world().get::<NavAgent2d>(e).unwrap().is_finished() {
                    break;
                }
            }
            let a = app.world().get::<NavAgent2d>(e).unwrap();
            let final_pos = app
                .world()
                .get::<Transform>(e)
                .unwrap()
                .translation
                .truncate();
            assert_eq!(
                a.path_status(),
                NavPathStatus::Arrived,
                "2D {kind:?} failed to finish explicit path: pos={final_pos:?} rem={:?}",
                a.remaining()
            );
            assert!(final_pos.abs_diff_eq(goal, 0.02));
        }
    }
}

#[test]
fn transform_arrival_syncs_previous_position_for_next_tick_observe() {
    // Tick 1: agent starts at P0, arrives at P1 on the same tick (motion_remainder cleared).
    // Tick 2a: give a new explicit path starting at P1 without moving Transform -> no spurious Observe.
    // Tick 2b: give a new explicit path starting at P1 and push Transform back to P0 -> Observe triggers.
    let dt = Duration::from_millis(50);
    let (planar, spatial) = grid(8, 3);

    // 3D
    {
        let p0 = xz(1.0, 1.5);
        let p1 = xz(1.5, 1.5);
        let p2 = xz(5.5, 1.5);
        for teleport_back_to_p0 in [false, true] {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
            app.insert_resource(spatial.clone()).unwrap();
            let first = spatial.find_path(p0, p1, 0.0).unwrap();
            let second = spatial.find_path(p1, p2, 0.0).unwrap();
            let mut agent = NavAgent3d::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(20.0)
                .with_acceleration(0.0)
                .with_radius(0.0);
            agent.follow_path(first);
            let e = app
                .world_mut()
                .unwrap()
                .spawn((Transform::from_translation(p0), agent))
                .id();
            app.step_fixed(dt).unwrap();
            assert!(app.world().get::<NavAgent3d>(e).unwrap().is_finished());
            assert_eq!(app.world().get::<Transform>(e).unwrap().translation, p1);

            {
                let w = app.world_mut().unwrap();
                w.get_mut::<NavAgent3d>(e).unwrap().follow_path(second);
                if teleport_back_to_p0 {
                    w.get_mut::<Transform>(e).unwrap().translation = p0;
                }
            }
            app.step_fixed(dt).unwrap();
            let a = app.world().get::<NavAgent3d>(e).unwrap();
            assert_eq!(a.path_status(), NavPathStatus::Following);
            let pos = app.world().get::<Transform>(e).unwrap().translation;
            if teleport_back_to_p0 {
                // Started from P0 after Observe spliced P0 in front of P1 -> moves from P0 toward P1.
                assert!(pos.x > p0.x && pos.x < p1.x + 1.1, "pos={pos:?}");
            } else {
                // Started from P1 without spurious Observe -> advances past P1 toward P2.
                assert!(pos.x > p1.x + 0.5, "pos={pos:?}");
            }
        }
    }

    // 2D
    {
        let p0 = xy(1.0, 1.5);
        let p1 = xy(1.5, 1.5);
        let p2 = xy(5.5, 1.5);
        for teleport_back_to_p0 in [false, true] {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
            let (nav, _) = grid(8, 3);
            let first = nav.find_path(p0, p1, nav.filter()).unwrap();
            let second = nav.find_path(p1, p2, nav.filter()).unwrap();
            app.insert_resource(nav).unwrap();
            let mut agent = NavAgent2d::default()
                .with_motion_mode(MotionMode::Transform)
                .with_speed(20.0)
                .with_acceleration(0.0)
                .with_arrival_distance(0.01)
                .with_radius(0.0);
            agent.follow_path(first);
            let e = app
                .world_mut()
                .unwrap()
                .spawn((Transform::from_xy(p0.x, p0.y), agent))
                .id();
            app.step_fixed(dt).unwrap();
            assert!(app.world().get::<NavAgent2d>(e).unwrap().is_finished());
            assert_eq!(
                app.world()
                    .get::<Transform>(e)
                    .unwrap()
                    .translation
                    .truncate(),
                p1
            );

            {
                let w = app.world_mut().unwrap();
                w.get_mut::<NavAgent2d>(e).unwrap().follow_path(second);
                if teleport_back_to_p0 {
                    w.get_mut::<Transform>(e).unwrap().set_xy(p0);
                }
            }
            app.step_fixed(dt).unwrap();
            let a = app.world().get::<NavAgent2d>(e).unwrap();
            assert_eq!(a.path_status(), NavPathStatus::Following);
            let pos = app
                .world()
                .get::<Transform>(e)
                .unwrap()
                .translation
                .truncate();
            if teleport_back_to_p0 {
                assert!(pos.x > p0.x && pos.x < p1.x + 1.1, "pos={pos:?}");
            } else {
                assert!(pos.x > p1.x + 0.5, "pos={pos:?}");
            }
        }
    }
    let _ = planar;
}
