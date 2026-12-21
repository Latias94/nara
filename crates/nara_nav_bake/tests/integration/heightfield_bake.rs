use std::sync::Arc;

use nara_asset::Heightfield3dAsset;
use nara_core::{Quat, Vec2, Vec3};
use nara_nav::{NavMesh3dAsset, NavMesh3dQuery, NavReachability};
use nara_nav_bake::{
    NavBake3dGeometry, NavBake3dSettings, NavBakeError, bake_nav_mesh_from_heightfield,
};
use nara_scene::spatial::Transform3d;

#[test]
fn gentle_hill_bakes_a_connected_walkable_surface() {
    let hill = Heightfield3dAsset::from_fn(17, 33, Vec2::new(16.0, 8.0), 2.0, |x, _| {
        0.8 - (x.abs() * 0.1)
    })
    .unwrap();
    let transform = Transform3d::from_xyz(3.0, 2.0, -4.0)
        .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
        .with_scale(Vec3::new(1.0, 1.25, 1.0));
    let local_surface = |x| Vec3::new(x, hill.sample_height(x, 0.0).unwrap(), 0.0);
    let low = transform.transform_point(local_surface(-6.0));
    let crest = transform.transform_point(local_surface(0.0));
    let high = transform.transform_point(local_surface(6.0));
    let mesh =
        bake_nav_mesh_from_heightfield(&hill, transform, NavBake3dSettings::default()).unwrap();
    let cooked = mesh.encode_cooked();
    assert_eq!(&cooked[..6], b"NNAV\x01\x00");
    let query =
        NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::from_cooked(&cooked).unwrap())).unwrap();
    assert!(query.project(crest, 0.35).is_some());
    for (from, to) in [(low, crest), (crest, high)] {
        let path = query.find_path(from, to, 0.35).unwrap();
        assert!(path.points()[0].distance(from) <= 0.35);
        assert!(path.points().last().unwrap().distance(to) <= 0.35);
    }
    assert!(query.find_path(low, high, 0.35).is_some());
}

#[test]
fn steep_cliff_separates_two_individually_walkable_plateaus() {
    let cliff = Heightfield3dAsset::from_fn(17, 33, Vec2::new(16.0, 8.0), 1.0, |x, _| {
        if x < 0.0 { 0.0 } else { 6.0 }
    })
    .unwrap();
    let mesh =
        bake_nav_mesh_from_heightfield(&cliff, Transform3d::IDENTITY, NavBake3dSettings::default())
            .unwrap();
    let query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let low = Vec3::new(-4.0, 0.0, 0.0);
    let high = Vec3::new(4.0, 6.0, 0.0);
    for point in [low, high] {
        assert!(query.project(point, 0.35).is_some());
        assert!(query.find_path(point, point + Vec3::Z, 0.35).is_some());
    }
    assert!(query.find_path(low, high, 0.35).is_none());
    assert!(!matches!(
        query.reachability(low, high, 0.35),
        NavReachability::Reachable(_)
    ));
}

#[test]
fn heightfield_append_rejects_invalid_transforms_and_oversized_grids_atomically() {
    let field = Heightfield3dAsset::flat(3, 3, Vec2::splat(8.0), 0.0).unwrap();
    let settings = NavBake3dSettings::default();
    let mut geometry = NavBake3dGeometry::default();
    geometry
        .extend_heightfield(&field, Transform3d::IDENTITY)
        .unwrap();
    let expected = geometry.clone().bake(settings).unwrap().encode_cooked();
    for transform in [
        Transform3d::from_xyz(f32::NAN, 0.0, 0.0),
        Transform3d::from_scale(Vec3::new(1.0, 0.0, 1.0)),
        Transform3d::from_rotation(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0)),
    ] {
        assert!(matches!(
            geometry.extend_heightfield(&field, transform),
            Err(NavBakeError::InvalidGeometry)
        ));
    }
    let large = Heightfield3dAsset::flat(3073, 3073, Vec2::ONE, 0.0).unwrap();
    assert!(matches!(
        geometry.extend_heightfield(&large, Transform3d::IDENTITY),
        Err(NavBakeError::TooLarge)
    ));
    assert_eq!(geometry.bake(settings).unwrap().encode_cooked(), expected);

    let terrain = Heightfield3dAsset::flat(1025, 1025, Vec2::ONE, 0.0).unwrap();
    NavBake3dGeometry::default()
        .extend_heightfield(&terrain, Transform3d::IDENTITY)
        .unwrap();
}
