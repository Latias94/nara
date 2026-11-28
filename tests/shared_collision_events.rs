#![cfg(all(feature = "physics-2d", feature = "physics-3d"))]

use std::time::Duration;

use nara::{ecs::bevy_ecs::message::Messages, physics2d::Sensor2d, prelude::*};

#[test]
fn both_dimensions_deliver_contacts_to_the_same_fixed_message_queue() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    let world = app.world_mut().unwrap();
    let plane_sensor = world
        .spawn((
            Transform2d::default(),
            Collider2d::Box {
                half_extents: Vec2::ONE,
            },
            Sensor2d,
        ))
        .id();
    let plane_body = world
        .spawn((
            Transform2d::default(),
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
        ))
        .id();
    let space_sensor = world
        .spawn((
            Transform3d::default(),
            Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            },
            Sensor3d,
        ))
        .id();
    let space_body = world
        .spawn((
            Transform3d::default(),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
        ))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();

    let messages = app.world().resource::<Messages<CollisionEvent>>();
    let mut cursor = messages.get_cursor();
    let observed: Vec<_> = cursor.read(messages).copied().collect();
    let started = |a: Entity, b: Entity| CollisionEvent::Started(a.min(b), a.max(b));
    assert_eq!(
        observed,
        [
            started(plane_sensor, plane_body),
            started(space_sensor, space_body)
        ]
    );
}
