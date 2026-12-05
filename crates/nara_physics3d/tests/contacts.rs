use std::time::Duration;

use bevy_ecs::{
    message::MessageCursor,
    prelude::{Entity, Messages},
};
use nara_app::{App, FixedTime};
use nara_core::Vec3;
use nara_physics3d::SensorEvent;
use nara_physics3d::{
    Collider3d, CollisionEvent, ContactEvent3d, ContactForceEvent3d, Physics3dPlugin,
    PhysicsWorld3d, RigidBody3d, Sensor3d,
};
use nara_scene::spatial::Transform3d;

fn pair(a: Entity, b: Entity) -> (Entity, Entity) {
    (a.min(b), a.max(b))
}

#[test]
fn publishes_touch_geometry_forces_and_sensor_lifetimes() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let step = Duration::from_millis(10);
    app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(5.0, 0.5, 5.0),
            },
            Transform3d::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(0.0, 0.45, 0.0),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor3d,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(10.0, 0.0, 0.0),
        ))
        .id();
    let actor = world
        .spawn((
            RigidBody3d::Kinematic,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(10.25, 0.0, 0.0),
        ))
        .id();
    let (solid_a, solid_b) = pair(floor, ball);
    let (sensor_a, sensor_b) = pair(sensor, actor);

    app.update_with_delta(step * 3).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld3d>();
    let ongoing = physics.contacts_with(ball);
    assert_eq!(ongoing.len(), 1);
    assert_eq!((ongoing[0].a, ongoing[0].b), (solid_a, solid_b));
    assert!(physics.contacts_with(actor)[0].is_sensor);

    let mut contacts = MessageCursor::default();
    let events: Vec<_> = contacts
        .read(world.resource::<Messages<ContactEvent3d>>())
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
        Vec3::Y
    } else {
        Vec3::NEG_Y
    };
    assert!(start.normal.abs_diff_eq(up, 1.0e-4), "{start:?}");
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
        [SensorEvent::Entered(sensor_a, sensor_b)]
    );
    assert!(
        collisions
            .read(world.resource::<Messages<CollisionEvent>>())
            .any(|event| *event == CollisionEvent::Started(sensor_a, sensor_b))
    );
    let forces = world.resource::<Messages<ContactForceEvent3d>>();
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
    assert!(app.world().resource::<Messages<ContactEvent3d>>().len() >= 2);
    app.world_mut().unwrap().despawn(sensor);
    app.update_with_delta(step / 2).unwrap();
    let world = app.world();
    assert!(
        world
            .resource::<PhysicsWorld3d>()
            .contacts_with(actor)
            .is_empty()
    );
    assert_eq!(
        sensors
            .read(world.resource::<Messages<SensorEvent>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent::Exited(sensor_a, sensor_b)]
    );
    assert!(
        collisions
            .read(world.resource::<Messages<CollisionEvent>>())
            .any(|event| *event == CollisionEvent::Stopped(sensor_a, sensor_b))
    );
    let exited = contacts
        .read(world.resource::<Messages<ContactEvent3d>>())
        .find(|event| (event.a, event.b) == (sensor_a, sensor_b))
        .unwrap();
    assert!(!exited.started && exited.is_sensor);
    assert_eq!(exited.point, entered.point);
    assert_eq!(exited.normal, entered.normal);

    app.step_fixed(step).unwrap();
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ContactEvent3d>>())
            .all(|event| !event.started)
    );
}
