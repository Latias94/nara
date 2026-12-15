use std::time::Duration;

use nara_core::Vec3;

use nara_app::RuntimeTimeSettings;
#[cfg(feature = "render-3d")]
use nara_core::Affine3A;
use nara_nav::{
    NavMesh3dAsset, NavMesh3dQuery, NavMeshTile3d, NavObstacle3d, NavTileCoord, TiledNavMesh3d,
};
use nara_scene::spatial::Transform3d;

use super::*;

#[test]
fn navigation_layer_draws_resident_tiles_and_falls_back_to_standalone() {
    use std::sync::Arc;

    let square = |origin| {
        NavMesh3dAsset::new(
            [Vec3::ZERO, Vec3::X, Vec3::X + Vec3::Z, Vec3::Z]
                .map(|corner| origin + corner)
                .to_vec(),
            vec![[0, 1, 2], [0, 2, 3]],
        )
        .unwrap()
    };
    let mut app = App::new();
    app.add_plugins(crate::DefaultPlugins::offscreen()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<DebugDrawLayers>().navigation = true;
    world.insert_resource(NavMesh3dQuery::new(Arc::new(square(Vec3::Y))).unwrap());
    let extract = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .three_d
            .lines()
            .to_vec()
    };
    let standalone = extract(&mut app);
    assert_eq!(standalone.len(), 5);
    app.world_mut().unwrap().init_resource::<TiledNavMesh3d>();
    assert_eq!(extract(&mut app), standalone);

    let origins = [Vec3::new(2.0, 0.0, 2.0), Vec3::new(18.0, 0.0, 2.0)];
    let mut tiled = app.world_mut().unwrap().resource_mut::<TiledNavMesh3d>();
    for (x, origin) in (0..).zip(origins) {
        tiled
            .insert_tile(NavTileCoord::new(x, 0), NavMeshTile3d::new(square(origin)))
            .unwrap();
    }
    let lines = extract(&mut app);
    assert_eq!(lines.len(), 10);
    for origin in origins {
        let start = origin + Vec3::new(0.0, 0.025, 0.0);
        let points = [
            start,
            start + Vec3::X,
            start + Vec3::X + Vec3::Z,
            start + Vec3::Z,
        ];
        let boundary = [0.22, 0.96, 0.61, 1.0];
        let portal = [0.08, 0.56, 0.54, 1.0];
        for (from, to, color) in [
            (0, 1, boundary),
            (1, 2, boundary),
            (2, 3, boundary),
            (3, 0, boundary),
            (0, 2, portal),
        ] {
            assert!(lines.iter().any(|line| {
                line.color == color
                    && (line.points == [points[from], points[to]]
                        || line.points == [points[to], points[from]])
            }));
        }
    }
}

#[test]
fn paused_extract_rebuilds_developer_layers_from_propagated_transforms() {
    let mut app = App::new();
    app.add_plugins(crate::DefaultPlugins::offscreen()).unwrap();
    #[cfg(not(feature = "render-3d"))]
    app.add_systems(
        CoreStage::Extract,
        nara_scene::spatial::propagate_spatial_3d,
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn((Transform3d::IDENTITY, NavObstacle3d::default()))
        .id();
    #[cfg(feature = "render-3d")]
    {
        use nara_animation::MeshSkin3d;
        use nara_asset::model::{SkeletonAsset, SkeletonJoint};
        use nara_scene::spatial::ChildOf;
        use std::sync::Arc;

        let child = world
            .spawn((Transform3d::from_translation(Vec3::Y), ChildOf(parent)))
            .id();
        let joint = |name: &str, parent| SkeletonJoint {
            name: name.into(),
            parent,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        };
        let skeleton =
            Arc::new(SkeletonAsset::new(vec![joint("root", None), joint("tip", Some(0))]).unwrap());
        world.spawn(MeshSkin3d::new(skeleton, vec![parent, child]).unwrap());
    }
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let frame = app.update_with_delta(Duration::ZERO).unwrap();
    assert!(frame.status.simulation_paused);
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform3d>(parent).unwrap().translation = Vec3::X * 10.0;
    for (skeletons, navigation) in [(true, true), (false, true), (true, false), (false, false)] {
        *app.world_mut().unwrap().resource_mut::<DebugDrawLayers>() = DebugDrawLayers {
            skeletons,
            navigation,
            ..Default::default()
        };
        app.update_with_delta(Duration::ZERO).unwrap();
        let geometry = app.world().resource::<DeveloperDebugGeometry>();
        let lines = geometry.three_d.lines().to_vec();
        let expected =
            52 * usize::from(navigation) + usize::from(skeletons && cfg!(feature = "render-3d"));
        assert_eq!(lines.len(), expected);
        assert!(
            lines
                .iter()
                .flat_map(|line| line.points)
                .all(|point| (point.x - 10.0).abs() < 1.0)
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        let rebuilt = app.world().resource::<DeveloperDebugGeometry>();
        assert_eq!(rebuilt.three_d.lines(), lines);
    }
}
