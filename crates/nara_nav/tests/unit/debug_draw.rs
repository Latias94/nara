use nara_core::{Affine3A, Quat};
use nara_scene::spatial::Transform3d;

use super::*;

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
