use nara_core::Vec3;

use super::*;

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
        NavMeshAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]]).unwrap();
    let query = NavMeshQuery::new(Arc::new(
        NavMeshAsset::from_cooked(&asset.encode_cooked()).unwrap(),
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
    let query = NavMeshQuery::new(Arc::new(NavMeshAsset::new(vertices, faces).unwrap())).unwrap();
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
    let query = NavMeshQuery::new(Arc::new(
        NavMeshAsset::new(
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
    agent.set_path(route);
    let first = agent.advance(start, 2.0);
    assert!(first.abs_diff_eq(
        Vec3::new(2.0, 0.0, 0.75) + Vec3::new(1.0, 1.0, 0.0).normalize() * 0.5,
        1e-4
    ));
    assert_eq!(agent.advance(first, 10.0), goal);
    assert!(agent.remaining().is_empty());
}
