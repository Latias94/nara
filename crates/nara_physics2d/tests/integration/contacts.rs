use nara_physics::PhysicsDimension;

use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_ecs::{Entity, Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::SensorEvent;
use nara_physics2d::{
    Collider2d, CollisionEvent, ContactEvent, ContactForceEvent, Physics2dPlugin, PhysicsWorld2d,
    RigidBody2d, Sensor2d,
};
use nara_scene::spatial::Transform2d;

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
            Transform2d::from_xy(0.0, -0.5),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform2d::from_xy(0.0, 0.45),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor2d,
            Collider2d::Circle { radius: 0.5 },
            Transform2d::from_xy(10.0, 0.0),
        ))
        .id();
    let actor = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Circle { radius: 0.5 },
            Transform2d::from_xy(10.25, 0.0),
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
    assert!(physics.contacts_with(actor)[0].is_sensor);

    let mut contacts = MessageCursor::default();
    let events: Vec<_> = contacts
        .read(world.resource::<Messages<ContactEvent>>())
        .copied()
        .collect();
    let start = events
        .iter()
        .find(|event| (event.a, event.b) == (solid_a, solid_b))
        .unwrap();
    assert!(start.started && !start.is_sensor);
    assert!((start.penetration - 0.05).abs() < 0.01, "{start:?}");
    assert!(start.point.y.abs() < 0.05, "{start:?}");
    let up = if solid_a == floor {
        Vec2::Y
    } else {
        Vec2::NEG_Y
    };
    assert!(start.normal.truncate().abs_diff_eq(up, 1.0e-4), "{start:?}");
    let entered = events
        .iter()
        .find(|event| (event.a, event.b) == (sensor_a, sensor_b))
        .unwrap();
    assert!(entered.started && entered.is_sensor && entered.penetration > 0.0);

    let mut sensors = MessageCursor::default();
    let mut collisions = MessageCursor::default();
    assert_eq!(
        sensors
            .read(world.resource::<Messages<SensorEvent>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent::Entered {
            dimension: PhysicsDimension::TwoD,
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert!(
        collisions
            .read(world.resource::<Messages<CollisionEvent>>())
            .any(|event| *event
                == CollisionEvent::Started {
                    dimension: PhysicsDimension::TwoD,
                    a: sensor_a,
                    b: sensor_b
                })
    );
    let forces = world.resource::<Messages<ContactForceEvent>>();
    assert!(MessageCursor::default().read(forces).any(|force| {
        (force.a, force.b) == (solid_a, solid_b)
            && force.total_force_magnitude > 0.0
            && force.max_force_magnitude > 0.0
            && force.total_force.truncate().dot(up) > 0.0
            && force.max_force_direction.truncate().dot(up) > 0.99
    }));
    assert!(
        MessageCursor::default()
            .read(forces)
            .all(|force| (force.a, force.b) != (sensor_a, sensor_b))
    );

    app.update_with_delta(step / 2).unwrap();
    assert!(app.world().resource::<Messages<ContactEvent>>().len() >= 2);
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
            .read(world.resource::<Messages<SensorEvent>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent::Exited {
            dimension: PhysicsDimension::TwoD,
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert!(
        collisions
            .read(world.resource::<Messages<CollisionEvent>>())
            .any(|event| *event
                == CollisionEvent::Stopped {
                    dimension: PhysicsDimension::TwoD,
                    a: sensor_a,
                    b: sensor_b
                })
    );
    let exited = contacts
        .read(world.resource::<Messages<ContactEvent>>())
        .find(|event| (event.a, event.b) == (sensor_a, sensor_b))
        .unwrap();
    assert!(!exited.started && exited.is_sensor);
    assert_eq!(exited.point, entered.point);
    assert_eq!(exited.normal, entered.normal);

    app.step_fixed(step).unwrap();
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ContactEvent>>())
            .all(|event| !event.started)
    );
}
