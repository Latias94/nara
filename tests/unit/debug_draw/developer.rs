use std::time::Duration;

use nara_app::RuntimeTimeSettings;
use nara_core::{Affine3A, Quat};
use nara_nav::{NavMesh3dAsset, NavMeshTile3d, NavTileCoord, TiledNavMesh3d};
use nara_scene::spatial::Transform3d;

use super::super::DebugDraw3d;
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
    app.add_plugins(crate::DefaultPlugins::headless()).unwrap();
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
fn navigation_lines_show_centered_cylinder_and_link_anchors() {
    let mut world = World::new();
    world.spawn((
        GlobalTransform3d::from_transform(Transform3d::from_translation(Vec3::X)),
        NavObstacle3d::default(),
    ));
    let mut draw = DebugDraw3d::default();
    navigation(&mut draw, &world);
    assert_eq!(draw.lines().len(), 52);
    assert!(
        draw.lines().iter().any(|line| {
            line.points == [Vec3::new(1.3, 0.875, 0.0), Vec3::new(1.3, -0.875, 0.0)]
        })
    );

    let mut lines = Vec::new();
    link_lines(Vec3::ZERO, Vec3::Y, |a, b| lines.push((a, b)));
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], (Vec3::ZERO, Vec3::Y));
    assert_eq!((lines[1].0 + lines[1].1) * 0.5, Vec3::ZERO);
    assert_eq!((lines[2].0 + lines[2].1) * 0.5, Vec3::Y);
}

#[test]
fn navigation_extracts_the_rotated_scaled_box_shape() {
    let transform = Transform3d {
        translation: Vec3::new(3.0, 4.0, 5.0),
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        scale: Vec3::new(2.0, 1.0, 3.0),
    };
    let obstacle = NavObstacle3d {
        shape: NavObstacleShape3d::Box {
            half_extents: Vec3::new(2.0, 0.75, 0.5),
        },
        ..Default::default()
    };
    let mut world = World::new();
    world.spawn((GlobalTransform3d::from_transform(transform), obstacle));

    let mut draw = DebugDraw3d::default();
    navigation(&mut draw, &world);
    let lines = draw.lines();
    assert_eq!(lines.len(), 12);
    let extent = Vec3::new(1.5, 0.75, 4.0);
    for line in lines {
        for point in line.points {
            assert!(
                (point - transform.translation)
                    .abs()
                    .abs_diff_eq(extent, 1e-5)
            );
        }
    }
}

#[test]
fn navigation_sphere_uses_the_full_affine() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let obstacle = NavObstacle3d {
        shape: NavObstacleShape3d::Sphere { radius: 2.0 },
        ..Default::default()
    };
    let transform = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, 1.0, 0.5),
        Quat::IDENTITY,
        Vec3::Y,
    );
    let obstacle = NavTileObstacle::new(entity, obstacle, transform).unwrap();
    let mut draw = DebugDraw3d::default();
    draw_obstacle(&mut draw, obstacle, Color::WHITE);
    let lines = draw.lines();
    assert_eq!(lines.len(), 72);
    assert_eq!(lines[0].points[0], Vec3::new(4.0, 1.0, 0.0));
    assert!(lines.iter().flat_map(|line| line.points).all(|point| {
        (transform.inverse().transform_point3(point).length() - 2.0).abs() < 1e-5
    }));
}

#[test]
fn paused_extract_rebuilds_developer_layers_from_propagated_transforms() {
    let mut app = App::new();
    app.add_plugins(crate::DefaultPlugins::headless()).unwrap();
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
