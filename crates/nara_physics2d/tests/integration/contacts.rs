use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_ecs::{Entity, Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::SensorEvent2d;
use nara_physics2d::{
    Collider2d, CollisionEvent2d, ContactEvent2d, ContactForceEvent2d, Physics2dPlugin,
    PhysicsWorld2d, RigidBody2d, Sensor2d,
};
use nara_scene::spatial::Transform;

fn pair(a: Entity, b: Entity) -> (Entity, Entity) {
    (a.min(b), a.max(b))
}

#[test]
fn publishes_touch_geometry_forces_and_sensor_lifetimes() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let step = Duration::from_millis(10);
    app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(5.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xy(0.0, 0.45),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor2d,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xy(10.0, 0.0),
        ))
        .id();
    let actor = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xy(10.25, 0.0),
        ))
        .id();
    let (solid_a, solid_b) = pair(floor, ball);
    let (sensor_a, sensor_b) = pair(sensor, actor);

    app.update_with_delta(step).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    let ongoing = physics.contacts_with(ball);
    assert_eq!(ongoing.len(), 1);
    assert_eq!((ongoing[0].a, ongoing[0].b), (solid_a, solid_b));
    assert!(physics.contact_manifolds(actor, sensor).is_empty());
    let overlaps = physics.contacts_with(actor);
    assert_eq!(overlaps.len(), 1);
    assert!(overlaps[0].is_sensor && overlaps[0].penetration > 0.0);
    assert_eq!((overlaps[0].a, overlaps[0].b), (sensor_a, sensor_b));

    let mut contacts = MessageCursor::default();
    let events: Vec<_> = contacts
        .read(world.resource::<Messages<ContactEvent2d>>())
        .copied()
        .collect();
    let start = events
        .iter()
        .find(|event| (event.a, event.b) == (solid_a, solid_b))
        .unwrap();
    assert!(start.started);
    assert_eq!(events.len(), 1);
    assert!((start.penetration - 0.05).abs() < 0.01, "{start:?}");
    assert!(start.point.y.abs() < 0.05, "{start:?}");
    let up = if solid_a == floor {
        Vec2::Y
    } else {
        Vec2::NEG_Y
    };
    assert!(start.normal.abs_diff_eq(up, 1.0e-4), "{start:?}");

    let mut sensors = MessageCursor::default();
    let mut collisions = MessageCursor::default();
    assert_eq!(
        sensors
            .read(world.resource::<Messages<SensorEvent2d>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent2d::Entered {
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert_eq!(
        collisions
            .read(world.resource::<Messages<CollisionEvent2d>>())
            .copied()
            .collect::<Vec<_>>(),
        [CollisionEvent2d::Started {
            a: solid_a,
            b: solid_b
        }]
    );
    let forces = world.resource::<Messages<ContactForceEvent2d>>();
    assert!(MessageCursor::default().read(forces).any(|force| {
        (force.a, force.b) == (solid_a, solid_b)
            && force.total_force_magnitude > 0.0
            && force.max_force_magnitude > 0.0
            && force.total_force.dot(up) > 0.0
            && force.max_force_direction.dot(up) > 0.99
    }));
    assert!(
        MessageCursor::default()
            .read(forces)
            .all(|force| (force.a, force.b) != (sensor_a, sensor_b))
    );

    app.update_with_delta(step / 2).unwrap();
    assert_eq!(app.world().resource::<Messages<ContactEvent2d>>().len(), 1);
    assert_eq!(app.world().resource::<Messages<SensorEvent2d>>().len(), 1);
    app.world_mut().unwrap().despawn(sensor);
    app.update_with_delta(step / 2).unwrap();
    let world = app.world();
    assert!(
        world
            .resource::<PhysicsWorld2d>()
            .contacts_with(actor)
            .is_empty()
    );
    assert_eq!(
        sensors
            .read(world.resource::<Messages<SensorEvent2d>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent2d::Exited {
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert_eq!(
        collisions
            .read(world.resource::<Messages<CollisionEvent2d>>())
            .count(),
        0
    );
    assert_eq!(
        contacts
            .read(world.resource::<Messages<ContactEvent2d>>())
            .count(),
        0
    );

    app.step_fixed(step).unwrap();
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ContactEvent2d>>())
            .all(|event| !event.started)
    );
}

#[test]
fn sensor_overlap_publishes_only_sensor_edges() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let sensor = world.spawn((Sensor2d, Collider2d::circle(0.5))).id();
    let actor = world
        .spawn((RigidBody2d::KinematicPosition, Collider2d::circle(0.5)))
        .id();
    let (a, b) = pair(sensor, actor);
    for expected in [
        SensorEvent2d::Entered { a, b },
        SensorEvent2d::Exited { a, b },
    ] {
        if matches!(expected, SensorEvent2d::Exited { .. }) {
            app.world_mut()
                .unwrap()
                .entity_mut(actor)
                .insert((Transform::from_xy(5.0, 0.0), nara_physics2d::Teleport2d));
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let events = world.resource::<Messages<SensorEvent2d>>();
        let actual: Vec<_> = MessageCursor::default().read(events).copied().collect();
        assert_eq!(actual, [expected]);
        assert_eq!(actual[0].other(actor), Some(sensor));
        assert_eq!(actual[0].other(sensor), Some(actor));
        assert_eq!(actual[0].other(Entity::PLACEHOLDER), None);
        assert!(world.resource::<Messages<CollisionEvent2d>>().is_empty());
        assert!(world.resource::<Messages<ContactEvent2d>>().is_empty());
        assert!(world.resource::<Messages<ContactForceEvent2d>>().is_empty());
    }
}

#[test]
fn falling_speed_scales_solved_impulse() {
    use nara_physics2d::{ImpactEvent2d, Velocity2d};
    let strike = |speed| {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let floor = world
            .spawn((
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
                Transform::from_xy(0.0, -0.5),
            ))
            .id();
        let ball = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.5 },
                Transform::from_xy(0.0, 0.5),
                Velocity2d {
                    linear: Vec2::NEG_Y * speed + Vec2::X,
                    ..Default::default()
                },
            ))
            .id();
        app.step_fixed(Duration::from_millis(10)).unwrap();
        let events = app.world().resource::<Messages<ImpactEvent2d>>();
        let event = *MessageCursor::default().read(events).next().unwrap();
        assert_eq!((event.a, event.b), pair(floor, ball));
        assert!(
            event.normal.dot(if event.a == floor {
                Vec2::Y
            } else {
                Vec2::NEG_Y
            }) > 0.999
        );
        assert!(event.point.y.abs() < 0.05);
        assert_eq!(event.total_normal_impulse, event.max_normal_impulse);
        assert!(event.total_tangent_impulse > 0.0);
        event.total_normal_impulse
    };
    let slow = strike(2.0);
    let fast = strike(6.0);
    assert!(
        slow > 0.0 && (2.6..3.2).contains(&(fast / slow)),
        "{slow}, {fast}"
    );
}

#[test]
fn persistent_witnesses_and_solved_loads_replay_then_clear_on_separation() {
    use nara_physics2d::{ImpactEvent2d, Velocity2d};
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xy(0.0, 0.5),
            Velocity2d::default(),
        ))
        .id();
    let step = Duration::from_millis(10);
    for _ in 0..30 {
        app.step_fixed(step).unwrap();
    }
    let world = app.world_mut().unwrap();
    let pose = *world.get::<Transform>(ball).unwrap();
    let velocity = *world.get::<Velocity2d>(ball).unwrap();
    world.resource_mut::<Messages<ImpactEvent2d>>().clear();
    let physics = world.resource::<PhysicsWorld2d>();
    let checkpoint = physics.capture_checkpoint();
    let before = physics.contact_manifolds(ball, floor);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].contact_count(), 1);
    let normal = if before[0].a == floor {
        Vec2::Y
    } else {
        Vec2::NEG_Y
    };
    let run = |app: &mut App| {
        (0..6)
            .map(|_| {
                app.step_fixed(step).unwrap();
                let world = app.world_mut().unwrap();
                let physics = world.resource::<PhysicsWorld2d>();
                let patches = physics.contact_manifolds(floor, ball);
                assert_eq!(patches, physics.contact_manifolds(ball, floor));
                let patch = &patches[0];
                assert!(patch.normal.abs_diff_eq(normal, 1e-5));
                let p = patch.points[0];
                assert!(
                    p.distance.abs() < 0.01
                        && p.world_a.abs_diff_eq(before[0].points[0].world_a, 0.001)
                );
                assert!(
                    (p.local_a.y.abs() - 0.5).abs() < 0.001
                        && (p.local_b.y.abs() - 0.5).abs() < 0.001
                );
                let impulses: Vec<_> = world
                    .resource_mut::<Messages<ImpactEvent2d>>()
                    .drain()
                    .collect();
                assert!(!impulses.is_empty());
                (patches, impulses)
            })
            .collect::<Vec<_>>()
    };
    let expected = run(&mut app);
    let world = app.world_mut().unwrap();
    world.entity_mut(ball).insert((pose, velocity));
    world
        .resource_mut::<PhysicsWorld2d>()
        .restore_checkpoint(&checkpoint);
    assert_eq!(
        world
            .resource::<PhysicsWorld2d>()
            .contact_manifolds(floor, ball),
        before
    );
    assert_eq!(run(&mut app), expected);
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity2d>(ball)
        .unwrap()
        .linear = Vec2::Y * 5.0;
    for _ in 0..3 {
        app.step_fixed(step).unwrap();
    }
    assert!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .contact_manifolds(floor, ball)
            .is_empty()
    );
}

#[test]
fn resting_box_reports_multiple_witnesses_and_distinct_peak_impulse() {
    use nara_physics2d::ImpactEvent2d;
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(2.0),
            },
            Transform::from_translation((Vec2::NEG_Y * 2.0).extend(0.0)),
        ))
        .id();
    let box_entity = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Box {
                half_extents: Vec2::splat(0.5),
            },
            Transform::from_translation((Vec2::Y * 0.5).extend(0.0)),
        ))
        .id();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let world = app.world();
    let patches = world
        .resource::<PhysicsWorld2d>()
        .contact_manifolds(box_entity, floor);
    assert!(patches.iter().map(|m| m.contact_count()).sum::<usize>() >= 2);
    let mut cursor = MessageCursor::default();
    let impact = cursor
        .read(world.resource::<Messages<ImpactEvent2d>>())
        .next()
        .unwrap();
    assert!(
        impact.total_normal_impulse > impact.max_normal_impulse && impact.max_normal_impulse > 0.0
    );
    assert!(impact.total_tangent_impulse.is_finite());
}
