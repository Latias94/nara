use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_ecs::Messages;
use nara_physics2d::{
    Collider2d, CollisionEvent2d, Joint2d, JointKind2d, OneWayCollider2d, Physics2dPlugin,
    PhysicsArea2d, PhysicsAreaEvent2d, PhysicsBackend, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d, PlatformerCharacter, PlatformerConfig, RigidBody2d, Sensor2d, SensorEvent2d,
    TopDownCharacter, Velocity2d,
    stateless::{
        StatelessTopDownCharacter, StaticCollisionScene, StaticQueryFilter, StaticShape2d,
        shape_collider,
    },
};
use nara_scene::spatial::{
    FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, Transform, WorldOriginOffset3d,
};

const STEP: Duration = Duration::from_millis(16);

fn baryx_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    app
}

#[test]
fn baryx_2d_provenance_and_backend_selection() {
    let mut app = baryx_app();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.backend(), PhysicsBackend::Baryx);
    let prov = physics.provenance();
    assert_eq!(prov.engine, "baryx-2d");
    assert_eq!(prov.version, "0.3.0");
    assert_eq!(prov.features[0], "dim2");
    assert!(physics.baryx_state_digest().is_some());
    assert!(physics.encode_baryx_binary_state().is_some());
}

#[test]
fn baryx_2d_rigid_body_gravity_and_floor_landing() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(10.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0.0, 3.0),
            Velocity2d::default(),
        ))
        .id();

    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    let pose = physics.body_pose(ball).unwrap();
    assert!(
        (pose.translation.y - 0.5).abs() < 0.08,
        "ball should rest on floor near y=0.5, got {}",
        pose.translation.y
    );
    assert!(
        !physics.contacts_with(floor).is_empty(),
        "floor should record active contact with landed ball"
    );
    let events: Vec<_> = app
        .world()
        .resource::<Messages<CollisionEvent2d>>()
        .iter_current_update_messages()
        .copied()
        .collect();
    let _ = events;
}

#[test]
fn baryx_2d_determinism_and_rollback_checkpoint_round_trip() {
    let run = |restore_midway: bool| {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(10.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ));
        let box_a = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
                Transform::from_xy(-0.1, 2.0),
                Velocity2d::linear(Vec2::new(0.5, 0.0)),
            ))
            .id();
        let box_b = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
                Transform::from_xy(0.2, 3.5),
                Velocity2d::default(),
            ))
            .id();

        for _ in 0..30 {
            app.step_fixed(STEP).unwrap();
        }
        let checkpoint = app
            .world()
            .resource::<PhysicsWorld2d>()
            .capture_checkpoint();
        let timeline = app.capture_fixed_timeline().unwrap();
        let saved_a = (
            *app.world().get::<Transform>(box_a).unwrap(),
            *app.world().get::<Velocity2d>(box_a).unwrap(),
        );
        let saved_b = (
            *app.world().get::<Transform>(box_b).unwrap(),
            *app.world().get::<Velocity2d>(box_b).unwrap(),
        );
        let mid_digest = app
            .world()
            .resource::<PhysicsWorld2d>()
            .baryx_state_digest()
            .unwrap()
            .unwrap();

        if restore_midway {
            // Advance along an alternate branch, then roll back.
            app.world_mut()
                .unwrap()
                .entity_mut(box_a)
                .insert(Velocity2d::linear(Vec2::new(20.0, 10.0)));
            for _ in 0..15 {
                app.step_fixed(STEP).unwrap();
            }
            app.restore_fixed_timeline(&timeline).unwrap();
            {
                let world = app.world_mut().unwrap();
                world.entity_mut(box_a).insert(saved_a);
                world.entity_mut(box_b).insert(saved_b);
                world
                    .resource_mut::<PhysicsWorld2d>()
                    .restore_checkpoint(&checkpoint);
            }
            let restored_digest = app
                .world()
                .resource::<PhysicsWorld2d>()
                .baryx_state_digest()
                .unwrap()
                .unwrap();
            assert_eq!(restored_digest, mid_digest);
        }

        for _ in 0..30 {
            app.step_fixed(STEP).unwrap();
        }
        let physics = app.world().resource::<PhysicsWorld2d>();
        (
            physics.baryx_state_digest().unwrap().unwrap(),
            physics.body_pose(box_a).unwrap(),
            physics.body_pose(box_b).unwrap(),
        )
    };

    let baseline = run(false);
    let rolled_back = run(true);
    assert_eq!(
        baseline.0, rolled_back.0,
        "Baryx 2D digest must match after rollback"
    );
    assert_eq!(baseline.1, rolled_back.1);
    assert_eq!(baseline.2, rolled_back.2);
}

#[test]
fn baryx_2d_floating_origin_rebase_shifts_solver_and_ecs_together() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let body = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(130.0, 4.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.0;
    settings.grid_snap = 1.0;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128.0, 0.0, 0.0)));
    app.update_with_delta(STEP / 2).unwrap();

    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, 128.0);
    let pose = world.resource::<PhysicsWorld2d>().body_pose(body).unwrap();
    assert!((pose.translation.x - 2.0).abs() < 1e-3);
    assert!((pose.translation.y - 4.0).abs() < 1e-3);
}

#[test]
fn baryx_2d_spatial_queries_and_characters_and_one_way() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let wall = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(0.5, 4.0),
            },
            Transform::from_xy(4.0, 0.0),
        ))
        .id();
    let floor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(8.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let _platform = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(3.0, 0.1),
            },
            OneWayCollider2d::default(),
            Transform::from_xy(0.0, 2.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld2d>();
    let ray = physics
        .cast_ray(
            Vec2::new(0.0, 0.5),
            Vec2::X,
            10.0,
            PhysicsQueryFilter2d::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(ray.entity, wall);
    assert!((ray.distance - 3.5).abs() < 1e-3);

    let shape_hit = physics
        .cast_shape(
            Collider2d::circle(0.5),
            PhysicsPose2d::new(Vec2::new(0.0, 0.6), 0.0),
            Vec2::new(10.0, 0.0),
            PhysicsQueryFilter2d::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(shape_hit.entity, wall);
    assert!((shape_hit.fraction - 0.3).abs() < 0.02);

    let proj = physics
        .project_point(Vec2::new(0.0, 0.2), true, PhysicsQueryFilter2d::default())
        .unwrap()
        .unwrap();
    assert_eq!(proj.entity, floor);
    assert!((proj.distance - 0.2).abs() < 1e-2);

    let top_down = TopDownCharacter::new(Collider2d::circle(0.25), 0.01).unwrap();
    let moved = physics
        .move_top_down_character(
            &top_down,
            PhysicsPose2d::new(Vec2::new(0.0, 0.5), 0.0),
            Vec2::new(5.0, 1.0),
            STEP,
            None,
        )
        .unwrap();
    assert!(moved.collision_count > 0);
    assert!(moved.translation.x < 3.3);
    assert!(moved.translation.y > 0.5);

    let platformer =
        PlatformerCharacter::new(Collider2d::circle(0.4), PlatformerConfig::default()).unwrap();
    let land = physics
        .move_platformer(
            &platformer,
            PhysicsPose2d::new(Vec2::new(0.0, 0.6), 0.0),
            Vec2::new(0.5, -0.5),
            STEP,
            PhysicsQueryFilter2d::default(),
        )
        .unwrap();
    assert!(land.grounded);
    assert!(land.translation.y < 0.0 && land.translation.y > -0.3);
}

#[test]
fn baryx_2d_sensors_areas_and_joints() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.2),
            Transform::from_xy(0.0, 4.0),
        ))
        .id();
    let bob = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.4),
            Transform::from_xy(2.0, 4.0),
        ))
        .id();
    let joint_owner = world
        .spawn(
            Joint2d::new(anchor, bob, JointKind2d::Revolute { limits: None })
                .with_anchors(Vec2::ZERO, Vec2::new(-2.0, 0.0)),
        )
        .id();
    let sensor = world
        .spawn((
            RigidBody2d::Static,
            Sensor2d,
            Collider2d::Box {
                half_extents: Vec2::splat(3.0),
            },
            PhysicsArea2d {
                wind_acceleration: Vec2::new(2.0, 0.0),
                ..Default::default()
            },
            Transform::from_xy(0.0, 2.0),
        ))
        .id();

    let mut entered_sensor = false;
    let mut entered_area = false;
    for _ in 0..30 {
        app.step_fixed(STEP).unwrap();
        let w = app.world_mut().unwrap();
        if w.resource_mut::<Messages<SensorEvent2d>>()
            .drain()
            .any(|e| matches!(e, SensorEvent2d::Entered { .. }) && e.matches_pair(sensor, bob))
        {
            entered_sensor = true;
        }
        if w.resource_mut::<Messages<PhysicsAreaEvent2d>>()
            .drain()
            .any(|e| {
                e == PhysicsAreaEvent2d::Entered {
                    area: sensor,
                    body: bob,
                }
            })
        {
            entered_area = true;
        }
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(physics.contains_joint(joint_owner));
    assert!(entered_sensor);
    assert!(entered_area);
    let bob_pose = physics.body_pose(bob).unwrap();
    let dist_from_anchor = (bob_pose.translation - Vec2::new(0.0, 4.0)).length();
    assert!(
        (dist_from_anchor - 2.0).abs() < 0.25,
        "revolute joint should keep bob near radius 2.0, got {dist_from_anchor}"
    );
}

#[test]
fn baryx_2d_stateless_scene_parity() {
    let wall = shape_collider(
        &Collider2d::Box {
            half_extents: Vec2::new(0.5, 2.0),
        },
        PhysicsPose2d::new(Vec2::new(3.0, 0.0), 0.0),
    )
    .unwrap();
    let scene = StaticCollisionScene::new_baryx([wall]).unwrap();
    assert_eq!(scene.backend(), PhysicsBackend::Baryx);
    assert_eq!(scene.collider_count(), 1);
    let hit = scene
        .cast_ray(Vec2::ZERO, Vec2::X, 10.0, StaticQueryFilter::default())
        .unwrap()
        .unwrap();
    assert!((hit.distance - 2.5).abs() < 1e-3);
    assert_eq!(hit.normal, -Vec2::X);

    let probe = StaticShape2d::new(&Collider2d::circle(0.5)).unwrap();
    let contacts = scene
        .shape_contacts(
            &probe,
            PhysicsPose2d::new(Vec2::new(2.0, 0.0), 0.0),
            0.1,
            StaticQueryFilter::default(),
        )
        .unwrap();
    assert_eq!(contacts.contacts.len(), 1);
    assert!(contacts.contacts[0].surface_clearance.abs() < 1e-3);

    let character = StatelessTopDownCharacter::new(&Collider2d::circle(0.25), 0.01).unwrap();
    let moved = character
        .move_shape(&scene, PhysicsPose2d::IDENTITY, Vec2::new(5.0, 1.0), STEP)
        .unwrap();
    assert!(moved.collision_count > 0);
    assert!((moved.translation.x - 2.24).abs() < 0.03);
    assert!(moved.translation.y > 0.5);
}

#[cfg(feature = "rapier")]
#[test]
fn dual_backend_2d_freefall_parity() {
    let run_backend = |backend: PhysicsBackend| {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::with_backend(backend))
            .unwrap();
        let ball = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(0.0, 10.0),
            ))
            .id();
        for _ in 0..30 {
            app.step_fixed(STEP).unwrap();
        }
        app.world()
            .resource::<PhysicsWorld2d>()
            .body_pose(ball)
            .unwrap()
            .translation
            .y
    };
    let y_rapier = run_backend(PhysicsBackend::Rapier);
    let y_baryx = run_backend(PhysicsBackend::Baryx);
    assert!(
        (y_rapier - y_baryx).abs() < 0.15,
        "Rapier ({y_rapier}) and Baryx ({y_baryx}) freefall should agree closely"
    );
}
