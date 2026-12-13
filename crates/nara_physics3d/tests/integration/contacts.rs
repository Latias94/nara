use std::time::Duration;

use bevy_ecs::{
    message::MessageCursor,
    prelude::{Entity, Messages},
};
use nara_app::{App, FixedTime};
use nara_core::Vec3;
use nara_physics3d::SensorEvent3d;
use nara_physics3d::{
    Collider3d, CollisionEvent3d, ContactEvent3d, ContactForceEvent3d, Physics3dPlugin,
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
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(10.25, 0.0, 0.0),
        ))
        .id();
    let (solid_a, solid_b) = pair(floor, ball);
    let (sensor_a, sensor_b) = pair(sensor, actor);

    app.update_with_delta(step).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld3d>();
    let ongoing = physics.contacts_with(ball);
    assert_eq!(ongoing.len(), 1);
    assert_eq!((ongoing[0].a, ongoing[0].b), (solid_a, solid_b));
    let overlaps = physics.contacts_with(actor);
    assert_eq!(overlaps.len(), 1);
    assert!(overlaps[0].is_sensor && overlaps[0].penetration > 0.0);
    assert_eq!((overlaps[0].a, overlaps[0].b), (sensor_a, sensor_b));

    let mut contacts = MessageCursor::default();
    let events: Vec<_> = contacts
        .read(world.resource::<Messages<ContactEvent3d>>())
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
        Vec3::Y
    } else {
        Vec3::NEG_Y
    };
    assert!(start.normal.abs_diff_eq(up, 1.0e-4), "{start:?}");

    let mut sensors = MessageCursor::default();
    let mut collisions = MessageCursor::default();
    assert_eq!(
        sensors
            .read(world.resource::<Messages<SensorEvent3d>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent3d::Entered {
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert_eq!(
        collisions
            .read(world.resource::<Messages<CollisionEvent3d>>())
            .copied()
            .collect::<Vec<_>>(),
        [CollisionEvent3d::Started {
            a: solid_a,
            b: solid_b
        }]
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
    assert_eq!(app.world().resource::<Messages<ContactEvent3d>>().len(), 1);
    assert_eq!(app.world().resource::<Messages<SensorEvent3d>>().len(), 1);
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
            .read(world.resource::<Messages<SensorEvent3d>>())
            .copied()
            .collect::<Vec<_>>(),
        [SensorEvent3d::Exited {
            a: sensor_a,
            b: sensor_b
        }]
    );
    assert_eq!(
        collisions
            .read(world.resource::<Messages<CollisionEvent3d>>())
            .count(),
        0
    );
    assert_eq!(
        contacts
            .read(world.resource::<Messages<ContactEvent3d>>())
            .count(),
        0
    );

    app.step_fixed(step).unwrap();
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ContactEvent3d>>())
            .all(|event| !event.started)
    );
}

#[test]
fn repeated_rebases_keep_sleep_velocity_and_contact_without_edge_events() {
    use nara_physics3d::{
        GravityScale3d, Joint3d, JointKind3d, PhysicsInterpolation, Sleeping3d, Velocity3d,
    };
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d, spatial::Spatial3dPlugin};

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut app = App::new();
    app.add_plugins((Spatial3dPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let start = 50_000.0;
    let anchor = world.spawn(FloatingOrigin3d).id();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            Transform3d::from_xyz(start, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(start, 0.5, 0.0),
            Sleeping3d::default(),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor3d,
            Collider3d::Sphere { radius: 1.0 },
            Transform3d::from_xyz(start, 5.0, 0.0),
        ))
        .id();
    let sensed = world
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(start, 5.0, 0.25),
        ))
        .id();
    let velocity = Velocity3d {
        linear: Vec3::Z * 4.0,
        angular: Vec3::X * 2.0,
    };
    let moving = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.25 },
            Transform3d::from_xyz(start, 8.0, 0.0),
            GravityScale3d(0.0),
            velocity,
            PhysicsInterpolation::Interpolate,
        ))
        .id();
    let pivot = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(start, 12.0, 0.0),
        ))
        .id();
    let tethered = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform3d::from_xyz(start, 12.0, 0.0),
            GravityScale3d(0.0),
            Sleeping3d::default(),
        ))
        .id();
    world.spawn(Joint3d::new(pivot, tethered, JointKind3d::Fixed));
    for _ in 0..120 {
        app.step_fixed(step).unwrap();
    }
    assert!(app.world().get::<Sleeping3d>(ball).unwrap().sleeping);
    assert!(app.world().get::<Sleeping3d>(tethered).unwrap().sleeping);
    let mut contacts = app
        .world()
        .resource::<Messages<ContactEvent3d>>()
        .get_cursor_current();
    let mut sensors = app
        .world()
        .resource::<Messages<SensorEvent3d>>()
        .get_cursor_current();
    let mut collisions = app
        .world()
        .resource::<Messages<CollisionEvent3d>>()
        .get_cursor_current();
    for delta in [10_000.0, 15_000.0, 25_000.0] {
        let previous = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(moving)
            .unwrap();
        let previous_velocity = *app.world().get::<Velocity3d>(moving).unwrap();
        assert_eq!(previous_velocity.linear, velocity.linear);
        assert!(
            (previous_velocity.angular - velocity.angular).length() < 1e-3,
            "unexpected pre-rebase angular drift: {previous_velocity:?}"
        );
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(anchor)
            .unwrap()
            .translation
            .x = delta;
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let physics = world.resource::<PhysicsWorld3d>();
        let pose = physics.body_pose(moving).unwrap();
        assert_eq!(pose.translation, previous.translation - Vec3::X * delta);
        assert_eq!(pose.rotation, previous.rotation);
        assert_eq!(world.get::<Velocity3d>(moving), Some(&previous_velocity));
        assert_eq!(physics.contacts_with(ball).len(), 1);
        assert_eq!(physics.contacts_with(sensed).len(), 1);
        assert!(physics.contacts_with(sensed)[0].is_sensor);
        assert!(physics.contacts_with(tethered).is_empty());
        assert_eq!(physics.body_pose(tethered), physics.body_pose(pivot));
        let offset = world.resource::<WorldOriginOffset3d>();
        assert_eq!(
            offset.local_to_world_f64(physics.body_pose(floor).unwrap().translation),
            [50_000.0, -0.5, 0.0]
        );
        assert!(
            physics.contacts_with(ball)[0].point.x.abs()
                <= (50_000.0 - offset.accumulated_offset[0]) as f32 + 0.01
        );
        app.step_fixed(step).unwrap();
        let world = app.world();
        assert!(world.get::<Sleeping3d>(ball).unwrap().sleeping);
        assert!(world.get::<Sleeping3d>(tethered).unwrap().sleeping);
        let stepped_velocity = *world.get::<Velocity3d>(moving).unwrap();
        assert_eq!(stepped_velocity.linear, previous_velocity.linear);
        assert!(
            (stepped_velocity.angular - previous_velocity.angular).length() < 1e-4,
            "unexpected post-rebase angular jump: {stepped_velocity:?} vs {previous_velocity:?}"
        );
        let physics = world.resource::<PhysicsWorld3d>();
        assert_eq!(physics.contacts_with(ball).len(), 1);
        assert_eq!(physics.contacts_with(sensed).len(), 1);
        assert_eq!(
            contacts
                .read(world.resource::<Messages<ContactEvent3d>>())
                .count(),
            0
        );
        assert_eq!(
            sensors
                .read(world.resource::<Messages<SensorEvent3d>>())
                .count(),
            0
        );
        assert_eq!(
            collisions
                .read(world.resource::<Messages<CollisionEvent3d>>())
                .count(),
            0
        );
        assert!(
            physics.contacts_with(sensed)[0].a == sensor
                || physics.contacts_with(sensed)[0].b == sensor
        );
    }
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
}

#[test]
fn sensor_overlap_publishes_only_sensor_edges() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let sensor = world
        .spawn((Sensor3d, Collider3d::Sphere { radius: 0.5 }))
        .id();
    let actor = world
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
        ))
        .id();
    let (a, b) = pair(sensor, actor);
    for expected in [
        SensorEvent3d::Entered { a, b },
        SensorEvent3d::Exited { a, b },
    ] {
        if matches!(expected, SensorEvent3d::Exited { .. }) {
            app.world_mut().unwrap().entity_mut(actor).insert((
                Transform3d::from_xyz(5.0, 0.0, 0.0),
                nara_physics3d::Teleport3d,
            ));
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let events = world.resource::<Messages<SensorEvent3d>>();
        let actual: Vec<_> = MessageCursor::default().read(events).copied().collect();
        assert_eq!(actual, [expected]);
        assert_eq!(actual[0].other(actor), Some(sensor));
        assert_eq!(actual[0].other(sensor), Some(actor));
        assert_eq!(actual[0].other(Entity::PLACEHOLDER), None);
        assert!(world.resource::<Messages<CollisionEvent3d>>().is_empty());
        assert!(world.resource::<Messages<ContactEvent3d>>().is_empty());
        assert!(world.resource::<Messages<ContactForceEvent3d>>().is_empty());
    }
}
