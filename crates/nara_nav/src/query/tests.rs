use nara_core::Vec3;

use super::*;

#[cfg(feature = "rollback")]
#[test]
fn rollback_restores_carve_geometry_even_if_the_blocked_triangle_is_unchanged() {
    use crate::rollback::NavCheckpoint3d;
    use nara_ecs::World;
    use nara_input::replay::CanonicalDigest;
    let mut world = World::new();
    let asset = NavMesh3dAsset::new(
        vec![Vec3::ZERO, Vec3::X * 8., Vec3::Z * 8.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let mut nav = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
    let carve = |x| {
        vec![Carve {
            local: false,
            center: DVec3::new(x, 0., 1.),
            half: DVec3::new(0.25, 0.5, 0.25),
            yaw: None,
            island: Default::default(),
        }]
    };
    assert!(nav.set_carves(carve(1.)));
    world.insert_resource(nav);
    let digest = |world: &World| {
        let mut digest = CanonicalDigest::new("carve");
        NavCheckpoint3d::write_digest(world, |_| None, &mut digest).unwrap();
        digest.finish()
    };
    let checkpoint = NavCheckpoint3d::capture(&world, |_| true);
    let initial = digest(&world);
    assert!(!world.resource_mut::<NavMesh3dQuery>().set_carves(carve(2.)));
    assert_ne!(digest(&world), initial);
    checkpoint.restore(&mut world);
    assert_eq!(digest(&world), initial);
}

#[test]
fn projected_ridge_endpoints_stay_on_the_portal_until_waypoint_emission() {
    for base in [Vec3::ZERO, Vec3::new(10_000.0, 0.0, 10_000.0)] {
        let vertices = [
            Vec3::new(0., 2., 0.),
            Vec3::new(6., 2., 4.),
            Vec3::new(0., 0., 6.),
            Vec3::new(6., 0., 0.),
        ]
        .map(|p| p + base);
        let query = NavMesh3dQuery::new(Arc::new(
            NavMesh3dAsset::new(vertices.to_vec(), vec![[0, 1, 2], [0, 3, 1]]).unwrap(),
        ))
        .unwrap();
        for step in 1..=23 {
            let source = base + Vec3::new(1.0 + step as f32 / 16.0, 3.0, 0.7 + step as f32 / 24.0);
            let start = query.project(source, 2.0).unwrap();
            for goal in [vertices[2], vertices[3]] {
                assert_eq!(
                    query.find_path(source, goal, 2.0).unwrap().points(),
                    &[start, goal]
                );
                assert_eq!(
                    query.find_path(goal, source, 2.0).unwrap().points(),
                    &[goal, start]
                );
            }
        }
    }
}

#[test]
fn curved_hallway_follows_the_inner_arc_between_tangent_segments() {
    const SECTIONS: usize = 120;
    for offset in [Vec3::ZERO, Vec3::new(10_000., 0., 10_000.)] {
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        for section in 0..=SECTIONS {
            let angle = std::f64::consts::PI * section as f64 / SECTIONS as f64;
            let (z, x) = angle.sin_cos();
            let direction = Vec3::new(x as f32, 0., z as f32);
            vertices.extend([offset + direction * 8.0, offset + direction * 9.0]);
            if section > 0 {
                let i = section as u32 * 2;
                faces.extend([[i - 2, i - 1, i + 1], [i - 2, i + 1, i]]);
            }
        }
        let start = (vertices[0] + vertices[1]) * 0.5;
        let goal = (vertices[2 * SECTIONS] + vertices[2 * SECTIONS + 1]) * 0.5;
        let inner: Vec<_> = vertices.iter().step_by(2).copied().collect();
        let query =
            NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(vertices, faces).unwrap())).unwrap();
        for (from, to) in [(start, goal), (goal, start)] {
            let path = query.find_path(from, to, 0.001).unwrap();
            let points = path.points();
            let turns = &points[1..points.len() - 1];
            assert!(
                turns.len() > SECTIONS / 2 && turns.len() < SECTIONS,
                "{points:?}"
            );
            assert!(turns.iter().all(|p| inner.contains(p)), "{points:?}");
            let tangent = (turns[0] - from).normalize();
            let edge = (turns[1] - turns[0]).normalize();
            assert!(tangent.dot(edge) > 0.999, "{points:?}");
        }
    }
}

#[test]
fn grounded_agent_follows_a_lifted_path_at_sixty_hz_and_respects_floor_height() {
    let mut agent = crate::NavAgent3d::default();
    let start = Vec3::Y * 0.075;
    let corner = Vec3::new(1.0, 0.075, 0.0);
    let end = Vec3::new(1.0, 3.0, 1.0);
    let mesh = NavMesh3dAsset::new(
        vec![
            start - Vec3::Z,
            corner - Vec3::Z,
            corner + Vec3::X - Vec3::Z,
            start,
            corner,
            corner + Vec3::X,
            end,
            end + Vec3::X,
        ],
        vec![
            [0, 1, 4],
            [0, 4, 3],
            [1, 2, 5],
            [1, 5, 4],
            [4, 5, 7],
            [4, 7, 6],
        ],
    )
    .unwrap();
    let route = NavMesh3dQuery::new(Arc::new(mesh))
        .unwrap()
        .find_path(start, end, 0.0)
        .unwrap();
    assert_eq!(route.points(), &[start, corner, end]);
    agent.follow_path(route.clone());
    assert_eq!(agent.advance(route.points()[0], 0.0), route.points()[0]);
    assert_eq!(agent.advance_xz(Vec3::ZERO, 0.0, 0.1), Vec3::ZERO);
    assert_eq!(agent.remaining(), route.points());
    let mut position = Vec3::ZERO;
    for frame in 1..=20 {
        position = agent.advance_xz(position, 3.0 / 60.0, 0.1);
        assert!(position.abs_diff_eq(Vec3::X * (frame as f32 * 0.05), 1e-6));
    }
    assert_eq!(
        agent.advance_xz(position, 2.0, 0.1),
        Vec3::new(1.0, 0.0, 1.0)
    );
    assert_eq!(agent.remaining(), &route.points()[2..]);
    assert_eq!(
        agent.advance_xz(route.points()[2], 0.05, 0.1),
        route.points()[2]
    );
    assert!(agent.remaining().is_empty());
}

#[test]
fn diagonal_boundary_endpoints_work_at_large_world_coordinates() {
    let base = Vec3::new(10_000.0, 0.0, 10_000.0);
    let vertices = [
        Vec3::ZERO,
        Vec3::X * 4.0,
        Vec3::Z * 4.0,
        Vec3::new(4.0, 0.0, 4.0),
    ]
    .map(|p| base + p)
    .to_vec();
    let query = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [1, 3, 2]]).unwrap(),
    ))
    .unwrap();
    let goal = base + Vec3::new(3.75, 0.0, 3.75);
    for step in 0..=256 {
        let x = step as f32 / 64.0;
        let start = base + Vec3::new(x, 0.0, 4.0 - x);
        assert_eq!(
            query.find_path(start, goal, 0.0).unwrap().points(),
            &[start, goal]
        );
    }
    assert_eq!(query.find_path(goal, goal, 0.0).unwrap().points(), &[goal]);
}

#[test]
fn stacked_gallery_revisits_the_same_corners_on_the_upper_floor() {
    // Two stories around an open square courtyard. The last side of the lower gallery
    // rises to the upper one, whose first inner corner lies directly above the start.
    let corners = [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)];
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    for (section, (x, z)) in corners.into_iter().cycle().take(8).enumerate() {
        let y = if section < 4 { 0.0 } else { 3.0 };
        vertices.extend([Vec3::new(x, y, z), Vec3::new(3.0 * x, y, 3.0 * z)]);
        if section > 0 {
            let i = 2 * section as u32;
            triangles.extend([[i - 2, i - 1, i + 1], [i - 2, i + 1, i]]);
        }
    }
    let start = vertices[0];
    let goal = Vec3::new(2.0, 3.0, -2.0);
    let query =
        NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(vertices, triangles).unwrap())).unwrap();
    let path = query.find_path(start, goal, 0.0).unwrap();
    let points = path.points();
    let upper = points
        .iter()
        .position(|p| *p == start + Vec3::Y * 3.0)
        .unwrap();
    assert!(points[upper..].iter().all(|p| p.y == 3.0), "{points:?}");
    for (x, z) in [corners[1], corners[2]] {
        assert!(
            points[..upper].contains(&Vec3::new(x, 0.0, z)),
            "{points:?}"
        );
        assert!(
            points[upper..].contains(&Vec3::new(x, 3.0, z)),
            "{points:?}"
        );
    }
    assert_eq!(points.last(), Some(&goal));
}

#[test]
fn overlapping_floors_keep_height_and_do_not_cross_without_a_portal() {
    let ground = [
        Vec3::ZERO,
        Vec3::X * 4.0,
        Vec3::new(4.0, 0.0, 4.0),
        Vec3::Z * 4.0,
    ];
    let vertices = ground
        .into_iter()
        .chain(ground.map(|point| point + Vec3::Y * 3.0))
        .collect();
    let asset =
        NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]]).unwrap();
    let query = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::from_cooked(&asset.encode_cooked()).unwrap(),
    ))
    .unwrap();
    let start = Vec3::new(1.0, 2.95, 0.5);
    let goal = Vec3::new(1.0, 3.05, 3.0);
    let route = query.find_path(start, goal, 0.2).unwrap();
    assert_eq!(route.points().first(), Some(&Vec3::new(1.0, 3.0, 0.5)));
    assert_eq!(route.points().last(), Some(&Vec3::new(1.0, 3.0, 3.0)));
    assert!(route.points().iter().all(|point| point.y == 3.0));
    assert!(
        query
            .find_path(start, Vec3::new(1.0, 0.02, 3.0), 0.2)
            .is_none()
    );
    assert!(query.project(Vec3::new(1.0, 1.0, 1.0), 0.99).is_none());
}

#[test]
fn an_oblique_crease_interpolates_the_height_at_the_crossed_edge_parameter() {
    let goal = Vec3::new(2.0, 0.0, 1.0);
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::ZERO,
            Vec3::new(2.0, 0.0, 0.0),
            Vec3::new(0.0, 4.0, 2.0),
            goal,
        ],
        vec![[0, 1, 2], [1, 3, 2]],
    )
    .unwrap();
    let query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let route = query.find_path(Vec3::ZERO, goal, 0.0).unwrap();
    let [start, ridge, end] = route.points() else {
        panic!("{route:?}")
    };
    assert_eq!((*start, *end), (Vec3::ZERO, goal));
    assert!(
        ridge.abs_diff_eq(Vec3::new(4.0, 4.0, 2.0) / 3.0, 1e-6),
        "{ridge:?}"
    );
}

#[test]
fn a_ramp_connects_stacked_floors_only_through_its_landing() {
    let vertices = vec![
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(2.0, 0.0, 0.0),
        Vec3::new(2.0, 0.0, 2.0),
        Vec3::new(0.0, 0.0, 2.0),
        Vec3::new(5.0, 3.0, 0.0),
        Vec3::new(5.0, 3.0, 2.0),
        Vec3::new(7.0, 3.0, 0.0),
        Vec3::new(7.0, 3.0, 2.0),
        Vec3::new(7.0, 3.0, 4.0),
        Vec3::new(5.0, 3.0, 4.0),
        Vec3::new(0.0, 3.0, 4.0),
        Vec3::new(0.0, 3.0, 2.0),
        Vec3::new(0.0, 3.0, 0.0),
    ];
    // The upper floor joins the landing at x = 5 and returns over the lower room.
    let faces = [
        [0, 1, 2, 3],
        [1, 4, 5, 2],
        [4, 6, 7, 5],
        [5, 7, 8, 9],
        [11, 5, 9, 10],
    ]
    .into_iter()
    .flat_map(|[a, b, c, d]| [[a, b, c], [a, c, d]])
    .chain([[12, 5, 11]])
    .collect();
    let start = Vec3::new(1.0, 0.0, 1.0);
    let goal = start + Vec3::Y * 3.0;
    let query =
        NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(vertices, faces).unwrap())).unwrap();
    let route = query.find_path(start, goal, 0.01).unwrap();
    assert_eq!(route.points().first(), Some(&start));
    assert_eq!(route.points().last(), Some(&goal));
    assert!(
        route.points().iter().any(|point| point.x >= 4.999),
        "{route:?}"
    );
}

#[test]
fn shared_ramp_preserves_exact_endpoint_height_and_steering_uses_remaining_distance() {
    let vertices = vec![
        Vec3::new(0.0, 0.0, 0.0),
        Vec3::new(0.0, 0.0, 2.0),
        Vec3::new(2.0, 0.0, 0.0),
        Vec3::new(2.0, 0.0, 2.0),
        Vec3::new(4.0, 2.0, 0.0),
        Vec3::new(4.0, 2.0, 2.0),
        Vec3::new(6.0, 2.0, 0.0),
        Vec3::new(6.0, 2.0, 2.0),
    ];
    let query = NavMesh3dQuery::new(Arc::new(
        NavMesh3dAsset::new(
            vertices,
            vec![
                [0, 2, 1],
                [1, 2, 3],
                [2, 4, 3],
                [3, 4, 5],
                [4, 6, 5],
                [5, 6, 7],
            ],
        )
        .unwrap(),
    ))
    .unwrap();
    let start = Vec3::new(0.5, 0.0, 0.75);
    let goal = Vec3::new(5.5, 2.0, 0.75);
    let slope = Vec3::new(3.5, 1.5, 1.25);
    assert!(
        query
            .project(slope + Vec3::new(-0.1, 0.1, 0.0), 0.2)
            .unwrap()
            .abs_diff_eq(slope, 1e-5)
    );
    let route = query.find_path(start, goal, 0.01).unwrap();
    assert!(
        route
            .points()
            .iter()
            .any(|point| point.abs_diff_eq(Vec3::new(2.0, 0.0, 0.75), 1e-4)),
        "{route:?}"
    );
    assert!(
        route
            .points()
            .iter()
            .any(|point| point.abs_diff_eq(Vec3::new(4.0, 2.0, 0.75), 1e-4)),
        "{route:?}"
    );
    let mut agent = crate::NavAgent3d::default();
    agent.follow_path(route);
    let first = agent.advance(start, 2.0);
    assert!(first.abs_diff_eq(
        Vec3::new(2.0, 0.0, 0.75) + Vec3::new(1.0, 1.0, 0.0).normalize() * 0.5,
        1e-4
    ));
    assert_eq!(agent.advance(first, 10.0), goal);
    assert!(agent.remaining().is_empty());
}

#[test]
fn hinted_face_matches_vertical_projection_in_seam_rounding_band() {
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::ZERO,
            Vec3::X * 4.,
            Vec3::new(4., 0., 4.),
            Vec3::Z * 4.,
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap();
    let nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    for offset in [0., f64::EPSILON, 1e-9, 1e-7, -1e-8] {
        let start = DVec3::new(1., 0., 1. + offset);
        let mut reference = None;
        let expected = nav.constrain_step(
            start,
            DVec3::new(1., start.y, 2.),
            nav.filter(),
            &mut reference,
            |_, _, _| {},
        );
        for id in [0, 1] {
            let view = nav.view();
            let tile = view.tile(Default::default()).unwrap();
            let mut hint = Some(hodox::identity::SurfaceKey {
                face: tile.logical_faces()[id],
                sheet: tile.sheets()[id],
                ..reference.unwrap()
            });
            assert_eq!(
                nav.constrain_step(
                    start,
                    DVec3::new(1., start.y, 2.),
                    nav.filter(),
                    &mut hint,
                    |_, _, _| {}
                ),
                expected
            );
            assert_eq!(hint, reference);
        }
    }
}

#[test]
fn rotating_deck_carries_avoidance_history_and_rebinding_uses_the_new_incarnation() {
    use hodox::{
        IslandPose3d,
        identity::{IslandId, TileCoord},
        verim::DVec3 as H,
    };
    use nara_scene::spatial::Transform;
    let mut app = nara_app::App::new();
    app.add_plugins((nara_asset::AssetPlugin, crate::Nav3dPlugin))
        .unwrap();
    let mesh = NavMesh3dAsset::new(
        vec![Vec3::ZERO, Vec3::X * 8., Vec3::Z * 8.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    let mut nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let id = IslandId(5);
    let coord = TileCoord(0, 0);
    let tile = nav.view().tile(coord).unwrap().clone();
    let initial = IslandPose3d::new(H::X * 10., 0.).unwrap();
    nav.mount_island(id, initial).unwrap();
    nav.mount_tile_on_island(id, coord, tile.clone()).unwrap();
    app.insert_resource(nav).unwrap();
    let obstacle = crate::NavObstacle3d {
        carve: true,
        ..crate::NavObstacle3d::cylinder(0.125, 1.)
    };
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::from_xyz(11., 0.5, 2.), obstacle.on_island(id)))
        .id();
    let dt = std::time::Duration::from_millis(20);
    app.step_fixed(dt).unwrap();
    let pose = IslandPose3d::new(H::X * 20., std::f64::consts::FRAC_PI_2).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<NavMesh3dQuery>()
        .set_island_pose(id, pose)
        .unwrap();
    app.step_fixed(dt).unwrap();
    let history = app.world().resource::<crate::NavSteeringState3d>();
    assert_eq!(history.previous[&entity], Vec3::new(22., 0.5, -1.));
    let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
    assert!(nav.project(Vec3::new(22., 0., -1.), 0.).is_none());
    nav.unmount_island(id).unwrap();
    nav.mount_island(id, IslandPose3d::new(H::X * 9., 0.).unwrap())
        .unwrap();
    nav.mount_tile_on_island(id, coord, tile).unwrap();
    app.step_fixed(dt).unwrap();
    let history = app.world().resource::<crate::NavSteeringState3d>();
    assert_eq!(history.previous[&entity], Vec3::new(11., 0.5, 2.));
}
