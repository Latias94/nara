use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, CoreStage, FixedTime};
use nara_core::{Vec2, Vec3};
use nara_ecs::{
    Commands, Entity, IntoScheduleConfigs, MessageReader, Messages, Query, Res, ResMut, Resource,
    bevy_ecs::message::MessageCursor,
};
use nara_physics2d::{
    Ccd2d, Collider2d, CollisionEvent2d, CollisionGroups2d, Damping2d, ExternalForce2d,
    ExternalImpulse2d, GravityScale2d, Joint2d, JointKind2d, LockedAxes2d, Physics2dPlugin,
    Physics2dSet, PhysicsError2d, PhysicsMaterial, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d, RigidBody2d, Sensor2d, SensorEvent2d, Teleport2d, TopDownCharacter, Velocity2d,
};
use nara_reflect::{ComponentValue, Schema};
use nara_scene::components::RigidBody3d;
use nara_scene::spatial::{ChildOf, GlobalTransform, Transform};

const CIRCLE: Collider2d = Collider2d::Circle { radius: 0.25 };
const UNIT_BOX: Collider2d = Collider2d::Box {
    half_extents: Vec2::splat(0.5),
};
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;

#[derive(Resource, Default)]
struct CollisionLog(Vec<CollisionEvent2d>);

#[derive(Resource, Default)]
struct SensorLog(Vec<SensorEvent2d>);

fn collect_events(
    mut events: MessageReader<CollisionEvent2d>,
    mut log: ResMut<CollisionLog>,
    mut sensors: MessageReader<SensorEvent2d>,
    mut sensor_log: ResMut<SensorLog>,
) {
    log.0.extend(events.read().copied());
    sensor_log.0.extend(sensors.read().copied());
}

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.init_resource::<CollisionLog>()
        .unwrap()
        .init_resource::<SensorLog>()
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        collect_events.after(Physics2dSet::Step),
    )
    .unwrap();
    app
}

fn pair(first: Entity, second: Entity) -> (Entity, Entity) {
    (first.min(second), first.max(second))
}

#[test]
fn reflected_parent_axes_determine_collider_orientation() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform {
            scale: Vec3::new(-2.0, 1.0, 1.0),
            ..Transform::from_xy(10.0, 4.0)
        })
        .id();
    let local = Transform {
        scale: Vec3::new(-1.0, 1.5, 1.0),
        ..Transform::from_xy(2.0, 3.0).with_rotation_z(FRAC_PI_2 * 0.5)
    };
    let collider = world.spawn((CIRCLE, ChildOf(parent), local)).id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let (origin, x, _, determinant) = world
        .get::<GlobalTransform>(collider)
        .unwrap()
        .affine_2d_axes();
    let committed = world
        .resource::<PhysicsWorld2d>()
        .body_pose(collider)
        .unwrap();
    assert_eq!(committed.translation, origin);
    assert!(determinant > 0.0);
    assert!(Vec2::from_angle(committed.rotation).abs_diff_eq(-x.normalize(), 1e-6));

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(parent)
        .unwrap()
        .scale = Vec3::Z;
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.body_error(collider),
        Some(PhysicsError2d::InvalidPose)
    );
    assert!(physics.body_pose(collider).is_none());
}

#[test]
fn a_three_dimensional_body_excludes_dynamic_and_motor_pose_writers() {
    use nara_physics2d::{CharacterMotor2d, CharacterState2d};

    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let dynamic = world
        .spawn((CIRCLE, RigidBody2d::Dynamic, RigidBody3d::Dynamic))
        .id();
    let motor_pose = Transform::from_xyz(4.0, 3.0, 5.0);
    let motor = world
        .spawn((
            CIRCLE,
            CharacterMotor2d {
                velocity: Vec2::X,
                ..Default::default()
            },
            RigidBody3d::KinematicPosition,
            motor_pose,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    for entity in [dynamic, motor] {
        assert_eq!(
            physics.body_error(entity),
            Some(PhysicsError2d::ConflictingPoseWriters)
        );
        assert!(physics.body_pose(entity).is_none());
    }
    assert_eq!(*world.get::<Transform>(motor).unwrap(), motor_pose);
    assert_eq!(
        world.get::<CharacterState2d>(motor).unwrap().movement,
        Some(Err(PhysicsError2d::ConflictingPoseWriters))
    );

    app.world_mut()
        .unwrap()
        .entity_mut(motor)
        .remove::<RigidBody3d>();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let transform = world.get::<Transform>(motor).unwrap();
    let physics = world.resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(motor), None);
    assert_eq!(
        physics.body_pose(motor).unwrap().translation,
        transform.xy()
    );
    assert!(transform.translation.x > motor_pose.translation.x);
    assert_eq!(transform.translation.z, motor_pose.translation.z);
}

#[test]
fn dynamics_use_the_fixed_delta_and_resolve_contacts_before_writing_back() {
    let mut app = physics_app();
    let floor = app
        .world_mut()
        .unwrap()
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(10.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform {
                scale: Vec2::new(2.0, 3.0).extend(1.0),
                ..Transform::from_xyz(0.0, 3.0, 17.0)
            },
        ))
        .id();

    app.step_fixed(Duration::from_millis(100)).unwrap();
    let initial_fall = app.world().get::<Transform>(ball).unwrap().translation.y;
    assert!((2.92..2.96).contains(&initial_fall), "{initial_fall}");
    {
        let mut transform = app.world_mut().unwrap().get_mut::<Transform>(ball).unwrap();
        transform.set_xy(Vec2::new(100.0, 100.0));
        transform.rotation = nara_core::Quat::from_rotation_z(1.0);
    }
    for _ in 0..120 {
        app.step_fixed(STEP).unwrap();
    }
    let transform = app.world().get::<Transform>(ball).unwrap();
    assert!(transform.translation.x.abs() < 0.001);
    assert!(
        (transform.translation.y - 0.5).abs() < 0.02,
        "{transform:?}"
    );
    assert!(transform.z_angle().abs() < 0.001);
    assert_eq!(transform.scale, Vec2::new(2.0, 3.0).extend(1.0));
    assert_eq!(transform.translation.z, 17.0);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(ball)
            .unwrap()
            .translation(),
        transform.translation
    );
    let (first, second) = pair(floor, ball);
    assert_eq!(
        app.world().resource::<CollisionLog>().0,
        [CollisionEvent2d::Started {
            a: first,
            b: second
        }]
    );

    app.world_mut()
        .unwrap()
        .entity_mut(ball)
        .insert((Transform::from_xy(0.0, 3.0), Teleport2d));
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Transform>(ball).unwrap().translation.y > 2.9);
    assert!(app.world().get::<Teleport2d>(ball).is_none());
    assert_eq!(
        app.world().resource::<CollisionLog>().0,
        [
            CollisionEvent2d::Started {
                a: first,
                b: second
            },
            CollisionEvent2d::Stopped {
                a: first,
                b: second
            }
        ],
    );
}

#[test]
fn kinematic_targets_follow_the_propagated_parent_and_receive_sensor_events() {
    let mut app = physics_app();
    let parent = app
        .world_mut()
        .unwrap()
        .spawn(Transform::from_xy(4.0, 0.0))
        .id();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::KinematicPosition,
            CIRCLE,
            Transform::from_xy(1.0, 0.0),
            ChildOf(parent),
        ))
        .id();
    let sensor = app
        .world_mut()
        .unwrap()
        .spawn((CIRCLE, Sensor2d, Transform::from_xy(4.0, 1.0)))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>, mut transforms: Query<&mut Transform>| {
            if time.tick() == 2 {
                transforms.get_mut(parent).unwrap().rotation =
                    nara_core::Quat::from_rotation_z(FRAC_PI_2);
            }
        })
        .before(Physics2dSet::Step),
    )
    .unwrap();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().resource::<SensorLog>().0.is_empty());

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    let geometry = physics
        .colliders()
        .find(|collider| collider.entity == actor)
        .unwrap();
    assert!((geometry.pose.translation - Vec2::new(4.0, 1.0)).length() < 0.001);
    assert!((geometry.pose.rotation - FRAC_PI_2).abs() < 0.001);
    assert_eq!(world.get::<Transform>(actor).unwrap().xy(), Vec2::X);
    assert_eq!(
        physics
            .overlap_circle(Vec2::new(4.0, 1.0), 0.1, PhysicsQueryFilter2d::default())
            .unwrap(),
        [actor],
    );

    app.step_fixed(STEP).unwrap();
    let (first, second) = pair(actor, sensor);
    assert_eq!(
        app.world().resource::<SensorLog>().0,
        [SensorEvent2d::Entered {
            a: first,
            b: second
        }]
    );
    assert!(app.world_mut().unwrap().despawn(sensor));
    let replacement = app
        .world_mut()
        .unwrap()
        .spawn((CIRCLE, Sensor2d, Transform::from_xy(4.0, 1.0)))
        .id();
    app.step_fixed(STEP).unwrap();
    let events = &app.world().resource::<SensorLog>().0;
    let (replaced_first, replaced_second) = pair(actor, replacement);
    assert_eq!(events.len(), 3);
    assert!(events[1..].contains(&SensorEvent2d::Exited {
        a: first,
        b: second
    }));
    assert!(events[1..].contains(&SensorEvent2d::Entered {
        a: replaced_first,
        b: replaced_second
    }));
}

#[test]
fn velocity_kinematic_schema_v1_drives_root_poses() {
    let mode = ComponentValue::map([(
        "mode",
        ComponentValue::map([("KinematicVelocity", ComponentValue::Null)]),
    )]);
    assert_eq!(RigidBody2d::type_schema().unwrap().version().0, 1);
    let body = RigidBody2d::decode_component((&mode).into()).unwrap();
    assert_eq!(body, RigidBody2d::KinematicVelocity);

    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let velocity = Velocity2d {
        linear: Vec2::X * 5.0,
        angular: 2.0,
    };
    let parent = world.spawn(Transform::default()).id();
    let actor = world.spawn((body, CIRCLE, velocity, ChildOf(parent))).id();
    let step = Duration::from_millis(10);
    app.step_fixed(step).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(actor),
        Some(PhysicsError2d::ParentedVelocityKinematic)
    );

    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<ChildOf>();
    app.step_fixed(step).unwrap();
    let pose = *app.world().get::<Transform>(actor).unwrap();
    assert!(
        pose.xy()
            .abs_diff_eq(velocity.linear * step.as_secs_f32(), 1.0e-5)
    );
    // The solver linearizes rotation over its substeps.
    let angle = velocity.angular * step.as_secs_f32();
    assert!((pose.z_angle() - angle).abs() < 1.0e-5, "{pose:?}");
    assert_eq!(app.world().get::<Velocity2d>(actor), Some(&velocity));

    let edited = Transform {
        rotation: nara_core::Quat::from_rotation_z(0.5),
        ..Transform::from_xy(4.0, 3.0)
    };
    app.world_mut().unwrap().entity_mut(actor).insert(edited);
    app.step_fixed(step).unwrap();
    let pose = *app.world().get::<Transform>(actor).unwrap();
    assert!(
        pose.xy()
            .abs_diff_eq(edited.xy() + velocity.linear * step.as_secs_f32(), 1.0e-5)
    );
    assert!(
        (pose.z_angle() - edited.z_angle() - angle).abs() < 1.0e-5,
        "{pose:?}"
    );
    assert_eq!(app.world().get::<Velocity2d>(actor), Some(&velocity));

    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<Velocity2d>();
    app.step_fixed(step).unwrap();
    let stopped = app.world().get::<Transform>(actor).unwrap();
    assert!(stopped.translation.abs_diff_eq(pose.translation, 1.0e-5));
    assert!((stopped.z_angle() - pose.z_angle()).abs() < 1.0e-5);
}

#[test]
fn sensor_readers_observe_every_tick_and_queues_expire_during_catch_up() {
    let mut app = physics_app();
    let timestep = Duration::from_millis(10);
    app.insert_resource(
        FixedTime::new(timestep)
            .unwrap()
            .with_max_steps_per_frame(6)
            .unwrap(),
    )
    .unwrap();
    let sensor = app.world_mut().unwrap().spawn((CIRCLE, Sensor2d)).id();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody2d::KinematicPosition, CIRCLE))
        .id();
    let (first, second) = pair(actor, sensor);
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>, mut commands: Commands| {
            let at_sensor = time.tick() % 2 == 1;
            let position = if at_sensor {
                Vec2::ZERO
            } else {
                Vec2::X * 10.0
            };
            commands.entity(actor).insert((
                Transform::from_translation((position).extend(0.0)),
                Teleport2d,
            ));
        })
        .before(Physics2dSet::Step),
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>, mut events: MessageReader<SensorEvent2d>| {
            let expected = if time.tick() % 2 == 1 {
                SensorEvent2d::Entered {
                    a: first,
                    b: second,
                }
            } else {
                SensorEvent2d::Exited {
                    a: first,
                    b: second,
                }
            };
            let mut observed = events.read().copied();
            assert_eq!(observed.next(), Some(expected));
            assert!(observed.next().is_none());
        })
        .in_set(nara_physics::PhysicsStep::ThreeD),
    )
    .unwrap();

    app.update_with_delta(timestep * 4).unwrap();
    let expected = [
        SensorEvent2d::Entered {
            a: first,
            b: second,
        },
        SensorEvent2d::Exited {
            a: first,
            b: second,
        },
        SensorEvent2d::Entered {
            a: first,
            b: second,
        },
        SensorEvent2d::Exited {
            a: first,
            b: second,
        },
    ];
    let buffered = |app: &App| {
        MessageCursor::default()
            .read(app.world().resource::<Messages<SensorEvent2d>>())
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(buffered(&app), expected[3..]);
    assert_eq!(app.world().resource::<SensorLog>().0, expected);

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(buffered(&app), expected[3..]);
    app.step_fixed(timestep).unwrap();
    assert_eq!(buffered(&app), expected[..1]);
    app.step_fixed(timestep).unwrap();
    assert_eq!(buffered(&app), expected[1..2]);
}

#[test]
fn ccd_can_be_enabled_and_removed_on_a_live_projectile() {
    let mut app = physics_app();
    // Use a heavy locked dynamic thin wall so dynamic-vs-dynamic CCD distinguishes continuous
    // (`Ccd2d`) vs discrete stepping identically across both Rapier and Baryx.
    app.world_mut().unwrap().spawn((
        RigidBody2d::Dynamic,
        GravityScale2d(0.0),
        nara_physics2d::MassProperties2d::mass(1_000.0),
        LockedAxes2d {
            lock_translation_x: true,
            lock_translation_y: true,
            lock_rotation: true,
        },
        Collider2d::Box {
            half_extents: Vec2::new(0.025, 2.0),
        },
    ));
    let projectile = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody2d::Dynamic, CIRCLE, GravityScale2d(0.0)))
        .id();
    let speed = Velocity2d {
        linear: Vec2::X * 100.0,
        angular: 0.0,
    };

    for ccd in [false, true, false] {
        let mut entity = app.world_mut().unwrap().entity_mut(projectile);
        entity.insert((Transform::from_xy(-2.0, 0.0), Teleport2d, speed));
        if ccd {
            entity.insert(Ccd2d);
        } else {
            entity.remove::<Ccd2d>();
        }
        app.step_fixed(Duration::from_millis(50)).unwrap();
        let x = app
            .world()
            .get::<Transform>(projectile)
            .unwrap()
            .translation
            .x;
        if ccd {
            assert!((-1.0..-0.2).contains(&x), "ccd={ccd}, x={x}");
        } else {
            assert!(x > 2.0, "ccd={ccd}, x={x}");
        }
    }
}

#[test]
fn kinematic_thin_wall_ccd_prevents_tunneling() {
    let mut app = physics_app();
    app.world_mut().unwrap().spawn((
        RigidBody2d::KinematicPosition,
        Collider2d::Box {
            half_extents: Vec2::new(0.025, 2.0),
        },
    ));
    let projectile = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            CIRCLE,
            GravityScale2d(0.0),
            Ccd2d,
            Transform::from_xy(-2.0, 0.0),
            Velocity2d {
                linear: Vec2::X * 100.0,
                angular: 0.0,
            },
        ))
        .id();
    app.step_fixed(Duration::from_millis(50)).unwrap();
    let x = app
        .world()
        .get::<Transform>(projectile)
        .unwrap()
        .translation
        .x;
    assert!((-1.0..-0.2).contains(&x), "x={x}");
}

#[cfg(not(all(feature = "rapier", feature = "baryx")))]
#[test]
fn unavailable_backend_returns_typed_error_instead_of_panicking() {
    use nara_physics2d::{
        PhysicsBackend, PhysicsError2d,
        stateless::{CollisionError, StaticCollisionScene},
    };

    #[cfg(not(feature = "baryx"))]
    let missing = PhysicsBackend::Baryx;
    #[cfg(not(feature = "rapier"))]
    let missing = PhysicsBackend::Rapier;

    assert!(matches!(
        PhysicsWorld2d::try_with_backend(missing),
        Err(PhysicsError2d::BackendUnavailable(b)) if b == missing
    ));
    assert!(matches!(
        StaticCollisionScene::with_backend(missing, []),
        Err(CollisionError::Physics(PhysicsError2d::BackendUnavailable(b))) if b == missing
    ));
    let mut app = App::new();
    let err = app
        .add_plugin(Physics2dPlugin::with_backend(missing))
        .err()
        .expect("missing backend plugin must fail");
    assert!(
        err.to_string().contains("not compiled"),
        "expected setup error for missing backend, got: {err}"
    );
}

#[test]
fn fixed_joint_can_be_replaced_by_a_hinge_and_removed() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody2d::Static).id();
    let body = world
        .spawn((
            RigidBody2d::Dynamic,
            CIRCLE,
            Transform::from_xy(1.0, 0.0),
            GravityScale2d(0.0),
            ExternalForce2d {
                force: Vec2::Y * 8.0,
                torque: 0.05,
            },
        ))
        .id();
    let mut joint = Joint2d::new(anchor, body, JointKind2d::Fixed);
    joint.first_frame.translation = Vec2::X;
    let owner = world.spawn(joint).id();

    for _ in 0..15 {
        app.step_fixed(STEP).unwrap();
    }
    let fixed = app.world().get::<Transform>(body).unwrap();
    assert!((fixed.xy() - Vec2::X).length() < 0.01, "{fixed:?}");
    assert!(fixed.z_angle().abs() < 0.01, "{fixed:?}");

    joint.kind = JointKind2d::Revolute { limits: None };
    app.world_mut().unwrap().entity_mut(owner).insert(joint);
    for _ in 0..15 {
        app.step_fixed(STEP).unwrap();
    }
    let hinged = app.world().get::<Transform>(body).unwrap();
    assert!((hinged.xy() - Vec2::X).length() < 0.01, "{hinged:?}");
    assert!(hinged.z_angle() > 0.1, "{hinged:?}");

    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Joint2d>();
    for _ in 0..8 {
        app.step_fixed(STEP).unwrap();
    }
    let released = app.world().get::<Transform>(body).unwrap();
    assert!(released.translation.y > 0.1, "{released:?}");
}

#[test]
fn prismatic_limits_and_spring_rest_length_constrain_motion() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody2d::Static).id();
    let slider = world
        .spawn((
            RigidBody2d::Dynamic,
            CIRCLE,
            GravityScale2d(0.0),
            ExternalForce2d {
                force: Vec2::splat(8.0),
                torque: 0.0,
            },
        ))
        .id();
    let mut rail = Joint2d::new(
        anchor,
        slider,
        JointKind2d::Prismatic {
            limits: Some([0.0, 0.75]),
        },
    );
    rail.first_frame.rotation = FRAC_PI_2;
    rail.second_frame.rotation = FRAC_PI_2;
    world.entity_mut(slider).insert(rail);

    let spring_anchor = world
        .spawn((RigidBody2d::Static, Transform::from_xy(10.0, 0.0)))
        .id();
    let spring_load = world
        .spawn((
            RigidBody2d::Dynamic,
            CIRCLE,
            Transform::from_xy(13.0, 0.0),
            GravityScale2d(0.0),
        ))
        .id();
    world.spawn(Joint2d::new(
        spring_anchor,
        spring_load,
        JointKind2d::Spring {
            rest_length: 1.0,
            stiffness: 40.0,
            damping: 4.0,
        },
    ));

    for _ in 0..60 {
        app.step_fixed(STEP).unwrap();
    }
    let slide = app.world().get::<Transform>(slider).unwrap().xy();
    assert!((slide - Vec2::Y * 0.75).length() < 0.02, "{slide:?}");
    let load = app.world().get::<Transform>(spring_load).unwrap().xy();
    assert!((load - Vec2::X * 11.0).length() < 0.05, "{load:?}");
}

#[test]
fn joints_retry_missing_bodies_and_discard_errors_when_the_owner_despawns() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn_empty().id();
    let body = world.spawn((RigidBody2d::Dynamic, CIRCLE)).id();
    let mut joint = Joint2d::new(anchor, anchor, JointKind2d::Fixed);
    let owner = world.spawn(joint).id();
    let status = |app: &App| {
        let physics = app.world().resource::<PhysicsWorld2d>();
        (physics.contains_joint(owner), physics.joint_error(owner))
    };
    let missing_anchor = (false, Some(PhysicsError2d::JointBodyUnavailable(anchor)));

    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (false, Some(PhysicsError2d::JointSameBody)));
    joint.second = body;
    app.world_mut().unwrap().entity_mut(owner).insert(joint);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), missing_anchor);

    app.world_mut()
        .unwrap()
        .entity_mut(anchor)
        .insert(RigidBody2d::Static);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (true, None));
    let invalid = Joint2d {
        kind: JointKind2d::Prismatic {
            limits: Some([1.0, -1.0]),
        },
        ..joint
    };
    app.world_mut().unwrap().entity_mut(owner).insert(invalid);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (false, Some(PhysicsError2d::InvalidJoint)));
    app.world_mut().unwrap().entity_mut(owner).insert(joint);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (true, None));

    app.world_mut()
        .unwrap()
        .entity_mut(anchor)
        .remove::<RigidBody2d>();
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), missing_anchor);
    app.world_mut()
        .unwrap()
        .entity_mut(anchor)
        .insert(RigidBody2d::Static);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (true, None));

    let world = app.world_mut().unwrap();
    assert!(world.despawn(anchor));
    let replacement = world.spawn(RigidBody2d::Static).id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), missing_anchor);
    joint.first = replacement;
    app.world_mut().unwrap().entity_mut(owner).insert(joint);
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (true, None));
    assert!(app.world_mut().unwrap().despawn(owner));
    app.step_fixed(STEP).unwrap();
    assert_eq!(status(&app), (false, None));
}

#[test]
fn changing_joint_contacts_refreshes_an_existing_collider_pair() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let left = world.spawn((RigidBody2d::KinematicPosition, CIRCLE)).id();
    let right = world
        .spawn((
            RigidBody2d::KinematicPosition,
            CIRCLE,
            Transform::from_xy(0.4, 0.0),
        ))
        .id();
    let (first, second) = pair(left, right);
    app.step_fixed(STEP).unwrap();

    let mut joint = Joint2d::new(left, right, JointKind2d::Fixed);
    joint.first_frame.translation = Vec2::X * 0.4;
    let owner = app.world_mut().unwrap().spawn(joint).id();
    app.step_fixed(STEP).unwrap();
    joint.contacts_enabled = true;
    app.world_mut().unwrap().entity_mut(owner).insert(joint);
    app.step_fixed(STEP).unwrap();

    assert_eq!(
        app.world().resource::<CollisionLog>().0,
        [
            CollisionEvent2d::Started {
                a: first,
                b: second
            },
            CollisionEvent2d::Stopped {
                a: first,
                b: second
            },
            CollisionEvent2d::Started {
                a: first,
                b: second
            },
        ]
    );
}

#[test]
fn native_queries_use_the_committed_world_and_apply_entity_and_sensor_filters() {
    let mut app = physics_app();
    let wall = app
        .world_mut()
        .unwrap()
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(0.05, 4.0),
            },
            Transform::from_xy(2.0, 0.0),
        ))
        .id();
    let sensor = app
        .world_mut()
        .unwrap()
        .spawn((CIRCLE, Sensor2d, Transform::from_xy(1.0, 0.0)))
        .id();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((CIRCLE, RigidBody2d::KinematicPosition))
        .id();
    let solids = PhysicsQueryFilter2d {
        exclude: Some(actor),
        ..Default::default()
    };
    assert!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .cast_ray(Vec2::ZERO, Vec2::X, 4.0, solids)
            .unwrap()
            .is_none()
    );

    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let hit = physics
        .cast_ray(Vec2::ZERO, Vec2::X * 3.0, 4.0, solids)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, wall);
    assert!((hit.distance - 1.95).abs() < 0.0001);
    assert!((hit.point - Vec2::new(1.95, 0.0)).length() < 0.0001);
    assert_eq!(hit.normal, Vec2::NEG_X);
    let with_sensors = PhysicsQueryFilter2d {
        include_sensors: true,
        ..solids
    };
    assert_eq!(
        physics.overlap_circle(Vec2::X, 0.1, with_sensors).unwrap(),
        [sensor]
    );
    assert!(
        physics
            .overlap_circle(Vec2::X, 0.1, solids)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        physics
            .cast_ray(Vec2::ZERO, Vec2::X, 4.0, with_sensors)
            .unwrap()
            .unwrap()
            .entity,
        sensor,
    );

    let hit = physics
        .cast_shape(CIRCLE, PhysicsPose2d::default(), Vec2::X * 4.0, solids)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, wall);
    assert!((hit.fraction - 0.425).abs() < 0.001);
    let character = TopDownCharacter::new(CIRCLE, 0.01).unwrap();
    let start = PhysicsPose2d::default();
    let movement = physics
        .move_top_down_character(&character, start, Vec2::new(4.0, 1.0), STEP, Some(actor))
        .unwrap();
    assert!((movement.translation.x - 1.69).abs() < 0.02, "{movement:?}");
    assert!(movement.translation.y > 0.95);
    assert!(movement.collision_count > 0);
    assert_eq!(
        physics
            .colliders()
            .find(|collider| collider.entity == actor)
            .unwrap()
            .pose,
        start
    );
    assert_eq!(
        physics.cast_ray(Vec2::ZERO, Vec2::ZERO, 4.0, solids),
        Err(PhysicsError2d::InvalidRay)
    );
}

#[test]
fn invalid_inputs_are_excluded_until_ecs_repairs_the_entity() {
    let mut app = physics_app();
    let parent = app.world_mut().unwrap().spawn(Transform::IDENTITY).id();
    let child = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody2d::Dynamic, CIRCLE, ChildOf(parent)))
        .id();
    let malformed = app
        .world_mut()
        .unwrap()
        .spawn((
            Collider2d::Circle {
                radius: f32::INFINITY,
            },
            Transform::from_xy(5.0, 0.0),
        ))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>, mut commands: Commands| {
            if time.tick() == 2 {
                commands.entity(child).remove::<ChildOf>();
                commands.entity(malformed).insert(Collider2d::CapsuleY {
                    half_height: 0.3,
                    radius: 0.2,
                });
            }
        })
        .before(Physics2dSet::Step),
    )
    .unwrap();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.body_error(child),
        Some(PhysicsError2d::ParentedDynamic)
    );
    assert_eq!(
        physics.body_error(malformed),
        Some(PhysicsError2d::InvalidCollider)
    );
    assert_eq!(physics.colliders().count(), 0);

    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(child), None);
    assert_eq!(physics.body_error(malformed), None);
    assert_eq!(physics.colliders().count(), 2);
    assert_eq!(
        physics
            .overlap_circle(Vec2::new(5.0, 0.45), 0.1, PhysicsQueryFilter2d::default())
            .unwrap(),
        [malformed]
    );

    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .remove::<Collider2d>();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<RigidBody2d>(child).is_some());
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics
            .colliders()
            .map(|collider| collider.entity)
            .collect::<Vec<_>>(),
        [malformed]
    );
}

#[test]
fn collision_groups_schema_defaults_to_all_bits() {
    let schema = CollisionGroups2d::type_schema().unwrap();
    assert_eq!(schema.id().as_str(), "nara.CollisionGroups2d");
    let defaults = schema
        .with_defaults(ComponentValue::Map(Default::default()))
        .unwrap();
    assert_eq!(
        CollisionGroups2d::decode_component((&defaults).into()).unwrap(),
        CollisionGroups2d::ALL,
    );
    assert_eq!(CollisionGroups2d::default(), CollisionGroups2d::ALL);
}

#[test]
fn bilateral_masks_update_contacts_and_committed_queries() {
    const PLAYER: u32 = 1;
    const WALL: u32 = 1 << 31;
    const ENEMY: u32 = 1 << 2;

    let mut app = physics_app();
    let wall = app
        .world_mut()
        .unwrap()
        .spawn((
            UNIT_BOX,
            Transform::from_xy(2.0, 0.0),
            CollisionGroups2d::new(WALL, ENEMY),
        ))
        .id();
    let actor_groups = CollisionGroups2d::new(PLAYER, WALL);
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::KinematicPosition,
            CIRCLE,
            Transform::from_xy(2.0, 0.0),
            actor_groups,
        ))
        .id();
    let filter = PhysicsQueryFilter2d {
        exclude: Some(actor),
        groups: Some(actor_groups),
        ..Default::default()
    };
    let character = TopDownCharacter::new(CIRCLE, 0.01).unwrap();
    let start = PhysicsPose2d::default();
    let displacement = Vec2::X * 4.0;
    let ray = |app: &App, filter| {
        app.world()
            .resource::<PhysicsWorld2d>()
            .cast_ray(Vec2::ZERO, Vec2::X, 4.0, filter)
            .unwrap()
            .map(|hit| hit.entity)
    };

    app.step_fixed(STEP).unwrap();
    assert_eq!(ray(&app, filter), None);
    assert!(app.world().resource::<CollisionLog>().0.is_empty());
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics
            .move_top_down_character_with_filter(&character, start, displacement, STEP, filter)
            .unwrap()
            .translation,
        displacement,
    );

    app.world_mut()
        .unwrap()
        .get_mut::<CollisionGroups2d>(wall)
        .unwrap()
        .filters
        .0 = PLAYER;
    assert_eq!(ray(&app, filter), None);
    app.step_fixed(STEP).unwrap();
    assert_eq!(ray(&app, filter), Some(wall));
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics
            .cast_shape(CIRCLE, start, displacement, filter)
            .unwrap()
            .unwrap()
            .entity,
        wall
    );
    assert_eq!(
        physics.overlap_circle(Vec2::X * 2.0, 0.1, filter).unwrap(),
        [wall]
    );
    let blocked = physics
        .move_top_down_character_with_filter(&character, start, displacement, STEP, filter)
        .unwrap();
    assert!(blocked.translation.x < 1.3, "{blocked:?}");
    let (first, second) = pair(actor, wall);
    assert_eq!(
        app.world().resource::<CollisionLog>().0,
        [CollisionEvent2d::Started {
            a: first,
            b: second
        }]
    );

    app.world_mut()
        .unwrap()
        .get_mut::<CollisionGroups2d>(wall)
        .unwrap()
        .memberships
        .0 = ENEMY;
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(
        physics
            .cast_shape(CIRCLE, start, displacement, filter)
            .unwrap()
            .is_none()
    );
    assert!(
        physics
            .overlap_circle(Vec2::X * 2.0, 0.1, filter)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        app.world().resource::<CollisionLog>().0,
        [
            CollisionEvent2d::Started {
                a: first,
                b: second
            },
            CollisionEvent2d::Stopped {
                a: first,
                b: second
            },
        ]
    );

    app.world_mut()
        .unwrap()
        .entity_mut(wall)
        .remove::<CollisionGroups2d>();
    app.step_fixed(STEP).unwrap();
    assert_eq!(ray(&app, filter), Some(wall));
    assert_eq!(
        app.world().resource::<CollisionLog>().0.last(),
        Some(&CollisionEvent2d::Started {
            a: first,
            b: second
        })
    );
}

#[test]
fn dynamic_velocity_is_written_back_force_persists_and_impulse_is_consumed_once() {
    let mut app = physics_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let force = ExternalForce2d {
        force: Vec2::X * 3.0,
        torque: 1.0 / 6.0,
    };
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            UNIT_BOX,
            Velocity2d {
                linear: Vec2::X * 2.0,
                angular: 1.0,
            },
            force,
            ExternalImpulse2d {
                impulse: Vec2::X * 4.0,
                torque_impulse: 1.0 / 6.0,
            },
        ))
        .id();
    let dt = Duration::from_millis(100);
    for (x, angular) in [(6.3, 2.1), (6.6, 2.2)] {
        app.step_fixed(dt).unwrap();
        let world = app.world();
        let velocity = world.get::<Velocity2d>(body).unwrap();
        assert!((velocity.linear.x - x).abs() < 0.001, "{velocity:?}");
        assert!((velocity.angular - angular).abs() < 0.001, "{velocity:?}");
        assert_eq!(world.get::<ExternalForce2d>(body), Some(&force));
        assert_eq!(
            world.get::<ExternalImpulse2d>(body),
            Some(&ExternalImpulse2d::default())
        );
    }

    let overwritten = Velocity2d {
        linear: Vec2::NEG_X,
        angular: -1.0,
    };
    let mut entity = app.world_mut().unwrap().entity_mut(body);
    entity.remove::<ExternalForce2d>();
    entity.insert(overwritten);
    app.step_fixed(dt).unwrap();
    assert_eq!(app.world().get::<Velocity2d>(body), Some(&overwritten));
}

#[test]
fn impulse_waits_for_a_valid_dynamic_collider_and_uses_replaced_mass() {
    let mut app = physics_app();
    let pending = ExternalImpulse2d {
        impulse: Vec2::X * 2.0,
        ..Default::default()
    };
    let body = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody2d::Static, Velocity2d::default(), pending))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().get::<ExternalImpulse2d>(body), Some(&pending));

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(RigidBody2d::Dynamic);
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().get::<ExternalImpulse2d>(body), Some(&pending));

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(Collider2d::Circle { radius: -1.0 });
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(body),
        Some(PhysicsError2d::InvalidCollider)
    );
    assert_eq!(app.world().get::<ExternalImpulse2d>(body), Some(&pending));

    app.world_mut().unwrap().entity_mut(body).insert(UNIT_BOX);
    app.step_fixed(STEP).unwrap();
    assert!((app.world().get::<Velocity2d>(body).unwrap().linear.x - 2.0).abs() < 0.001);
    assert_eq!(
        app.world().get::<ExternalImpulse2d>(body),
        Some(&ExternalImpulse2d::default())
    );

    app.world_mut().unwrap().entity_mut(body).insert((
        Collider2d::Box {
            half_extents: Vec2::new(1.0, 0.5),
        },
        Velocity2d::default(),
        pending,
    ));
    app.step_fixed(STEP).unwrap();
    assert!((app.world().get::<Velocity2d>(body).unwrap().linear.x - 1.0).abs() < 0.001);
    assert_eq!(
        app.world().get::<ExternalImpulse2d>(body),
        Some(&ExternalImpulse2d::default())
    );
}

#[test]
fn damping_gravity_scale_and_locks_apply_and_reset_from_ecs() {
    let mut app = physics_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::NEG_Y * 10.0)
        .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            UNIT_BOX,
            Velocity2d {
                linear: Vec2::X * 4.0,
                angular: 2.0,
            },
            Damping2d {
                linear: 5.0,
                angular: 5.0,
            },
            GravityScale2d(-1.0),
        ))
        .id();
    let dt = Duration::from_millis(100);
    app.step_fixed(dt).unwrap();
    let velocity = app.world().get::<Velocity2d>(body).unwrap();
    assert!((0.0..4.0).contains(&velocity.linear.x), "{velocity:?}");
    assert!(velocity.linear.y > 0.0, "{velocity:?}");
    assert!((0.0..2.0).contains(&velocity.angular), "{velocity:?}");

    let pose = *app.world().get::<Transform>(body).unwrap();
    app.world_mut().unwrap().entity_mut(body).insert((
        LockedAxes2d {
            lock_translation_x: true,
            lock_translation_y: true,
            lock_rotation: true,
        },
        Velocity2d {
            linear: Vec2::splat(5.0),
            angular: 5.0,
        },
        ExternalImpulse2d {
            impulse: Vec2::splat(5.0),
            torque_impulse: 5.0,
        },
    ));
    app.step_fixed(dt).unwrap();
    let locked = app.world().get::<Transform>(body).unwrap();
    assert!((locked.translation - pose.translation).length() < 0.001);
    assert!((locked.z_angle() - pose.z_angle()).abs() < 0.001);
    assert_eq!(
        app.world().get::<Velocity2d>(body),
        Some(&Velocity2d::default())
    );

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<(LockedAxes2d, Damping2d, GravityScale2d)>()
        .insert(Velocity2d {
            linear: Vec2::X,
            angular: 2.0,
        });
    app.step_fixed(dt).unwrap();
    let velocity = app.world().get::<Velocity2d>(body).unwrap();
    assert_eq!(velocity.linear.x, 1.0);
    assert!((velocity.linear.y + 1.0).abs() < 0.001, "{velocity:?}");
    assert_eq!(velocity.angular, 2.0);
}

#[test]
fn restitution_changes_take_effect_on_existing_colliders() {
    let mut app = physics_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let wall = app
        .world_mut()
        .unwrap()
        .spawn(Collider2d::Box {
            half_extents: Vec2::new(0.25, 2.0),
        })
        .id();
    let initial_pose = Transform::from_xy(-1.0, 0.0);
    let initial_velocity = Velocity2d {
        linear: Vec2::X * 5.0,
        angular: 0.0,
    };
    let body = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody2d::Dynamic, CIRCLE, initial_pose, initial_velocity))
        .id();
    for _ in 0..12 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(app.world().get::<Velocity2d>(body).unwrap().linear.x.abs() < 0.1);

    let elastic = PhysicsMaterial {
        restitution: 1.0,
        ..Default::default()
    };
    let world = app.world_mut().unwrap();
    world.entity_mut(wall).insert(elastic);
    world
        .entity_mut(body)
        .insert((initial_pose, Teleport2d, initial_velocity, elastic));
    for _ in 0..12 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(app.world().get::<Velocity2d>(body).unwrap().linear.x < -4.5);
}

#[test]
fn invalid_dynamic_and_material_inputs_are_reported_before_stepping() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let cases = [
        (
            world
                .spawn((
                    UNIT_BOX,
                    Velocity2d {
                        linear: Vec2::NAN,
                        angular: 0.0,
                    },
                ))
                .id(),
            PhysicsError2d::InvalidVelocity,
        ),
        (
            world
                .spawn((
                    UNIT_BOX,
                    ExternalForce2d {
                        torque: f32::NAN,
                        ..Default::default()
                    },
                ))
                .id(),
            PhysicsError2d::InvalidForce,
        ),
        (
            world
                .spawn((
                    UNIT_BOX,
                    ExternalImpulse2d {
                        impulse: Vec2::NAN,
                        ..Default::default()
                    },
                ))
                .id(),
            PhysicsError2d::InvalidImpulse,
        ),
        (
            world
                .spawn((
                    UNIT_BOX,
                    PhysicsMaterial {
                        friction: -0.5,
                        restitution: 0.0,
                    },
                ))
                .id(),
            PhysicsError2d::InvalidMaterial,
        ),
        (
            world
                .spawn((
                    UNIT_BOX,
                    Damping2d {
                        linear: 0.0,
                        angular: -1.0,
                    },
                ))
                .id(),
            PhysicsError2d::InvalidDamping,
        ),
        (
            world.spawn((UNIT_BOX, GravityScale2d(f32::INFINITY))).id(),
            PhysicsError2d::InvalidGravityScale,
        ),
    ];
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    for (entity, error) in cases {
        assert_eq!(physics.body_error(entity), Some(error));
    }
    assert_eq!(physics.colliders().count(), 0);
}
