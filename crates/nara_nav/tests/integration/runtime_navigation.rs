use std::{sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec3};
use nara_ecs::Entity;
use nara_nav::{
    MotionMode, Nav3dPlugin, NavAgent3d, NavAreaId, NavAreaMask, NavMesh3dAsset, NavMesh3dQuery,
    NavObstacle3d, NavPathStatus, NavQueryError, NavQueryFilter, NavRaycastOutcome3d,
    NavReachability, OffMeshLink3d,
};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};

const STEP: Duration = Duration::from_millis(50);

fn ground(x: f32, z: f32) -> Vec3 {
    Vec3::new(x, 0.0, z)
}

fn rectangles(tiles: &[(Vec3, Vec3)]) -> NavMesh3dAsset {
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    for &(lo, hi) in tiles {
        let first = vertices.len() as u32;
        vertices.extend([
            lo,
            Vec3::new(hi.x, hi.y, lo.z),
            hi,
            Vec3::new(lo.x, lo.y, hi.z),
        ]);
        triangles.extend([[first, first + 1, first + 2], [first, first + 2, first + 3]]);
    }
    NavMesh3dAsset::new(vertices, triangles).unwrap()
}

fn grid(width: u32, depth: u32, keep: impl Fn(u32, u32) -> bool) -> NavMesh3dAsset {
    let vertices = (0..=depth)
        .flat_map(|z| (0..=width).map(move |x| ground(x as f32, z as f32)))
        .collect();
    let mut triangles = Vec::new();
    for z in 0..depth {
        for x in 0..width {
            if keep(x, z) {
                let a = z * (width + 1) + x;
                let b = a + 1;
                let d = a + width + 1;
                let c = d + 1;
                triangles.extend([[a, b, c], [a, c, d]]);
            }
        }
    }
    NavMesh3dAsset::new(vertices, triangles).unwrap()
}

fn query(mesh: NavMesh3dAsset) -> NavMesh3dQuery {
    NavMesh3dQuery::new(Arc::new(mesh)).unwrap()
}

fn app(nav: NavMesh3dQuery) -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.add_plugin(Nav3dPlugin).unwrap();
    app.world_mut().unwrap().insert_resource(nav);
    app
}

fn tick(app: &mut App) {
    app.step_fixed(STEP).unwrap();
}

fn pose(app: &App, entity: Entity) -> Transform {
    *app.world().get::<Transform>(entity).unwrap()
}

fn agent(app: &App, entity: Entity) -> &NavAgent3d {
    app.world().get::<NavAgent3d>(entity).unwrap()
}

fn nav(app: &App) -> &NavMesh3dQuery {
    app.world().resource::<NavMesh3dQuery>()
}

fn spawn(app: &mut App, start: Vec3, agent: NavAgent3d) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((Transform::from_translation(start), agent))
        .id()
}

fn obstacle(app: &mut App, at: Vec3, radius: f32, carve: bool) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            Transform::from_translation(at + Vec3::Y * 0.875),
            NavObstacle3d {
                carve,
                ..NavObstacle3d::cylinder(radius, 1.75)
            },
        ))
        .id()
}

fn link(start: Vec3, end: Vec3, cost_multiplier: f32, area: NavAreaId, tag: u32) -> OffMeshLink3d {
    OffMeshLink3d {
        start,
        end,
        bidirectional: false,
        cost_multiplier,
        area,
        tag,
    }
}

#[test]
fn drain_only_snapshot_preserves_the_first_surface_step_on_a_projected_landing() {
    use nara_nav::OffMeshLinkPolicy::DrainOnly;
    let floor = |x, z| Vec3::new(x, 0.04, z);
    let mesh = Arc::new(rectangles(&[
        (floor(-3., -1.8), floor(3., 1.7)),
        // The plane-foot calculation on this width differs from the exact
        // constant floor height by one f64 ULP.
        (floor(-2.6, -6.), floor(2.6, -2.6)),
    ]));
    let bridge = link(ground(0., -1.45), ground(0., -2.95), 1., NavAreaId(0), 42);
    let setup = || {
        let mut q = NavMesh3dQuery::new(mesh.clone()).unwrap();
        let id = q.add_off_mesh_link(bridge, 0.5).unwrap();
        (app(q), id)
    };
    let runner = || {
        NavAgent3d::autonomous(ground(0., -4.35))
            .with_speed(1.6)
            .with_radius(0.)
    };
    let (mut live, id) = setup();
    let a = spawn(&mut live, floor(-0.95, -0.85), runner());
    for _ in 0..80 {
        tick(&mut live);
        if agent(&live, a)
            .active_off_mesh_link()
            .is_some_and(|s| s.progress > 0.3)
        {
            break;
        }
    }
    let (mut loaded, new_id) = setup();
    assert_ne!(id, new_id);
    for (world, key) in [(&mut live, id), (&mut loaded, new_id)] {
        assert!(
            world
                .world_mut()
                .unwrap()
                .resource_mut::<NavMesh3dQuery>()
                .set_off_mesh_link_policy(key, DrainOnly)
        );
    }
    let snapshot = agent(&live, a).off_mesh_link_snapshot().unwrap();
    let mut restored = runner();
    let position = restored
        .resume_off_mesh_link_snapshot_on_query(nav(&loaded), snapshot)
        .unwrap();
    let b = spawn(&mut loaded, position, restored);
    loaded
        .world_mut()
        .unwrap()
        .get_mut::<Transform>(b)
        .unwrap()
        .rotation = pose(&live, a).rotation;
    for step in 1..=60 {
        tick(&mut live);
        tick(&mut loaded);
        assert_eq!(pose(&live, a), pose(&loaded, b), "pose at step {step}");
        assert_eq!(
            agent(&live, a).velocity(),
            agent(&loaded, b).velocity(),
            "velocity at step {step}"
        );
    }
    assert!(agent(&live, a).is_finished());
}

#[test]
fn agent_inserts_a_transform_on_spawn() {
    let mut world = nara_ecs::World::new();
    let agent = world.spawn(NavAgent3d::default());
    assert_eq!(agent.get::<Transform>(), Some(&Transform::default()));
}

#[test]
fn weighted_links_can_beat_a_short_direct_link_and_respect_masks_and_direction() {
    let (start, remote, goal) = (ground(1.0, 1.0), ground(1.0, 26.0), ground(11.0, 1.0));
    let mut nav = query(rectangles(&[
        (ground(0.0, 0.0), ground(2.0, 2.0)),
        (ground(0.0, 25.0), ground(2.0, 27.0)),
        (ground(10.0, 0.0), ground(12.0, 2.0)),
    ]));
    let walk = NavAreaId(0);
    let jump = NavAreaId(4);
    assert!(nav.find_path(start, goal, 0.0).is_none());
    assert_eq!(nav.first_unreachable_triangle(0), Ok(Some(2)));
    let direct = nav
        .add_off_mesh_link(
            OffMeshLink3d {
                bidirectional: true,
                ..link(start, goal, 0.4, walk, 41)
            },
            0.0,
        )
        .unwrap();
    let via_remote = nav
        .add_off_mesh_link(link(start, remote, 0.02, jump, 42), 0.0)
        .unwrap();
    nav.add_off_mesh_link(link(remote, goal, 0.02, jump, 43), 0.0)
        .unwrap();
    assert_eq!(nav.first_unreachable_triangle(0), Ok(None));

    let route = nav.find_path(start, goal, 0.0).unwrap();
    assert_eq!(route.points(), &[start, remote, goal]);
    assert_eq!(
        route
            .links()
            .iter()
            .map(|marker| marker.tag)
            .collect::<Vec<_>>(),
        [42, 43]
    );
    assert_eq!(route.links()[0].id, via_remote);
    assert_eq!(route.links()[1].start_index, 1);
    let reverse = nav.find_path(goal, start, 0.0).unwrap();
    assert_eq!(reverse.points(), &[goal, start]);
    assert_eq!(reverse.links()[0].id, direct);

    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(jump, 10.0).unwrap();
    let costlier = nav
        .find_path_with_options(start, goal, 0.0, &filter, false)
        .unwrap();
    assert_eq!(costlier.path.links()[0].id, direct);
    filter.set_area_cost(jump, 1.0).unwrap();
    filter.area_mask = NavAreaMask::from_area(walk);
    let masked = nav
        .find_path_with_options(start, goal, 0.0, &filter, false)
        .unwrap();
    assert_eq!(masked.path.links()[0].id, direct);
    assert!(nav.remove_off_mesh_link(direct));
    assert!(!nav.remove_off_mesh_link(direct));
    assert!(nav.find_path(goal, start, 0.0).is_none());
    assert!(nav.find_path(start, goal, 0.0).is_some());
    assert_eq!(nav.first_unreachable_triangle(0), Ok(None));
    assert_eq!(nav.first_unreachable_triangle(4), Ok(Some(0)));
    assert!(
        nav.find_path_with_options(start, goal, 0.0, &filter, false)
            .is_none()
    );
    assert_eq!(
        nav.add_off_mesh_link(link(start, ground(6.0, 20.0), 1.0, walk, 99), 0.0),
        Err(NavQueryError::InvalidLinkEndpoints)
    );
}

#[test]
fn link_search_charges_the_last_walking_leg_even_inside_the_goal_triangle() {
    let start = ground(0.5, 0.25);
    let (near_entry, goal) = (ground(10.5, 0.25), ground(27.0, 0.25));
    let mut nav = query(rectangles(&[
        (Vec3::ZERO, ground(2.0, 2.0)),
        (ground(10.0, 0.0), ground(30.0, 2.0)),
    ]));
    nav.add_off_mesh_link(link(start, near_entry, 0.05, NavAreaId(0), 1), 0.0)
        .unwrap();
    let best = nav
        .add_off_mesh_link(link(start, goal, 0.1, NavAreaId(0), 2), 0.0)
        .unwrap();
    let path = nav.find_path(start, goal, 0.0).unwrap();
    assert_eq!(path.links()[0].id, best);
    assert_eq!(path.points(), &[start, goal]);
}

#[test]
fn expensive_and_masked_triangles_route_around_the_same_strip() {
    let mut nav = query(grid(7, 5, |_, _| true));
    let (start, goal) = (ground(0.5, 2.5), ground(6.5, 2.5));
    let expensive = NavAreaId(63);
    for x in 2..=4 {
        let face = 2 * (2 * 7 + x);
        nav.set_triangle_area(face, expensive).unwrap();
        nav.set_triangle_area(face + 1, expensive).unwrap();
    }
    assert_eq!(
        nav.find_path(start, goal, 0.0).unwrap().points(),
        &[start, goal]
    );
    let mut filter = NavQueryFilter::default();
    assert_eq!(
        filter.set_area_cost(expensive, f32::INFINITY),
        Err(NavQueryError::InvalidCost)
    );
    assert_eq!(
        nav.set_triangle_area(0, NavAreaId(64)),
        Err(NavQueryError::InvalidArea(NavAreaId(64)))
    );
    filter.set_area_cost(expensive, 20.0).unwrap();
    nav.set_filter(filter.clone());
    let detour = nav.find_path(start, goal, 0.0).unwrap();
    assert!(
        detour
            .points()
            .iter()
            .any(|point| (point.z - 2.5).abs() >= 0.49),
        "{detour:?}"
    );
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    let masked = nav
        .find_path_with_options(start, goal, 0.0, &filter, false)
        .unwrap();
    assert!(
        masked
            .path
            .points()
            .iter()
            .any(|point| (point.z - 2.5).abs() >= 0.49),
        "{masked:?}"
    );
    assert!(
        nav.project_with_filter(ground(3.5, 2.5), 0.0, &filter)
            .is_none()
    );
    let hit = nav.raycast_with_filter(start, goal, &filter).unwrap();
    assert!(hit.point.abs_diff_eq(ground(2.0, 2.5), 1e-5));
}

#[test]
fn partial_path_ends_at_the_closest_reachable_surface_for_disconnected_and_masked_goals() {
    let (start, goal) = (ground(0.5, 0.25), ground(6.0, 1.3));
    let nav = query(rectangles(&[
        (Vec3::ZERO, ground(2.0, 2.0)),
        (ground(5.0, 0.0), ground(7.0, 2.0)),
    ]));
    assert!(nav.find_path(start, goal, 0.0).is_none());
    let partial = nav
        .find_path_with_options(start, goal, 0.0, nav.filter(), true)
        .unwrap();
    assert!(partial.is_partial);
    assert_eq!(partial.path.points(), &[start, ground(2.0, 1.3)]);

    let mut nav = query(grid(3, 1, |_, _| true));
    let blocked = NavAreaId(1);
    nav.set_triangle_area(4, blocked).unwrap();
    nav.set_triangle_area(5, blocked).unwrap();
    let mut filter = nav.filter().clone();
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    nav.set_filter(filter);
    let goal = ground(2.5, 0.25);
    assert!(nav.find_path(start, goal, 1.0).is_none());
    let partial = nav
        .find_path_with_options(start, goal, 1.0, nav.filter(), true)
        .unwrap();
    assert!(partial.is_partial);
    assert_eq!(partial.path.points().last(), Some(&ground(2.0, 0.25)));
    assert!(
        nav.find_path_with_options(goal, start, 1.0, nav.filter(), true)
            .is_none()
    );
    let outside = nav
        .find_path_with_options(start, ground(10.0, 0.5), 0.0, nav.filter(), true)
        .unwrap();
    assert!(outside.is_partial);
    assert_eq!(outside.path.points().last(), Some(&ground(2.0, 0.5)));
}

#[test]
fn typed_spatial_queries_distinguish_missing_blocked_and_clear_surfaces() {
    let start = ground(0.25, 0.25);
    let across_portal = ground(0.75, 0.75);
    let outside = ground(1.75, 0.25);
    let empty = NavMesh3dQuery::default();
    assert_eq!(
        empty.raycast_outcome(start, across_portal),
        NavRaycastOutcome3d::NoSurface
    );
    assert_eq!(
        empty.reachability(start, across_portal, 0.0),
        NavReachability::Unknown
    );

    let mesh = NavMesh3dAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Z, Vec3::X + Vec3::Z],
        vec![[0, 2, 1], [1, 3, 2]],
    )
    .unwrap();
    assert_eq!(mesh.edges().filter(|(_, portal)| *portal).count(), 1);
    let nav = query(mesh);
    assert_eq!(
        nav.raycast_outcome(start, across_portal),
        NavRaycastOutcome3d::Clear
    );
    assert!(nav.raycast(start, across_portal).is_none());
    assert!(matches!(
        nav.reachability(start, across_portal, 0.0),
        NavReachability::Reachable(_)
    ));
    assert_eq!(
        nav.raycast_outcome(outside, start),
        NavRaycastOutcome3d::NoSurface
    );
    assert!(nav.raycast(outside, start).is_none());
    assert_eq!(
        nav.reachability(outside, start, 0.0),
        NavReachability::Unreachable
    );
    assert!(matches!(
        nav.reachability(start, outside, 0.0),
        NavReachability::Partial(_)
    ));
    let hit = nav.raycast(start, outside).unwrap();
    assert_eq!(
        nav.raycast_outcome(start, outside),
        NavRaycastOutcome3d::Hit(hit)
    );
    assert!(hit.point.abs_diff_eq(ground(1.0, 0.25), 1e-6));

    let mut blocked = NavQueryFilter::default();
    blocked.area_mask = NavAreaMask::NONE;
    assert_eq!(
        nav.raycast_outcome_with_filter(start, across_portal, &blocked),
        NavRaycastOutcome3d::NoSurface
    );
    assert_eq!(
        nav.reachability_with_filter(start, across_portal, 0.0, &blocked),
        NavReachability::Unreachable
    );
}

#[test]
fn raycast_walks_portals_through_vertices_and_reports_holes_and_slope_height() {
    let hole = query(grid(3, 3, |x, z| (x, z) != (1, 1)));
    let hit = hole.raycast(ground(0.25, 1.5), ground(2.75, 1.5)).unwrap();
    assert!(hit.point.abs_diff_eq(ground(1.0, 1.5), 1e-6));
    assert!((hit.t - 0.3).abs() < 1e-6);
    assert!(
        hole.mesh()
            .unwrap()
            .triangles()
            .get(hit.triangle as usize)
            .is_some()
    );
    assert!(hole.raycast(ground(0.25, 0.5), ground(2.75, 0.5)).is_none());
    let clean = query(grid(3, 3, |_, _| true));
    assert!(
        clean
            .raycast(ground(0.25, 0.25), ground(2.75, 2.75))
            .is_none()
    );

    let slopes = query(rectangles(&[
        (Vec3::ZERO, Vec3::new(2.0, 2.0, 2.0)),
        (Vec3::Y * 5.0, Vec3::new(1.0, 5.0, 2.0)),
    ]));
    let from = Vec3::new(0.5, 0.5, 0.25);
    let to = Vec3::new(3.0, 10.0, 0.25);
    let lower = slopes.raycast(from, to).unwrap();
    assert!(lower.point.abs_diff_eq(Vec3::new(2.0, 2.0, 0.25), 1e-6));
    assert!((lower.t - 0.6).abs() < 1e-6);
    let upper = slopes.raycast(from.with_y(4.99), to).unwrap();
    assert!(upper.point.abs_diff_eq(Vec3::new(1.0, 5.0, 0.25), 1e-6));
}

#[test]
fn seeded_samples_respect_radius_reachable_floors_and_directed_links() {
    let (center, far) = (ground(0.75, 0.5), ground(6.0, 0.5));
    let mut nav = query(rectangles(&[
        (Vec3::ZERO, ground(2.0, 2.0)),
        (Vec3::Y * 3.0, Vec3::new(2.0, 3.0, 2.0)),
        (ground(5.0, 0.0), ground(7.0, 2.0)),
    ]));
    let first = nav.random_reachable_point(center, 10.0, 0).unwrap();
    assert_eq!(nav.random_reachable_point(center, 10.0, 0), Some(first));
    let mut varied = false;
    for seed in 0..36 {
        let sample = nav.random_reachable_point(center, 10.0, seed).unwrap();
        assert_eq!(sample.y, 0.0);
        assert!(sample.x <= 2.0);
        varied |= sample != first;
        let near = nav.random_reachable_point(center, 0.06, seed).unwrap();
        assert!(near.distance(center) <= 0.06);
        assert!(nav.find_path(center, near, 0.0001).is_some());
        assert_eq!(
            nav.random_reachable_point(center + Vec3::Y * 3.0, 10.0, seed)
                .unwrap()
                .y,
            3.0
        );
    }
    assert!(varied);
    assert_eq!(nav.random_reachable_point(center, 0.0, 42), Some(center));
    assert!(nav.random_reachable_point(center, f32::NAN, 0).is_none());
    nav.add_off_mesh_link(link(center, far, 1.0, NavAreaId(1), 1), 0.0)
        .unwrap();
    assert!((0..36).any(|seed| nav.random_reachable_point(center, 10.0, seed).unwrap().x >= 5.0));
    for seed in 0..36 {
        assert!(nav.random_reachable_point(far, 10.0, seed).unwrap().x >= 5.0);
        let mut filter = NavQueryFilter::default();
        filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
        assert!(
            nav.random_reachable_point_with_filter(center, 10.0, seed, &filter)
                .unwrap()
                .x
                <= 2.0
        );
    }
}

#[test]
fn fixed_step_accelerates_turns_slows_and_leaves_manual_agents_alone() {
    let (start, goal) = (ground(1.5, 2.5), ground(7.5, 2.5));
    let nav = query(grid(10, 6, |_, _| true));
    let manual_start = ground(1.5, 5.0);
    let manual_goal = ground(7.5, 5.0);
    let route = nav.find_path(manual_start, manual_goal, 0.0).unwrap();
    let mut manual = NavAgent3d::default().with_motion_mode(MotionMode::Manual);
    manual.follow_path(route.clone());
    let mut app = app(nav);
    let manual = spawn(&mut app, manual_start, manual);
    let entity = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal)
            .with_speed(2.0)
            .with_acceleration(2.0)
            .with_turn_speed(1.0)
            .with_stopping_distance(1.5),
    );
    tick(&mut app);
    let steering = agent(&app, entity);
    assert!(steering.has_path());
    assert!((steering.velocity().x - 0.1).abs() < 1e-4);
    assert!(steering.desired_velocity().x > 1.9);
    assert!(pose(&app, entity).rotation.angle_between(Quat::IDENTITY) <= 0.0501);
    assert!(steering.remaining_distance(pose(&app, entity).translation) < 6.0);

    let mut slowing = false;
    for _ in 0..160 {
        tick(&mut app);
        let position = pose(&app, entity).translation;
        let steering = agent(&app, entity);
        assert!(position.x <= goal.x + 1e-4);
        assert!(steering.velocity().length() <= 2.001);
        if (0.05..0.25).contains(&position.distance(goal)) {
            slowing |= steering.desired_velocity().length() < 1.0;
        }
    }
    assert!(slowing);
    assert!(pose(&app, entity).translation.abs_diff_eq(goal, 1e-4));
    assert!((pose(&app, entity).rotation * Vec3::NEG_Z).abs_diff_eq(Vec3::X, 1e-3));
    assert!(agent(&app, entity).is_finished());
    assert!(!agent(&app, entity).has_path());
    assert_eq!(agent(&app, entity).velocity(), Vec3::ZERO);
    assert_eq!(pose(&app, manual).translation, manual_start);
    assert_eq!(agent(&app, manual).remaining(), route.points());

    let reroute = ground(8.5, 4.0);
    let world = app.world_mut().unwrap();
    let mut steering = world.get_mut::<NavAgent3d>(entity).unwrap();
    steering.set_destination(reroute);
    steering.motion_mode = MotionMode::Velocity;
    tick(&mut app);
    assert_eq!(agent(&app, entity).destination(), Some(reroute));
    assert!(agent(&app, entity).velocity().length() > 0.0);
    assert!(pose(&app, entity).translation.abs_diff_eq(goal, 1e-4));
    app.world_mut()
        .unwrap()
        .get_mut::<NavAgent3d>(entity)
        .unwrap()
        .stop();
    tick(&mut app);
    assert!(agent(&app, entity).is_finished());
    assert_eq!(agent(&app, entity).velocity(), Vec3::ZERO);
}

#[test]
fn agent_reprojects_after_entering_the_mesh() {
    let mut app = app(query(grid(6, 4, |_, _| true)));
    let start = ground(-3.0, 1.5);
    let goal = ground(4.0, 1.5);
    let entity = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal).with_auto_repath(false),
    );
    tick(&mut app);
    let waiting = agent(&app, entity);
    assert_eq!(waiting.destination(), Some(goal));
    assert!(!waiting.has_path());
    assert_eq!(waiting.velocity(), Vec3::ZERO);
    let entry = ground(1.0, 1.5);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap()
        .translation = entry;
    tick(&mut app);
    assert!(agent(&app, entity).has_path());
    assert!(pose(&app, entity).translation.x > entry.x);
    for _ in 0..40 {
        tick(&mut app);
    }
    assert!(pose(&app, entity).translation.abs_diff_eq(goal, 0.001));
}

#[test]
fn autonomous_motion_accumulates_sub_ulp_steps_on_a_distant_surface() {
    let start = ground(131_072.0, 1.0);
    let goal = start + Vec3::X / 16.0;
    let mesh = rectangles(&[(start - ground(1.0, 1.0), start + ground(1.0, 1.0))]);
    let mut app = app(query(mesh));
    let entity = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal)
            .with_speed(0.0625)
            .with_acceleration(0.0625)
            .with_stopping_distance(0.0)
            .with_radius(0.0),
    );
    tick(&mut app);
    assert_eq!(pose(&app, entity).translation, start);
    assert!(agent(&app, entity).velocity().x > 0.0);
    for _ in 0..8 {
        tick(&mut app);
    }
    assert_eq!(pose(&app, entity).translation, start);
    let teleported = start + Vec3::X / 64.0;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap()
        .translation = teleported;
    tick(&mut app);
    assert_eq!(pose(&app, entity).translation, teleported);
    for _ in 0..40 {
        tick(&mut app);
    }
    assert_eq!(pose(&app, entity).translation, goal);
    assert!(agent(&app, entity).is_finished());
}

#[test]
fn reciprocal_agents_pass_head_on_without_contact_and_reach_both_goals() {
    let (left, right) = (ground(1.0, 3.5), ground(10.0, 3.5));
    let mut app = app(query(grid(11, 7, |_, _| true)));
    let first = spawn(
        &mut app,
        left,
        NavAgent3d::autonomous(right)
            .with_speed(2.5)
            .with_radius(0.35),
    );
    let second = spawn(
        &mut app,
        right,
        NavAgent3d::autonomous(left)
            .with_speed(2.5)
            .with_radius(0.35),
    );
    let mut separation = f32::INFINITY;
    let mut detour = 0.0_f32;
    for _ in 0..180 {
        tick(&mut app);
        let (a, b) = (
            pose(&app, first).translation,
            pose(&app, second).translation,
        );
        separation = separation.min(a.distance(b));
        detour = detour.max((a.z - left.z).abs());
    }
    assert!(separation >= 0.69, "minimum separation {separation}");
    assert!(detour >= 0.25, "lateral progress {detour}");
    assert!(pose(&app, first).translation.abs_diff_eq(right, 1e-4));
    assert!(pose(&app, second).translation.abs_diff_eq(left, 1e-4));
    assert!(agent(&app, first).is_finished() && agent(&app, second).is_finished());
}

#[test]
fn agent_passes_a_stationary_non_carving_circle_centered_on_its_route() {
    let (start, goal, center) = (ground(1.0, 3.5), ground(10.0, 3.5), ground(5.5, 3.5));
    let mut app = app(query(grid(11, 7, |_, _| true)));
    let circle = obstacle(&mut app, center, 0.55, false);
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal)
            .with_speed(2.4)
            .with_radius(0.3),
    );
    let mut separation = f32::INFINITY;
    let mut detour = 0.0_f32;
    for _ in 0..220 {
        tick(&mut app);
        let at = pose(&app, walker).translation;
        separation = separation.min(at.distance(center));
        detour = detour.max((at.z - center.z).abs());
    }
    assert!(separation >= 0.84, "minimum separation {separation}");
    assert!(detour >= 0.8, "lateral progress {detour}");
    assert_eq!(pose(&app, circle).translation, center + Vec3::Y * 0.875);
    assert!(nav(&app).raycast(start, goal).is_none());
    assert!(pose(&app, walker).translation.abs_diff_eq(goal, 1e-4));
    assert!(agent(&app, walker).is_finished());
}

#[test]
fn agent_avoids_a_moving_non_carving_obstacle_crossing_its_route() {
    let (start, goal) = (ground(1.0, 3.5), ground(10.0, 3.5));
    let mut app = app(query(grid(11, 7, |_, _| true)));
    let circle = obstacle(&mut app, ground(5.0, 1.3), 0.45, false);
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal)
            .with_speed(2.4)
            .with_radius(0.3),
    );
    let mut separation = f32::INFINITY;
    let mut detour = 0.0_f32;
    for tick_index in 0..160 {
        let center = ground(5.0, 1.3 + (tick_index.min(85) as f32) * 0.05);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(circle)
            .unwrap()
            .translation = center + Vec3::Y * 0.875;
        tick(&mut app);
        let at = pose(&app, walker).translation;
        separation = separation.min(at.distance(center));
        detour = detour.max((at.z - start.z).abs());
    }
    assert!(separation >= 0.745, "minimum separation {separation}");
    assert!(detour >= 0.15, "lateral progress {detour}");
    assert!(nav(&app).raycast(start, goal).is_none());
    assert!(pose(&app, walker).translation.abs_diff_eq(goal, 1e-4));
    assert!(agent(&app, walker).is_finished());
}

#[test]
fn avoidance_can_exceed_the_waypoint_budget_when_needed_to_separate() {
    let (start, goal, center) = (ground(3.0, 2.5), ground(3.02, 2.5), ground(3.58, 2.5));
    let mut app = app(query(grid(8, 5, |_, _| true)));
    obstacle(&mut app, center, 0.4, false);
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal).with_radius(0.3),
    );
    tick(&mut app);
    let at = pose(&app, walker).translation;
    assert!(at.x < 2.89, "{at:?}");
    assert!(at.distance(center) >= 0.699, "{at:?}");
    assert!(agent(&app, walker).velocity().x < -2.2);
}

#[test]
fn a_moved_carve_invalidates_the_corridor_and_a_distant_carve_preserves_progress() {
    let (start, goal) = (ground(0.5, 3.5), ground(9.5, 3.5));
    let mut app = app(query(grid(10, 7, |_, _| true)));
    let circle = obstacle(&mut app, ground(4.5, 1.5), 0.22, true);
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal)
            .with_speed(2.5)
            .with_radius(0.14),
    );
    for _ in 0..10 {
        tick(&mut app);
    }
    assert_eq!(agent(&app, walker).remaining(), &[goal]);
    let center = ground(4.5, 3.5);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(circle)
        .unwrap()
        .translation = center + Vec3::Y * 0.875;
    tick(&mut app);
    let hit = nav(&app).raycast(start, goal).unwrap();
    assert!(hit.point.abs_diff_eq(ground(4.0, 3.5), 1e-5));
    let detour = agent(&app, walker).remaining().to_vec();
    assert!(
        detour.len() > 1
            && detour
                .iter()
                .any(|point| (point.z - center.z).abs() >= 0.49)
    );
    obstacle(&mut app, ground(8.5, 0.5), 0.22, true);
    tick(&mut app);
    assert_eq!(agent(&app, walker).remaining(), detour.as_slice());

    let mut separation = f32::INFINITY;
    for _ in 0..150 {
        tick(&mut app);
        separation = separation.min(pose(&app, walker).translation.distance(center));
    }
    assert!(separation >= 0.35, "minimum clearance {separation}");
    assert!(pose(&app, walker).translation.abs_diff_eq(goal, 1e-4));
    app.world_mut()
        .unwrap()
        .get_mut::<NavObstacle3d>(circle)
        .unwrap()
        .enabled = false;
    tick(&mut app);
    assert!(nav(&app).raycast(start, goal).is_none());
}

#[test]
fn disabled_repath_stops_an_invalid_route_and_lower_carves_spare_the_upper_floor() {
    let low = Vec3::ZERO;
    let high = Vec3::Y * 4.0;
    let (start, goal) = (ground(0.25, 0.5), ground(6.5, 0.5));
    let mut app = app(query(rectangles(&[
        (low, ground(2.0, 1.0)),
        (ground(5.0, 0.0), ground(7.0, 1.0)),
        (high, ground(2.0, 1.0) + high),
        (ground(5.0, 0.0) + high, ground(7.0, 1.0) + high),
    ])));
    let from = ground(1.75, 0.5);
    let to = ground(5.25, 0.5);
    for floor in [low, high] {
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .add_off_mesh_link(link(from + floor, to + floor, 1.0, NavAreaId(0), 10), 0.0)
            .unwrap();
    }
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal).with_auto_repath(false),
    );
    tick(&mut app);
    assert!(agent(&app, walker).has_path());
    let prior = pose(&app, walker).translation;
    obstacle(&mut app, to, 0.15, true);
    tick(&mut app);
    assert_eq!(pose(&app, walker).translation, prior);
    assert_eq!(agent(&app, walker).velocity(), Vec3::ZERO);
    assert!(!agent(&app, walker).has_path());
    assert!(
        nav(&app)
            .find_path(start + high, goal + high, 0.0)
            .is_some()
    );
    assert!(nav(&app).find_path(start, goal, 0.0).is_none());
}

fn bridge(z: f32) -> OffMeshLink3d {
    link(ground(9., z), ground(16., z), 1., NavAreaId(0), z as u32)
}

fn banks() -> NavMesh3dQuery {
    query(rectangles(&[
        (Vec3::ZERO, ground(10., 12.)),
        (ground(15., 0.), ground(25., 12.)),
    ]))
}

fn walkers(app: &mut App, count: usize, goal: Vec3) -> Vec<Entity> {
    (0..count)
        .map(|_| {
            spawn(
                app,
                ground(1., 1.),
                NavAgent3d::autonomous(goal)
                    .with_radius(0.)
                    .with_speed(1.)
                    .with_acceleration(0.),
            )
        })
        .collect()
}

fn assert_moving(app: &App, ids: &[Entity]) {
    for &id in ids {
        assert_eq!(agent(app, id).path_status(), NavPathStatus::Following);
        assert!(agent(app, id).velocity().length() > 0.9);
    }
}

#[test]
fn unused_bridge_removal_never_stalls_256_locals_or_consumes_a_search_slot() {
    let mut nav = banks();
    let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
    let mut app = app(nav);
    let locals = walkers(&mut app, 288, ground(8., 1.));
    for _ in 0..9 {
        tick(&mut app);
    }
    assert_moving(&app, &locals);
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(direct)
    );
    // The 256 older searches sort before these explicit repeat requests.
    for &id in &locals[256..] {
        app.world_mut()
            .unwrap()
            .get_mut::<NavAgent3d>(id)
            .unwrap()
            .set_destination(ground(8.5, 1.));
    }
    for step in 0..10 {
        if step == 1 {
            obstacle(&mut app, ground(21., 2.), 0.2, true);
        }
        tick(&mut app);
        assert_moving(&app, &locals);
    }
}

#[test]
fn bridge_edits_keep_2048_locals_moving_while_crossers_replan_in_batches() {
    use nara_nav::{NavRepathConfig, NavStepMetrics3d, OffMeshLinkController3d, OffMeshLinkPolicy};

    let mut nav = banks();
    let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
    let backup = nav.add_off_mesh_link(bridge(9.), 0.).unwrap();
    let mut app = app(nav);
    app.insert_resource(NavRepathConfig::new(32)).unwrap();
    let local = walkers(&mut app, 1, ground(8., 1.))[0];
    let crosser = walkers(&mut app, 1, ground(23., 1.))[0];
    tick(&mut app);
    assert_moving(&app, &[local, crosser]);
    assert!(agent(&app, crosser).remaining().contains(&bridge(1.).start));

    let mut replicate = |id, count: usize| {
        let walker = (pose(&app, id), agent(&app, id).clone());
        let mut ids = vec![id];
        ids.extend(
            app.world_mut()
                .unwrap()
                .spawn_batch(std::iter::repeat_n(walker, count - 1)),
        );
        ids
    };
    let locals = replicate(local, 2048);
    let crossers = replicate(crosser, 64);
    let step = |app: &mut App, searches| {
        let before: Vec<_> = locals
            .iter()
            .map(|&id| pose(app, id).translation.x)
            .collect();
        tick(app);
        let metrics = app.world().resource::<NavStepMetrics3d>();
        assert_eq!(metrics.searches_performed, searches);
        assert_moving(app, &locals);
        for (&id, previous) in locals.iter().zip(before) {
            assert!(pose(app, id).translation.x > previous);
        }
    };

    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(backup)
    );
    step(&mut app, 0);
    assert_moving(&app, &crossers);

    let mut gate = OffMeshLinkController3d::new(direct);
    gate.target_closed = true;
    {
        let mut query = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
        let transition = gate.step_and_sync(&mut query, 1.0, 0);
        assert_eq!(transition.current, OffMeshLinkPolicy::Closed);
        assert_eq!(query.off_mesh_link_policy(direct), Some(transition.current));
        assert!(!gate.sync_query(&mut query));
    }
    for expected_pending in [32, 0] {
        step(&mut app, 32);
        let mut pending = 0;
        for &id in &crossers {
            let walker = agent(&app, id);
            assert!(!walker.remaining().contains(&bridge(1.).start));
            if walker.has_path() {
                assert_eq!(walker.path_status(), NavPathStatus::Partial);
            } else {
                assert_eq!(walker.path_status(), NavPathStatus::Pending);
                pending += 1;
            }
        }
        assert_eq!(pending, expected_pending);
    }

    gate.target_closed = false;
    assert_eq!(gate.step(1.0, 0).current, OffMeshLinkPolicy::Open);
    assert!(gate.sync_query(&mut app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>()));
    step(&mut app, 32);
}

#[test]
fn mixed_banks_only_queue_crossers_and_use_the_alternate_bridge() {
    let mut nav = banks();
    let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
    nav.add_off_mesh_link(bridge(9.), 0.).unwrap();
    let mut app = app(nav);
    let locals = walkers(&mut app, 64, ground(8., 1.));
    let crossers = walkers(&mut app, 64, ground(23., 1.));
    for _ in 0..4 {
        tick(&mut app);
    }
    assert!(
        crossers
            .iter()
            .all(|&id| agent(&app, id).remaining().contains(&bridge(1.).start))
    );
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(direct)
    );
    for expected_pending in [32, 0, 0, 0] {
        tick(&mut app);
        assert_moving(&app, &locals);
        let mut pending = 0;
        for &id in &crossers {
            let a = agent(&app, id);
            assert!(!a.remaining().contains(&bridge(1.).start));
            if a.has_path() {
                assert!(a.remaining().contains(&bridge(9.).start));
                assert_eq!(a.path_status(), NavPathStatus::Following);
                assert!(a.velocity().z > 0.);
            } else {
                pending += 1;
                assert_eq!(a.path_status(), NavPathStatus::Pending);
                assert_eq!(a.velocity(), Vec3::ZERO);
            }
        }
        assert_eq!(pending, expected_pending);
    }
}

#[test]
fn adding_a_shortcut_upgrades_32_walkers_per_step_without_stalling_the_rest() {
    let mut nav = banks();
    nav.add_off_mesh_link(bridge(9.), 0.).unwrap();
    let mut app = app(nav);
    let ids = walkers(&mut app, 96, ground(23., 1.));
    for _ in 0..3 {
        tick(&mut app);
    }
    assert!(
        ids.iter()
            .all(|&id| agent(&app, id).remaining().contains(&bridge(9.).start))
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh3dQuery>()
        .add_off_mesh_link(bridge(1.), 0.)
        .unwrap();
    for expected in [32, 64, 96] {
        tick(&mut app);
        assert_moving(&app, &ids);
        assert_eq!(
            ids.iter()
                .filter(|&&id| agent(&app, id).remaining().contains(&bridge(1.).start))
                .count(),
            expected
        );
    }
}

#[test]
fn losing_the_only_bridge_returns_the_walker_to_a_near_bank_partial_path() {
    let mut nav = banks();
    let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
    let mut app = app(nav);
    let id = spawn(
        &mut app,
        bridge(1.).start,
        NavAgent3d::autonomous(ground(23., 1.))
            .with_speed(4.)
            .with_acceleration(0.)
            .with_max_snap_distance(0.1),
    );
    for _ in 0..20 {
        tick(&mut app);
    }
    let interrupted = pose(&app, id).translation.x;
    assert!(interrupted > 12. && interrupted < 15.);
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(direct)
    );
    tick(&mut app);
    assert_eq!(agent(&app, id).path_status(), NavPathStatus::Partial);
    assert!(pose(&app, id).translation.x < interrupted);
    assert_eq!(agent(&app, id).remaining()[0], bridge(1.).start);
    for _ in 0..50 {
        tick(&mut app);
    }
    assert!(agent(&app, id).is_finished());
    assert_eq!(agent(&app, id).path_status(), NavPathStatus::Partial);
    assert!(pose(&app, id).translation.x <= 10.);
}

#[test]
fn crossing_ignores_a_lower_floor_carve_but_rejects_a_blocked_landing() {
    let high = Vec3::Y * 5.;
    let mut nav = query(rectangles(&[
        (Vec3::ZERO, ground(25., 12.)),
        (high, ground(10., 12.) + high),
        (ground(15., 0.) + high, ground(25., 12.) + high),
    ]));
    let entry = bridge(1.).start + high;
    let landing = bridge(1.).end + high;
    nav.add_off_mesh_link(link(entry, landing, 1., NavAreaId(0), 1), 0.)
        .unwrap();
    let mut app = app(nav);
    let id = spawn(
        &mut app,
        entry,
        NavAgent3d::autonomous(ground(23., 1.) + high)
            .with_speed(4.)
            .with_acceleration(0.)
            .with_radius(0.),
    );
    for _ in 0..15 {
        tick(&mut app);
    }
    let mid = pose(&app, id).translation;
    assert!(mid.x > 11. && mid.x < 14.);
    obstacle(&mut app, mid - high, 0.2, true);
    tick(&mut app);
    assert_eq!(agent(&app, id).path_status(), NavPathStatus::Following);
    assert!(agent(&app, id).velocity().x > 0.);
    assert_eq!(agent(&app, id).remaining()[0], landing);
    obstacle(&mut app, landing, 0.2, true);
    tick(&mut app);
    assert_eq!(agent(&app, id).path_status(), NavPathStatus::Partial);
    assert!(agent(&app, id).velocity().x < 0.);
    assert_eq!(agent(&app, id).remaining()[0], entry);
}

#[cfg(feature = "rollback")]
#[test]
fn restoring_a_query_or_switching_removal_branches_can_reopen_a_shortcut() {
    for fork in [false, true] {
        let mut nav = banks();
        let direct = nav.add_off_mesh_link(bridge(1.), 0.).unwrap();
        nav.add_off_mesh_link(bridge(9.), 0.).unwrap();
        let distant = nav.add_off_mesh_link(bridge(11.), 0.).unwrap();
        let mut restored = nav.clone();
        assert!(nav.remove_off_mesh_link(direct));
        if fork {
            assert!(restored.remove_off_mesh_link(distant));
        }
        let mut app = app(nav);
        let id = walkers(&mut app, 1, ground(23., 1.))[0];
        tick(&mut app);
        assert!(agent(&app, id).remaining().contains(&bridge(9.).start));
        app.world_mut().unwrap().insert_resource(restored);
        tick(&mut app);
        assert!(agent(&app, id).remaining().contains(&bridge(1.).start));
    }
}

#[test]
fn interrupted_crossing_returns_to_takeoff_and_finishes_via_the_detour() {
    let (start, goal) = (ground(0.5, 0.5), Vec3::new(6.5, 1.0, 0.5));
    let (takeoff, landing) = (ground(1.75, 0.5), Vec3::new(5.25, 1.0, 0.5));
    let mut navigation = query(rectangles(&[
        (Vec3::ZERO, ground(2.0, 2.0)),
        (Vec3::new(5.0, 1.0, 0.0), Vec3::new(7.0, 1.0, 2.0)),
    ]));
    let id = navigation
        .add_off_mesh_link(link(takeoff, landing, 1.0, NavAreaId(0), 87), 0.0)
        .unwrap();
    let alternate = link(takeoff + Vec3::Z, landing + Vec3::Z, 1.0, NavAreaId(0), 88);
    navigation.add_off_mesh_link(alternate, 0.0).unwrap();
    let mut app = app(navigation);
    let walker = spawn(
        &mut app,
        start,
        NavAgent3d::autonomous(goal).with_speed(2.5),
    );
    let mut removed = false;
    let mut detoured = false;
    for _ in 0..120 {
        tick(&mut app);
        let position = pose(&app, walker).translation;
        if position.x > 2.1 && position.x < 4.9 {
            assert!((position.y - (position.x - takeoff.x) / (landing.x - takeoff.x)).abs() < 1e-4);
            if removed && position.z > 1.4 {
                detoured = true;
            }
            if !removed && position.x > 3.0 {
                removed = true;
                assert!(
                    app.world_mut()
                        .unwrap()
                        .resource_mut::<NavMesh3dQuery>()
                        .remove_off_mesh_link(id)
                );
                tick(&mut app);
                assert!(pose(&app, walker).translation.x < position.x);
                assert!(agent(&app, walker).remaining().contains(&alternate.start));
                assert!(!agent(&app, walker).remaining().contains(&landing));
            }
        }
    }
    assert!(removed && detoured);
    assert!(pose(&app, walker).translation.abs_diff_eq(goal, 1e-4));
    assert!(agent(&app, walker).is_finished());
    assert_eq!(
        nav(&app).find_path(start, goal, 0.0).unwrap().links()[0].tag,
        88
    );
}

#[test]
fn simultaneous_parent_and_child_motion_writes_world_destinations_through_a_spacer() {
    let mut app = app(query(grid(15, 13, |_, _| true)));
    app.add_plugin(SpatialPlugin).unwrap();
    let parent_start = ground(4.0, 7.0);
    let parent_goal = ground(4.0, 10.0);
    let parent_pose = Transform {
        translation: parent_start,
        rotation: Quat::from_rotation_y(0.7),
        scale: Vec3::new(1.5, 2.0, 0.5),
    };
    let child_local = Transform::from_xyz(2.0, 0.0, 0.0);
    let child_start = parent_pose
        .affine()
        .transform_point3(child_local.translation);
    let child_goal = child_start + Vec3::X * 4.0;
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((
            parent_pose,
            NavAgent3d::autonomous(parent_goal).with_radius(0.0),
        ))
        .id();
    let spacer = world.spawn(ChildOf(parent)).id();
    let child = world
        .spawn((
            child_local,
            NavAgent3d::autonomous(child_goal).with_radius(0.0),
            ChildOf(spacer),
        ))
        .id();

    tick(&mut app);
    let position = |app: &App, id| {
        app.world()
            .get::<GlobalTransform>(id)
            .unwrap()
            .translation()
    };
    assert!(position(&app, parent).abs_diff_eq(parent_start + Vec3::Z * 0.03, 1e-4));
    assert!(position(&app, child).abs_diff_eq(child_start + Vec3::X * 0.03, 1e-4));
    for _ in 0..100 {
        tick(&mut app);
    }
    assert!(position(&app, parent).abs_diff_eq(parent_goal, 1e-4));
    assert!(position(&app, child).abs_diff_eq(child_goal, 1e-4));
    assert_eq!(pose(&app, parent).scale, parent_pose.scale);
    assert_eq!(pose(&app, child).scale, child_local.scale);
    let world_forward = app
        .world()
        .get::<GlobalTransform>(child)
        .unwrap()
        .affine()
        .transform_vector3(Vec3::NEG_Z)
        .normalize();
    assert!(
        world_forward.abs_diff_eq(Vec3::X, 1e-3),
        "{world_forward:?}"
    );
}

#[test]
fn explicit_reprice_consumes_only_new_spatial_corners() {
    for mesh in [
        NavMesh3dAsset::new(
            vec![Vec3::ZERO, Vec3::X * 8., Vec3::Z * 8.],
            vec![[0, 1, 2]],
        )
        .unwrap(),
        grid(6, 4, |x, y| !(2..4).contains(&x) || y == 3),
    ] {
        let mut nav = query(mesh);
        let start = ground(0.5, 0.5);
        let end = ground(5.5, 0.5);
        let path = nav.find_path(start, end, 0.).unwrap();
        let first = path.points()[1];
        let mut agent = NavAgent3d::default();
        agent.follow_path(path);
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(NavAreaId(0), 3.).unwrap();
        nav.set_filter(filter);
        let p = agent.advance_with_query(&nav, start, start.distance(first));
        assert!(p.distance(first) < 1e-5);
        if first != end {
            assert!(agent.remaining().len() >= 2);
        }
        let actual = agent.advance_with_query(&nav, p, 20.);
        assert_eq!(actual, end);
        assert!(agent.remaining().is_empty());
    }
}
