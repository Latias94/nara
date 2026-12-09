#![cfg(feature = "debug-draw")]

use std::{f32::consts::FRAC_PI_2, num::NonZeroU32, time::Duration};

use bevy_ecs::prelude::{Bundle, IntoScheduleConfigs, Res, ResMut};
use nara_app::{App, CoreStage, PluginGroupBuilder, RuntimeTimeSettings};
use nara_core::{Color, Quat, Vec3};
use nara_physics3d::{
    Collider3d, ColliderOffset3d, CompoundCollider3d, Joint3d, JointKind3d, PHYSICS_3D_PLUGIN_ID,
    Physics3dPlugin, PhysicsDebugDraw3dConfig, PhysicsDebugDraw3dPlugin, PhysicsPose3d,
    PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Sensor3d, Sleeping3d, draw_physics_world_3d,
};
use nara_render_core::{
    DebugDraw3d, DebugDrawDeveloperSet, DebugDrawLayers, DebugDrawPlugin, DeveloperDebugGeometry,
};
use nara_scene::spatial::Transform3d;

const STEP: Duration = Duration::from_millis(16);
const ORIGIN: Vec3 = Vec3::new(9.0, -7.0, 5.0);

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

fn rgba(color: Color) -> [f32; 4] {
    [
        color.r * color.a,
        color.g * color.a,
        color.b * color.a,
        color.a,
    ]
}

fn assert_valid(draw: &DebugDraw3d) {
    assert!(!draw.lines().is_empty());
    for line in draw.lines() {
        assert!(line.points.iter().all(|point| point.is_finite()));
        assert_ne!(line.points[0], line.points[1]);
        assert!(line.color.iter().all(|channel| channel.is_finite()));
        assert!(line.entity.is_none());
    }
}

fn has_line(draw: &DebugDraw3d, a: Vec3, b: Vec3, color: Color) -> bool {
    draw.lines().iter().any(|line| {
        let [from, to] = line.points;
        let matches = |from: Vec3, to: Vec3| from.abs_diff_eq(a, 1e-4) && to.abs_diff_eq(b, 1e-4);
        line.color == rgba(color) && (matches(from, to) || matches(to, from))
    })
}

fn world_point(local: Vec3) -> Vec3 {
    ORIGIN + Vec3::new(-local.y, local.x, local.z)
}

fn draw_collider(collider: impl Bundle) -> DebugDraw3d {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d {
                translation: ORIGIN,
                rotation: Quat::from_rotation_z(FRAC_PI_2),
                scale: Vec3::new(3.0, 5.0, 7.0),
            },
            collider,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(physics.body_error(entity), None);
    let config = PhysicsDebugDraw3dConfig::default();
    let mut draw = DebugDraw3d::default();
    draw_physics_world_3d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert!(
        draw.lines()
            .iter()
            .all(|line| line.color == rgba(config.static_color))
    );
    draw
}

#[test]
fn collider_layer_rebuilds_while_paused_and_preserves_other_layers() {
    fn skeleton(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
        if layers.skeletons {
            geometry.three_d.line(Vec3::ZERO, Vec3::Y, Color::BLACK);
        }
    }

    let mut app = physics_app();
    app.add_plugins((PhysicsDebugDraw3dPlugin, DebugDrawPlugin))
        .unwrap();
    app.add_systems(
        CoreStage::Extract,
        skeleton.in_set(DebugDrawDeveloperSet::Populate),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<DebugDrawLayers>().skeletons = true;
    world
        .resource_mut::<DebugDraw3d>()
        .line(Vec3::ZERO, Vec3::X, Color::WHITE);
    let entity = world
        .spawn((
            Transform3d::from_translation(ORIGIN),
            Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);

    for (enabled, expected) in [(false, 1), (true, 13), (true, 13), (false, 1), (true, 13)] {
        app.world_mut()
            .unwrap()
            .resource_mut::<DebugDrawLayers>()
            .colliders = enabled;
        let frame = app.update_with_delta(Duration::ZERO).unwrap();
        assert!(frame.status.simulation_paused);
        let geometry = app.world().resource::<DeveloperDebugGeometry>();
        assert_eq!(geometry.three_d.lines().len(), expected);
        assert!(has_line(
            &geometry.three_d,
            Vec3::ZERO,
            Vec3::Y,
            Color::BLACK
        ));
        assert_eq!(app.world().resource::<DebugDraw3d>().lines().len(), 1);
    }
    app.world_mut().unwrap().despawn(entity);
    app.step_fixed(STEP).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .three_d
            .lines()
            .len(),
        1
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<DebugDrawLayers>()
        .skeletons = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .three_d
            .lines()
            .is_empty()
    );
}

#[test]
fn disabling_physics_keeps_the_debug_draw_plugin_usable() {
    let mut app = App::new();
    app.add_plugins(
        PluginGroupBuilder::new()
            .add_default::<Physics3dPlugin>()
            .add_default::<PhysicsDebugDraw3dPlugin>()
            .add_default::<DebugDrawPlugin>()
            .disable_id(PHYSICS_3D_PLUGIN_ID),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    assert!(!world.contains_resource::<PhysicsWorld3d>());
    assert!(world.contains_resource::<PhysicsDebugDraw3dConfig>());
    world.resource_mut::<DebugDrawLayers>().colliders = true;
    world
        .resource_mut::<DebugDraw3d>()
        .line(Vec3::ZERO, Vec3::X, Color::WHITE);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .three_d
            .lines()
            .is_empty()
    );
    assert_eq!(app.world().resource::<DebugDraw3d>().lines().len(), 1);
}

#[test]
fn cuboid_edges_include_collider_offset_and_ignore_visual_scale() {
    let half_extents = Vec3::new(2.0, 1.0, 3.0);
    let offset = Vec3::new(1.0, 2.0, 3.0);
    let draw = draw_collider((
        Collider3d::Cuboid { half_extents },
        ColliderOffset3d(PhysicsPose3d::new(offset, Quat::from_rotation_y(FRAC_PI_2))),
    ));
    let world = |p: Vec3| world_point(offset + Vec3::new(p.z, p.y, -p.x));
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 12);
    for axis in 0..3 {
        let other = [(axis + 1) % 3, (axis + 2) % 3];
        for first in [-1.0, 1.0] {
            for second in [-1.0, 1.0] {
                let mut a = -half_extents;
                a[other[0]] = first * half_extents[other[0]];
                a[other[1]] = second * half_extents[other[1]];
                let mut b = a;
                b[axis] = half_extents[axis];
                assert!(has_line(&draw, world(a), world(b), color));
            }
        }
    }
}

#[test]
fn sphere_has_three_orthogonal_rings() {
    let radius = 1.25;
    let draw = draw_collider(Collider3d::Sphere { radius });
    assert_eq!(draw.lines().len(), 72);
    for point in draw.lines().iter().flat_map(|line| line.points) {
        assert!(((point - ORIGIN).length() - radius).abs() < 1e-4);
    }
    for axis in 0..3 {
        assert_eq!(
            draw.lines()
                .iter()
                .filter(|line| line
                    .points
                    .iter()
                    .all(|point| (point[axis] - ORIGIN[axis]).abs() < 1e-4))
                .count(),
            24
        );
    }
}

#[test]
fn capsule_and_cylinder_show_caps_and_straight_sides() {
    let (half_height, radius) = (2.0, 0.75);
    let capsule = draw_collider(Collider3d::CapsuleY {
        half_height,
        radius,
    });
    let cylinder = draw_collider(Collider3d::CylinderY {
        half_height,
        radius,
    });
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    assert_eq!(capsule.lines().len(), 100);
    assert_eq!(cylinder.lines().len(), 52);
    for axis in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
        for draw in [&capsule, &cylinder] {
            assert!(has_line(
                draw,
                world_point(axis * radius - Vec3::Y * half_height),
                world_point(axis * radius + Vec3::Y * half_height),
                color
            ));
        }
    }
    for sign in [-1.0, 1.0] {
        assert!(
            capsule
                .lines()
                .iter()
                .flat_map(|line| line.points)
                .any(|point| point
                    .abs_diff_eq(world_point(Vec3::Y * (sign * (half_height + radius))), 1e-4))
        );
        let center = Vec3::Y * sign * half_height;
        assert_eq!(
            cylinder
                .lines()
                .iter()
                .filter(|line| line
                    .points
                    .iter()
                    .all(|point| (point.x - world_point(center).x).abs() < 1e-4))
                .count(),
            24
        );
    }
}

#[test]
fn hull_and_trimesh_draw_actual_edges_including_triangle_diagonals() {
    let tetrahedron = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
    let hull = draw_collider(Collider3d::ConvexHull {
        points: tetrahedron.into_iter().chain([Vec3::splat(0.1)]).collect(),
    });
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    assert_eq!(hull.lines().len(), 6);
    for (i, a) in tetrahedron.into_iter().enumerate() {
        for &b in &tetrahedron[i + 1..] {
            assert!(has_line(&hull, world_point(a), world_point(b), color));
        }
    }

    let vertices = [Vec3::ZERO, Vec3::X, Vec3::X + Vec3::Z, Vec3::Z];
    let mesh = draw_collider(Collider3d::TriMesh {
        vertices: vertices.into(),
        indices: vec![[0, 1, 2], [0, 2, 3]].into(),
    });
    assert_eq!(mesh.lines().len(), 5);
    for (a, b) in [(0, 1), (1, 2), (2, 0), (2, 3), (3, 0)] {
        assert!(has_line(
            &mesh,
            world_point(vertices[a]),
            world_point(vertices[b]),
            color
        ));
    }
}

#[test]
fn cuboid_convex_hull_draws_only_its_twelve_perimeter_edges() {
    let vertices: Vec<_> = [-1.0, 1.0]
        .into_iter()
        .flat_map(|x| {
            [-1.0, 1.0]
                .into_iter()
                .flat_map(move |y| [-1.0, 1.0].map(|z| Vec3::new(x, y, z)))
        })
        .collect();
    let draw = draw_collider(Collider3d::ConvexHull {
        points: vertices.clone().into(),
    });
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 12);
    for (i, &a) in vertices.iter().enumerate() {
        for &b in &vertices[i + 1..] {
            if a.distance_squared(b) == 4.0 {
                assert!(has_line(&draw, world_point(a), world_point(b), color));
            }
        }
    }
}

#[test]
fn tetrahedron_trimesh_draws_all_six_edges_with_six_remaining_lines() {
    let vertices = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        Transform3d::IDENTITY,
        Collider3d::TriMesh {
            vertices: vertices.into(),
            indices: [[0, 1, 2], [0, 3, 1], [0, 2, 3], [1, 3, 2]].into(),
        },
    ));
    app.step_fixed(STEP).unwrap();
    let mut draw = DebugDraw3d::with_max_lines(7);
    draw.line(Vec3::ZERO, Vec3::NEG_X, Color::WHITE);
    let config = PhysicsDebugDraw3dConfig::default();
    draw_physics_world_3d(app.world().resource::<PhysicsWorld3d>(), &config, &mut draw);
    assert_valid(&draw);
    assert_eq!(draw.lines().len(), 7);
    assert_eq!(draw.lines()[0].points, [Vec3::ZERO, Vec3::NEG_X]);
    for (i, &a) in vertices.iter().enumerate() {
        for &b in &vertices[i + 1..] {
            assert!(has_line(&draw, a, b, config.static_color));
        }
    }
}

#[test]
fn large_trimesh_samples_across_the_mesh_with_a_small_line_limit() {
    let mut app = physics_app();
    let triangles = 1_000;
    let vertices: Vec<_> = (0..triangles)
        .flat_map(|i| {
            let x = Vec3::X * (2 * i) as f32;
            [x, x + Vec3::X, x + Vec3::Z]
        })
        .collect();
    let indices = (0..triangles)
        .map(|i| [3 * i, 3 * i + 1, 3 * i + 2])
        .collect();
    app.world_mut().unwrap().spawn((
        Transform3d::IDENTITY,
        Collider3d::TriMesh {
            vertices: vertices.into(),
            indices,
        },
    ));
    app.step_fixed(STEP).unwrap();
    let mut draw = DebugDraw3d::with_max_lines(31);
    draw_physics_world_3d(
        app.world().resource::<PhysicsWorld3d>(),
        &PhysicsDebugDraw3dConfig::default(),
        &mut draw,
    );
    assert_valid(&draw);
    assert!(draw.lines().len() <= 31);
    assert!(
        draw.lines()
            .iter()
            .flat_map(|line| line.points)
            .any(|point| point.x > 1500.0)
    );
}

#[test]
fn compound_parts_compose_their_local_poses_with_the_body_pose() {
    let center = Vec3::new(3.0, 1.0, -2.0);
    let draw = draw_collider(
        CompoundCollider3d::new(vec![
            (
                PhysicsPose3d::new(center, Quat::from_rotation_y(FRAC_PI_2)),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(2.0, 1.0, 0.5),
                },
            ),
            (
                PhysicsPose3d::new(-center, Quat::IDENTITY),
                Collider3d::Sphere { radius: 0.25 },
            ),
        ])
        .unwrap(),
    );
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 12 + 72);
    let cuboid_world = |p: Vec3| world_point(center + Vec3::new(p.z, p.y, -p.x));
    assert!(has_line(
        &draw,
        cuboid_world(Vec3::new(-2.0, -1.0, -0.5)),
        cuboid_world(Vec3::new(2.0, -1.0, -0.5)),
        color
    ));
    assert_eq!(
        draw.lines()
            .iter()
            .filter(|line| line
                .points
                .iter()
                .all(|point| ((*point - world_point(-center)).length() - 0.25).abs() < 1e-4))
            .count(),
        72
    );
}

#[test]
fn heightfield_grid_uses_row_major_heights_and_world_space() {
    let rows = 3;
    let columns = 4;
    let heights: Vec<_> = (0..rows * columns).map(|i| i as f32 * 0.25).collect();
    let scale = Vec3::new(6.0, 2.0, 4.0);
    let draw = draw_collider(Collider3d::Heightfield {
        rows,
        columns,
        heights: heights.clone().into(),
        scale,
    });
    let color = PhysicsDebugDraw3dConfig::default().static_color;
    let point = |row: usize, column: usize| {
        world_point(Vec3::new(
            -3.0 + column as f32 * 2.0,
            heights[row * columns + column] * 2.0,
            -2.0 + row as f32 * 2.0,
        ))
    };
    assert_eq!(
        draw.lines().len(),
        rows * (columns - 1) + columns * (rows - 1)
    );
    for row in 0..rows {
        for col in 0..columns {
            if col + 1 < columns {
                assert!(has_line(&draw, point(row, col), point(row, col + 1), color));
            }
            if row + 1 < rows {
                assert!(has_line(&draw, point(row, col), point(row + 1, col), color));
            }
        }
    }
}

#[test]
fn downsampled_heightfield_edges_stay_on_alternating_ridges_and_valleys() {
    let mut app = physics_app();
    let (rows, columns) = (65, 65);
    let heights: Vec<_> = (0..rows * columns)
        .map(|i| ((i % columns) % 2) as f32 * 8.0)
        .collect();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::IDENTITY,
            Collider3d::Heightfield {
                rows,
                columns,
                heights: heights.into(),
                scale: Vec3::new(64.0, 1.0, 64.0),
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let config = PhysicsDebugDraw3dConfig {
        heightfield_max_lines: 127,
        ..Default::default()
    };
    let mut draw = DebugDraw3d::default();
    draw_physics_world_3d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert_eq!(draw.lines().len(), config.heightfield_max_lines);
    for line in draw.lines() {
        let [a, b] = line.points;
        let delta = (b - a).abs();
        assert!((delta.x + delta.z - 1.0).abs() < 1e-5);
        assert!(delta.x == 0.0 || delta.z == 0.0);
        let midpoint = (a + b) * 0.5;
        let surface = physics
            .project_point(midpoint, false, PhysicsQueryFilter3d::default())
            .unwrap()
            .unwrap();
        assert_eq!(surface.entity, entity);
        assert!(
            surface.distance < 1e-4,
            "{midpoint:?} is away from {surface:?}"
        );
    }
}

#[test]
fn huge_heightfield_budget_is_shared_and_keeps_the_outer_boundaries() {
    let mut app = physics_app();
    let (rows, columns) = (257, 198);
    let heights: Vec<_> = (0..rows * columns).map(|i| (i % 13) as f32 * 0.1).collect();
    let shape = Collider3d::Heightfield {
        rows,
        columns,
        heights: heights.clone().into(),
        scale: Vec3::new(20.0, 3.0, 10.0),
    };
    app.world_mut()
        .unwrap()
        .spawn((Transform3d::from_translation(ORIGIN), shape.clone()));
    app.step_fixed(STEP).unwrap();
    let config = PhysicsDebugDraw3dConfig {
        heightfield_max_lines: 127,
        ..Default::default()
    };
    let mut draw = DebugDraw3d::default();
    draw_physics_world_3d(app.world().resource::<PhysicsWorld3d>(), &config, &mut draw);
    assert_valid(&draw);
    assert!(draw.lines().len() <= 127);
    assert!(draw.lines().len() > 4);
    for (row, z) in [(0, -5.0), (rows - 1, 5.0)] {
        for (col, x) in [(0, -10.0), (columns - 1, 10.0)] {
            let expected = ORIGIN + Vec3::new(x, heights[row * columns + col] * 3.0, z);
            assert!(
                draw.lines()
                    .iter()
                    .flat_map(|line| line.points)
                    .any(|point| point.abs_diff_eq(expected, 1e-4))
            );
        }
    }

    let world = app.world_mut().unwrap();
    world.spawn((
        Transform3d::from_translation(ORIGIN + Vec3::X * 100.0),
        shape,
    ));
    world.spawn((
        Transform3d::from_translation(ORIGIN + Vec3::Y * 10.0),
        Collider3d::Cuboid {
            half_extents: Vec3::ONE,
        },
        Sensor3d,
    ));
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    draw.clear();
    draw_physics_world_3d(physics, &config, &mut draw);
    assert!(draw.lines().len() <= 127 + 12);
    assert_eq!(
        draw.lines()
            .iter()
            .filter(|line| line.color == rgba(config.sensor_color))
            .count(),
        12
    );

    let mut limited = DebugDraw3d::with_max_lines(5);
    limited.line(Vec3::ZERO, Vec3::X, Color::WHITE);
    draw_physics_world_3d(physics, &config, &mut limited);
    assert_valid(&limited);
    assert_eq!(limited.lines().len(), 5);
    assert_eq!(limited.lines()[0].points, [Vec3::ZERO, Vec3::X]);

    draw.clear();
    draw_physics_world_3d(
        physics,
        &PhysicsDebugDraw3dConfig {
            heightfield_max_lines: 0,
            ..config
        },
        &mut draw,
    );
    assert_eq!(draw.lines().len(), 12);
}

#[test]
fn body_activation_kinematics_and_sensors_use_distinct_colors() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::ONE,
    };
    let awake = world
        .spawn((
            Transform3d::from_translation(Vec3::X * -50.0),
            RigidBody3d::Dynamic,
            shape.clone(),
            Sleeping3d {
                sleeping: false,
                can_sleep: false,
            },
        ))
        .id();
    let sleeping = world
        .spawn((
            Transform3d::from_translation(Vec3::X * -20.0),
            RigidBody3d::Dynamic,
            shape.clone(),
            Sleeping3d::default(),
        ))
        .id();
    let kinematic = world
        .spawn((
            Transform3d::from_translation(Vec3::X * -10.0),
            RigidBody3d::Kinematic,
            shape.clone(),
        ))
        .id();
    let velocity_kinematic = world
        .spawn((
            Transform3d::IDENTITY,
            RigidBody3d::KinematicVelocity,
            shape.clone(),
        ))
        .id();
    let fixed = world
        .spawn((Transform3d::from_translation(Vec3::X * 10.0), shape.clone()))
        .id();
    let sensor = world
        .spawn((
            Transform3d::from_translation(Vec3::X * 20.0),
            RigidBody3d::Kinematic,
            shape,
            Sensor3d,
        ))
        .id();
    app.step_fixed_batch(STEP, NonZeroU32::new(180).unwrap())
        .unwrap();
    assert!(app.world().get::<Sleeping3d>(sleeping).unwrap().sleeping);
    assert!(!app.world().get::<Sleeping3d>(awake).unwrap().sleeping);
    let physics = app.world().resource::<PhysicsWorld3d>();
    let config = PhysicsDebugDraw3dConfig::default();
    let mut draw = DebugDraw3d::default();
    draw_physics_world_3d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert_eq!(draw.lines().len(), 72);
    for (entity, color) in [
        (awake, config.dynamic_color),
        (sleeping, config.sleeping_color),
        (kinematic, config.kinematic_color),
        (velocity_kinematic, config.kinematic_color),
        (fixed, config.static_color),
        (sensor, config.sensor_color),
    ] {
        assert_eq!(physics.body_error(entity), None);
        let center = physics.body_pose(entity).unwrap().translation;
        let lines = draw
            .lines()
            .iter()
            .filter(|line| {
                line.points
                    .iter()
                    .all(|point| (*point - center).abs().max_element() <= 1.001)
            })
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 12);
        assert!(
            lines.iter().all(|line| line.color == rgba(color)),
            "wrong color near {center:?}"
        );
    }
}

#[test]
fn joint_lines_connect_committed_rotated_anchors() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let first = world
        .spawn((
            Transform3d {
                translation: Vec3::new(2.0, 3.0, 4.0),
                rotation: Quat::from_rotation_z(FRAC_PI_2),
                ..Default::default()
            },
            RigidBody3d::Static,
        ))
        .id();
    let second = world
        .spawn((
            Transform3d::from_translation(Vec3::new(8.0, 3.0, 4.0)),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.25 },
        ))
        .id();
    let mut joint = Joint3d::new(
        first,
        second,
        JointKind3d::Spring {
            rest_length: 6.0,
            stiffness: 1.0,
            damping: 0.0,
        },
    );
    joint.first_frame = PhysicsPose3d::new(Vec3::Y, Quat::IDENTITY);
    joint.second_frame = PhysicsPose3d::new(Vec3::new(-1.0, 0.5, 0.25), Quat::IDENTITY);
    let owner = world.spawn(joint).id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert!(physics.contains_joint(owner));
    let second_pose = physics.body_pose(second).unwrap();
    let anchor_a = Vec3::new(1.0, 3.0, 4.0);
    let anchor_b = second_pose.translation + second_pose.rotation * joint.second_frame.translation;
    let mut draw = DebugDraw3d::default();
    let config = PhysicsDebugDraw3dConfig::default();
    draw_physics_world_3d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert!(has_line(
        &draw,
        Vec3::new(2.0, 3.0, 4.0),
        anchor_a,
        config.joint_color
    ));
    assert!(has_line(&draw, anchor_a, anchor_b, config.joint_color));
    assert!(has_line(
        &draw,
        anchor_b,
        second_pose.translation,
        config.joint_color
    ));
}
