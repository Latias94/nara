use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_ecs::Messages;
use nara_physics3d::{
    CharacterMotor3d, CharacterState3d, Collider3d, CollisionEvent3d, Joint3d, JointKind3d,
    MassProperties3d, Physics3dPlugin, PhysicsArea3d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode,
    PhysicsBackend, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RaycastVehicle3d,
    RigidBody3d, Sensor3d, SensorEvent3d, VehicleInput3d, VehicleWheel3d, VehicleWheelState3d,
    Velocity3d,
    stateless::{StaticCollisionScene, StaticQueryFilter, StaticShape3d, shape_collider},
};
use nara_scene::spatial::{
    ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, Transform,
    WorldOriginOffset3d,
};

const STEP: Duration = Duration::from_nanos(16_666_667);

fn baryx_app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    app
}

#[test]
fn baryx_3d_provenance_and_backend_selection() {
    let world = PhysicsWorld3d::new_baryx();
    assert_eq!(world.backend(), PhysicsBackend::Baryx);
    let prov = world.provenance();
    assert_eq!(prov.engine, "baryx-3d");
    assert_eq!(prov.version, "0.3.0");
    assert_eq!(prov.features[0], "dim3");
    assert!(world.baryx_state_digest().is_some());
    let bytes = world.encode_baryx_binary_state().unwrap();
    assert!(bytes.starts_with(b"BARYXWLD"));

    #[cfg(not(feature = "rapier"))]
    {
        let default_world = PhysicsWorld3d::new();
        assert_eq!(default_world.backend(), PhysicsBackend::Baryx);
    }
}

#[test]
fn baryx_3d_rigid_body_simulation_and_rapier_parity() {
    fn run(backend: PhysicsBackend) -> (f32, usize) {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics3dPlugin::with_backend(backend)))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ));
        let box_entity = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Transform::from_xyz(0.0, 3.0, 0.0),
                Velocity3d::default(),
            ))
            .id();
        let mut contact_events = 0usize;
        for _ in 0..90 {
            app.step_fixed(STEP).unwrap();
            contact_events += app
                .world_mut()
                .unwrap()
                .resource_mut::<Messages<CollisionEvent3d>>()
                .drain()
                .count();
        }
        let pose = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(box_entity)
            .unwrap();
        (pose.translation.y, contact_events)
    }

    let (baryx_y, baryx_events) = run(PhysicsBackend::Baryx);
    assert!(
        (baryx_y - 0.5).abs() < 0.08,
        "expected box resting on y=0 floor (center ~0.5), got {baryx_y}"
    );
    assert!(baryx_events > 0, "expected collision events on landing");

    #[cfg(feature = "rapier")]
    {
        let (rapier_y, rapier_events) = run(PhysicsBackend::Rapier);
        assert!(rapier_events > 0);
        assert!(
            (baryx_y - rapier_y).abs() < 0.1,
            "baryx_y={baryx_y}, rapier_y={rapier_y}"
        );
    }
}

#[test]
fn baryx_3d_determinism_and_rollback_checkpoint_round_trip() {
    fn setup() -> (App, nara_ecs::Entity) {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ));
        let body = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                Transform::from_xyz(0.0, 4.0, 0.0),
                Velocity3d {
                    linear: Vec3::new(1.5, 0.0, -0.5),
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        (app, body)
    }

    let (mut run_a, body_a) = setup();
    let (mut run_b, _body_b) = setup();
    for _ in 0..40 {
        run_a.step_fixed(STEP).unwrap();
        run_b.step_fixed(STEP).unwrap();
    }
    assert_eq!(
        run_a
            .world()
            .resource::<PhysicsWorld3d>()
            .baryx_state_digest(),
        run_b
            .world()
            .resource::<PhysicsWorld3d>()
            .baryx_state_digest()
    );

    let (mut app, body) = setup();
    for _ in 0..20 {
        app.step_fixed(STEP).unwrap();
    }
    let cp = app
        .world()
        .resource::<PhysicsWorld3d>()
        .capture_checkpoint();
    let saved_tf = *app.world().get::<Transform>(body).unwrap();
    let saved_vel = *app.world().get::<Velocity3d>(body).unwrap();
    let mid_digest = app
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest();

    for _ in 0..25 {
        app.step_fixed(STEP).unwrap();
    }
    let expected_digest = app
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest();
    let expected_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();

    {
        let world = app.world_mut().unwrap();
        *world.get_mut::<Transform>(body).unwrap() = saved_tf;
        *world.get_mut::<Velocity3d>(body).unwrap() = saved_vel;
        world
            .resource_mut::<PhysicsWorld3d>()
            .restore_checkpoint(&cp);
    }
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .baryx_state_digest(),
        mid_digest
    );

    for _ in 0..25 {
        app.step_fixed(STEP).unwrap();
    }
    let replayed_digest = app
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest();
    let replayed_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    assert_eq!(replayed_digest, expected_digest);
    assert_eq!(replayed_pose, expected_pose);
    let _ = body_a;
}

#[test]
fn baryx_3d_floating_origin_rebase() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let body = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(130.0, 2.0, 0.0),
            Velocity3d::default(),
        ))
        .id();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(10.0, 0.5, 10.0),
        },
        Transform::from_xyz(130.0, -0.5, 0.0),
    ));
    app.step_fixed(STEP).unwrap();

    {
        let world = app.world_mut().unwrap();
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 64.0;
        settings.grid_snap = 1.0;
        world.spawn((FloatingOrigin3d, Transform::from_xyz(128.0, 0.0, 0.0)));
    }
    app.update_with_delta(STEP / 4).unwrap();
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().last_delta.x,
        128.0
    );
    let pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    assert!((pose.translation.x - 2.0).abs() < 1e-3, "{pose:?}");
    for _ in 0..30 {
        app.step_fixed(STEP).unwrap();
    }
    let settled = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    assert!(settled.translation.y >= 0.4, "{settled:?}");
}

#[test]
fn baryx_3d_spatial_queries_and_centered_heightfield() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    // 5x5 heightfield spanning [-4, 4] x [-4, 4] in XZ with a raised 2.0m center peak.
    let mut heights = vec![0.0_f32; 25];
    heights[2 * 5 + 2] = 2.0;
    let hf = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Heightfield {
                rows: 5,
                columns: 5,
                heights: heights.into(),
                scale: Vec3::new(8.0, 1.0, 8.0),
            },
            Transform::default(),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.4 },
            Transform::from_xyz(0.0, 4.0, 0.0),
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld3d>();
    let filter = PhysicsQueryFilter3d {
        exclude: Some(ball),
        ..Default::default()
    };
    // Corner and center raycasts prove centered-origin and per-cell spacing translation!
    let hit_neg = physics
        .cast_ray(Vec3::new(-3.5, 5.0, -3.5), -Vec3::Y, 10.0, filter)
        .unwrap()
        .expect("expected hit on negative quadrant of centered heightfield");
    assert_eq!(hit_neg.entity, hf);
    assert!(hit_neg.point.y.abs() < 0.05, "{hit_neg:?}");

    let hit_pos = physics
        .cast_ray(Vec3::new(3.5, 5.0, 3.5), -Vec3::Y, 10.0, filter)
        .unwrap()
        .expect("expected hit on positive quadrant of centered heightfield");
    assert_eq!(hit_pos.entity, hf);
    assert!(hit_pos.point.y.abs() < 0.05, "{hit_pos:?}");

    let hit_center = physics
        .cast_ray(Vec3::new(0.0, 5.0, 0.0), -Vec3::Y, 10.0, filter)
        .unwrap()
        .expect("expected hit on center peak of centered heightfield");
    assert_eq!(hit_center.entity, hf);
    assert!((hit_center.point.y - 2.0).abs() < 0.1, "{hit_center:?}");

    // Sphere cast and overlap queries.
    let cast = physics
        .sphere_cast(Vec3::new(0.0, 4.0, 0.0), 0.25, Vec3::NEG_Y * 3.0, filter)
        .unwrap()
        .expect("expected sphere cast hit on heightfield");
    assert_eq!(cast.entity, hf);

    let proj = physics
        .project_point(Vec3::new(3.5, 1.0, 3.5), true, filter)
        .unwrap()
        .expect("expected point projection on heightfield");
    assert_eq!(proj.entity, hf);

    // Dynamic sphere drops onto the heightfield and stays above y=0 (never falls through!).
    for _ in 0..80 {
        app.step_fixed(STEP).unwrap();
    }
    let ball_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(ball)
        .unwrap();
    assert!(
        ball_pose.translation.y > 0.2,
        "sphere fell through heightfield: {ball_pose:?}"
    );
}

#[test]
fn baryx_3d_character_controller_walks_grounds_and_stops_at_wall() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(20.0, 0.5, 20.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.5, 3.0, 5.0),
        },
        Transform::from_xyz(3.0, 2.5, 0.0),
    ));
    let actor = world
        .spawn((
            CharacterMotor3d {
                velocity: Vec3::new(4.0, 0.0, 0.0),
                gravity_scale: Some(1.0),
                ..Default::default()
            },
            Collider3d::CapsuleY {
                half_height: 0.5,
                radius: 0.35,
            },
            Transform::from_xyz(0.0, 1.0, 0.0),
        ))
        .id();

    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    let state = app.world().get::<CharacterState3d>(actor).unwrap();
    let tf = app.world().get::<Transform>(actor).unwrap();
    assert!(
        state.is_grounded(),
        "character should be grounded: {state:?}"
    );
    assert!(
        tf.translation.x > 1.5 && tf.translation.x < 2.3,
        "character should stop at wall near x=2.15, got {:?}",
        tf.translation
    );
}

#[test]
fn baryx_3d_vehicle_forward_neg_z_steering_and_suspension() {
    fn spawn_vehicle(steering: f32) -> (App, nara_ecs::Entity, [nara_ecs::Entity; 4]) {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(80.0, 0.5, 80.0),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ));
        let chassis = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::new(0.85, 0.35, 1.8),
                },
                MassProperties3d::mass(1_200.0),
                Transform::from_xyz(0.0, 0.9, 0.0),
                Velocity3d::default(),
                RaycastVehicle3d::default(),
                VehicleInput3d {
                    throttle: 0.0,
                    steering: 0.0,
                    brake: 0.0,
                    handbrake: 0.0,
                },
            ))
            .id();
        let mounts = [
            (Vec3::new(-0.85, -0.1, -1.2), 0, true, 0.0),
            (Vec3::new(0.85, -0.1, -1.2), 0, true, 0.0),
            (Vec3::new(-0.85, -0.1, 1.2), 1, false, 3_500.0),
            (Vec3::new(0.85, -0.1, 1.2), 1, false, 3_500.0),
        ];
        let wheels = mounts.map(|(mount, axle, steerable, drive_force)| {
            world
                .spawn((
                    ChildOf(chassis),
                    VehicleWheel3d {
                        mount,
                        axle,
                        steerable,
                        drive_force,
                        ..Default::default()
                    },
                    Transform::from_translation(mount),
                ))
                .id()
        });
        // Settle suspension first.
        for _ in 0..45 {
            app.step_fixed(STEP).unwrap();
        }
        // Apply throttle + steering.
        app.world_mut()
            .unwrap()
            .get_mut::<VehicleInput3d>(chassis)
            .unwrap()
            .throttle = 0.8;
        app.world_mut()
            .unwrap()
            .get_mut::<VehicleInput3d>(chassis)
            .unwrap()
            .steering = steering;
        for _ in 0..90 {
            app.step_fixed(STEP).unwrap();
        }
        (app, chassis, wheels)
    }

    // 1. Straight forward drive MUST move along Nara -Z!
    let (straight_app, straight_chassis, straight_wheels) = spawn_vehicle(0.0);
    let straight_pose = straight_app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(straight_chassis)
        .unwrap();
    assert!(
        straight_pose.translation.z < -0.8,
        "expected forward throttle to drive along -Z, got {straight_pose:?}"
    );
    assert!(
        straight_pose.translation.x.abs() < 0.3,
        "expected straight travel near x=0, got {straight_pose:?}"
    );
    let wheel_state = straight_app
        .world()
        .get::<VehicleWheelState3d>(straight_wheels[0])
        .unwrap();
    assert!(wheel_state.active);
    assert!(wheel_state.contact.is_some());
    assert!(wheel_state.normal_load > 100.0);

    // 2. Positive steering MUST turn LEFT (-X in Nara's -Z forward / +X right frame)!
    let (left_app, left_chassis, left_wheels) = spawn_vehicle(0.8);
    let left_pose = left_app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(left_chassis)
        .unwrap();
    let left_steer = left_app
        .world()
        .get::<VehicleWheelState3d>(left_wheels[0])
        .unwrap()
        .steering_angle;
    assert!(
        left_steer > 0.1,
        "positive Nara steering should produce positive wheel steering_angle, got {left_steer}"
    );
    assert!(
        left_pose.translation.z < -0.5 && left_pose.translation.x < -0.15,
        "expected left turn (-Z, -X), got {left_pose:?}"
    );

    // 3. Negative steering MUST turn RIGHT (+X)!
    let (right_app, right_chassis, right_wheels) = spawn_vehicle(-0.8);
    let right_pose = right_app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(right_chassis)
        .unwrap();
    let right_steer = right_app
        .world()
        .get::<VehicleWheelState3d>(right_wheels[0])
        .unwrap()
        .steering_angle;
    assert!(
        right_steer < -0.1,
        "negative Nara steering should produce negative wheel steering_angle, got {right_steer}"
    );
    assert!(
        right_pose.translation.z < -0.5 && right_pose.translation.x > 0.15,
        "expected right turn (-Z, +X), got {right_pose:?}"
    );
}

#[test]
fn baryx_3d_sensors_areas_and_joints() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let sensor = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(2.0),
            },
            Sensor3d,
            PhysicsArea3d {
                gravity: Some(Vec3::Y * 12.0),
                gravity_mode: PhysicsAreaOverrideMode::Replace,
                ..Default::default()
            },
            Transform::from_xyz(0.0, 2.0, 0.0),
        ))
        .id();
    let floater = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.4 },
            Transform::from_xyz(0.0, 2.0, 0.0),
            Velocity3d::default(),
        ))
        .id();

    let anchor = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Sphere { radius: 0.2 },
            Transform::from_xyz(6.0, 4.0, 0.0),
        ))
        .id();
    let pendulum = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.3 },
            Transform::from_xyz(6.0, 2.0, 0.0),
            Velocity3d::default(),
        ))
        .id();
    let joint = world
        .spawn(
            Joint3d::new(anchor, pendulum, JointKind3d::Spherical)
                .with_frames(
                    PhysicsPose3d::IDENTITY,
                    PhysicsPose3d::new(Vec3::Y * 2.0, Quat::IDENTITY),
                )
                .with_cone_limit(0.6),
        )
        .id();

    let mut entered_sensor = false;
    let mut entered_area = false;
    for _ in 0..20 {
        app.step_fixed(STEP).unwrap();
        for ev in app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<SensorEvent3d>>()
            .drain()
        {
            if matches!(ev, SensorEvent3d::Entered { a, b } if (a == sensor && b == floater) || (b == sensor && a == floater))
            {
                entered_sensor = true;
            }
        }
        for ev in app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<PhysicsAreaEvent3d>>()
            .drain()
        {
            if matches!(ev, PhysicsAreaEvent3d::Entered { area, body } if area == sensor && body == floater)
            {
                entered_area = true;
            }
        }
    }
    assert!(entered_sensor, "expected SensorEvent3d::Entered");
    assert!(entered_area, "expected PhysicsAreaEvent3d::Entered");
    let floater_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(floater)
        .unwrap();
    assert!(
        floater_pose.translation.y > 2.2,
        "upward gravity area should lift floater: {floater_pose:?}"
    );
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .contains_joint(joint)
    );
    let pend_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(pendulum)
        .unwrap();
    let anchor_dist = (pend_pose.translation - Vec3::new(6.0, 4.0, 0.0)).length();
    assert!(
        (anchor_dist - 2.0).abs() < 0.15,
        "spherical swing-twist joint should hold distance ~2.0, got {anchor_dist}"
    );
}

#[test]
fn baryx_3d_stateless_scene_queries() {
    let wall = shape_collider(
        &Collider3d::Cuboid {
            half_extents: Vec3::new(0.5, 2.0, 2.0),
        },
        PhysicsPose3d::new(Vec3::new(3.0, 0.0, 0.0), Quat::IDENTITY),
    )
    .unwrap();
    let scene = StaticCollisionScene::with_ids_baryx([(7, wall)]).unwrap();
    assert_eq!(scene.backend(), PhysicsBackend::Baryx);
    let hit = scene
        .cast_ray(Vec3::ZERO, Vec3::X, 10.0, StaticQueryFilter::default())
        .unwrap()
        .expect("expected stateless ray hit");
    assert_eq!(hit.id, 7);
    assert!((hit.distance - 2.5).abs() < 1e-4);

    let probe = StaticShape3d::new(&Collider3d::Sphere { radius: 0.5 }).unwrap();
    assert!(
        scene
            .overlaps_shape(
                &probe,
                PhysicsPose3d::new(Vec3::new(2.2, 0.0, 0.0), Quat::IDENTITY),
                StaticQueryFilter::default(),
            )
            .unwrap()
    );
    let contacts = scene
        .shape_contacts(
            &probe,
            PhysicsPose3d::new(Vec3::new(1.8, 0.0, 0.0), Quat::IDENTITY),
            0.3,
            StaticQueryFilter::default(),
        )
        .unwrap();
    assert_eq!(contacts.contacts.len(), 1);
    assert!((contacts.contacts[0].surface_clearance - 0.2).abs() < 1e-3);
}

#[test]
fn baryx_3d_vhacd_convex_decomposition() {
    // Closed unit cube triangulated into 12 triangles.
    let vertices = [
        Vec3::new(-0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, -0.5),
        Vec3::new(0.5, 0.5, -0.5),
        Vec3::new(-0.5, 0.5, -0.5),
        Vec3::new(-0.5, -0.5, 0.5),
        Vec3::new(0.5, -0.5, 0.5),
        Vec3::new(0.5, 0.5, 0.5),
        Vec3::new(-0.5, 0.5, 0.5),
    ];
    let indices = [
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [2, 3, 7],
        [2, 7, 6],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    let compound = nara_physics3d::CompoundCollider3d::decompose_trimesh(&vertices, &indices, 8)
        .expect("VHACD decomposition should succeed on a closed mesh");
    assert!(!compound.parts().is_empty());

    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(5.0, 0.5, 5.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    let body = world
        .spawn((
            RigidBody3d::Dynamic,
            compound,
            Transform::from_xyz(0.0, 2.0, 0.0),
            Velocity3d::default(),
        ))
        .id();
    for _ in 0..60 {
        app.step_fixed(STEP).unwrap();
    }
    let pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    assert!(
        pose.translation.y > 0.35 && pose.translation.y < 0.7,
        "VHACD compound should rest on floor: {pose:?}"
    );
}

#[cfg(feature = "debug-draw")]
#[test]
fn baryx_3d_debug_draw_emits_lines() {
    let mut app = baryx_app();
    app.world_mut().unwrap().spawn((
        RigidBody3d::Dynamic,
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        },
        Transform::from_xyz(0.0, 1.0, 0.0),
    ));
    app.step_fixed(STEP).unwrap();
    let mut draw = nara_render_frame::DebugDraw3d::default();
    let config = nara_physics3d::PhysicsDebugDraw3dConfig::default();
    nara_physics3d::draw_physics_world_3d(
        app.world().resource::<PhysicsWorld3d>(),
        &config,
        &mut draw,
    );
    assert!(
        !draw.lines().is_empty(),
        "expected Baryx 3D debug draw lines"
    );
}
