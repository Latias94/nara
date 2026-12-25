use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec3;
use nara_ecs::{Entity, MessageCursor, Messages};
use nara_physics3d::SensorEvent3d;
use nara_physics3d::{
    Collider3d, CollisionEvent3d, ContactEvent3d, ContactForceEvent3d, Physics3dPlugin,
    PhysicsWorld3d, RigidBody3d, Sensor3d,
};
use nara_scene::spatial::Transform;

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
            Transform::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(0.0, 0.45, 0.0),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor3d,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(10.0, 0.0, 0.0),
        ))
        .id();
    let actor = world
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(10.25, 0.0, 0.0),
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
    assert!(physics.contact_manifolds(actor, sensor).is_empty());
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
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d, spatial::SpatialPlugin};

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let start = 50_000.0;
    let anchor = world.spawn(FloatingOrigin3d).id();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            Transform::from_xyz(start, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(start, 0.5, 0.0),
            Sleeping3d::default(),
        ))
        .id();
    let sensor = world
        .spawn((
            Sensor3d,
            Collider3d::Sphere { radius: 1.0 },
            Transform::from_xyz(start, 5.0, 0.0),
        ))
        .id();
    let sensed = world
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(start, 5.0, 0.25),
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
            Transform::from_xyz(start, 8.0, 0.0),
            GravityScale3d(0.0),
            velocity,
            PhysicsInterpolation::Interpolate,
        ))
        .id();
    let pivot = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(start, 12.0, 0.0),
        ))
        .id();
    let tethered = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(start, 12.0, 0.0),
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
            .get_mut::<Transform>(anchor)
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
                Transform::from_xyz(5.0, 0.0, 0.0),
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

#[test]
fn falling_speed_scales_solved_impulse() {
    use nara_physics3d::{ImpactEvent3d, Velocity3d};
    let strike = |speed| {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld3d>()
            .enable_per_contact_friction();
        let floor = world
            .spawn((
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Transform::from_xyz(0.0, -0.5, 0.0),
            ))
            .id();
        let ball = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                Transform::from_xyz(0.0, 0.5, 0.0),
                Velocity3d {
                    linear: Vec3::NEG_Y * speed + Vec3::X,
                    ..Default::default()
                },
            ))
            .id();
        app.step_fixed(Duration::from_millis(10)).unwrap();
        let events = app.world().resource::<Messages<ImpactEvent3d>>();
        let event = *MessageCursor::default().read(events).next().unwrap();
        assert_eq!((event.a, event.b), pair(floor, ball));
        assert!(
            event.normal.dot(if event.a == floor {
                Vec3::Y
            } else {
                Vec3::NEG_Y
            }) > 0.999
        );
        assert!(event.point.y.abs() < 0.05);
        assert_eq!(event.total_normal_impulse, event.max_normal_impulse);
        if app.world().resource::<PhysicsWorld3d>().backend()
            == nara_physics3d::PhysicsBackend::Baryx
        {
            assert!(!event.tangent_impulse_is_accumulated);
        } else {
            assert!(event.tangent_impulse_is_accumulated && event.total_tangent_impulse > 0.0);
        }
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
    use nara_physics3d::{ImpactEvent3d, Velocity3d};
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(0.0, 0.5, 0.0),
            Velocity3d::default(),
        ))
        .id();
    let step = Duration::from_millis(10);
    for _ in 0..30 {
        app.step_fixed(step).unwrap();
    }
    let world = app.world_mut().unwrap();
    let pose = *world.get::<Transform>(ball).unwrap();
    let velocity = *world.get::<Velocity3d>(ball).unwrap();
    world.resource_mut::<Messages<ImpactEvent3d>>().clear();
    let physics = world.resource::<PhysicsWorld3d>();
    let checkpoint = physics.capture_checkpoint();
    let before = physics.contact_manifolds(ball, floor);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].contact_count(), 1);
    let normal = if before[0].a == floor {
        Vec3::Y
    } else {
        Vec3::NEG_Y
    };
    let run = |app: &mut App| {
        (0..6)
            .map(|_| {
                app.step_fixed(step).unwrap();
                let world = app.world_mut().unwrap();
                let physics = world.resource::<PhysicsWorld3d>();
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
                    .resource_mut::<Messages<ImpactEvent3d>>()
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
        .resource_mut::<PhysicsWorld3d>()
        .restore_checkpoint(&checkpoint);
    assert_eq!(
        world
            .resource::<PhysicsWorld3d>()
            .contact_manifolds(floor, ball),
        before
    );
    assert_eq!(run(&mut app), expected);
    app.world_mut()
        .unwrap()
        .get_mut::<Velocity3d>(ball)
        .unwrap()
        .linear = Vec3::Y * 5.0;
    for _ in 0..3 {
        app.step_fixed(step).unwrap();
    }
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .contact_manifolds(floor, ball)
            .is_empty()
    );
}

#[test]
fn resting_box_reports_multiple_witnesses_and_distinct_peak_impulse() {
    use nara_physics3d::ImpactEvent3d;
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::splat(2.0),
            },
            Transform::from_translation(Vec3::NEG_Y * 2.0),
        ))
        .id();
    let box_entity = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Transform::from_translation(Vec3::Y * 0.5),
        ))
        .id();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let world = app.world();
    let patches = world
        .resource::<PhysicsWorld3d>()
        .contact_manifolds(box_entity, floor);
    assert!(patches.iter().map(|m| m.contact_count()).sum::<usize>() >= 2);
    let mut cursor = MessageCursor::default();
    let impact = cursor
        .read(world.resource::<Messages<ImpactEvent3d>>())
        .next()
        .unwrap();
    assert!(
        impact.total_normal_impulse > impact.max_normal_impulse && impact.max_normal_impulse > 0.0
    );
    assert!(impact.total_tangent_impulse.is_finite());
    assert!(!impact.tangent_impulse_is_accumulated);
}
