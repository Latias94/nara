use std::{sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, load_dependency_sync,
    reload_asset_product_sync,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::{AssetId, Vec2};
use nara_ecs::{Entity, Mut};
use nara_nav::{
    MotionMode, Nav2dPlugin, NavAgent2d, NavAreaId, NavAreaMask, NavMesh2dAsset, NavMesh2dQuery,
    NavMeshError, NavObstacle2d, NavQueryFilter, NavRaycastOutcome2d, NavReachability,
    OffMeshLink2d,
};
use nara_scene::spatial::Transform2d;

fn grid(width: u32, height: u32, keep: impl Fn(u32, u32) -> bool) -> NavMesh2dAsset {
    let vertices = (0..=height)
        .flat_map(|y| (0..=width).map(move |x| Vec2::new(x as f32, y as f32)))
        .collect();
    let mut triangles = Vec::new();
    for y in 0..height {
        for x in 0..width {
            if keep(x, y) {
                let a = y * (width + 1) + x;
                let b = a + 1;
                let d = a + width + 1;
                let c = d + 1;
                triangles.extend([[a, b, c], [a, c, d]]);
            }
        }
    }
    NavMesh2dAsset::new(vertices, triangles).unwrap()
}

fn query(mesh: NavMesh2dAsset) -> NavMesh2dQuery {
    NavMesh2dQuery::new(Arc::new(mesh)).unwrap()
}

#[test]
fn nnav_v1_uses_xy_vertices_and_rejects_the_wrong_dimension() {
    let vertices = vec![Vec2::ZERO, Vec2::X, Vec2::Y];
    let mesh = NavMesh2dAsset::new(vertices.clone(), vec![[0, 2, 1]]).unwrap();
    assert_eq!(mesh.triangles(), &[[0, 1, 2]]);
    let bytes = mesh.encode_cooked();
    assert_eq!(&bytes[..12], b"NNAV\x01\0\0\0\x02\0\0\0");
    assert_eq!(bytes.len(), 24 + 3 * 8 + 12 + 1 + 64 * 4);
    assert_eq!(NavMesh2dAsset::from_cooked(&bytes).unwrap(), mesh);
    assert!(matches!(
        NavMesh2dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 1]]),
        Err(NavMeshError::InvalidEdge(_))
    ));
    let mut trailing = bytes;
    trailing.push(0);
    assert!(matches!(
        NavMesh2dAsset::from_cooked(&trailing),
        Err(NavMeshError::InvalidCooked)
    ));
    trailing[8..12].copy_from_slice(&3_u32.to_le_bytes());
    assert!(matches!(
        NavMesh2dAsset::from_cooked(&trailing),
        Err(NavMeshError::DimensionMismatch {
            expected: 2,
            actual: 3
        })
    ));
}

#[test]
fn paths_pull_to_exact_corners_and_rays_stop_at_holes() {
    let nav = query(grid(3, 3, |x, y| x != 1 || y != 1));
    let filter = NavQueryFilter::default();
    let start = Vec2::new(0.5, 1.5);
    let end = Vec2::new(2.5, 1.5);
    assert!(nav.contains_point(start, &filter));
    assert!(!nav.contains_point(Vec2::splat(1.5), &filter));
    assert_eq!(
        nav.closest_point(Vec2::splat(1.5), &filter),
        Some(Vec2::new(1.5, 1.0))
    );
    let hit = nav.raycast(start, end, &filter).unwrap();
    assert_eq!(hit.point, Vec2::new(1.0, 1.5));
    assert_eq!(hit.t, 0.25);
    let distant = nav
        .raycast(start, Vec2::new(f32::MAX, start.y), &filter)
        .unwrap();
    assert_eq!(distant.point, hit.point);
    let path = nav.find_path(start, end, &filter).unwrap();
    let points = path.points();
    assert_eq!(points.len(), 4, "{points:?}");
    assert_eq!(points[0], start);
    assert_eq!(points[3], end);
    assert!(points[1] == Vec2::new(1.0, 1.0) || points[1] == Vec2::new(1.0, 2.0));
    assert_eq!(points[2], Vec2::new(2.0, points[1].y));
    for pair in points.windows(2) {
        assert_eq!(
            nav.raycast_outcome(pair[0], pair[1], &filter),
            nara_nav::NavRaycastOutcome2d::Clear
        );
    }
    let straight = query(grid(4, 4, |_, _| true));
    assert_eq!(
        straight
            .find_path(Vec2::ZERO, Vec2::splat(4.0), &filter)
            .unwrap()
            .points(),
        &[Vec2::ZERO, Vec2::splat(4.0)]
    );
    assert!(
        straight
            .raycast(Vec2::ZERO, Vec2::splat(4.0), &filter)
            .is_none()
    );
}

#[test]
fn off_mesh_links_keep_direction_and_area_after_roundtrip() {
    let start = Vec2::new(0.5, 0.5);
    let end = Vec2::new(2.5, 0.5);
    let mesh = grid(3, 1, |x, _| x != 1);
    assert_ne!(mesh.component_id(0), mesh.component_id(2));
    let link = OffMeshLink2d {
        start,
        end,
        area: NavAreaId(4),
        tag: 8,
        bidirectional: false,
        cost_multiplier: 0.5,
        max_snap_distance: 0.0,
    };
    let mut costs = [1.0; 64];
    costs[4] = 2.5;
    let mesh = mesh
        .with_navigation(vec![NavAreaId(0); 4], costs, vec![link])
        .unwrap();
    let bytes = mesh.encode_cooked();
    assert_eq!(bytes.len(), 24 + 8 * 8 + 13 * 4 + 64 * 4 + 36);
    let decoded = NavMesh2dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.off_mesh_links().collect::<Vec<_>>(), vec![link]);
    assert_eq!(decoded.area_cost(NavAreaId(4)), Some(2.5));
    let nav = query(decoded);
    let mut filter = NavQueryFilter::default();
    let path = nav.find_path(start, end, &filter).unwrap();
    assert_eq!(path.points(), &[start, end]);
    assert_eq!(path.links()[0].start_index, 0);
    assert_eq!(path.links()[0].tag, 8);
    assert!(nav.find_path(end, start, &filter).is_none());
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    assert!(nav.find_path(start, end, &filter).is_none());
    let NavReachability::Partial(path) = nav.reachability(start, end, &filter) else {
        panic!("expected partial path")
    };
    assert_eq!(path.points().last(), Some(&Vec2::new(1.0, 0.5)));
}

#[test]
fn ray_that_grazes_a_portal_vertex_hits_the_finite_wall() {
    let vertices = vec![
        Vec2::new(-1.0, -1.0),
        Vec2::ZERO,
        Vec2::new(-1.0, 1.0),
        Vec2::new(1.0, -0.5),
    ];
    let nav = query(NavMesh2dAsset::new(vertices, vec![[0, 1, 2], [1, 3, 2]]).unwrap());
    let start = Vec2::new(-0.5, 0.0);
    let filter = NavQueryFilter::default();
    let hit = nav
        .raycast(start, Vec2::new(0.25, -1e-16), &filter)
        .unwrap();
    assert_eq!(hit.triangle, 0);
    assert_eq!(hit.t, 2.0 / 3.0);
    assert!(hit.point.x < 0.0 && hit.point.y < 0.0);
    assert_eq!(
        nav.raycast_outcome(start, Vec2::new(0.25, 0.0), &filter),
        NavRaycastOutcome2d::Clear
    );
}

#[test]
fn shared_edge_and_vertex_anchors_use_allowed_incident_faces_in_both_directions() {
    for anchor in [Vec2::splat(0.5), Vec2::ZERO] {
        let mesh = grid(3, 1, |x, _| x != 1);
        let allowed = NavAreaId(1);
        let left = Vec2::new(0.25, 0.75);
        let right = Vec2::new(2.75, 0.25);
        let mesh = mesh
            .with_navigation(
                vec![NavAreaId(0), allowed, allowed, NavAreaId(0)],
                [1.0; 64],
                vec![OffMeshLink2d {
                    start: anchor,
                    end: Vec2::new(2.5, 0.5),
                    bidirectional: true,
                    cost_multiplier: 1.0,
                    max_snap_distance: 0.0,
                    area: allowed,
                    tag: 42,
                }],
            )
            .unwrap();
        let nav = query(NavMesh2dAsset::from_cooked(&mesh.encode_cooked()).unwrap());
        let mut filter = NavQueryFilter::default();
        filter.area_mask = NavAreaMask::from_area(allowed);
        for (start, goal) in [(left, right), (right, left)] {
            let path = nav.find_path(start, goal, &filter).unwrap();
            assert_eq!(path.links().len(), 1);
            assert_eq!(path.links()[0].tag, 42);
            assert_eq!(path.points().last(), Some(&goal));
        }
    }
}

#[test]
fn rejects_duplicate_and_excessive_incident_links_on_2d_assets() {
    let mesh = grid(3, 1, |x, _| x != 1);
    let link = OffMeshLink2d {
        start: Vec2::new(0.25, 0.75),
        end: Vec2::new(2.5, 0.5),
        bidirectional: true,
        cost_multiplier: 1.0,
        max_snap_distance: 0.0,
        area: NavAreaId(0),
        tag: 0,
    };
    let annotate = |links| {
        mesh.clone()
            .with_navigation(vec![NavAreaId(0); 4], [1.0; 64], links)
    };
    let reversed = OffMeshLink2d {
        start: link.end,
        end: link.start,
        max_snap_distance: 1.0,
        ..link
    };
    assert!(matches!(
        annotate(vec![link, reversed]),
        Err(NavMeshError::DuplicateLink(1))
    ));
    let links = |count| {
        (0..count)
            .map(|tag| OffMeshLink2d { tag, ..link })
            .collect()
    };
    assert!(annotate(links(64)).is_ok());
    assert!(matches!(
        annotate(links(65)),
        Err(NavMeshError::LinkDegree(1))
    ));
}

fn set_meshes(app: &mut App, meshes: impl IntoIterator<Item = (AssetId, Vec<u8>)>) {
    let mut files = MemoryAssetSource::new();
    let kinds: Vec<_> = meshes
        .into_iter()
        .map(|(id, bytes)| {
            let product = AssetProductRef::primary(id);
            files.insert(&asset_product_path(product), bytes).unwrap();
            (product, NpakEntryKind::NavMesh2d)
        })
        .collect();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        kinds,
    ))
    .unwrap();
}

fn position(app: &App, entity: Entity) -> Vec2 {
    app.world().get::<Transform2d>(entity).unwrap().translation
}

#[test]
fn xy_agents_replan_on_a_resident_replacement() {
    for bind_handle in [false, true] {
        check_resident_replacement(bind_handle);
    }
}

fn check_resident_replacement(bind_handle: bool) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let xy = "0193a100-1111-7000-8000-000000000001"
        .parse::<AssetId>()
        .unwrap();
    set_meshes(&mut app, [(xy, grid(4, 1, |x, _| x != 2).encode_cooked())]);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<NavMesh2dAsset>(world, xy).unwrap();
    assert_eq!(load_dependency_sync(world, xy).unwrap(), handle.id());
    let product = AssetProductRef::primary(xy);
    if bind_handle {
        let mut nav = world.resource_mut::<NavMesh2dQuery>();
        nav.bind_handle(handle);
        assert!(nav.mesh().is_none());
    } else {
        world.resource_scope(|world, mut nav: Mut<NavMesh2dQuery>| {
            let assets = world.resource::<Assets<NavMesh2dAsset>>();
            let server = world.resource::<AssetServer>();
            assert!(nav.refresh_from_assets(product, server, assets).unwrap());
            assert!(!nav.refresh_from_assets(product, server, assets).unwrap());
        });
    }
    let start = Vec2::splat(0.5);
    let target = Vec2::new(3.5, 0.5);
    let agent = world
        .spawn((
            Transform2d::from_translation(start),
            NavAgent2d::autonomous(target).with_arrival_distance(0.001),
        ))
        .id();
    let delta = Duration::from_millis(16);
    app.step_fixed(delta).unwrap();
    assert!(app.world().get::<NavAgent2d>(agent).unwrap().is_partial());
    set_meshes(&mut app, [(xy, grid(4, 1, |_, _| true).encode_cooked())]);
    assert_eq!(
        reload_asset_product_sync::<NavMesh2dAsset>(app.world_mut().unwrap(), product).unwrap(),
        handle
    );
    for _ in 0..100 {
        app.step_fixed(delta).unwrap();
    }
    assert!(position(&app, agent).distance(target) <= 0.001);
    let agent = app.world().get::<NavAgent2d>(agent).unwrap();
    assert!(agent.is_finished());
    assert!(!agent.is_partial());
}

#[test]
fn closing_a_cooked_link_mid_crossing_replans_from_the_near_bank() {
    let bridge = |y, area| OffMeshLink2d {
        start: Vec2::new(0.5, y),
        end: Vec2::new(4.5, y),
        area: NavAreaId(area),
        tag: u32::from(area),
        bidirectional: false,
        cost_multiplier: 1.,
        max_snap_distance: 0.,
    };
    let direct = bridge(0.5, 1);
    let detour = bridge(2.5, 0);
    let mesh = grid(5, 3, |x, _| x == 0 || x == 4)
        .with_navigation(vec![NavAreaId(0); 12], [1.; 64], vec![direct, detour])
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(query(mesh)).unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform2d::from_translation(direct.start),
            NavAgent2d::autonomous(direct.end)
                .with_radius(0.)
                .with_speed(4.)
                .with_acceleration(0.)
                .with_arrival_distance(0.001)
                .with_max_snap_distance(0.1),
        ))
        .id();
    let tick = |app: &mut App| {
        app.step_fixed(Duration::from_millis(50)).unwrap();
    };
    for _ in 0..6 {
        tick(&mut app);
    }
    let before = position(&app, id);
    assert!(before.x > 1.1 && before.x < 4.);
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_filter(filter);
    tick(&mut app);
    assert!(position(&app, id).x < before.x);
    assert!(
        app.world()
            .get::<NavAgent2d>(id)
            .unwrap()
            .remaining()
            .contains(&detour.start)
    );
    for _ in 0..60 {
        tick(&mut app);
    }
    assert!(position(&app, id).abs_diff_eq(direct.end, 0.001));
}

#[test]
fn agent_reprojects_after_entering_the_mesh() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(query(grid(4, 2, |_, _| true))).unwrap();
    let start = Vec2::new(-2.0, 0.5);
    let goal = Vec2::new(3.5, 0.5);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform2d::from_translation(start),
            NavAgent2d::autonomous(goal)
                .with_arrival_distance(0.001)
                .with_max_snap_distance(0.25)
                .with_auto_repath(false),
        ))
        .id();
    let step = Duration::from_millis(16);
    app.step_fixed(step).unwrap();
    let waiting = app.world().get::<NavAgent2d>(entity).unwrap();
    assert_eq!(waiting.destination(), Some(goal));
    assert!(!waiting.has_path());
    assert_eq!(waiting.velocity(), Vec2::ZERO);
    let entry = Vec2::splat(0.5);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform2d>(entity)
        .unwrap()
        .translation = entry;
    app.step_fixed(step).unwrap();
    assert!(app.world().get::<NavAgent2d>(entity).unwrap().has_path());
    assert!(position(&app, entity).x > entry.x);
    for _ in 0..40 {
        app.step_fixed(step).unwrap();
    }
    assert!(position(&app, entity).abs_diff_eq(goal, 0.001));
}

#[test]
fn autonomous_motion_accumulates_sub_ulp_steps_on_a_distant_surface() {
    let start = Vec2::new(131_072.0, 1.0);
    let goal = start + Vec2::X / 16.0;
    let mesh = NavMesh2dAsset::new(
        [
            Vec2::NEG_ONE,
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
            Vec2::new(-1.0, 1.0),
        ]
        .map(|offset| start + offset)
        .to_vec(),
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(query(mesh));
    let agent = NavAgent2d::autonomous(goal)
        .with_speed(0.0625)
        .with_acceleration(0.0625)
        .with_arrival_distance(0.001)
        .with_radius(0.0);
    let entity = world
        .spawn((Transform2d::from_translation(start), agent))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    assert_eq!(position(&app, entity), start);
    assert!(app.world().get::<NavAgent2d>(entity).unwrap().velocity().x > 0.0);
    for _ in 0..40 {
        app.step_fixed(step).unwrap();
    }
    assert_eq!(position(&app, entity), goal);
    assert!(app.world().get::<NavAgent2d>(entity).unwrap().is_finished());
}

#[test]
fn large_x_does_not_skip_a_waypoint_one_unit_away_on_y() {
    let start = Vec2::new(8_388_608.0, 0.0);
    let goal = start + Vec2::X * 8.0;
    let nav = query(
        NavMesh2dAsset::new(vec![start, goal, start + Vec2::Y * 8.0], vec![[0, 1, 2]]).unwrap(),
    );
    let path = nav
        .find_path(start, goal, &NavQueryFilter::default())
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(nav);
    let [offset, exact, adjacent] = [start + Vec2::Y, start, Vec2::new(start.x.next_up(), 0.0)]
        .map(|position| {
            let mut agent = NavAgent2d::default()
                .with_motion_mode(MotionMode::Velocity)
                .with_radius(0.0)
                .with_arrival_distance(0.0);
            agent.follow_path(path.clone());
            world
                .spawn((Transform2d::from_translation(position), agent))
                .id()
        });
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let remaining = |id| app.world().get::<NavAgent2d>(id).unwrap().remaining();
    assert_eq!(remaining(offset), [start, goal]);
    assert_eq!(remaining(exact), [goal]);
    assert_eq!(remaining(adjacent), [goal]);
}

#[test]
fn autonomous_disc_avoids_a_stationary_obstacle_while_manual_cursor_stays_put() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let start = Vec2::new(0.5, 2.0);
    let goal = Vec2::new(7.5, 2.0);
    let nav = query(grid(8, 4, |_, _| true));
    let path = nav
        .find_path(start, goal, &NavQueryFilter::default())
        .unwrap();
    let mut manual = NavAgent2d::default()
        .with_motion_mode(MotionMode::Manual)
        .with_radius(0.3);
    manual.follow_path(path);
    assert_eq!(manual.advance(start, 1.0), Vec2::new(1.5, 2.0));
    let world = app.world_mut().unwrap();
    world.insert_resource(nav);
    let manual = world.spawn((Transform2d::from_xy(0.5, 0.5), manual)).id();
    let center = Vec2::new(4.0, 2.0);
    world.spawn((
        Transform2d::from_translation(center),
        NavObstacle2d::default().with_radius(0.5),
    ));
    let agent = world
        .spawn((
            Transform2d::from_translation(start),
            NavAgent2d::autonomous(goal)
                .with_speed(3.5)
                .with_acceleration(12.0)
                .with_radius(0.3)
                .with_arrival_distance(0.001),
        ))
        .id();
    let mut shortest = f32::INFINITY;
    for _ in 0..360 {
        app.step_fixed(Duration::from_millis(16)).unwrap();
        shortest = shortest.min(position(&app, agent).distance(center));
    }
    assert!(shortest >= 0.79, "minimum separation {shortest}");
    assert!(
        position(&app, agent).distance(goal) <= 0.001,
        "agent ended at {:?}",
        position(&app, agent)
    );
    assert_eq!(position(&app, manual), Vec2::splat(0.5));
}

#[test]
fn auto_move_follows_an_explicit_path_like_a_target() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let start = Vec2::new(0.5, 1.5);
    let goal = Vec2::new(2.5, 1.5);
    let nav = query(grid(3, 3, |x, y| x != 1 || y != 1));
    let path = nav
        .find_path(start, goal, &NavQueryFilter::default())
        .unwrap();
    assert!(path.points().len() > 2);
    world.insert_resource(nav);

    let agent = || {
        NavAgent2d::default()
            .with_speed(3.5)
            .with_radius(0.0)
            .with_arrival_distance(0.001)
    };
    let mut explicit = agent().with_motion_mode(MotionMode::Transform);
    explicit.follow_path(path);
    let mut target = agent().with_motion_mode(MotionMode::Transform);
    target.set_destination(goal);
    let explicit = world.spawn(explicit).id();
    let target = world.spawn(target).id();
    for entity in [explicit, target] {
        world.get_mut::<Transform2d>(entity).unwrap().translation = start;
    }
    let obstacle = world.spawn(NavObstacle2d::default().with_enabled(false));
    assert!(obstacle.contains::<Transform2d>());

    for _ in 0..80 {
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(position(&app, explicit), position(&app, target));
    }
    assert!(position(&app, explicit).abs_diff_eq(goal, 0.001));
    assert!(
        app.world()
            .get::<NavAgent2d>(explicit)
            .unwrap()
            .is_finished()
    );
}

#[test]
fn retargeting_a_physics_driven_agent_preserves_manual_motion() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(query(grid(4, 4, |_, _| true)));
    let start = Vec2::splat(0.5);
    let mut agent = NavAgent2d::default()
        .with_motion_mode(MotionMode::Velocity)
        .with_radius(0.0);
    agent.set_destination(Vec2::new(2.5, 0.5));
    agent.set_destination(Vec2::new(3.5, 0.5));
    assert_eq!(agent.motion_mode, MotionMode::Velocity);
    let entity = world
        .spawn((agent, Transform2d::from_translation(start)))
        .id();

    app.step_fixed(Duration::from_millis(16)).unwrap();

    assert_eq!(position(&app, entity), start);
    assert!(app.world().get::<NavAgent2d>(entity).unwrap().velocity().x > 0.0);
}

#[test]
fn explicit_auto_paths_reject_stale_queries_and_distant_entry_points() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let nav = query(grid(4, 4, |_, _| true));
    let start = Vec2::splat(0.5);
    let goal = Vec2::new(3.5, 0.5);
    let find = |nav: &NavMesh2dQuery| {
        nav.find_path(start, goal, &NavQueryFilter::default())
            .unwrap()
    };
    let current = find(&nav);
    let stale = find(&query(grid(4, 4, |_, _| true)));
    world.insert_resource(nav);
    let distant = Vec2::new(0.5, 3.5);
    let spawn = |world: &mut nara_ecs::World, path, origin| {
        let mut agent = NavAgent2d::default()
            .with_motion_mode(MotionMode::Transform)
            .with_max_snap_distance(0.25);
        agent.follow_path(path);
        world
            .spawn((agent, Transform2d::from_translation(origin)))
            .id()
    };
    let stale_agent = spawn(world, stale, start);
    let distant_agent = spawn(world, current, distant);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(position(&app, stale_agent), start);
    assert_eq!(position(&app, distant_agent), distant);
    let mut agent = app
        .world_mut()
        .unwrap()
        .get_mut::<NavAgent2d>(stale_agent)
        .unwrap();
    assert!(agent.advance(start, 0.1).x > start.x);
}

#[test]
fn explicit_link_checks_first_filter_and_stops_on_mask_changes() {
    use nara_nav::NavPathStatus;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let start = Vec2::splat(0.5);
    let end = Vec2::new(2.5, 0.5);
    let link = OffMeshLink2d {
        start,
        end,
        area: NavAreaId(4),
        tag: 8,
        bidirectional: false,
        cost_multiplier: 1.0,
        max_snap_distance: 0.0,
    };
    let mut nav = query(
        grid(3, 1, |x, _| x != 1)
            .with_navigation(vec![NavAreaId(0); 4], [1.0; 64], vec![link])
            .unwrap(),
    );
    let mut agent = NavAgent2d::default()
        .with_motion_mode(MotionMode::Transform)
        .with_radius(0.0);
    agent.follow_path(
        nav.find_path(start, end, &NavQueryFilter::default())
            .unwrap(),
    );
    let mut closed = NavQueryFilter::default();
    closed.area_mask = NavAreaMask::from_area(NavAreaId(0));
    nav.set_filter(closed.clone());
    let world = app.world_mut().unwrap();
    world.insert_resource(nav);
    let entity = world
        .spawn((agent, Transform2d::from_translation(start)))
        .id();
    let tick = Duration::from_millis(16);
    let status = |app: &App| app.world().get::<NavAgent2d>(entity).unwrap().path_status();
    app.step_fixed(tick).unwrap();
    assert_eq!(status(&app), NavPathStatus::Invalidated);
    assert_eq!(position(&app, entity), start);
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_filter(NavQueryFilter::default());
    app.step_fixed(tick).unwrap();
    let crossing = position(&app, entity);
    assert!(crossing.x > start.x && crossing.x < end.x);
    app.world_mut()
        .unwrap()
        .get_mut::<NavAgent2d>(entity)
        .unwrap()
        .area_mask = closed.area_mask;
    for _ in 0..2 {
        app.step_fixed(tick).unwrap();
        assert_eq!(status(&app), NavPathStatus::Invalidated);
        assert_eq!(position(&app, entity), crossing);
    }
}

#[test]
fn unrelated_area_closure_accepts_a_rounded_projected_endpoint() {
    for start in [Vec2::splat(0.1), Vec2::new(0.01, 0.99)] {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
        let nav = query(
            NavMesh2dAsset::new(vec![Vec2::ZERO, 2.0 * Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap(),
        );
        let path = nav
            .find_path(start, Vec2::ONE, &NavQueryFilter::default())
            .unwrap();
        assert_eq!(path.points().last(), Some(&Vec2::new(0.8, 0.6)));
        let mut agent = NavAgent2d::default()
            .with_motion_mode(MotionMode::Transform)
            .with_speed(1.0)
            .with_radius(0.0);
        agent.follow_path(path);
        let world = app.world_mut().unwrap();
        world.insert_resource(nav);
        let entity = world
            .spawn((agent, Transform2d::from_translation(start)))
            .id();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let before = position(&app, entity);
        assert!(before.x > start.x);
        let mut filter = NavQueryFilter::default();
        filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh2dQuery>()
            .set_filter(filter);
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(position(&app, entity).x > before.x);
    }
}
