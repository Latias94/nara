use std::{sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, load_dependency_sync,
    reload_asset_product_sync,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::{Affine2, AssetId, Vec2};
use nara_ecs::{Entity, Mut};
use nara_nav::{
    MotionMode, Nav2dPlugin, NavAgent2d, NavAreaId, NavAreaMask, NavMesh2dAsset, NavMesh2dQuery,
    NavMeshError, NavObstacle2d, NavQueryFilter, NavRaycastOutcome2d, NavReachability,
    OffMeshLink2d,
};
use nara_scene::spatial::Transform;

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
fn hodxbn_v1_uses_xy_vertices_and_rejects_the_wrong_dimension() {
    let vertices = vec![Vec2::ZERO, Vec2::X, Vec2::Y];
    let mesh = NavMesh2dAsset::new(vertices.clone(), vec![[0, 2, 1]]).unwrap();
    assert_eq!(mesh.triangles(), &[[0, 1, 2]]);
    let bytes = mesh.encode_cooked();
    assert_eq!(&bytes[..8], b"HODXBN\x01\x00");
    assert_eq!(mesh.bundle().encode().unwrap(), bytes);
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
    trailing.pop();
    let dimension = 17 + 9 * usize::from(trailing[16]);
    trailing[dimension] = 3;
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
    let authored = mesh.bundle().links.values().next().unwrap();
    assert_eq!(authored.start, [0.5, 0., 0.5]);
    assert_eq!(authored.end, [2.5, 0., 0.5]);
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
    app.world().get::<Transform>(entity).unwrap().xy()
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
            Transform::from_translation((start).extend(0.0)),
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
            Transform::from_translation((direct.start).extend(0.0)),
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
            Transform::from_translation((start).extend(0.0)),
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
        .get_mut::<Transform>(entity)
        .unwrap()
        .set_xy(entry);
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
        .spawn((Transform::from_translation((start).extend(0.0)), agent))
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
                .spawn((Transform::from_translation((position).extend(0.0)), agent))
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
    let manual = world.spawn((Transform::from_xy(0.5, 0.5), manual)).id();
    let center = Vec2::new(4.0, 2.0);
    world.spawn((
        Transform::from_translation((center).extend(0.0)),
        NavObstacle2d::default().with_radius(0.5),
    ));
    let agent = world
        .spawn((
            Transform::from_translation((start).extend(0.0)),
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
        world.get_mut::<Transform>(entity).unwrap().set_xy(start);
    }
    let obstacle = world.spawn(NavObstacle2d::default().with_enabled(false));
    assert!(obstacle.contains::<Transform>());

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
        .spawn((agent, Transform::from_translation((start).extend(0.0))))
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
    let spawn = |world: &mut nara_ecs::World, path, origin: Vec2| {
        let mut agent = NavAgent2d::default()
            .with_motion_mode(MotionMode::Transform)
            .with_max_snap_distance(0.25);
        agent.follow_path(path);
        world
            .spawn((agent, Transform::from_translation((origin).extend(0.0))))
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
        .spawn((agent, Transform::from_translation((start).extend(0.0))))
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
            .spawn((agent, Transform::from_translation((start).extend(0.0))))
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

fn bridge_spec() -> OffMeshLink2d {
    OffMeshLink2d {
        start: Vec2::splat(0.5),
        end: Vec2::new(4.5, 0.5),
        bidirectional: true,
        max_snap_distance: 0.,
        cost_multiplier: 1.,
        tag: 91,
        area: NavAreaId(3),
    }
}

#[test]
fn reopening_an_unsampled_bridge_cannot_admit_stale_endpoints() {
    use nara_nav::{NavLinkAnchor::World, OffMeshLinkPolicy};
    let mut nav = query(grid(5, 1, |x, _| x == 0 || x == 4));
    let spec = bridge_spec();
    let id = nav.add_off_mesh_link(spec).unwrap();
    assert!(nav.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end)));
    assert!(nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Closed));
    assert!(nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open));
    let path = |q: &NavMesh2dQuery| q.find_path(spec.start, spec.end, &NavQueryFilter::default());
    assert!(path(&nav).is_none());
    assert!(nav.update_link_anchors(|_, _| None));
    assert!(path(&nav).is_some());
}

#[test]
fn runtime_bridge_updates_connectivity_and_rejects_stale_handles() {
    let mut nav = query(grid(5, 1, |x, _| x == 0 || x == 4));
    let spec = bridge_spec();
    let filter = NavQueryFilter::default();
    let path = |q: &NavMesh2dQuery| q.find_path(spec.start, spec.end, &filter);
    assert!(path(&nav).is_none());
    let before = nav.topology_version();
    let id = nav.add_off_mesh_link(spec).unwrap();
    assert!(nav.topology_version() > before);
    let route = path(&nav).unwrap();
    let version = nav.topology_version();
    assert_eq!(
        nav.add_off_mesh_link(spec),
        Err(nara_nav::NavQueryError::DuplicateLink)
    );
    assert_eq!(nav.topology_version(), version);
    let mut blocked = filter.clone();
    blocked.area_mask = NavAreaMask::from_area(NavAreaId(0));
    assert!(nav.find_path(spec.start, spec.end, &blocked).is_none());
    assert!(nav.remove_off_mesh_link(id));
    assert!(!nav.is_path_current(&route));
    assert!(!nav.remove_off_mesh_link(id));
    assert!(path(&nav).is_none());
    let other = nav.add_off_mesh_link(spec).unwrap();
    assert_ne!(id, other);
    let mut agent = NavAgent2d::default();
    agent.follow_path(route);
    assert_eq!(agent.advance_with_query(&nav, spec.start, 10.), spec.start);
}

#[test]
fn moving_carves_repair_only_intersecting_routes_and_restore_direct_motion() {
    use nara_nav::NavStepMetrics2d;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let floor = NavMesh2dAsset::new(
        vec![
            Vec2::ZERO,
            Vec2::new(12., 0.),
            Vec2::new(12., 8.),
            Vec2::new(0., 8.),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    app.insert_resource(query(floor)).unwrap();
    let [near, far] = [2., 6.].map(|y| {
        app.world_mut()
            .unwrap()
            .spawn((
                Transform::from_xy(1., y),
                NavAgent2d::autonomous(Vec2::new(11., y))
                    .with_radius(0.)
                    .with_speed(1.)
                    .with_acceleration(0.)
                    .with_max_snap_distance(0.01),
            ))
            .id()
    });
    let step = Duration::from_millis(50);
    let tick = |app: &mut App| {
        app.step_fixed(step).unwrap();
        app.world()
            .resource::<NavStepMetrics2d>()
            .searches_performed
    };
    let remaining = |app: &App, id| {
        app.world()
            .get::<NavAgent2d>(id)
            .unwrap()
            .remaining()
            .to_vec()
    };
    let nav = |app: &App| app.world().resource::<NavMesh2dQuery>().topology_version();
    assert_eq!(tick(&mut app), 2);
    let direct = remaining(&app, far);
    let routes = [2., 6.].map(|y| {
        app.world()
            .resource::<NavMesh2dQuery>()
            .find_path(
                Vec2::new(1., y),
                Vec2::new(11., y),
                &NavQueryFilter::default(),
            )
            .unwrap()
    });
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_xy(6., 2.),
            NavObstacle2d::rectangle(Vec2::ONE)
                .with_avoid(false)
                .with_carve(true),
        ))
        .id();
    assert_eq!(tick(&mut app), 1);
    let q = app.world().resource::<NavMesh2dQuery>();
    assert!(!q.is_path_current(&routes[0]));
    assert!(q.is_path_current(&routes[1]));
    assert!(!q.contains_point(Vec2::new(6., 2.), q.filter()));
    assert!(remaining(&app, near).len() > 1);
    assert_eq!(remaining(&app, far), direct);
    let version = nav(&app);
    assert_eq!(tick(&mut app), 0);
    assert_eq!(nav(&app), version);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(obstacle)
        .unwrap()
        .translation
        .y = 6.;
    assert_eq!(tick(&mut app), 2);
    assert_eq!(remaining(&app, near).len(), 1);
    assert!(remaining(&app, far).len() > 1);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle2d>(obstacle)
        .unwrap()
        .enabled = false;
    assert_eq!(tick(&mut app), 1);
    assert_eq!(remaining(&app, far), direct);
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle2d>(obstacle)
        .unwrap()
        .enabled = true;
    assert_eq!(tick(&mut app), 1);
    app.world_mut().unwrap().despawn(obstacle);
    assert_eq!(tick(&mut app), 1);
    assert_eq!(remaining(&app, far), direct);
}

#[test]
fn jump_progress_is_explicit_even_when_the_pose_projects_beyond_the_endpoint() {
    use nara_nav::{NavQueryError, NavTraversalKind, OffMeshLinkPolicy};
    let mut nav = query(grid(5, 1, |x, _| x == 0 || x == 4));
    let spec = bridge_spec();
    let id = nav.add_off_mesh_link(spec).unwrap();
    assert!(nav.set_off_mesh_link_kind(id, NavTraversalKind::Jump));
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(nav).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation((spec.start).extend(0.0)),
            NavAgent2d::autonomous(spec.end).with_radius(0.),
        ))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    let submit = |app: &mut App, progress, pose| {
        app.world_mut()
            .unwrap()
            .resource_scope(|world, nav: Mut<NavMesh2dQuery>| {
                let result = world
                    .get_mut::<NavAgent2d>(entity)
                    .unwrap()
                    .submit_traversal_progress(&nav, id, progress, pose)?;
                world.get_mut::<Transform>(entity).unwrap().set_xy(result);
                Ok::<_, NavQueryError>(result)
            })
    };
    let agent = |app: &App| app.world().get::<NavAgent2d>(entity).unwrap().clone();
    assert_eq!(agent(&app).traversal_request().unwrap().progress, 0.);
    assert!(agent(&app).active_off_mesh_link().is_none());
    let apex = Vec2::new(5., 8.);
    assert_eq!(submit(&mut app, 0.4, apex), Ok(apex));
    app.step_fixed(step).unwrap();
    assert_eq!(position(&app, entity), apex);
    assert_eq!(agent(&app).velocity(), Vec2::ZERO);
    let snapshot = agent(&app).off_mesh_link_snapshot().unwrap();
    assert_eq!(snapshot.link.progress, 0.4);
    assert_eq!(snapshot.position, apex.as_dvec2());
    assert_eq!(snapshot.traversal_kind, NavTraversalKind::Jump);
    let mut deferred = NavAgent2d::default();
    assert_eq!(deferred.resume_off_mesh_link_snapshot(snapshot), Ok(apex));
    assert_eq!(
        deferred.traversal_request(),
        agent(&app).traversal_request()
    );
    assert_eq!(
        deferred.submit_traversal_progress(app.world().resource(), id, 1., apex),
        Ok(spec.end)
    );
    let mut restored = NavAgent2d::default();
    assert_eq!(
        restored.resume_off_mesh_link_snapshot_on_query(app.world().resource(), snapshot),
        Ok(apex)
    );
    assert_eq!(restored.cancel_traversal(), Some(spec.start));
    assert!(restored.traversal_request().is_none());
    assert_eq!(
        submit(&mut app, f32::NAN, apex),
        Err(NavQueryError::InvalidLinkProgress)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_off_mesh_link_policy(id, OffMeshLinkPolicy::Closed);
    assert_eq!(
        submit(&mut app, 1., apex),
        Err(NavQueryError::LinkUnavailable)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    assert_eq!(submit(&mut app, 1., apex), Ok(spec.end));
    app.step_fixed(step).unwrap();
    assert!(agent(&app).is_finished());
}

#[cfg(feature = "rollback")]
#[test]
fn replay_restores_carved_areas_costs_and_dynamic_link_state() {
    use nara_input::replay::CanonicalDigest;
    use nara_nav::{NavLinkAnchor, NavTraversalKind, rollback::NavCheckpoint2d};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let mut costs = [1.; 64];
    costs[2] = 3.;
    let mesh = grid(12, 6, |_, _| true)
        .with_navigation(vec![NavAreaId(2); 144], costs, vec![])
        .unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(Transform::from_xy(4.5, 0.5)).id();
    let obstacle = world
        .spawn((
            Transform::from_xy(6., 3.),
            NavObstacle2d::circle(0.75)
                .with_padding(0.25)
                .with_carve(true),
        ))
        .id();
    let mut nav = query(mesh);
    let spec = bridge_spec();
    let id = nav.add_off_mesh_link(spec).unwrap();
    nav.set_off_mesh_link_kind(id, NavTraversalKind::Ladder);
    nav.set_off_mesh_link_anchors(
        id,
        NavLinkAnchor::World(spec.start),
        NavLinkAnchor::EntityLocal {
            entity: anchor,
            offset: Vec2::ZERO,
        },
    );
    world.insert_resource(nav);
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    let path = |app: &App| {
        let q = app.world().resource::<NavMesh2dQuery>();
        q.find_path(Vec2::new(1., 3.), Vec2::new(11., 3.), q.filter())
            .unwrap()
    };
    let digest = |app: &App| {
        let mut d = CanonicalDigest::new("carved");
        NavCheckpoint2d::write_digest(app.world(), |e| Some(u64::from(e == anchor)), &mut d)
            .unwrap();
        d.finish()
    };
    let q = app.world().resource::<NavMesh2dQuery>();
    let expected = path(&app);
    assert!(expected.points().len() > 2);
    assert!(
        q.mesh()
            .unwrap()
            .triangle_areas()
            .iter()
            .all(|&a| a == NavAreaId(2))
    );
    assert_eq!(q.mesh().unwrap().area_cost(NavAreaId(2)), Some(3.));
    assert!(!q.contains_point(Vec2::new(6., 3.9), q.filter()));
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    assert!(q.find_path(spec.start, spec.end, &filter).is_none());
    let saved = NavCheckpoint2d::capture(app.world(), |_| true);
    let before = digest(&app);
    let version = q.topology_version();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<NavMesh2dQuery>()
        .remove_off_mesh_link(id);
    *world.get_mut::<NavObstacle2d>(obstacle).unwrap() =
        NavObstacle2d::polygon(&[Vec2::new(-1., -1.), Vec2::new(1., -1.), Vec2::Y])
            .unwrap()
            .with_carve(true);
    app.step_fixed(step).unwrap();
    assert_ne!(before, digest(&app));
    assert_ne!(expected, path(&app));
    assert!(
        !app.world()
            .resource::<NavMesh2dQuery>()
            .contains_point(Vec2::new(6., 3.), &NavQueryFilter::default())
    );
    saved.restore(app.world_mut().unwrap());
    assert_eq!(digest(&app), before);
    assert_eq!(path(&app), expected);
    let q = app.world().resource::<NavMesh2dQuery>();
    assert_eq!(q.topology_version(), version);
    assert_eq!(q.off_mesh_link_kind(id), Some(NavTraversalKind::Ladder));
}

#[test]
fn resident_refresh_keeps_runtime_and_authored_handles_and_gates() {
    use nara_nav::{NavTraversalKind, OffMeshLinkPolicy};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    let asset = "0193a100-1111-7000-8000-000000000001"
        .parse::<AssetId>()
        .unwrap();
    let spec = bridge_spec();
    let contents = |height| {
        grid(5, height, |x, _| x == 0 || x == 4)
            .with_navigation(
                vec![NavAreaId(0); height as usize * 4],
                [1.; 64],
                vec![spec],
            )
            .unwrap()
            .encode_cooked()
    };
    set_meshes(&mut app, [(asset, contents(1))]);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<NavMesh2dAsset>(world, asset).unwrap();
    world.resource_mut::<NavMesh2dQuery>().bind_handle(handle);
    let tick = Duration::from_millis(50);
    app.step_fixed(tick).unwrap();
    let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh2dQuery>();
    let authored = nav.off_mesh_link_ids()[0];
    let runtime = nav
        .add_off_mesh_link(OffMeshLink2d { tag: 92, ..spec })
        .unwrap();
    nav.set_off_mesh_link_kind(runtime, NavTraversalKind::Jump);
    nav.set_off_mesh_link_policy(authored, OffMeshLinkPolicy::Closed);
    let before = nav.topology_version();
    set_meshes(&mut app, [(asset, contents(2))]);
    reload_asset_product_sync::<NavMesh2dAsset>(
        app.world_mut().unwrap(),
        AssetProductRef::primary(asset),
    )
    .unwrap();
    app.step_fixed(tick).unwrap();
    let nav = app.world().resource::<NavMesh2dQuery>();
    assert!(nav.topology_version() > before);
    assert_eq!(nav.off_mesh_link_ids(), [authored, runtime]);
    assert_eq!(
        nav.off_mesh_link_policy(authored),
        Some(OffMeshLinkPolicy::Closed)
    );
    assert_eq!(
        nav.off_mesh_link_kind(runtime),
        Some(NavTraversalKind::Jump)
    );
    assert_eq!(
        nav.find_path(spec.start, spec.end, nav.filter())
            .unwrap()
            .links()[0]
            .id,
        runtime
    );
}

#[test]
fn standalone_carves_cover_docks_without_snapping_across_the_cut() {
    let mut nav = query(grid(5, 1, |x, _| x == 0 || x == 4));
    let spec = OffMeshLink2d {
        max_snap_distance: 1.,
        ..bridge_spec()
    };
    let id = nav.add_off_mesh_link(spec).unwrap();
    let wall = NavObstacle2d::rectangle(Vec2::new(0.1, 1.))
        .with_carve(true)
        .with_padding(0.1);
    let pose = Affine2::from_translation(spec.end);
    assert!(nav.update_obstacles([(&wall, pose)]));
    assert!(!nav.update_obstacles([(&wall, pose)]));
    assert!(!nav.contains_point(spec.end - Vec2::X * 0.15, nav.filter()));
    assert!(
        nav.find_path(spec.start, spec.end + Vec2::X * 0.4, nav.filter())
            .is_none()
    );
    assert!(nav.update_obstacles([]));
    assert_eq!(
        nav.find_path(spec.start, spec.end, nav.filter())
            .unwrap()
            .links()[0]
            .id,
        id
    );
}

#[test]
fn queued_agent_boards_only_after_a_runtime_bridge_opens_and_retreats_on_removal() {
    use nara_nav::{NavTraversalKind, OffMeshLinkPolicy};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(query(grid(5, 1, |x, _| x == 0 || x == 4)))
        .unwrap();
    let spec = bridge_spec();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation((spec.start).extend(0.0)),
            NavAgent2d::autonomous(spec.end)
                .with_max_snap_distance(0.01)
                .with_radius(0.)
                .with_speed(2.)
                .with_acceleration(0.)
                .with_arrival_distance(0.01),
        ))
        .id();
    let agent = |app: &App| app.world().get::<NavAgent2d>(entity).unwrap().clone();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    assert!(agent(&app).is_partial());
    let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh2dQuery>();
    let id = nav.add_off_mesh_link(spec).unwrap();
    nav.set_off_mesh_link_kind(id, NavTraversalKind::MovingPlatform);
    nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    app.step_fixed(step).unwrap();
    assert!(agent(&app).traversal_request().is_none());
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open);
    for _ in 0..10 {
        app.step_fixed(step).unwrap();
        if agent(&app).traversal_request().is_some() {
            break;
        }
    }
    assert_eq!(agent(&app).traversal_request().unwrap().progress, 0.);
    let mid = spec.start.lerp(spec.end, 0.5);
    let world = app.world_mut().unwrap();
    world.resource_scope(|world, mut nav: Mut<NavMesh2dQuery>| {
        let mut rider = world.get_mut::<NavAgent2d>(entity).unwrap();
        nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
        assert_eq!(
            rider.submit_traversal_progress(&nav, id, 0.5, mid),
            Err(nara_nav::NavQueryError::LinkUnavailable)
        );
        nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open);
        rider.submit_traversal_progress(&nav, id, 0.5, mid).unwrap();
        world.get_mut::<Transform>(entity).unwrap().set_xy(mid);
        assert!(nav.remove_off_mesh_link(id));
    });
    app.step_fixed(step).unwrap();
    assert!(agent(&app).traversal_request().is_none());
    assert!(position(&app, entity).x < mid.x);
    assert!(agent(&app).is_partial());
}

#[test]
fn agent_reaches_goal_around_a_circle_inside_a_single_cooked_face() {
    let mesh = NavMesh2dAsset::new(
        vec![Vec2::ZERO, Vec2::X * 24., Vec2::Y * 24.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(query(mesh)).unwrap();
    let world = app.world_mut().unwrap();
    let center = Vec2::new(6., 3.);
    world.spawn((
        Transform::from_translation((center).extend(0.0)),
        NavObstacle2d::circle(1.).with_carve(true).with_avoid(false),
    ));
    let goal = Vec2::new(11., 3.);
    let id = world
        .spawn((
            Transform::from_xy(1., 3.),
            NavAgent2d::autonomous(goal)
                .with_radius(0.)
                .with_speed(5.)
                .with_acceleration(0.)
                .with_arrival_distance(0.001),
        ))
        .id();
    for _ in 0..120 {
        app.step_fixed(Duration::from_millis(50)).unwrap();
        assert!(position(&app, id).distance(center) >= 0.999);
        if app.world().get::<NavAgent2d>(id).unwrap().is_finished() {
            break;
        }
    }
    assert!(
        position(&app, id).distance(goal) < 0.001,
        "{:?}",
        app.world().get::<NavAgent2d>(id)
    );
}

#[test]
fn manual_advance_rechecks_carved_ground_after_committed_landing() {
    let mut nav = query(grid(9, 1, |x, _| x == 0 || x >= 4));
    let spec = bridge_spec();
    nav.add_off_mesh_link(spec).unwrap();
    let goal = Vec2::new(8.5, 0.5);
    let mut agent = NavAgent2d::default();
    agent.follow_path(nav.find_path(spec.start, goal, nav.filter()).unwrap());
    let mid = agent.advance_with_query(&nav, spec.start, 2.);
    assert!(agent.active_off_mesh_link().is_some());
    let wall = NavObstacle2d::rectangle(Vec2::new(0.2, 1.)).with_carve(true);
    nav.update_obstacles([(&wall, Affine2::from_translation(Vec2::new(6., 0.5)))]);
    assert_eq!(agent.advance_with_query(&nav, mid, 20.), spec.end);
    assert_eq!(agent.path_status(), nara_nav::NavPathStatus::Invalidated);
    assert_eq!(agent.advance_with_query(&nav, spec.end, 20.), spec.end);
    nav.update_obstacles([]);
    assert_eq!(agent.advance_with_query(&nav, spec.end, 20.), goal);
}

#[test]
fn dynamic_linear_advance_uses_live_exit_and_keeps_only_matching_remainders() {
    use nara_nav::NavLinkAnchor::World;
    for shift in [Vec2::ZERO, Vec2::Y] {
        let mut nav = query(grid(8, 2, |x, _| x == 0 || x >= 4));
        let spec = bridge_spec();
        let id = nav.add_off_mesh_link(spec).unwrap();
        nav.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end));
        nav.update_link_anchors(|_, _| None);
        let goal = Vec2::new(7.5, 0.5);
        let mut agent = NavAgent2d::default();
        agent.follow_path(nav.find_path(spec.start, goal, nav.filter()).unwrap());
        let mid = agent.advance_with_query(&nav, spec.start, 1.);
        nav.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end + shift));
        nav.update_link_anchors(|_, _| None);
        let exit = agent.advance_with_query(&nav, mid, 20.);
        if shift == Vec2::ZERO {
            assert_eq!(exit, goal);
            assert_eq!(agent.path_status(), nara_nav::NavPathStatus::Arrived);
        } else {
            assert_eq!(exit, spec.end + shift);
            assert_eq!(agent.path_status(), nara_nav::NavPathStatus::Invalidated);
        }
    }
}

#[test]
fn explicit_external_cancel_recovers_original_launch_after_closure_or_despawn() {
    use nara_nav::{NavLinkAnchor, NavTraversalKind, OffMeshLinkPolicy};
    for despawn in [false, true] {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
        let spec = bridge_spec();
        let platform = app
            .world_mut()
            .unwrap()
            .spawn(Transform::from_translation((spec.start).extend(0.0)))
            .id();
        let mut nav = query(grid(5, 2, |x, _| x == 0 || x == 4));
        let id = nav.add_off_mesh_link(spec).unwrap();
        nav.set_off_mesh_link_kind(id, NavTraversalKind::MovingPlatform);
        nav.set_off_mesh_link_anchors(
            id,
            NavLinkAnchor::EntityLocal {
                entity: platform,
                offset: Vec2::ZERO,
            },
            NavLinkAnchor::World(spec.end),
        );
        nav.update_link_anchors(|_, _| Some(spec.start));
        let mut agent = NavAgent2d::default().with_motion_mode(MotionMode::Transform);
        agent.follow_path(nav.find_path(spec.start, spec.end, nav.filter()).unwrap());
        assert_eq!(agent.advance_with_query(&nav, spec.start, 2.), spec.start);
        let pose = Vec2::new(2., 3.);
        agent
            .submit_traversal_progress(&nav, id, 0.5, pose)
            .unwrap();
        app.insert_resource(nav).unwrap();
        let rider = app
            .world_mut()
            .unwrap()
            .spawn((Transform::from_translation((pose).extend(0.0)), agent))
            .id();
        let step = Duration::from_millis(50);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(platform)
            .unwrap()
            .translation
            .y += 1.0;
        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world()
                .get::<NavAgent2d>(rider)
                .unwrap()
                .traversal_request()
                .unwrap()
                .start,
            spec.start + Vec2::Y
        );
        if despawn {
            app.world_mut().unwrap().despawn(platform);
        } else {
            app.world_mut()
                .unwrap()
                .resource_mut::<NavMesh2dQuery>()
                .set_off_mesh_link_policy(id, OffMeshLinkPolicy::Closed);
        }
        app.step_fixed(step).unwrap();
        let mut agent = app
            .world_mut()
            .unwrap()
            .get_mut::<NavAgent2d>(rider)
            .unwrap();
        assert_eq!(agent.path_status(), nara_nav::NavPathStatus::Invalidated);
        assert_eq!(agent.cancel_traversal(), Some(spec.start));
        assert_eq!(agent.cancel_traversal(), None);
    }
}

#[test]
fn polygon_rejects_intersections_overlaps_and_reversals_but_allows_concavity() {
    use nara_nav::NavPolygon2d;
    for points in [
        vec![[0., 0.], [2., 2.], [0., 2.], [2., 0.]],
        vec![[0., 0.], [2., 0.], [1., 0.], [1., 1.]],
        vec![[0., 0.], [4., 0.], [4., 2.], [1., 0.], [3., 0.], [0., 2.]],
    ] {
        assert!(
            NavPolygon2d::new(&points.into_iter().map(Vec2::from_array).collect::<Vec<_>>())
                .is_none()
        );
    }
    let mut valid = [Vec2::ZERO, Vec2::X, Vec2::splat(0.25), Vec2::Y];
    assert!(NavPolygon2d::new(&valid).is_some());
    valid.reverse();
    assert!(NavPolygon2d::new(&valid).is_some());
}

#[test]
fn registration_checks_live_docks_and_carved_faces_before_publication() {
    use nara_nav::{NavLinkAnchor::World, NavQueryError};
    let mut nav = query(grid(5, 2, |x, _| x == 0 || x == 4));
    let spec = bridge_spec();
    let moved = OffMeshLink2d {
        start: spec.start + Vec2::Y,
        end: spec.end + Vec2::Y,
        ..spec
    };
    let id = nav.add_off_mesh_link(spec).unwrap();
    nav.set_off_mesh_link_anchors(id, World(moved.start), World(moved.end));
    nav.update_link_anchors(|_, _| None);
    let version = nav.topology_version();
    assert_eq!(
        nav.add_off_mesh_link(moved),
        Err(NavQueryError::DuplicateLink)
    );
    assert_eq!(nav.topology_version(), version);
    assert_eq!(nav.off_mesh_link_ids(), [id]);
    let wall = NavObstacle2d::rectangle(Vec2::splat(0.25)).with_carve(true);
    nav.update_obstacles([(&wall, Affine2::from_translation(spec.end))]);
    assert_eq!(
        nav.add_off_mesh_link(spec),
        Err(NavQueryError::InvalidLinkEndpoints)
    );
    nav.update_obstacles([]);
    let other = nav.add_off_mesh_link(spec).unwrap();
    assert_eq!(
        nav.find_path(spec.start, spec.end, nav.filter())
            .unwrap()
            .links()[0]
            .id,
        other
    );
}

const LARGE_X: f32 = 16_777_216.;

fn distant_floor() -> NavMesh2dQuery {
    query(
        NavMesh2dAsset::new(
            vec![
                Vec2::new(LARGE_X, 0.),
                Vec2::new(LARGE_X + 32., 0.),
                Vec2::new(LARGE_X + 32., 12.),
                Vec2::new(LARGE_X, 12.),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap(),
    )
}

#[test]
fn distant_polygon_cuts_preserve_portals_in_both_windings() {
    let mut ring = [
        Vec2::new(-4., -2.),
        Vec2::new(4., -1.),
        Vec2::new(2., 3.),
        Vec2::new(-4., 2.),
    ];
    let carve = |ring: &[Vec2]| {
        let mut nav = distant_floor();
        let shape = NavObstacle2d::polygon(ring).unwrap().with_carve(true);
        let center = Vec2::new(LARGE_X + 16., 6.);
        nav.update_obstacles([(&shape, Affine2::from_translation(center))]);
        let mesh = nav.mesh().unwrap();
        assert!(!nav.contains_point(center, nav.filter()));
        assert!((0..mesh.triangles().len()).all(|i| mesh.component_id(i as u32) == Some(0)));
        let path = nav
            .find_path(center - Vec2::X * 12., center + Vec2::X * 12., nav.filter())
            .unwrap();
        assert!(path.points().len() > 2);
        (mesh.clone(), path.points().to_vec())
    };
    let forward = carve(&ring);
    ring.reverse();
    assert_eq!(forward, carve(&ring));
}

#[test]
fn large_x_never_hides_a_short_y_wall_or_disconnected_bank() {
    let mut nav = distant_floor();
    let center = Vec2::new(LARGE_X + 16., 6.);
    let start = center - Vec2::Y * 0.5;
    let end = center + Vec2::Y * 0.5;
    let path = nav.find_path(start, end, nav.filter()).unwrap();
    let wall = NavObstacle2d::rectangle(Vec2::new(20., 0.125)).with_carve(true);
    nav.update_obstacles([(&wall, Affine2::from_translation(center))]);
    assert!(nav.contains_point(start, nav.filter()) && nav.contains_point(end, nav.filter()));
    assert!(nav.find_path(start, end, nav.filter()).is_none());
    assert!(!nav.is_path_current(&path));
    let mut agent = NavAgent2d::default();
    agent.follow_path(path);
    assert_eq!(agent.advance_with_query(&nav, start, 3.), start);
}

#[cfg(feature = "rollback")]
#[test]
fn agent_digest_distinguishes_covered_deleted_and_foreign_link_paths() {
    use nara_input::replay::CanonicalDigest;
    let make = || query(grid(5, 1, |x, _| x == 0 || x == 4));
    let spec = bridge_spec();
    let mut nav = make();
    let id = nav.add_off_mesh_link(spec).unwrap();
    let mut agent = NavAgent2d::default();
    agent.follow_path(nav.find_path(spec.start, spec.end, nav.filter()).unwrap());
    let digest = |nav: &NavMesh2dQuery| {
        let mut digest = CanonicalDigest::new("test.link");
        agent
            .write_checkpoint_digest(Some(nav), &mut digest)
            .unwrap();
        digest.finish()
    };
    let original = digest(&nav);
    let obstacle = NavObstacle2d::rectangle(Vec2::splat(0.2)).with_carve(true);
    nav.update_obstacles([(&obstacle, Affine2::from_translation(spec.end))]);
    let covered = digest(&nav);
    assert_ne!(covered, original);
    nav.remove_off_mesh_link(id);
    let deleted = digest(&nav);
    assert_ne!(covered, deleted);
    assert_ne!(deleted, digest(&make()));
}

#[test]
fn unrelated_carves_preserve_weighted_detour_and_search_budget() {
    use nara_nav::NavStepMetrics2d;
    let mut costs = [1.; 64];
    costs[1] = 100.;
    let mut areas = vec![NavAreaId(0); 80];
    areas[6..14].fill(NavAreaId(1));
    let floor = grid(10, 4, |_, _| true)
        .with_navigation(areas, costs, vec![])
        .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(query(floor)).unwrap();
    let start = Vec2::splat(0.5);
    let goal = Vec2::new(9.5, 0.5);
    let id = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation((start).extend(0.0)),
            NavAgent2d::autonomous(goal).with_speed(0.),
        ))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    let nav = app.world().resource::<NavMesh2dQuery>();
    assert_eq!(
        nav.raycast_outcome(start, goal, nav.filter()),
        NavRaycastOutcome2d::Clear
    );
    let before = app
        .world()
        .get::<NavAgent2d>(id)
        .unwrap()
        .remaining()
        .to_vec();
    assert!(before.len() > 1);
    let obstacle = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::from_xy(5., 3.5),
            NavObstacle2d::rectangle(Vec2::splat(0.25)).with_carve(true),
        ))
        .id();
    for enabled in [true, false] {
        app.world_mut()
            .unwrap()
            .get_mut::<NavObstacle2d>(obstacle)
            .unwrap()
            .enabled = enabled;
        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world()
                .resource::<NavStepMetrics2d>()
                .searches_performed,
            0
        );
        assert_eq!(
            app.world().get::<NavAgent2d>(id).unwrap().remaining(),
            before
        );
    }
}

#[test]
fn fixed_linear_lands_and_walks_the_rest_of_an_explicit_path() {
    use nara_nav::{NavLinkAnchor::World, NavPathStatus, OffMeshLinkPolicy};
    let mut nav = query(grid(8, 1, |x, _| x == 0 || x >= 4));
    let spec = bridge_spec();
    let id = nav.add_off_mesh_link(spec).unwrap();
    nav.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end));
    nav.update_link_anchors(|_, _| None);
    let goal = Vec2::new(7.5, 0.5);
    let mut agent = NavAgent2d::default()
        .with_motion_mode(MotionMode::Transform)
        .with_radius(0.)
        .with_speed(10.)
        .with_acceleration(0.)
        .with_arrival_distance(0.001);
    agent.follow_path(nav.find_path(spec.start, goal, nav.filter()).unwrap());
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
    app.insert_resource(nav).unwrap();
    let rider = app
        .world_mut()
        .unwrap()
        .spawn((Transform::from_translation((spec.start).extend(0.0)), agent))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    assert!(
        app.world()
            .get::<NavAgent2d>(rider)
            .unwrap()
            .active_off_mesh_link()
            .is_some()
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh2dQuery>()
        .set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    for _ in 0..20 {
        app.step_fixed(step).unwrap();
    }
    assert_eq!(position(&app, rider), goal);
    assert_eq!(
        app.world().get::<NavAgent2d>(rider).unwrap().path_status(),
        NavPathStatus::Arrived
    );
}

#[test]
fn explicit_reprice_consumes_only_new_planar_corners() {
    for mesh in [
        NavMesh2dAsset::new(
            vec![Vec2::ZERO, Vec2::X * 8., Vec2::Y * 8.],
            vec![[0, 1, 2]],
        )
        .unwrap(),
        grid(6, 4, |x, y| !(2..4).contains(&x) || y == 3),
    ] {
        let mut nav = query(mesh);
        let start = Vec2::splat(0.5);
        let end = Vec2::new(5.5, 0.5);
        let path = nav.find_path(start, end, nav.filter()).unwrap();
        let first = path.points()[1];
        let mut agent = NavAgent2d::default();
        agent.follow_path(path);
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(NavAreaId(0), 3.).unwrap();
        nav.set_filter(filter);
        let p = agent.advance_with_query(&nav, start, start.distance(first));
        assert!(p.distance(first) < 1e-5);
        if first != end {
            assert!(agent.remaining().len() >= 2);
        }
        assert_eq!(agent.advance_with_query(&nav, p, 20.), end);
        assert!(agent.remaining().is_empty());
    }
}

#[test]
fn live_area_blocks_explicit_bridge_and_resume_until_reopened() {
    use nara_nav::OffMeshLinkPolicy;
    let mut nav = query(grid(5, 1, |x, _| x == 0 || x == 4));
    let link = bridge_spec();
    let id = nav.add_off_mesh_link(link).unwrap();
    let mut filter = NavQueryFilter::default();
    filter.area_mask = NavAreaMask(!(1 << 2));
    nav.set_filter(filter);
    let path = nav.find_path(link.start, link.end, nav.filter()).unwrap();
    let mut agent = NavAgent2d::default();
    agent.follow_path(path.clone());
    let mid = agent.advance_with_query(&nav, link.start, 1.);
    let saved = agent.active_off_mesh_link().unwrap();
    let mut waiting = NavAgent2d::default();
    waiting.follow_path(path.clone());
    assert_eq!(
        nav.set_area_in_bounds(
            link.end - Vec2::splat(0.1),
            link.end + Vec2::splat(0.1),
            NavAreaId(2)
        )
        .unwrap(),
        2
    );
    assert!(!nav.is_path_current(&path));
    assert_eq!(
        waiting.advance_with_query(&nav, link.start, 10.),
        link.start
    );
    assert!(
        NavAgent2d::default()
            .resume_off_mesh_link_on_query(&nav, saved)
            .is_err()
    );
    assert_eq!(nav.clear_area_overrides().unwrap(), 2);
    nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    assert_eq!(
        waiting.advance_with_query(&nav, link.start, 10.),
        link.start
    );
    assert_eq!(
        agent.resume_off_mesh_link_on_query(&nav, saved).unwrap(),
        mid
    );
    assert_eq!(agent.advance_with_query(&nav, mid, 10.), link.end);
    nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open);
    assert_eq!(waiting.advance_with_query(&nav, link.start, 10.), link.end);
}

#[test]
fn planar_cut_cannot_hide_an_area_reprice() {
    let mut nav = query(grid(6, 4, |_, _| true));
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(NavAreaId(2), 10.).unwrap();
    nav.set_filter(filter);
    let path = nav
        .find_path(Vec2::splat(0.5), Vec2::new(5.5, 0.5), nav.filter())
        .unwrap();
    let obstacle = NavObstacle2d::rectangle(Vec2::splat(0.25)).with_carve(true);
    nav.update_obstacles([(&obstacle, Affine2::from_translation(Vec2::new(2.5, 3.5)))]);
    assert!(nav.is_path_current(&path));
    nav.set_area_in_bounds(Vec2::new(2.1, 0.1), Vec2::new(2.9, 0.9), NavAreaId(2))
        .unwrap();
    assert!(!nav.is_path_current(&path));
}
