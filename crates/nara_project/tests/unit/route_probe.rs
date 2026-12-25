use super::*;
use crate::dev_session::spatial::route_clearance;

#[test]
fn floor_and_wall_on_one_entity_retain_distinct_collider_ids() {
    let id: EntityUuid = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    let floor = shape_collider(
        &Collider3d::Cuboid {
            half_extents: Vec3::new(4., 0.25, 2.),
        },
        PhysicsPose3d::new(Vec3::new(0., -0.25, 0.), Quat::IDENTITY),
    )
    .unwrap();
    let wall = shape_collider(
        &Collider3d::Cuboid {
            half_extents: Vec3::new(1., 1., 0.1),
        },
        PhysicsPose3d::new(Vec3::new(0., 1., 0.3), Quat::IDENTITY),
    )
    .unwrap();
    let parts = StaticParts(vec![(id, &floor), (id, &wall)]);
    let world = StaticCollisionScene::with_ids(parts.inputs()).unwrap();
    let mut stop = || false;
    let probe = OfflineProbe {
        parts: &parts,
        world: &world,
        stop: RefCell::new(&mut stop),
        error: RefCell::new(None),
    };
    let query =
        serde_json::from_value(serde_json::json!({"waypoints":[[-1.,0.,0.],[1.,0.,0.]]})).unwrap();
    let report = route_clearance(&query, &probe).unwrap();
    assert!(probe.error.borrow().is_none());
    assert!(!report.pass && report.gaps.is_empty());
    assert_eq!(
        report.body_collisions[0].blocker_entity,
        Some(id.to_string())
    );
}
