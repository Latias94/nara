use std::{f32::consts::FRAC_PI_2, num::NonZeroU32, time::Duration};

use nara_app::{App, CoreStage, PluginGroupBuilder, RuntimeTimeSettings};
use nara_core::{Color, Vec2};
use nara_ecs::{Bundle, IntoScheduleConfigs, Res, ResMut};
use nara_physics2d::{
    Collider2d, CompoundBox2d, CompoundCollider2d, Joint2d, JointKind2d, PHYSICS_2D_PLUGIN_ID,
    Physics2dPlugin, PhysicsDebugDraw2dConfig, PhysicsDebugDraw2dPlugin, PhysicsPose2d,
    PhysicsWorld2d, RigidBody2d, Sensor2d, Velocity2d, draw_physics_world_2d,
};
use nara_render_frame::{
    DebugDraw2d, DebugDrawDeveloperSet, DebugDrawLayers, DebugDrawPlugin, DeveloperDebugGeometry,
};
use nara_scene::spatial::Transform;

const STEP: Duration = Duration::from_millis(16);
const ORIGIN: Vec2 = Vec2::new(9.0, -7.0);

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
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

fn assert_valid(draw: &DebugDraw2d) {
    assert!(!draw.lines().is_empty());
    for line in draw.lines() {
        assert!(line.points.iter().all(|point| point.is_finite()));
        assert_ne!(line.points[0], line.points[1]);
        assert!(line.color.iter().all(|channel| channel.is_finite()));
        assert!(line.entity.is_none());
    }
}

fn has_line(draw: &DebugDraw2d, a: Vec2, b: Vec2, color: Color) -> bool {
    draw.lines().iter().any(|line| {
        let [from, to] = line.points;
        let matches = |from: Vec2, to: Vec2| from.abs_diff_eq(a, 1e-4) && to.abs_diff_eq(b, 1e-4);
        line.color == rgba(color) && (matches(from, to) || matches(to, from))
    })
}

fn world_point(local: Vec2) -> Vec2 {
    ORIGIN + Vec2::new(-local.y, local.x)
}

fn draw_collider(collider: impl Bundle) -> DebugDraw2d {
    let mut app = physics_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform {
                translation: ORIGIN.extend(0.0),
                rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
                scale: Vec2::new(3.0, 5.0).extend(1.0),
            },
            collider,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(entity), None);
    let config = PhysicsDebugDraw2dConfig::default();
    let mut draw = DebugDraw2d::default();
    draw_physics_world_2d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert!(
        draw.lines()
            .iter()
            .all(|line| line.color == rgba(config.static_color))
    );
    draw
}

#[test]
fn collider_layer_rebuilds_while_paused_and_clears_on_toggle() {
    fn navigation(layers: Res<DebugDrawLayers>, mut geometry: ResMut<DeveloperDebugGeometry>) {
        if layers.navigation {
            geometry.two_d.line(Vec2::ZERO, Vec2::Y, Color::BLACK);
        }
    }

    let mut app = physics_app();
    app.add_plugins((PhysicsDebugDraw2dPlugin, DebugDrawPlugin))
        .unwrap();
    app.add_systems(
        CoreStage::Extract,
        navigation.in_set(DebugDrawDeveloperSet::Populate),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<DebugDrawLayers>().navigation = true;
    world
        .resource_mut::<DebugDraw2d>()
        .line(Vec2::ZERO, Vec2::X, Color::WHITE);
    world.spawn((
        Transform::from_xy(3.0, 4.0),
        Collider2d::Box {
            half_extents: Vec2::ONE,
        },
    ));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);

    for (enabled, expected) in [(false, 1), (true, 5), (true, 5), (false, 1)] {
        app.world_mut()
            .unwrap()
            .resource_mut::<DebugDrawLayers>()
            .colliders = enabled;
        let frame = app.update_with_delta(Duration::ZERO).unwrap();
        assert!(frame.status.simulation_paused);
        let geometry = app.world().resource::<DeveloperDebugGeometry>();
        assert_eq!(geometry.two_d.lines().len(), expected);
        assert!(has_line(&geometry.two_d, Vec2::ZERO, Vec2::Y, Color::BLACK));
        assert_eq!(app.world().resource::<DebugDraw2d>().lines().len(), 1);
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<DebugDrawLayers>()
        .navigation = false;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .two_d
            .lines()
            .is_empty()
    );
}

#[test]
fn disabling_physics_keeps_the_debug_draw_plugin_usable() {
    let mut app = App::new();
    app.add_plugins(
        PluginGroupBuilder::new()
            .add_default::<Physics2dPlugin>()
            .add_default::<PhysicsDebugDraw2dPlugin>()
            .add_default::<DebugDrawPlugin>()
            .disable_id(PHYSICS_2D_PLUGIN_ID),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    assert!(!world.contains_resource::<PhysicsWorld2d>());
    assert!(world.contains_resource::<PhysicsDebugDraw2dConfig>());
    world.resource_mut::<DebugDrawLayers>().colliders = true;
    world
        .resource_mut::<DebugDraw2d>()
        .line(Vec2::ZERO, Vec2::X, Color::WHITE);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<DeveloperDebugGeometry>()
            .two_d
            .lines()
            .is_empty()
    );
    assert_eq!(app.world().resource::<DebugDraw2d>().lines().len(), 1);
}

#[test]
fn rotated_cuboid_uses_physics_size_and_world_pose() {
    let draw = draw_collider(Collider2d::Box {
        half_extents: Vec2::new(2.0, 1.0),
    });
    let corners = [
        Vec2::new(-2.0, -1.0),
        Vec2::new(2.0, -1.0),
        Vec2::new(2.0, 1.0),
        Vec2::new(-2.0, 1.0),
    ];
    let color = PhysicsDebugDraw2dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 4);
    for i in 0..4 {
        assert!(has_line(
            &draw,
            world_point(corners[i]),
            world_point(corners[(i + 1) % 4]),
            color
        ));
    }
}

#[test]
fn circle_and_capsule_outlines_follow_their_radii_and_straight_sides() {
    let radius = 1.25;
    let circle = draw_collider(Collider2d::Circle { radius });
    assert_eq!(circle.lines().len(), 24);
    for point in circle.lines().iter().flat_map(|line| line.points) {
        assert!(((point - ORIGIN).length() - radius).abs() < 1e-4);
    }

    let capsule = draw_collider(Collider2d::CapsuleY {
        half_height: 2.0,
        radius: 0.5,
    });
    let color = PhysicsDebugDraw2dConfig::default().static_color;
    assert_eq!(capsule.lines().len(), 26);
    for x in [-0.5, 0.5] {
        assert!(has_line(
            &capsule,
            world_point(Vec2::new(x, -2.0)),
            world_point(Vec2::new(x, 2.0)),
            color
        ));
    }
    for y in [-2.5, 2.5] {
        assert!(
            capsule
                .lines()
                .iter()
                .flat_map(|line| line.points)
                .any(|point| point.abs_diff_eq(world_point(Vec2::new(0.0, y)), 1e-4))
        );
    }
}

#[test]
fn segments_polylines_and_convex_hulls_use_the_committed_edges() {
    let [a, b, c] = [
        Vec2::new(-2.0, 1.0),
        Vec2::new(3.0, -1.0),
        Vec2::new(2.0, 2.0),
    ];
    let color = PhysicsDebugDraw2dConfig::default().static_color;
    let segment = draw_collider(Collider2d::segment(a, b));
    assert_eq!(segment.lines().len(), 1);
    assert!(has_line(&segment, world_point(a), world_point(b), color));

    let polyline = draw_collider(Collider2d::polyline(vec![a, b, c]));
    assert_eq!(polyline.lines().len(), 2);
    assert!(has_line(&polyline, world_point(a), world_point(b), color));
    assert!(has_line(&polyline, world_point(b), world_point(c), color));

    let polygon = draw_collider(Collider2d::convex_polygon(vec![a, (a + b + c) / 3.0, c, b]));
    assert_eq!(polygon.lines().len(), 3);
    for (from, to) in [(a, b), (b, c), (c, a)] {
        assert!(has_line(
            &polygon,
            world_point(from),
            world_point(to),
            color
        ));
    }
}

#[test]
fn compound_outlines_compose_every_local_primitive_with_the_body_pose() {
    use nara_physics2d::CompoundPart2d;
    let parts = [
        Collider2d::rect(Vec2::new(4.0, 1.0)),
        Collider2d::circle(0.75),
        Collider2d::capsule_x(1.0, 0.5),
        Collider2d::capsule_y(1.0, 0.5),
        Collider2d::convex_polygon([Vec2::NEG_X, Vec2::X, Vec2::Y]),
        Collider2d::segment(Vec2::ZERO, Vec2::X),
        Collider2d::polyline([Vec2::ZERO, Vec2::X, Vec2::Y]),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, shape)| CompoundPart2d {
        pose: PhysicsPose2d::new(Vec2::new(5.0 * i as f32, 2.0), FRAC_PI_2),
        shape,
    })
    .collect::<Vec<_>>();
    let draw = draw_collider(CompoundCollider2d::from_parts(parts.clone()).unwrap());
    let color = PhysicsDebugDraw2dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 4 + 24 + 26 + 26 + 3 + 1 + 2);
    for part in parts {
        let reference = draw_collider(part.shape);
        let compose = |point: Vec2| world_point(part.pose.translation + point - ORIGIN);
        for line in reference.lines() {
            let [a, b] = line.points.map(compose);
            assert!(has_line(&draw, a, b, color), "missing {a:?} to {b:?}");
        }
    }
}

#[test]
fn compound_boxes_compose_parent_rotation_and_local_offsets() {
    let boxes = [
        CompoundBox2d {
            center: Vec2::new(-3.0, 1.0),
            half_extents: Vec2::ONE,
        },
        CompoundBox2d {
            center: Vec2::new(4.0, -2.0),
            half_extents: Vec2::splat(0.5),
        },
    ];
    let draw = draw_collider(CompoundCollider2d::new(boxes.to_vec()).unwrap());
    let color = PhysicsDebugDraw2dConfig::default().static_color;
    assert_eq!(draw.lines().len(), 8);
    for part in boxes {
        let min = part.center - part.half_extents;
        let max = part.center + part.half_extents;
        let corners = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)];
        for i in 0..4 {
            assert!(has_line(
                &draw,
                world_point(corners[i]),
                world_point(corners[(i + 1) % 4]),
                color
            ));
        }
    }
}

#[test]
fn sensors_and_body_activation_use_distinct_configured_colors() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let shape = Collider2d::Box {
        half_extents: Vec2::ONE,
    };
    let awake = world
        .spawn((
            Transform::from_xy(-50.0, 0.0),
            RigidBody2d::Dynamic,
            shape.clone(),
            Velocity2d {
                linear: Vec2::X,
                angular: 0.0,
            },
        ))
        .id();
    let sleeping = world
        .spawn((
            Transform::from_xy(-10.0, 0.0),
            RigidBody2d::Dynamic,
            shape.clone(),
        ))
        .id();
    let kinematic = world
        .spawn((
            Transform::from_xy(0.0, 0.0),
            RigidBody2d::KinematicPosition,
            shape.clone(),
        ))
        .id();
    let fixed = world
        .spawn((Transform::from_xy(10.0, 0.0), shape.clone()))
        .id();
    let sensor = world
        .spawn((
            Transform::from_xy(20.0, 0.0),
            RigidBody2d::KinematicPosition,
            shape,
            Sensor2d,
        ))
        .id();
    app.step_fixed_batch(STEP, NonZeroU32::new(180).unwrap())
        .unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let config = PhysicsDebugDraw2dConfig::default();
    let mut draw = DebugDraw2d::default();
    draw_physics_world_2d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert_eq!(draw.lines().len(), 20);
    for (entity, color) in [
        (awake, config.dynamic_color),
        (sleeping, config.sleeping_color),
        (kinematic, config.kinematic_color),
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
        assert_eq!(lines.len(), 4);
        assert!(
            lines.iter().all(|line| line.color == rgba(color)),
            "wrong color near {center:?}"
        );
    }
}

#[test]
fn joints_use_rotated_local_anchors_and_respect_remaining_queue_capacity() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let first = world
        .spawn((
            Transform {
                translation: Vec2::new(2.0, 3.0).extend(0.0),
                rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
                ..Default::default()
            },
            RigidBody2d::Static,
        ))
        .id();
    let second = world
        .spawn((
            Transform::from_xy(8.0, 3.0),
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.25 },
        ))
        .id();
    let mut joint = Joint2d::new(
        first,
        second,
        JointKind2d::Spring {
            rest_length: 6.0,
            stiffness: 1.0,
            damping: 0.0,
        },
    );
    joint.first_frame = PhysicsPose2d::new(Vec2::Y, 0.0);
    joint.second_frame = PhysicsPose2d::new(Vec2::new(-1.0, 0.5), 0.0);
    let owner = world.spawn(joint).id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(physics.contains_joint(owner));
    let second_pose = physics.body_pose(second).unwrap();
    let anchor_a = Vec2::new(1.0, 3.0);
    let anchor_b = second_pose.translation
        + Vec2::from_angle(second_pose.rotation).rotate(joint.second_frame.translation);
    let mut draw = DebugDraw2d::default();
    let config = PhysicsDebugDraw2dConfig::default();
    draw_physics_world_2d(physics, &config, &mut draw);
    assert_valid(&draw);
    assert!(has_line(
        &draw,
        Vec2::new(2.0, 3.0),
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

    let mut limited = DebugDraw2d::with_max_lines(2);
    limited.line(Vec2::ZERO, Vec2::X, Color::WHITE);
    draw_physics_world_2d(physics, &config, &mut limited);
    assert_eq!(limited.lines().len(), 2);
    assert_eq!(limited.lines()[0].points, [Vec2::ZERO, Vec2::X]);
}
