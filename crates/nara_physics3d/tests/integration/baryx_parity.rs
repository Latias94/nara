use std::time::Duration;

use nara_app::{App, FixedBytes, FixedTime};
#[cfg(feature = "debug-draw")]
use nara_core::Color;
use nara_core::{Quat, Vec3};
use nara_ecs::{Entity, Messages};
use nara_physics3d::{
    CharacterAutostep3d, CharacterConfig3d, CharacterController3d, CharacterMotor3d, CharacterPush,
    CharacterState3d, Collider3d, ColliderOffset3d, CollisionEvent3d, CollisionGroups3d,
    CompoundCollider3d, ContactForceEvent3d, Damping3d, Dominance3d, ExternalImpulse3d,
    ImpactEvent3d, Joint3d, JointKind3d, JointMotor3d, MassProperties3d, Physics3dPlugin,
    PhysicsArea3d, PhysicsAreaEvent3d, PhysicsAreaOverrideMode, PhysicsBackend, PhysicsError3d,
    PhysicsMaterial, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RaycastVehicle3d,
    RigidBody3d, Sensor3d, SensorEvent3d, Sleeping3d, Teleport3d, VehicleInput3d, VehicleWheel3d,
    VehicleWheelState3d, Velocity3d,
    stateless::{
        CollisionError, StaticCollisionScene, StaticQueryFilter, StaticShape3d, shape_collider,
    },
};
use nara_scene::{
    EntityIdentity,
    spatial::{
        ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, SpatialAffineOverride, SpatialPlugin,
        Transform, WorldOriginOffset3d,
    },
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
fn compound_contact_geometry_survives_reversed_spawn_and_restore() {
    use nara_physics3d::ContactEvent3d;
    let run = |reverse: bool, authored: bool, coincident: bool| {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let mut spawn = |upper: bool| {
            let xs = if upper { [2., -2.] } else { [-2., 2.] };
            let offset = if upper && coincident {
                Vec3::Y
            } else {
                Vec3::ZERO
            };
            let parts = xs.map(|x| {
                (
                    PhysicsPose3d::new(Vec3::X * x + offset, Quat::IDENTITY),
                    Collider3d::sphere(0.75),
                )
            });
            let mut body = world.spawn((
                RigidBody3d::KinematicPosition,
                CompoundCollider3d::new(parts).unwrap(),
                Transform::from_xyz(0., if upper && !coincident { 1. } else { 0. }, 0.),
            ));
            if authored {
                body.insert(test_identity(if upper { 2 } else { 1 }));
            }
            body.id()
        };
        let mut ids = [spawn(reverse), spawn(!reverse)];
        if reverse {
            ids.reverse();
        }
        let [a, b] = ids;
        app.step_fixed(STEP).unwrap();
        let events = app.world().resource::<Messages<ContactEvent3d>>();
        assert_eq!(events.len(), 1);
        let event = *events.get_cursor().read(events).next().unwrap();
        assert!(event.started);
        let physics = app.world().resource::<PhysicsWorld3d>();
        let active = physics.contacts_with(a);
        assert_eq!(active.len(), 1);
        let pair = active[0];
        assert_eq!((event.a, event.b), (pair.a, pair.b));
        assert_eq!(
            (event.point, event.normal, event.penetration),
            (pair.point, pair.normal, pair.penetration)
        );
        let checkpoint = physics.capture_checkpoint();
        let mut restored = PhysicsWorld3d::new_baryx();
        restored.try_restore_checkpoint(&checkpoint).unwrap();
        let restored_contacts = restored.contacts_with(a);
        assert_eq!(restored_contacts, active);
        let ordered = restored_contacts[0].ordered_by(|e| e == b);
        assert_eq!((ordered.a, ordered.b), (a, b));
        assert_eq!(ordered.normal, Vec3::Y);
        assert_eq!(ordered.penetration, 0.5);
        (
            ordered.point.to_array().map(f32::to_bits),
            ordered.normal.to_array().map(f32::to_bits),
            ordered.penetration.to_bits(),
        )
    };
    for (authored, coincident) in [(false, false), (false, true), (true, false), (true, true)] {
        let forward = run(false, authored, coincident);
        assert_eq!(forward, run(true, authored, coincident));
        assert_eq!(forward.0[0], (-2.0_f32).to_bits());
    }
}

#[test]
fn baryx_3d_provenance_and_backend_selection() {
    let world = PhysicsWorld3d::new_baryx();
    assert_eq!(world.backend(), PhysicsBackend::Baryx);
    let prov = world.provenance();
    assert_eq!(prov.engine, "baryx-3d");
    assert_eq!(prov.version, "0.7.0");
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

fn test_identity(id: u64) -> EntityIdentity {
    EntityIdentity(format!("00000000-0000-0000-0000-{id:012}").parse().unwrap())
}

fn trigger_rebase(app: &mut App, delta: Vec3) {
    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 1.0;
    settings.grid_snap = 1.0;
    let generation = world.resource::<WorldOriginOffset3d>().generation;
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_translation(delta)))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().generation,
        generation + 1
    );
    assert!(world.despawn(anchor));
}

fn encode_canonical_state(app: &App, entities: &[Entity]) -> Vec<u8> {
    let mut ordered = entities.to_vec();
    ordered.sort_unstable_by_key(|&e| app.world().get::<EntityIdentity>(e).map(|id| id.0));
    let ordinal = |entity| ordered.iter().position(|&e| e == entity).map(|i| i as u64);
    let mut out = FixedBytes::new(&ordinal);
    app.world()
        .resource::<PhysicsWorld3d>()
        .encode_solver_state(&ordered, &mut out);
    out.try_finish().expect("canonical FixedBytes must finish")
}

#[test]
fn baryx_3d_determinism_and_rollback_checkpoint_round_trip() {
    fn setup() -> (App, Entity, Entity) {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let floor = world
            .spawn((
                test_identity(1),
                RigidBody3d::Static,
                Collider3d::Cuboid {
                    half_extents: Vec3::new(10.0, 0.5, 10.0),
                },
                Transform::from_xyz(0.0, -0.5, 0.0),
            ))
            .id();
        // Start at y = 1.2 so the sphere impacts and settles on the floor BEFORE checkpoint capture.
        let body = world
            .spawn((
                test_identity(2),
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                Transform::from_xyz(0.0, 1.2, 0.0),
                Velocity3d {
                    linear: Vec3::new(1.5, 0.0, -0.5),
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        (app, floor, body)
    }

    let (mut run_a, floor_a, body_a) = setup();
    let (mut run_b, floor_b, body_b) = setup();
    for _ in 0..45 {
        run_a.step_fixed(STEP).unwrap();
        run_b.step_fixed(STEP).unwrap();
    }
    let digest_a = run_a
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest()
        .expect("baryx state digest must be Some");
    let digest_b = run_b
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest()
        .expect("baryx state digest must be Some");
    assert_eq!(digest_a, digest_b);
    assert_eq!(
        encode_canonical_state(&run_a, &[floor_a, body_a]),
        encode_canonical_state(&run_b, &[floor_b, body_b])
    );

    let (mut app, floor, body) = setup();
    for _ in 0..35 {
        app.step_fixed(STEP).unwrap();
    }
    // Confirm the sphere actually contacted and settled on the ground before checkpointing!
    let mid_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    assert!(
        mid_pose.translation.y < 0.7,
        "sphere must have contacted floor before checkpoint, got {mid_pose:?}"
    );
    assert!(
        !app.world()
            .resource::<PhysicsWorld3d>()
            .contact_manifolds(floor, body)
            .is_empty(),
        "sphere must have active ground contact manifold at checkpoint"
    );

    let cp = app
        .world()
        .resource::<PhysicsWorld3d>()
        .try_capture_checkpoint()
        .expect("checkpoint capture must succeed");
    assert_eq!(cp.backend(), PhysicsBackend::Baryx);
    let saved_tf = *app.world().get::<Transform>(body).unwrap();
    let saved_vel = *app.world().get::<Velocity3d>(body).unwrap();
    let saved_time = *app.world().resource::<FixedTime>();
    let mid_digest = app
        .world()
        .resource::<PhysicsWorld3d>()
        .baryx_state_digest()
        .expect("mid digest");
    let mid_bytes = encode_canonical_state(&app, &[floor, body]);

    let mut expected_ticks = Vec::new();
    for _ in 0..25 {
        app.step_fixed(STEP).unwrap();
        expected_ticks.push((
            app.world()
                .resource::<PhysicsWorld3d>()
                .baryx_state_digest()
                .expect("step digest"),
            app.world()
                .resource::<PhysicsWorld3d>()
                .body_pose(body)
                .unwrap(),
            encode_canonical_state(&app, &[floor, body]),
        ));
    }

    {
        let world = app.world_mut().unwrap();
        *world.get_mut::<Transform>(body).unwrap() = saved_tf;
        *world.get_mut::<Velocity3d>(body).unwrap() = saved_vel;
        *world.resource_mut::<FixedTime>() = saved_time;
        world
            .resource_mut::<PhysicsWorld3d>()
            .try_restore_checkpoint(&cp)
            .expect("checkpoint restore must succeed");
    }
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .baryx_state_digest()
            .expect("restored digest"),
        mid_digest
    );
    assert_eq!(encode_canonical_state(&app, &[floor, body]), mid_bytes);

    for (tick_idx, (exp_digest, exp_pose, exp_bytes)) in expected_ticks.into_iter().enumerate() {
        app.step_fixed(STEP).unwrap();
        let got_digest = app
            .world()
            .resource::<PhysicsWorld3d>()
            .baryx_state_digest()
            .expect("replayed digest");
        let got_pose = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(body)
            .unwrap();
        let got_bytes = encode_canonical_state(&app, &[floor, body]);
        assert_eq!(got_digest, exp_digest, "digest diverged at tick {tick_idx}");
        assert_eq!(got_pose, exp_pose, "pose diverged at tick {tick_idx}");
        assert_eq!(
            got_bytes, exp_bytes,
            "canonical state diverged at tick {tick_idx}"
        );
    }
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
                holes: None,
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
fn baryx_3d_two_sensors_survive_uniform_rebase_and_cross_instance_restore() {
    fn scene(x: f32) -> (App, Entity, Entity) {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let mut spawn = |mode: RigidBody3d, x| {
            world
                .spawn((
                    mode,
                    Sensor3d,
                    Collider3d::Sphere { radius: 1.0 },
                    Transform::from_xyz(x, 0.0, 0.0),
                ))
                .id()
        };
        let a = spawn(RigidBody3d::Static, x);
        let b = spawn(RigidBody3d::Dynamic, x + 1.0);
        (app, a, b)
    }
    let (mut app, a, b) = scene(130.0);
    let check = |app: &App| {
        let physics = app.world().resource::<PhysicsWorld3d>();
        for entity in [a, b] {
            let contacts = physics.contacts_with(entity);
            assert_eq!(contacts.len(), 1);
            assert!(contacts[0].is_sensor);
        }
        assert!(physics.contact_manifolds(a, b).is_empty());
        let center = physics.body_pose(a).unwrap().translation;
        for include_sensors in [false, true] {
            let filter = PhysicsQueryFilter3d {
                include_sensors,
                exclude: Some(a),
                ..Default::default()
            };
            let hits = physics.overlap_sphere(center, 0.5, filter).unwrap();
            if include_sensors {
                assert_eq!(hits, [b]);
            } else {
                assert!(hits.is_empty());
            }
        }
    };
    app.step_fixed(STEP).unwrap();
    check(&app);
    let mut cursor = nara_ecs::MessageCursor::default();
    let mut events = cursor.read(app.world().resource::<Messages<SensorEvent3d>>());
    assert!(matches!(events.next(), Some(SensorEvent3d::Entered { .. })));
    assert!(events.next().is_none());
    trigger_rebase(&mut app, Vec3::X * 128.0);
    check(&app);
    app.step_fixed(STEP).unwrap();
    check(&app);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<SensorEvent3d>>())
            .count(),
        0
    );
    let cp = app
        .world()
        .resource::<PhysicsWorld3d>()
        .try_capture_checkpoint()
        .unwrap();
    let (mut restored, c, d) = scene(2.0);
    assert_eq!((a, b), (c, d));
    restored
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .try_restore_checkpoint(&cp)
        .unwrap();
    check(&restored);
    restored.step_fixed(STEP).unwrap();
    check(&restored);
    assert!(
        restored
            .world()
            .resource::<Messages<SensorEvent3d>>()
            .is_empty()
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

// ============================================================================
// Wave 104-C 3D Audit Regression Suite (All 3D P1 & P2 Fixes)
// ============================================================================

#[cfg(feature = "rapier")]
#[test]
fn baryx_3d_explicit_plugin_rejects_mismatched_preexisting_world_while_default_preserves_it() {
    // Explicit Baryx plugin rejects pre-existing Rapier world.
    let mut app = App::new();
    app.insert_resource(PhysicsWorld3d::new_rapier()).unwrap();
    assert!(app.add_plugin(Physics3dPlugin::baryx()).is_err());

    // Explicit Rapier plugin rejects pre-existing Baryx world.
    let mut app = App::new();
    app.insert_resource(PhysicsWorld3d::new_baryx()).unwrap();
    assert!(app.add_plugin(Physics3dPlugin::rapier()).is_err());

    // Default plugin preserves pre-configured Baryx world.
    let mut app = App::new();
    app.insert_resource(PhysicsWorld3d::new_baryx()).unwrap();
    app.add_plugin(Physics3dPlugin).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().backend(),
        PhysicsBackend::Baryx
    );
}

#[test]
fn baryx_3d_checkpoint_exposes_backend_and_handles_cross_backend_without_panic() {
    let mut baryx = PhysicsWorld3d::new_baryx();
    let cp = baryx.try_capture_checkpoint().unwrap();
    assert_eq!(cp.backend(), PhysicsBackend::Baryx);
    baryx.try_restore_checkpoint(&cp).unwrap();

    #[cfg(feature = "rapier")]
    {
        let mut rapier = PhysicsWorld3d::new_rapier();
        assert_eq!(
            rapier.try_restore_checkpoint(&cp),
            Err(PhysicsError3d::CheckpointBackendMismatch {
                world: PhysicsBackend::Rapier,
                checkpoint: PhysicsBackend::Baryx,
            })
        );
        assert_eq!(rapier.backend(), PhysicsBackend::Rapier);
        // Non-fallible restore replaces cleanly without panicking (matching 2D contract).
        rapier.restore_checkpoint(&cp);
        assert_eq!(rapier.backend(), PhysicsBackend::Baryx);
    }
}

#[test]
fn baryx_3d_canonical_solver_state_matches_across_reverse_entity_order_and_extra_entities() {
    fn build(reverse: bool, extra_dummies: usize) -> (App, Vec<Entity>) {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        for _ in 0..extra_dummies {
            world.spawn_empty();
        }
        let specs = [
            (
                10u64,
                RigidBody3d::Static,
                Collider3d::Cuboid {
                    half_extents: Vec3::new(10.0, 0.5, 10.0),
                },
                Vec3::new(128.0, -0.5, 0.0),
                false,
            ),
            (
                20u64,
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Vec3::new(128.0, 0.5, 0.0),
                false,
            ),
            (
                30u64,
                RigidBody3d::KinematicPosition,
                Collider3d::Sphere { radius: 0.6 },
                Vec3::new(131.0, 0.5, 0.0),
                true,
            ),
            (
                40u64,
                RigidBody3d::KinematicPosition,
                Collider3d::Sphere { radius: 0.6 },
                Vec3::new(131.5, 0.5, 0.0),
                false,
            ),
        ];
        let iter: Vec<_> = if reverse {
            specs.into_iter().rev().collect()
        } else {
            specs.into_iter().collect()
        };
        let mut entities = Vec::new();
        for (uuid, rb, col, pos, is_sensor) in iter {
            let mut cmd = world.spawn((
                test_identity(uuid),
                rb,
                col,
                Transform::from_translation(pos),
            ));
            if is_sensor {
                cmd.insert(Sensor3d);
            }
            if rb == RigidBody3d::Dynamic {
                cmd.insert(Velocity3d::default());
            }
            entities.push(cmd.id());
        }
        for _ in 0..10 {
            app.step_fixed(STEP).unwrap();
        }
        // Trigger origin rebase to populate `pending_rebase_contacts` as well.
        trigger_rebase(&mut app, Vec3::new(128.0, 0.0, 0.0));
        (app, entities)
    }

    let (app_fwd, ent_fwd) = build(false, 0);
    let (app_rev, ent_rev) = build(true, 17);
    let bytes_fwd = encode_canonical_state(&app_fwd, &ent_fwd);
    let bytes_rev = encode_canonical_state(&app_rev, &ent_rev);
    assert_eq!(
        bytes_fwd, bytes_rev,
        "canonical solver bytes must be identical regardless of Entity spawn order or dummy entities"
    );
}

#[test]
fn baryx_3d_canonical_solver_state_distinguishes_same_visible_state_different_history() {
    // 1. Sleep timer divergence: identical pose/vel/awake, different accumulated sleep time.
    let spawn_zero_g_box = || {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let e = app
            .world_mut()
            .unwrap()
            .spawn((
                test_identity(101),
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Transform::IDENTITY,
                Velocity3d::default(),
            ))
            .id();
        (app, e)
    };
    let (mut fresh_app, fresh_e) = spawn_zero_g_box();
    let (mut aged_app, aged_e) = spawn_zero_g_box();
    fresh_app.step_fixed(STEP).unwrap();
    for _ in 0..15 {
        aged_app.step_fixed(STEP).unwrap();
    }
    assert_eq!(
        fresh_app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(fresh_e),
        aged_app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(aged_e)
    );
    assert_ne!(
        encode_canonical_state(&fresh_app, &[fresh_e]),
        encode_canonical_state(&aged_app, &[aged_e]),
        "canonical state must distinguish bodies with different sleep timers"
    );

    // 2. KinematicPosition velocity history divergence: identical final pose, one moved last step.
    let mut kin_still = baryx_app();
    let e_still = kin_still
        .world_mut()
        .unwrap()
        .spawn((
            test_identity(201),
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(1.0, 0.0, 0.0),
        ))
        .id();
    kin_still.step_fixed(STEP).unwrap();

    let mut kin_moved = baryx_app();
    let e_moved = kin_moved
        .world_mut()
        .unwrap()
        .spawn((
            test_identity(201),
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(0.5, 0.0, 0.0),
        ))
        .id();
    kin_moved.step_fixed(STEP).unwrap();
    kin_moved
        .world_mut()
        .unwrap()
        .get_mut::<Transform>(e_moved)
        .unwrap()
        .translation
        .x = 1.0;
    kin_moved.step_fixed(STEP).unwrap();
    assert_eq!(
        kin_still
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(e_still),
        kin_moved
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(e_moved)
    );
    assert_ne!(
        encode_canonical_state(&kin_still, &[e_still]),
        encode_canonical_state(&kin_moved, &[e_moved]),
        "canonical state must distinguish KinematicPosition bodies with different committed velocity"
    );
}

#[test]
fn baryx_3d_origin_rebase_tick_by_tick_rollback_matches() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            test_identity(301),
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(15.0, 0.5, 15.0),
            },
            Transform::from_xyz(128.0, -0.5, 0.0),
        ))
        .id();
    let ball = world
        .spawn((
            test_identity(302),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(128.0, 1.0, 0.0),
            Velocity3d {
                linear: Vec3::new(1.0, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    trigger_rebase(&mut app, Vec3::new(128.0, 0.0, 0.0));
    let cp = app
        .world()
        .resource::<PhysicsWorld3d>()
        .try_capture_checkpoint()
        .unwrap();
    let saved_floor_tf = *app.world().get::<Transform>(floor).unwrap();
    let saved_ball_tf = *app.world().get::<Transform>(ball).unwrap();
    let saved_ball_vel = *app.world().get::<Velocity3d>(ball).unwrap();
    let saved_time = *app.world().resource::<FixedTime>();

    let mut expected = Vec::new();
    for _ in 0..20 {
        app.step_fixed(STEP).unwrap();
        expected.push((
            app.world()
                .resource::<PhysicsWorld3d>()
                .body_pose(ball)
                .unwrap(),
            encode_canonical_state(&app, &[floor, ball]),
        ));
    }

    {
        let world = app.world_mut().unwrap();
        *world.get_mut::<Transform>(floor).unwrap() = saved_floor_tf;
        *world.get_mut::<Transform>(ball).unwrap() = saved_ball_tf;
        *world.get_mut::<Velocity3d>(ball).unwrap() = saved_ball_vel;
        *world.resource_mut::<FixedTime>() = saved_time;
        world
            .resource_mut::<PhysicsWorld3d>()
            .try_restore_checkpoint(&cp)
            .unwrap();
    }

    for (tick, (exp_pose, exp_bytes)) in expected.into_iter().enumerate() {
        app.step_fixed(STEP).unwrap();
        let got_pose = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(ball)
            .unwrap();
        let got_bytes = encode_canonical_state(&app, &[floor, ball]);
        assert_eq!(got_pose, exp_pose, "rebased pose diverged at tick {tick}");
        assert_eq!(
            got_bytes, exp_bytes,
            "rebased canonical state diverged at tick {tick}"
        );
    }
}

#[test]
fn baryx_3d_preserves_custom_mass_across_groups_sensor_and_offset_edits() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            MassProperties3d {
                mass: nara_physics3d::ColliderMass3d::Mass(10.0),
                center_of_mass: Some(Vec3::new(0.1, 0.2, 0.0)),
            },
            CollisionGroups3d::ALL,
            ColliderOffset3d::default(),
            Transform::IDENTITY,
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    // Edit CollisionGroups3d (triggers `set_shape_filter` -> `clear_mass_override` in baryx-3d).
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(CollisionGroups3d::new(1 << 2, 1 << 2));
    app.step_fixed(STEP).unwrap();

    // Toggle Sensor3d on and off, and shift ColliderOffset3d.
    app.world_mut().unwrap().entity_mut(body).insert(Sensor3d);
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<Sensor3d>()
        .insert(ColliderOffset3d(PhysicsPose3d::new(
            Vec3::new(0.0, 0.1, 0.0),
            Quat::IDENTITY,
        )));
    app.step_fixed(STEP).unwrap();

    // Apply central impulse of 10.0 N·s -> velocity must be ~1.0 m/s (NOT 10.0 m/s from default mass 1.0!).
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert(ExternalImpulse3d {
            impulse: Vec3::X * 10.0,
            torque_impulse: Vec3::ZERO,
        });
    app.step_fixed(STEP).unwrap();
    let vel = app.world().get::<Velocity3d>(body).unwrap().linear;
    assert!(
        (vel.x - 1.0).abs() < 0.05,
        "custom mass 10.0 must survive groups/sensor/offset edits, got vel={vel:?}"
    );
}

#[test]
fn baryx_3d_same_frame_static_trimesh_to_dynamic_sphere_migration() {
    let mut app = baryx_app();
    let mesh = Collider3d::TriMesh {
        vertices: vec![
            Vec3::new(-1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(-1.0, 0.0, 1.0),
        ]
        .into(),
        indices: vec![[0, 1, 2], [0, 2, 3]].into(),
    };
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            mesh,
            Transform::from_xyz(0.0, 5.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().body_error(entity),
        None
    );

    // Same-frame transition from Static TriMesh -> Dynamic Sphere!
    app.world_mut().unwrap().entity_mut(entity).insert((
        RigidBody3d::Dynamic,
        Collider3d::Sphere { radius: 0.5 },
        Velocity3d::default(),
    ));
    for _ in 0..20 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(physics.body_error(entity), None);
    let pose = physics.body_pose(entity).unwrap();
    assert!(
        pose.translation.y < 4.6,
        "migrated Dynamic Sphere must fall under gravity, got {pose:?}"
    );
}

#[test]
fn baryx_3d_damped_body_naturally_sleeps_and_parked_damped_vehicle_stays_asleep() {
    // 1. Damped body in zero gravity must naturally sleep (damping must NOT reset sleep timer each tick).
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Damping3d {
                linear: 0.5,
                angular: 0.5,
            },
            Sleeping3d::default(),
            Transform::IDENTITY,
            Velocity3d::default(),
        ))
        .id();
    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(
        app.world().get::<Sleeping3d>(body).unwrap().sleeping,
        "damped body in zero gravity must naturally fall asleep"
    );

    // 2. Parked vehicle with non-zero damping must sleep AND stay asleep on subsequent ticks.
    let mut vapp = baryx_app();
    let world = vapp.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(30.0, 0.5, 30.0),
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
            Damping3d {
                linear: 0.25,
                angular: 0.25,
            },
            Sleeping3d::default(),
            Transform::from_xyz(0.0, 0.85, 0.0),
            Velocity3d::default(),
            RaycastVehicle3d::default(),
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
        ))
        .id();
    for (mount, axle, steerable) in [
        (Vec3::new(-0.85, -0.1, -1.2), 0, true),
        (Vec3::new(0.85, -0.1, -1.2), 0, true),
        (Vec3::new(-0.85, -0.1, 1.2), 1, false),
        (Vec3::new(0.85, -0.1, 1.2), 1, false),
    ] {
        world.spawn((
            ChildOf(chassis),
            VehicleWheel3d {
                mount,
                axle,
                steerable,
                ..Default::default()
            },
            Transform::from_translation(mount),
        ));
    }
    for _ in 0..240 {
        vapp.step_fixed(STEP).unwrap();
    }
    assert!(
        vapp.world().get::<Sleeping3d>(chassis).unwrap().sleeping,
        "parked damped vehicle must fall asleep and remain asleep"
    );
    for _ in 0..10 {
        vapp.step_fixed(STEP).unwrap();
        assert!(
            vapp.world().get::<Sleeping3d>(chassis).unwrap().sleeping,
            "parked damped vehicle must NOT be woken on subsequent ticks"
        );
    }
}

#[test]
fn baryx_3d_body_without_sleeping_component_writes_back_on_natural_sleep_tick() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    // No `Sleeping3d` component attached!
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::IDENTITY,
            // Undamped drift can exceed Baryx's displacement window even below the speed threshold.
            Damping3d {
                linear: 0.5,
                angular: 0.0,
            },
            Velocity3d {
                linear: Vec3::new(0.01, 0.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Velocity3d>(body).unwrap().linear.x > 0.0);
    for _ in 1..90 {
        app.step_fixed(STEP).unwrap();
    }
    let committed_pose = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(body)
        .unwrap();
    let ecs_tf = *app.world().get::<Transform>(body).unwrap();
    let ecs_vel = *app.world().get::<Velocity3d>(body).unwrap();
    assert_eq!(
        ecs_tf.translation, committed_pose.translation,
        "final pose on sleep transition tick must be written back to Transform"
    );
    assert_eq!(
        ecs_vel.linear,
        Vec3::ZERO,
        "zeroed velocity on sleep transition tick must be written back even without Sleeping3d"
    );
}

#[test]
fn baryx_3d_rejects_nonzero_dominance_with_typed_error() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let ok_entity = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Dominance3d(0),
            Transform::IDENTITY,
        ))
        .id();
    let err_entity = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Dominance3d(5),
            Transform::from_xyz(3.0, 0.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(physics.body_error(ok_entity), None);
    assert_eq!(
        physics.body_error(err_entity),
        Some(PhysicsError3d::UnsupportedDominance)
    );
}

#[test]
fn baryx_3d_compound_partial_subshape_exit_keeps_contact_and_sensor_alive() {
    let compound = CompoundCollider3d::new(vec![
        (
            PhysicsPose3d::new(Vec3::new(-0.6, 0.0, 0.0), Quat::IDENTITY),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.5, 0.5),
            },
        ),
        (
            PhysicsPose3d::new(Vec3::new(0.6, 0.0, 0.0), Quat::IDENTITY),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.5, 0.5),
            },
        ),
    ])
    .unwrap();

    // 1. Compound sensor: visitor enters both parts, leaves left part while staying in right part.
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let sensor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            compound.clone(),
            Sensor3d,
            Transform::IDENTITY,
        ))
        .id();
    let visitor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.3, 0.3),
            },
            Transform::IDENTITY, // spans [-0.5, 0.5] -> overlaps BOTH left [-1.1,-0.1] and right [0.1,1.1]
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let entered: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent3d>>()
        .drain()
        .collect();
    assert_eq!(entered.len(), 1);
    assert!(matches!(entered[0], SensorEvent3d::Entered { .. }));

    // Move visitor to x = 0.7 -> exits left part, STILL overlaps right part [0.1, 1.1]!
    {
        let world = app.world_mut().unwrap();
        world
            .entity_mut(visitor)
            .insert((Transform::from_xyz(0.7, 0.0, 0.0), Teleport3d));
    }
    app.step_fixed(STEP).unwrap();
    assert!(
        (app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(visitor)
            .unwrap()
            .translation
            .x
            - 0.7)
            .abs()
            < 1e-3
    );
    let mid_events: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent3d>>()
        .drain()
        .collect();
    assert!(
        mid_events.is_empty(),
        "leaving one sub-shape must NOT emit Exited while another sub-shape still overlaps: {mid_events:?}"
    );
    assert!(
        !app.world()
            .resource::<PhysicsWorld3d>()
            .committed_contacts()
            .is_empty(),
        "committed_contacts must retain active pair during partial exit"
    );

    // Move visitor fully out to x = 5.0 -> NOW Exited must fire once!
    {
        let world = app.world_mut().unwrap();
        world
            .entity_mut(visitor)
            .insert((Transform::from_xyz(5.0, 0.0, 0.0), Teleport3d));
    }
    app.step_fixed(STEP).unwrap();
    let exit_events: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent3d>>()
        .drain()
        .collect();
    assert_eq!(exit_events.len(), 1);
    assert!(matches!(exit_events[0], SensorEvent3d::Exited { .. }));
    let _ = sensor;

    // 2. Compound solid floor: dynamic wide bar resting across both parts slides onto right part only.
    let mut solid_app = baryx_app();
    let floor = solid_app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            compound,
            Transform::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    let bar = solid_app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.25, 0.25),
            },
            Transform::from_xyz(0.0, 0.25, 0.0),
            Velocity3d::default(),
        ))
        .id();
    for _ in 0..5 {
        solid_app.step_fixed(STEP).unwrap();
    }
    solid_app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<CollisionEvent3d>>()
        .clear();
    solid_app
        .world_mut()
        .unwrap()
        .entity_mut(bar)
        .insert((Transform::from_xyz(0.65, 0.25, 0.0), Teleport3d));
    solid_app.step_fixed(STEP).unwrap();
    assert!(
        (solid_app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(bar)
            .unwrap()
            .translation
            .x
            - 0.65)
            .abs()
            < 0.05
    );
    let solid_events: Vec<_> = solid_app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<CollisionEvent3d>>()
        .drain()
        .collect();
    assert!(
        solid_events.is_empty(),
        "leaving one solid sub-shape while touching the second must NOT emit Stopped: {solid_events:?}"
    );
    assert!(
        !solid_app
            .world()
            .resource::<PhysicsWorld3d>()
            .contacts_with(floor)
            .is_empty()
    );
    // Now teleport bar completely away -> Stopped must fire once!
    solid_app
        .world_mut()
        .unwrap()
        .entity_mut(bar)
        .insert((Transform::from_xyz(5.0, 2.0, 0.0), Teleport3d));
    solid_app.step_fixed(STEP).unwrap();
    let final_solid_events: Vec<_> = solid_app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<CollisionEvent3d>>()
        .drain()
        .collect();
    assert_eq!(final_solid_events.len(), 1);
    assert!(matches!(
        final_solid_events[0],
        CollisionEvent3d::Stopped { .. }
    ));
}

#[test]
fn baryx_3d_contact_manifolds_distinct_witnesses_and_compound_local_anchors() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let floor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            CompoundCollider3d::new(vec![(
                PhysicsPose3d::new(Vec3::new(0.0, 1.0, 0.0), Quat::IDENTITY),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(4.0, 0.5, 4.0),
                },
            )])
            .unwrap(),
            Transform::from_xyz(0.0, -1.5, 0.0), // part center at y = -0.5, top face at y = 0.0
        ))
        .id();
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::from_xyz(0.0, 0.45, 0.0), // initial penetration 0.05
            Velocity3d {
                linear: Vec3::new(0.0, -2.0, 0.0),
                angular: Vec3::ZERO,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let fwd = physics.contact_manifolds(floor, ball);
    let rev = physics.contact_manifolds(ball, floor);
    assert_eq!(
        fwd, rev,
        "contact_manifolds must be symmetric in argument order"
    );
    assert!(!fwd.is_empty());
    let m = &fwd[0];
    assert!(!m.points.is_empty());
    for pt in &m.points {
        let proj = (pt.world_b - pt.world_a).dot(m.normal);
        assert!(
            (proj - pt.distance).abs() < 1.0e-4,
            "(world_b - world_a).dot(normal)={proj} != distance={}",
            pt.distance
        );
        if pt.distance.abs() > 1.0e-4 {
            assert_ne!(
                pt.world_a, pt.world_b,
                "penetrating/separated witnesses must be distinct points"
            );
        }
        // Floor compound part top face is at collider-local y = +1.5 (NOT sub-shape local +0.5!).
        let floor_local = if m.a == floor { pt.local_a } else { pt.local_b };
        assert!(
            (floor_local.y - 1.5).abs() < 0.05,
            "compound anchor must be in public collider-local space (~1.5), got {floor_local:?}"
        );
    }
}

#[test]
fn baryx_3d_contact_telemetry_excludes_sleeping_sums_vectors_and_reports_honest_friction_flag() {
    // 1. Resting mass on floor: full weight ~m*g while awake, ZERO forces/impacts once sleeping,
    // and honest `tangent_impulse_is_accumulated == false` even with per-contact friction enabled.
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .enable_per_contact_friction();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(10.0, 0.5, 10.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    let block = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            MassProperties3d::mass(2.0),
            Sleeping3d::default(),
            Transform::from_xyz(0.0, 0.5, 0.0),
            Velocity3d::default(),
        ))
        .id();

    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let awake_forces: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<ContactForceEvent3d>>()
        .drain()
        .collect();
    let awake_impacts: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<ImpactEvent3d>>()
        .drain()
        .collect();
    assert!(!awake_forces.is_empty());
    let expected_weight = 2.0 * 9.81;
    let last_force = awake_forces.last().unwrap();
    assert!(
        (last_force.total_force.y.abs() - expected_weight).abs() < 3.0,
        "resting force should report full ~m*g ({expected_weight}), got {:?}",
        last_force.total_force
    );
    assert!(
        awake_impacts
            .iter()
            .all(|ev| !ev.tangent_impulse_is_accumulated),
        "Baryx 3D must not set tangent_impulse_is_accumulated=true"
    );

    // Step until block sleeps, then confirm sleeping manifolds emit ZERO forces and impacts.
    for _ in 0..120 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(app.world().get::<Sleeping3d>(block).unwrap().sleeping);
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<ContactForceEvent3d>>()
        .clear();
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<ImpactEvent3d>>()
        .clear();
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .resource::<Messages<ContactForceEvent3d>>()
            .is_empty(),
        "sleeping cached manifold must NOT emit ContactForceEvent3d"
    );
    assert!(
        app.world().resource::<Messages<ImpactEvent3d>>().is_empty(),
        "sleeping cached manifold must NOT emit ImpactEvent3d"
    );

    // 2. Symmetric V-trough compound floor: opposite horizontal normals cancel in `total_force`
    // while `total_force_magnitude` sums scalar magnitudes!
    let mut trough_app = baryx_app();
    let angle = std::f32::consts::FRAC_PI_4;
    let trough = CompoundCollider3d::new(vec![
        (
            PhysicsPose3d::new(Vec3::new(-1.0, 0.0, 0.0), Quat::from_rotation_z(-angle)),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 0.25, 2.0),
            },
        ),
        (
            PhysicsPose3d::new(Vec3::new(1.0, 0.0, 0.0), Quat::from_rotation_z(angle)),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 0.25, 2.0),
            },
        ),
    ])
    .unwrap();
    let world = trough_app.world_mut().unwrap();
    world.spawn((RigidBody3d::Static, trough, Transform::IDENTITY));
    world.spawn((
        RigidBody3d::Dynamic,
        Collider3d::Sphere { radius: 0.5 },
        MassProperties3d::mass(2.0),
        Transform::from_xyz(0.0, 0.3, 0.0),
        Velocity3d::default(),
    ));
    for _ in 0..20 {
        trough_app.step_fixed(STEP).unwrap();
    }
    let forces: Vec<_> = trough_app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<ContactForceEvent3d>>()
        .drain()
        .collect();
    let last = forces.last().expect("expected trough contact force");
    assert!(
        last.total_force.x.abs() < last.total_force.y.abs() * 0.25,
        "V-trough vector force should sum opposite horizontal normals near zero: {:?}",
        last.total_force
    );
    assert!(
        last.total_force.length() < last.total_force_magnitude * 0.9,
        "vector sum magnitude ({}) must be strictly smaller than scalar sum ({})",
        last.total_force.length(),
        last.total_force_magnitude
    );
}

#[test]
fn baryx_3d_static_scene_concave_and_thin_cuboid_queries() {
    let near_sphere =
        shape_collider(&Collider3d::Sphere { radius: 0.5 }, PhysicsPose3d::IDENTITY).unwrap();
    let far_sphere = shape_collider(
        &Collider3d::Sphere { radius: 0.5 },
        PhysicsPose3d::new(Vec3::new(100.0, 0.0, 0.0), Quat::IDENTITY),
    )
    .unwrap();
    let mesh_col = Collider3d::TriMesh {
        vertices: vec![
            Vec3::new(-1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(-1.0, 0.0, 1.0),
        ]
        .into(),
        indices: vec![[0, 1, 2], [0, 2, 3]].into(),
    };
    let far_mesh = shape_collider(
        &mesh_col,
        PhysicsPose3d::new(Vec3::new(20.0, 0.0, 0.0), Quat::IDENTITY),
    )
    .unwrap();
    let scene =
        StaticCollisionScene::with_ids_baryx([(1, near_sphere), (2, far_sphere), (3, far_mesh)])
            .unwrap();

    // Thin cuboid (converted to TriMesh internally!) overlapping near_sphere.
    let thin_box = StaticShape3d::new(&Collider3d::Cuboid {
        half_extents: Vec3::new(1.0, 0.001, 1.0),
    })
    .unwrap();
    assert_eq!(
        scene.overlaps_shape(
            &thin_box,
            PhysicsPose3d::IDENTITY,
            StaticQueryFilter::default()
        ),
        Ok(true)
    );
    let contacts = scene
        .shape_contacts(
            &thin_box,
            PhysicsPose3d::IDENTITY,
            0.0,
            StaticQueryFilter::default(),
        )
        .unwrap();
    assert_eq!(contacts.contacts.len(), 1);
    assert_eq!(contacts.contacts[0].id, 1);
    assert!(
        contacts.unsupported_ids.is_empty(),
        "distant unrelated colliders must NOT be marked unsupported: {:?}",
        contacts.unsupported_ids
    );

    // Explicit TriMesh query vs near_sphere succeeds; vs far_mesh returns UnsupportedShapePair.
    let mesh_probe = StaticShape3d::new(&mesh_col).unwrap();
    assert_eq!(
        scene.overlaps_shape(
            &mesh_probe,
            PhysicsPose3d::IDENTITY,
            StaticQueryFilter::default()
        ),
        Ok(true)
    );
    assert_eq!(
        scene.overlaps_shape(
            &mesh_probe,
            PhysicsPose3d::new(Vec3::new(20.0, 0.0, 0.0), Quat::IDENTITY),
            StaticQueryFilter::default(),
        ),
        Err(CollisionError::UnsupportedShapePair)
    );
}

#[test]
fn baryx_3d_vehicle_quiet_time_respects_coupled_island_and_external_impulse() {
    // 1. Stationary vehicle coupled via Spherical joint to a spinning dynamic body must NOT
    // force-sleep the spinning coupled body.
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(30.0, 0.5, 30.0),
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
            Sleeping3d::default(),
            Transform::from_xyz(0.0, 0.85, 0.0),
            Velocity3d::default(),
            RaycastVehicle3d::default(),
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
        ))
        .id();
    for (mount, axle, steerable) in [
        (Vec3::new(-0.85, -0.1, -1.2), 0, true),
        (Vec3::new(0.85, -0.1, -1.2), 0, true),
        (Vec3::new(-0.85, -0.1, 1.2), 1, false),
        (Vec3::new(0.85, -0.1, 1.2), 1, false),
    ] {
        world.spawn((
            ChildOf(chassis),
            VehicleWheel3d {
                mount,
                axle,
                steerable,
                ..Default::default()
            },
            Transform::from_translation(mount),
        ));
    }
    let spinner = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.25 },
            MassProperties3d::mass(1.0),
            Sleeping3d::default(),
            Transform::from_xyz(0.0, 2.0, 0.0),
            Velocity3d {
                linear: Vec3::ZERO,
                angular: Vec3::new(0.0, 12.0, 0.0),
            },
        ))
        .id();
    world.spawn(
        Joint3d::new(chassis, spinner, JointKind3d::Spherical).with_frames(
            PhysicsPose3d::new(Vec3::Y * 1.15, Quat::IDENTITY),
            PhysicsPose3d::IDENTITY,
        ),
    );
    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(
        !app.world().get::<Sleeping3d>(spinner).unwrap().sleeping,
        "stationary vehicle quiet_time must NOT force-sleep a coupled spinning body"
    );
    assert!(
        app.world().get::<Velocity3d>(spinner).unwrap().angular.y > 5.0,
        "coupled spinning body must remain spinning"
    );

    // 2. Small external impulse on a sleeping parked vehicle resets quiet_time so it stays awake
    // rather than immediately re-sleeping on the next tick.
    let mut vapp = baryx_app();
    let world = vapp.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(30.0, 0.5, 30.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    let car = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.85, 0.35, 1.8),
            },
            MassProperties3d::mass(1_000.0),
            Sleeping3d::default(),
            Transform::from_xyz(0.0, 0.85, 0.0),
            Velocity3d::default(),
            RaycastVehicle3d::default(),
            VehicleInput3d {
                brake: 1.0,
                ..Default::default()
            },
        ))
        .id();
    for (mount, axle, steerable) in [
        (Vec3::new(-0.85, -0.1, -1.2), 0, true),
        (Vec3::new(0.85, -0.1, -1.2), 0, true),
        (Vec3::new(-0.85, -0.1, 1.2), 1, false),
        (Vec3::new(0.85, -0.1, 1.2), 1, false),
    ] {
        world.spawn((
            ChildOf(car),
            VehicleWheel3d {
                mount,
                axle,
                steerable,
                ..Default::default()
            },
            Transform::from_translation(mount),
        ));
    }
    for _ in 0..240 {
        vapp.step_fixed(STEP).unwrap();
    }
    assert!(vapp.world().get::<Sleeping3d>(car).unwrap().sleeping);
    // Impulse gives dv = 0.02 (< 0.05 threshold), which must reset quiet_time and keep car awake!
    vapp.world_mut()
        .unwrap()
        .entity_mut(car)
        .insert(ExternalImpulse3d {
            impulse: Vec3::new(20.0, 0.0, 0.0),
            torque_impulse: Vec3::ZERO,
        });
    vapp.step_fixed(STEP).unwrap();
    assert!(
        !vapp.world().get::<Sleeping3d>(car).unwrap().sleeping,
        "external impulse must wake vehicle and reset quiet_time"
    );
    vapp.step_fixed(STEP).unwrap();
    assert!(
        !vapp.world().get::<Sleeping3d>(car).unwrap().sleeping,
        "reset quiet_time must prevent immediate re-sleep on the following tick"
    );
}

#[test]
fn baryx_3d_dynamic_sensor_honors_explicit_mass_and_consumes_impulse() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let sensor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Sensor3d,
            MassProperties3d::mass(4.0),
            ExternalImpulse3d {
                impulse: Vec3::X * 8.0,
                torque_impulse: Vec3::ZERO,
            },
            Transform::IDENTITY,
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        *app.world().get::<ExternalImpulse3d>(sensor).unwrap(),
        ExternalImpulse3d::default(),
        "ExternalImpulse3d must be consumed on dynamic sensor"
    );
    let vel = app.world().get::<Velocity3d>(sensor).unwrap().linear;
    assert!(
        (vel.x - 2.0).abs() < 0.05,
        "dynamic sensor with mass 4.0 and impulse 8.0 must move at 2.0 m/s, got {vel:?}"
    );
}

#[test]
fn baryx_3d_rejects_restitution_above_one() {
    let mut app = baryx_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            PhysicsMaterial {
                friction: 0.5,
                restitution: 1.5,
            },
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().body_error(entity),
        Some(PhysicsError3d::UnsupportedRestitution)
    );
}

#[test]
fn baryx_3d_tiny_body_inertia_not_clamped_to_1e_6() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    // Solid sphere r=0.01, m=0.01 => I = 0.4 * 0.01 * 0.0001 = 4e-7 (< 1e-6 old floor!).
    let expected_i = 0.4 * 0.01 * 0.01 * 0.01;
    let tiny = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.01 },
            MassProperties3d::mass(0.01),
            ExternalImpulse3d {
                impulse: Vec3::ZERO,
                torque_impulse: Vec3::Y * expected_i,
            },
            Transform::IDENTITY,
            Velocity3d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let ang_y = app.world().get::<Velocity3d>(tiny).unwrap().angular.y;
    assert!(
        (ang_y - 1.0).abs() < 0.05,
        "tiny body angular velocity should be ~1.0 rad/s (unclamped I={expected_i}), got {ang_y}"
    );
}

#[test]
fn baryx_3d_spring_joint_uses_zero_static_inv_mass_and_refreshes_on_mass_change() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    let anchor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(1.0),
            },
            Transform::IDENTITY,
        ))
        .id();
    let bob = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            MassProperties3d::mass(1.0),
            Transform::from_xyz(0.0, -3.0, 0.0),
            Velocity3d::default(),
        ))
        .id();
    app.world_mut().unwrap().spawn(Joint3d::new(
        anchor,
        bob,
        JointKind3d::Spring {
            rest_length: 2.0,
            stiffness: 40.0,
            damping: 0.0,
        },
    ));
    // Measure acceleration over 3 ticks with mass=1.0.
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    let light_vy = app.world().get::<Velocity3d>(bob).unwrap().linear.y;

    // Reset pose/velocity and increase mass to 10.0 WITHOUT touching Joint3d!
    {
        let world = app.world_mut().unwrap();
        let mut e = world.entity_mut(bob);
        e.insert((
            MassProperties3d::mass(10.0),
            Transform::from_xyz(0.0, -3.0, 0.0),
            Velocity3d::default(),
        ));
    }
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    let heavy_vy = app.world().get::<Velocity3d>(bob).unwrap().linear.y;
    assert!(
        light_vy > 1.0 && heavy_vy > 0.05 && light_vy > heavy_vy * 4.0,
        "spring softness must refresh on mass edit: light_vy={light_vy}, heavy_vy={heavy_vy}"
    );
}

#[test]
fn baryx_3d_pure_velocity_revolute_and_prismatic_motors_honor_damping() {
    fn run_prismatic(damping: f32) -> f32 {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let a = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody3d::Static, Transform::IDENTITY))
            .id();
        let b = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                MassProperties3d::mass(2.0),
                Transform::IDENTITY,
                Velocity3d::default(),
            ))
            .id();
        app.world_mut().unwrap().spawn((
            Joint3d::new(a, b, JointKind3d::Prismatic { limits: None }),
            JointMotor3d {
                target_pos: 0.0,
                target_vel: 5.0,
                stiffness: 0.0,
                damping,
                max_force: 200.0,
            },
        ));
        for _ in 0..10 {
            app.step_fixed(STEP).unwrap();
        }
        app.world().get::<Velocity3d>(b).unwrap().linear.x
    }

    fn run_revolute(damping: f32) -> f32 {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let a = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody3d::Static, Transform::IDENTITY))
            .id();
        let b = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                MassProperties3d::mass(2.0),
                Transform::IDENTITY,
                Velocity3d::default(),
            ))
            .id();
        app.world_mut().unwrap().spawn((
            Joint3d::new(a, b, JointKind3d::Revolute { limits: None }),
            JointMotor3d {
                target_pos: 0.0,
                target_vel: 5.0,
                stiffness: 0.0,
                damping,
                max_force: 200.0,
            },
        ));
        for _ in 0..10 {
            app.step_fixed(STEP).unwrap();
        }
        app.world().get::<Velocity3d>(b).unwrap().angular.x
    }

    let p_zero = run_prismatic(0.0);
    let p_low = run_prismatic(0.2);
    let p_high = run_prismatic(20.0);
    assert!(p_zero.abs() < 1e-4, "damping=0 should not drive: {p_zero}");
    assert!(
        p_low > 0.05 && p_high > p_low * 3.0,
        "prismatic pure-velocity motor must honor damping: low={p_low}, high={p_high}"
    );

    let r_zero = run_revolute(0.0);
    let r_low = run_revolute(0.1);
    let r_high = run_revolute(20.0);
    assert!(r_zero.abs() < 1e-4, "damping=0 should not drive: {r_zero}");
    assert!(
        r_low > 0.05 && r_high > r_low * 3.0,
        "revolute pure-velocity motor must honor damping: low={r_low}, high={r_high}"
    );
}

#[test]
fn baryx_3d_parented_spatial_affine_override_rebase_preserves_residual() {
    fn check(backend: PhysicsBackend) {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics3dPlugin::with_backend(backend)))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let far = 50_000.0_f32;
        let residual = 0.001_f32;
        let root = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_xyz(far, 0.0, 0.0),
                SpatialAffineOverride(
                    nara_core::Affine3A::from_translation(Vec3::X * far).as_daffine3(),
                ),
            ))
            .id();
        let child = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Static,
                Collider3d::Sphere { radius: 0.5 },
                ChildOf(root),
                Transform::from_xyz(residual, 0.0, 0.0),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        trigger_rebase(&mut app, Vec3::X * far);
        let pose = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(child)
            .unwrap();
        assert!(
            (pose.translation.x - residual).abs() < 1.0e-4,
            "{backend:?}: expected residual {residual}, got {}",
            pose.translation.x
        );
    }

    check(PhysicsBackend::Baryx);
    #[cfg(feature = "rapier")]
    check(PhysicsBackend::Rapier);
}

#[test]
fn baryx_3d_none_groups_queries_find_zero_mask_colliders() {
    let mut app = baryx_app();
    let zero_box = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            CollisionGroups3d::new(0, 0),
            Transform::from_xyz(3.0, 0.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let none_filter = PhysicsQueryFilter3d::default();
    let all_filter = PhysicsQueryFilter3d {
        groups: Some(CollisionGroups3d::ALL),
        ..Default::default()
    };

    assert_eq!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, none_filter)
            .unwrap()
            .map(|h| h.entity),
        Some(zero_box)
    );
    assert_eq!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, all_filter)
            .unwrap(),
        None
    );
    assert_eq!(
        physics
            .cast_ray_all(Vec3::ZERO, Vec3::X, 10.0, none_filter)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        physics
            .project_point(Vec3::new(3.0, 1.0, 0.0), true, none_filter)
            .unwrap()
            .map(|p| p.entity),
        Some(zero_box)
    );
    assert_eq!(
        physics
            .colliders_at_point(Vec3::new(3.0, 0.0, 0.0), none_filter)
            .unwrap(),
        vec![zero_box]
    );
    assert_eq!(
        physics
            .sphere_cast(Vec3::ZERO, 0.25, Vec3::X * 5.0, none_filter)
            .unwrap()
            .map(|h| h.entity),
        Some(zero_box)
    );
    assert_eq!(
        physics
            .overlap_aabb(
                Vec3::new(2.0, -1.0, -1.0),
                Vec3::new(4.0, 1.0, 1.0),
                none_filter
            )
            .unwrap(),
        vec![zero_box]
    );
    assert_eq!(
        physics
            .overlap_sphere(Vec3::new(3.0, 0.0, 0.0), 0.25, none_filter)
            .unwrap(),
        vec![zero_box]
    );
}

#[test]
fn baryx_3d_shape_cast_across_multi_triangle_plane_uses_seam_filtered_result() {
    let mut app = baryx_app();
    let floor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Static,
            Collider3d::TriMesh {
                vertices: vec![
                    Vec3::new(-5.0, 0.0, -5.0),
                    Vec3::new(5.0, 0.0, -5.0),
                    Vec3::new(5.0, 0.0, 5.0),
                    Vec3::new(-5.0, 0.0, 5.0),
                ]
                .into(),
                indices: vec![[0, 2, 1], [0, 3, 2]].into(),
            },
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let hit = physics
        .sphere_cast(
            Vec3::new(-1.0, 0.55, 0.0),
            0.5,
            Vec3::new(2.0, -0.2, 0.0),
            PhysicsQueryFilter3d::default(),
        )
        .unwrap()
        .expect("expected floor cast hit");
    assert_eq!(hit.entity, floor);
    assert!(
        hit.normal.y > 0.99,
        "seam-filtered plane cast must return +Y normal, got {:?}",
        hit.normal
    );
}

#[test]
fn baryx_3d_character_autostep_honors_include_dynamic_bodies() {
    fn run(include_dynamic_bodies: bool) -> Vec3 {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(15.0, 0.5, 15.0),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ));
        // Heavy low dynamic step directly ahead of character.
        world.spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.6, 0.15, 1.0),
            },
            MassProperties3d::mass(500.0),
            Transform::from_xyz(1.2, 0.15, 0.0),
            Velocity3d::default(),
        ));
        let capsule = Collider3d::CapsuleY {
            half_height: 0.5,
            radius: 0.3,
        };
        let controller = CharacterController3d::new(
            &capsule,
            CharacterConfig3d {
                autostep: Some(CharacterAutostep3d {
                    max_height: 0.4,
                    min_width: 0.1,
                    include_dynamic_bodies,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let actor = world
            .spawn((
                controller,
                CharacterMotor3d {
                    velocity: Vec3::new(3.0, 0.0, 0.0),
                    gravity_scale: Some(1.0),
                    ..Default::default()
                },
                capsule,
                Transform::from_xyz(0.0, 0.85, 0.0),
            ))
            .id();
        for _ in 0..40 {
            app.step_fixed(STEP).unwrap();
        }
        app.world().get::<Transform>(actor).unwrap().translation
    }

    let climbed = run(true);
    let blocked = run(false);
    assert!(
        climbed.y > 1.05 && climbed.x > 0.6,
        "include_dynamic_bodies=true must climb onto dynamic step, got {climbed:?}"
    );
    assert!(
        blocked.y < 0.95 && blocked.x < 0.5,
        "include_dynamic_bodies=false must NOT climb onto dynamic step, got {blocked:?}"
    );
}

#[test]
fn baryx_3d_character_push_clamps_scale_rejects_invalid_mass_and_avoids_spin() {
    fn run_push(backend: PhysicsBackend, push: CharacterPush) -> Velocity3d {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics3dPlugin::with_backend(backend)))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let box_e = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                MassProperties3d::mass(2.0),
                Transform::from_xyz(1.2, 0.0, 0.0),
                Velocity3d::default(),
            ))
            .id();
        // Push above the box COM (y = 0.35) to catch any spurious angular impulse!
        let sphere = Collider3d::Sphere { radius: 0.3 };
        let controller = CharacterController3d::new(&sphere, CharacterConfig3d::default()).unwrap();
        app.world_mut().unwrap().spawn((
            controller,
            CharacterMotor3d {
                velocity: Vec3::new(4.0, 0.0, 0.0),
                gravity_scale: Some(0.0),
                ..Default::default()
            },
            push,
            sphere,
            Transform::from_xyz(0.3, 0.35, 0.0),
        ));
        for _ in 0..4 {
            app.step_fixed(STEP).unwrap();
        }
        *app.world().get::<Velocity3d>(box_e).unwrap()
    }

    let backends: Vec<PhysicsBackend> = vec![
        PhysicsBackend::Baryx,
        #[cfg(feature = "rapier")]
        PhysicsBackend::Rapier,
    ];
    for backend in backends {
        let normal = run_push(
            backend,
            CharacterPush {
                push_dynamic_bodies: true,
                character_mass: 2.0,
                max_push_mass: None,
                push_impulse_scale: 1.0,
            },
        );
        let over_scaled = run_push(
            backend,
            CharacterPush {
                push_dynamic_bodies: true,
                character_mass: 2.0,
                max_push_mass: None,
                push_impulse_scale: 3.0,
            },
        );
        let zero_mass = run_push(
            backend,
            CharacterPush {
                push_dynamic_bodies: true,
                character_mass: 0.0,
                max_push_mass: None,
                push_impulse_scale: 1.0,
            },
        );
        let nan_mass = run_push(
            backend,
            CharacterPush {
                push_dynamic_bodies: true,
                character_mass: f32::NAN,
                max_push_mass: None,
                push_impulse_scale: 1.0,
            },
        );
        assert!(
            normal.linear.x > 0.5,
            "{backend:?}: expected positive push, got {normal:?}"
        );
        assert!(
            normal.angular.length() < 1e-4,
            "{backend:?}: central character push must not impart angular spin: {normal:?}"
        );
        assert!(
            (over_scaled.linear.x - normal.linear.x).abs() < 1e-3,
            "{backend:?}: push_impulse_scale > 1.0 must clamp to 1.0: normal={normal:?}, over={over_scaled:?}"
        );
        assert_eq!(
            zero_mass.linear,
            Vec3::ZERO,
            "{backend:?}: zero character_mass must produce zero push"
        );
        assert_eq!(
            nan_mass.linear,
            Vec3::ZERO,
            "{backend:?}: NaN character_mass must produce zero push"
        );
    }
}

#[test]
fn baryx_3d_kinematic_position_offset_com_velocity_matches_committed_bodies() {
    let mut app = baryx_app();
    let kin = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::KinematicPosition,
            Collider3d::Sphere { radius: 0.25 },
            ColliderOffset3d(PhysicsPose3d::new(Vec3::new(2.0, 0.0, 0.0), Quat::IDENTITY)),
            Transform::IDENTITY,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let angle = 0.1_f32;
    let rot = Quat::from_rotation_z(angle);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(kin)
        .unwrap()
        .rotation = rot;
    app.step_fixed(STEP).unwrap();
    let dt = STEP.as_secs_f32();
    let expected_lin = (rot * Vec3::new(2.0, 0.0, 0.0) - Vec3::new(2.0, 0.0, 0.0)) / dt;
    let bodies = app.world().resource::<PhysicsWorld3d>().committed_bodies();
    let sample = bodies.iter().find(|b| b.entity == kin).unwrap();
    assert!(
        sample.velocity.linear.abs_diff_eq(expected_lin, 0.05),
        "committed KinematicPosition COM velocity mismatch: got {:?}, expected {expected_lin:?}",
        sample.velocity.linear
    );
    assert!(
        (sample.velocity.angular.z - angle / dt).abs() < 0.05,
        "committed angular velocity mismatch: {:?}",
        sample.velocity.angular
    );
}

#[test]
fn baryx_3d_vehicle_in_replace_gravity_area_balances_wheel_loads() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(30.0, 0.5, 30.0),
        },
        Transform::from_xyz(0.0, -0.5, 0.0),
    ));
    // Area replaces gravity with 2x downward acceleration (-19.62 m/s^2).
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Cuboid {
            half_extents: Vec3::new(20.0, 10.0, 20.0),
        },
        Sensor3d,
        PhysicsArea3d {
            gravity: Some(Vec3::new(0.0, -19.62, 0.0)),
            gravity_mode: PhysicsAreaOverrideMode::Replace,
            ..Default::default()
        },
        Transform::from_xyz(0.0, 2.0, 0.0),
    ));
    let mass = 1_000.0;
    let chassis = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.85, 0.35, 1.8),
            },
            MassProperties3d::mass(mass),
            Transform::from_xyz(0.0, 0.85, 0.0),
            Velocity3d::default(),
            RaycastVehicle3d::default(),
            VehicleInput3d::default(),
        ))
        .id();
    let wheels: Vec<_> = [
        Vec3::new(-0.85, -0.1, -1.2),
        Vec3::new(0.85, -0.1, -1.2),
        Vec3::new(-0.85, -0.1, 1.2),
        Vec3::new(0.85, -0.1, 1.2),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, mount)| {
        world
            .spawn((
                ChildOf(chassis),
                VehicleWheel3d {
                    mount,
                    axle: (i / 2) as u16,
                    steerable: i < 2,
                    spring_stiffness: 60_000.0,
                    compression_damping: 6_000.0,
                    rebound_damping: 6_000.0,
                    max_suspension_force: 40_000.0,
                    ..Default::default()
                },
                Transform::from_translation(mount),
            ))
            .id()
    })
    .collect();
    for _ in 0..150 {
        app.step_fixed(STEP).unwrap();
    }
    let total_load: f32 = wheels
        .iter()
        .map(|&w| {
            app.world()
                .get::<VehicleWheelState3d>(w)
                .unwrap()
                .normal_load
        })
        .sum();
    let expected = mass * 19.62;
    assert!(
        (total_load - expected).abs() < expected * 0.12,
        "wheel loads in 2x Replace-gravity area must balance ~{expected} N, got {total_load}"
    );
}

#[test]
fn baryx_3d_vehicle_small_inertia_dynamic_support_rotates_under_offcenter_wheel() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    // Small-inertia dynamic support (I ~ 1e-5 => det ~ 1e-15 << 1e-12 old threshold!).
    let support = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.05, 0.5),
            },
            MassProperties3d::mass(0.0002),
            Transform::from_xyz(0.0, -0.05, 0.0),
            Velocity3d::default(),
        ))
        .id();
    let chassis = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 0.25, 0.5),
            },
            MassProperties3d::mass(100.0),
            Transform::from_xyz(0.35, 0.5, 0.0),
            Velocity3d::default(),
            RaycastVehicle3d::default(),
            VehicleInput3d::default(),
        ))
        .id();
    app.world_mut().unwrap().spawn((
        ChildOf(chassis),
        VehicleWheel3d {
            mount: Vec3::ZERO,
            radius: 0.2,
            rest_length: 0.5,
            max_compression: 0.4,
            max_droop: 0.2,
            spring_stiffness: 1_000.0,
            ..Default::default()
        },
        Transform::IDENTITY,
    ));
    app.step_fixed(STEP).unwrap();
    let ang = app.world().get::<Velocity3d>(support).unwrap().angular;
    assert!(
        ang.length() > 1.0e-3,
        "small-inertia dynamic support (det < 1e-12) must rotate under off-center wheel load, got ang={ang:?}"
    );
}

#[cfg(feature = "debug-draw")]
#[test]
fn baryx_3d_debug_draw_honors_custom_colors_and_heightfield_budget() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::Static,
        Collider3d::Heightfield {
            holes: None,
            rows: 5,
            columns: 5,
            heights: vec![0.0; 25].into(),
            scale: Vec3::new(8.0, 1.0, 8.0),
        },
        Transform::IDENTITY,
    ));
    let sensor = world
        .spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Sensor3d,
            Transform::from_xyz(10.0, 0.0, 0.0),
        ))
        .id();
    let _ = sensor;
    app.step_fixed(STEP).unwrap();

    let custom_sensor = Color::rgb(0.11, 0.22, 0.33);
    let config = nara_physics3d::PhysicsDebugDraw3dConfig {
        sensor_color: custom_sensor,
        heightfield_max_lines: 0,
        ..Default::default()
    };
    let mut draw = nara_render_frame::DebugDraw3d::default();
    nara_physics3d::draw_physics_world_3d(
        app.world().resource::<PhysicsWorld3d>(),
        &config,
        &mut draw,
    );
    // Heightfield is hidden (budget 0), leaving only the 12 sensor cuboid lines in `custom_sensor`.
    assert_eq!(draw.lines().len(), 12);
    let expected_rgba = [custom_sensor.r, custom_sensor.g, custom_sensor.b, 1.0];
    assert!(draw.lines().iter().all(|l| l.color == expected_rgba));
}

#[test]
fn separated_high_speed_bounce_preserves_impact_and_force_direction() {
    let mut app = baryx_app();
    let w = app.world_mut().unwrap();
    let elastic = PhysicsMaterial::new(0., 1.);
    let floor = w
        .spawn((
            RigidBody3d::Static,
            Collider3d::cuboid_half(Vec3::new(5., 0.5, 5.)),
            Transform::from_xyz(0., -0.5, 0.),
            elastic,
        ))
        .id();
    let ball = w
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(2., 0.51, 0.),
            elastic,
            Velocity3d {
                linear: Vec3::NEG_Y * 60.,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    let p = w.resource::<PhysicsWorld3d>();
    assert!(p.body_pose(ball).unwrap().translation.y > 0.6);
    assert!(w.get::<Velocity3d>(ball).unwrap().linear.y > 0.);
    let impact = w
        .resource_mut::<Messages<ImpactEvent3d>>()
        .drain()
        .next()
        .unwrap();
    let force = w
        .resource_mut::<Messages<ContactForceEvent3d>>()
        .drain()
        .next()
        .unwrap();
    let direction = if impact.a == floor { Vec3::Y } else { -Vec3::Y };
    assert!(impact.total_normal_impulse > 0. && impact.normal.dot(direction) > 0.99);
    assert!(!impact.tangent_impulse_is_accumulated);
    assert!(force.total_force_magnitude > 0. && force.total_force.dot(direction) > 0.);
    assert!(force.max_force_direction.dot(direction) > 0.99);
}

#[test]
fn baryx_3d_motion_edits_preserve_native_contacts_without_duplicate_edges() {
    for (from, to) in [
        (RigidBody3d::Static, RigidBody3d::KinematicPosition),
        (
            RigidBody3d::KinematicPosition,
            RigidBody3d::KinematicVelocity,
        ),
        (RigidBody3d::Dynamic, RigidBody3d::KinematicPosition),
    ] {
        for sensor in [false, true] {
            let mut app = baryx_app();
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld3d>()
                .set_gravity(Vec3::ZERO)
                .unwrap();
            let a = world
                .spawn((
                    from,
                    Collider3d::Sphere { radius: 0.5 },
                    Transform::IDENTITY,
                ))
                .id();
            let b = world
                .spawn((
                    RigidBody3d::Dynamic,
                    Collider3d::Sphere { radius: 0.5 },
                    Transform::from_xyz(0.999, 0., 0.),
                ))
                .id();
            if sensor {
                world.entity_mut(b).insert(Sensor3d);
            }
            let mut collisions = nara_ecs::MessageCursor::default();
            let mut sensors = nara_ecs::MessageCursor::default();
            for step in 0..3 {
                if step == 1 {
                    app.world_mut().unwrap().entity_mut(a).insert(to);
                }
                app.step_fixed(STEP).unwrap();
                let world = app.world();
                let contacts = world.resource::<PhysicsWorld3d>().contacts_with(a);
                assert_eq!(
                    contacts.len(),
                    1,
                    "{from:?} -> {to:?}, sensor={sensor}, step={step}"
                );
                assert_eq!(contacts[0].is_sensor, sensor);
                let solid: Vec<_> = collisions
                    .read(world.resource::<Messages<CollisionEvent3d>>())
                    .collect();
                let overlaps: Vec<_> = sensors
                    .read(world.resource::<Messages<SensorEvent3d>>())
                    .collect();
                assert_eq!(solid.len(), usize::from(step == 0 && !sensor));
                assert_eq!(overlaps.len(), usize::from(step == 0 && sensor));
                assert!(
                    solid
                        .iter()
                        .all(|e| matches!(e, CollisionEvent3d::Started { .. })
                            && e.matches_pair(a, b))
                );
                assert!(overlaps.iter().all(|e| matches!(e, SensorEvent3d::Entered { .. }) && e.matches_pair(a,b)));
            }
        }
    }
}

#[test]
fn projection_ties_follow_authored_part_order_even_for_masked_shapes() {
    for first in [-2., 2.] {
        for masked in [false, true] {
            let mut app = baryx_app();
            let parts = [first, -first].map(|x| {
                (
                    PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                    Collider3d::Sphere { radius: 0.5 },
                )
            });
            let compound = CompoundCollider3d::new(parts.to_vec()).unwrap();
            let mut body = app
                .world_mut()
                .unwrap()
                .spawn((compound, Transform::IDENTITY));
            if masked {
                body.insert(CollisionGroups3d::new(1, 0));
            }
            app.step_fixed(STEP).unwrap();
            let hit = app
                .world()
                .resource::<PhysicsWorld3d>()
                .project_point(Vec3::ZERO, false, Default::default())
                .unwrap()
                .unwrap();
            assert_eq!(hit.point, Vec3::X * (first * 0.75));
            assert_eq!(hit.distance, 1.5);
        }
    }
}
