use std::sync::Arc;

use nara_core::Quat;

use crate::NavMeshQuery;

use super::*;

fn obstacle() -> NavBakeGeometry {
    let mut geometry = NavBakeGeometry::default();
    for (center, half_extents) in [
        (Vec3::new(0.0, -0.1, 0.0), Vec3::new(4.0, 0.1, 4.0)),
        (Vec3::new(0.0, 0.7, 0.0), Vec3::new(0.65, 0.7, 1.2)),
    ] {
        geometry
            .extend_collider(
                &Collider3d::Cuboid { half_extents },
                PhysicsPose3d::new(center, Quat::IDENTITY),
            )
            .unwrap();
    }
    geometry
}

#[test]
fn recast_cooks_a_deterministic_route_around_a_solid_obstacle() {
    let settings = NavBakeSettings {
        agent_radius: 0.25,
        agent_height: 0.8,
        ..Default::default()
    };
    let geometry = obstacle();
    let mesh = geometry.clone().bake(settings).unwrap();
    assert_eq!(
        mesh.encode_cooked(),
        geometry.bake(settings).unwrap().encode_cooked()
    );
    let nav = NavMeshQuery::new(Arc::new(mesh)).unwrap();
    let route = nav
        .find_path(Vec3::NEG_X * 2.5, Vec3::X * 2.5, 0.3)
        .unwrap();
    assert!(route.points().len() > 2, "{route:?}");
    assert!(
        route.points().iter().any(|point| point.z.abs() >= 1.2),
        "{route:?}"
    );
    assert!(
        route.points().iter().all(|point| point.y < 0.3),
        "{route:?}"
    );
}

#[test]
fn excessively_fine_voxels_are_rejected_before_building_the_heightfield() {
    assert!(matches!(
        obstacle().bake(NavBakeSettings {
            agent_radius: 1e-8,
            ..Default::default()
        }),
        Err(NavBakeError::TooLarge)
    ));
}
