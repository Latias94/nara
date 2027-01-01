use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use nara_app::{App, FixedBytes, FixedTime};
use nara_core::{Quat, Vec2};
use nara_ecs::{Entity, Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::{
    Ccd2d, Collider2d, ColliderMass2d, CollisionEvent2d, CollisionGroups2d, CompoundCollider2d,
    CompoundPart2d, ContactForceEvent2d, Damping2d, Dominance2d, ExternalImpulse2d,
    ExternalImpulseAtPoint2d, ImpactEvent2d, Joint2d, JointKind2d, JointMotor2d, LockedAxes2d,
    MassProperties2d, OneWayCollider2d, OneWayPassThrough2d, Physics2dConfig, Physics2dPlugin,
    PhysicsArea2d, PhysicsAreaEvent2d, PhysicsBackend, PhysicsError2d, PhysicsMaterial,
    PhysicsPose2d, PhysicsQueryFilter2d, PhysicsWorld2d, PlatformerCharacter, PlatformerConfig,
    RigidBody2d, Sensor2d, SensorEvent2d, Teleport2d, TopDownCharacter, Velocity2d,
    stateless::{
        StatelessTopDownCharacter, StaticCollisionScene, StaticQueryFilter, StaticShape2d,
        shape_collider,
    },
};
use nara_scene::{
    EntityIdentity,
    spatial::{
        ChildOf, FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin,
        Transform, WorldOriginOffset3d,
    },
};

const STEP: Duration = Duration::from_millis(16);

fn baryx_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::baryx()).unwrap();
    app
}

#[test]
fn compound_contact_geometry_survives_reversed_spawn_and_restore() {
    use nara_physics2d::ContactEvent2d;
    let run = |reverse: bool, authored: bool, coincident: bool| {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let mut spawn = |upper: bool| {
            let xs = if upper { [2., -2.] } else { [-2., 2.] };
            let offset = if upper && coincident {
                Vec2::Y
            } else {
                Vec2::ZERO
            };
            let parts = xs.map(|x| {
                part(
                    PhysicsPose2d::new(Vec2::X * x + offset, 0.),
                    Collider2d::circle(0.75),
                )
            });
            let mut body = world.spawn((
                RigidBody2d::KinematicPosition,
                CompoundCollider2d::from_parts(parts).unwrap(),
                Transform::from_xyz(0., if upper && !coincident { 1. } else { 0. }, 0.),
            ));
            if authored {
                body.insert(entity_id(if upper { 2 } else { 1 }));
            }
            body.id()
        };
        let mut ids = [spawn(reverse), spawn(!reverse)];
        if reverse {
            ids.reverse();
        }
        let [a, b] = ids;
        app.step_fixed(STEP).unwrap();
        let events = app.world().resource::<Messages<ContactEvent2d>>();
        assert_eq!(events.len(), 1);
        let event = *events.get_cursor().read(events).next().unwrap();
        assert!(event.started);
        let physics = app.world().resource::<PhysicsWorld2d>();
        let active = physics.contacts_with(a);
        assert_eq!(active.len(), 1);
        let pair = active[0];
        assert_eq!((event.a, event.b), (pair.a, pair.b));
        assert_eq!(
            (event.point, event.normal, event.penetration),
            (pair.point, pair.normal, pair.penetration)
        );
        let checkpoint = physics.capture_checkpoint();
        let mut restored = PhysicsWorld2d::new_baryx();
        restored.try_restore_checkpoint(&checkpoint).unwrap();
        let restored_contacts = restored.contacts_with(a);
        assert_eq!(restored_contacts, active);
        let ordered = restored_contacts[0].ordered_by(|e| e == b);
        assert_eq!((ordered.a, ordered.b), (a, b));
        assert_eq!(ordered.normal, Vec2::Y);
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
fn baryx_2d_provenance_and_backend_selection() {
    let mut app = baryx_app();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.backend(), PhysicsBackend::Baryx);
    let prov = physics.provenance();
    assert_eq!(prov.engine, "baryx-2d");
    assert_eq!(prov.version, "0.7.0");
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
    let events: Vec<_> = MessageCursor::default()
        .read(app.world().resource::<Messages<CollisionEvent2d>>())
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

fn entity_id(n: u64) -> EntityIdentity {
    EntityIdentity(
        format!("0193f990-1111-7000-8000-{n:012}")
            .parse()
            .expect("valid uuid"),
    )
}

fn part(pose: PhysicsPose2d, shape: Collider2d) -> CompoundPart2d {
    CompoundPart2d { pose, shape }
}

fn encode_solver_bytes(physics: &PhysicsWorld2d, ordered_entities: &[Entity]) -> Vec<u8> {
    let ordinal = |entity| {
        ordered_entities
            .iter()
            .position(|&candidate| candidate == entity)
            .map(|idx| idx as u64)
    };
    let mut bytes = FixedBytes::new(&ordinal);
    physics.encode_solver_state(ordered_entities, &mut bytes);
    bytes.try_finish().expect("finite canonical solver state")
}

#[cfg(feature = "rapier")]
#[test]
fn explicit_backend_plugin_rejects_conflicting_preinserted_world() {
    let mut app = App::new();
    app.insert_resource(PhysicsWorld2d::new_rapier()).unwrap();
    let err = app
        .add_plugin(Physics2dPlugin::baryx())
        .err()
        .expect("conflicting explicit backend plugin must fail");
    assert!(
        err.to_string().contains("PhysicsWorld2d already uses"),
        "expected backend conflict setup error, got: {err}"
    );

    // Default `Physics2dPlugin` continues to honor pre-inserted worlds.
    let mut default_app = App::new();
    default_app
        .insert_resource(PhysicsWorld2d::new_baryx())
        .unwrap();
    default_app.add_plugin(Physics2dPlugin).unwrap();
    assert_eq!(
        default_app.world().resource::<PhysicsWorld2d>().backend(),
        PhysicsBackend::Baryx
    );
}

#[cfg(feature = "rapier")]
#[test]
fn checkpoint_reports_backend_and_rejects_cross_backend_restore() {
    let mut rapier_app = App::new();
    rapier_app.add_plugin(Physics2dPlugin::rapier()).unwrap();
    rapier_app.step_fixed(STEP).unwrap();
    let rapier_cp = rapier_app
        .world()
        .resource::<PhysicsWorld2d>()
        .capture_checkpoint();
    assert_eq!(rapier_cp.backend(), PhysicsBackend::Rapier);

    let mut baryx = baryx_app();
    baryx.step_fixed(STEP).unwrap();
    let err = baryx
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .try_restore_checkpoint(&rapier_cp)
        .unwrap_err();
    assert_eq!(
        err,
        PhysicsError2d::BackendMismatch {
            world: PhysicsBackend::Baryx,
            checkpoint: PhysicsBackend::Rapier,
        }
    );
    assert_eq!(
        baryx.world().resource::<PhysicsWorld2d>().backend(),
        PhysicsBackend::Baryx
    );
}

#[test]
fn baryx_2d_encode_solver_state_is_invariant_to_spawn_order_and_unrelated_entities() {
    let run = |reverse_and_churn: bool| {
        let mut app = baryx_app();
        if reverse_and_churn {
            // Bump entity & native slot generations before spawning the canonical scene.
            for idx in 0..4 {
                let dummy = app
                    .world_mut()
                    .unwrap()
                    .spawn((
                        RigidBody2d::Dynamic,
                        Collider2d::circle(0.25),
                        Transform::from_xy(300.0 + idx as f32 * 5.0, 10.0),
                    ))
                    .id();
                app.step_fixed(STEP).unwrap();
                app.world_mut().unwrap().despawn(dummy);
            }
            app.step_fixed(STEP).unwrap();
            // Keep an extra unrelated colliding pair active far away.
            let world = app.world_mut().unwrap();
            world.spawn((
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::new(5.0, 0.5),
                },
                Transform::from_xy(500.0, -0.5),
            ));
            world.spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(500.0, 0.6),
            ));
        } else {
            // Advance the same number of empty pre-ticks so `committed_tick` matches.
            for _ in 0..5 {
                app.step_fixed(STEP).unwrap();
            }
        }
        let (floor, ball) = {
            let world = app.world_mut().unwrap();
            let floor_bundle = (
                entity_id(10),
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::new(10.0, 0.5),
                },
                Transform::from_xy(0.0, -0.5),
            );
            let ball_bundle = (
                entity_id(20),
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(0.0, 1.0),
                Velocity2d::default(),
            );
            if reverse_and_churn {
                let ball = world.spawn(ball_bundle).id();
                let floor = world.spawn(floor_bundle).id();
                (floor, ball)
            } else {
                let floor = world.spawn(floor_bundle).id();
                let ball = world.spawn(ball_bundle).id();
                (floor, ball)
            }
        };
        for _ in 0..25 {
            app.step_fixed(STEP).unwrap();
        }
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert!(!physics.contacts_with(ball).is_empty());
        encode_solver_bytes(physics, &[floor, ball])
    };

    assert_eq!(run(false), run(true));
}

#[test]
fn baryx_2d_encode_solver_state_captures_sleep_timers_and_one_way_passages() {
    // 1. Sleep timer divergence: same visible pose & zero velocity, different sleep accumulation.
    let run_rest = |ticks: usize| {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let body = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::from_xy(0.0, 0.0),
                Velocity2d::default(),
            ))
            .id();
        for _ in 0..ticks {
            app.step_fixed(STEP).unwrap();
        }
        let physics = app.world().resource::<PhysicsWorld2d>();
        (
            physics.body_pose(body).unwrap(),
            encode_solver_bytes(physics, &[body]),
        )
    };
    let (pose_a, bytes_a) = run_rest(2);
    let (pose_b, bytes_b) = run_rest(15);
    assert_eq!(pose_a, pose_b);
    assert_ne!(
        bytes_a, bytes_b,
        "encode_solver_state must distinguish sleep timer accumulation"
    );

    // 2. Explicit one-way passage state divergence with identical visible pose.
    let run_one_way = |drop_through: bool| {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let world = app.world_mut().unwrap();
        let plat = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::new(4.0, 0.2),
                },
                OneWayCollider2d::default(),
                Transform::from_xy(0.0, 0.0),
            ))
            .id();
        let mut actor_cmd = world.spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0.0, 0.0),
            Velocity2d::default(),
        ));
        if drop_through {
            actor_cmd.insert(OneWayPassThrough2d {
                remaining_seconds: 0.0,
                ignored_platforms: vec![plat],
            });
        }
        let actor = actor_cmd.id();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        encode_solver_bytes(physics, &[plat, actor])
    };
    assert_ne!(
        run_one_way(false),
        run_one_way(true),
        "encode_solver_state must capture active one-way passage state"
    );
}

#[test]
fn baryx_2d_multi_contact_retirement_produces_deterministic_order() {
    let run = |reverse: bool| {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let ids = if reverse { [4, 3, 2, 1] } else { [1, 2, 3, 4] };
        let mut neighbors = Vec::new();
        let center;
        {
            let world = app.world_mut().unwrap();
            for id in ids {
                let ent = world
                    .spawn((
                        entity_id(id),
                        RigidBody2d::Static,
                        Collider2d::circle(0.6),
                        Transform::from_xy((id as f32 - 2.5) * 0.2, 0.0),
                    ))
                    .id();
                neighbors.push((id, ent));
            }
            center = world
                .spawn((
                    entity_id(100),
                    RigidBody2d::KinematicPosition,
                    Collider2d::circle(1.0),
                    Transform::from_xy(0.0, 0.0),
                ))
                .id();
        }
        app.step_fixed(STEP).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<CollisionEvent2d>>()
            .clear();
        app.world_mut().unwrap().despawn(center);
        app.step_fixed(STEP).unwrap();

        let id_of = |e: Entity| {
            if e == center {
                100u64
            } else {
                neighbors.iter().find(|&&(_, ne)| ne == e).unwrap().0
            }
        };
        MessageCursor::default()
            .read(app.world().resource::<Messages<CollisionEvent2d>>())
            .map(|ev| match *ev {
                CollisionEvent2d::Stopped { a, b } => (id_of(a), id_of(b)),
                CollisionEvent2d::Started { a, b } => (u64::MAX, id_of(a) + id_of(b)),
            })
            .collect::<Vec<_>>()
    };

    let forward = run(false);
    let reversed = run(true);
    assert_eq!(forward.len(), 4);
    assert_eq!(forward, reversed);
}

#[test]
fn baryx_2d_custom_mass_properties_survive_group_and_sensor_edits() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let ball = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            MassProperties2d {
                mass: ColliderMass2d::Mass(8.0),
                center_of_mass: Some(Vec2::new(0.25, 0.0)),
            },
            Transform::from_xy(0.0, 0.0),
            Velocity2d::default(),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    // Edit CollisionGroups2d (triggers `replace_shape`) and verify mass/COM override persists.
    app.world_mut()
        .unwrap()
        .entity_mut(ball)
        .insert(CollisionGroups2d::new(0b10, 0b10));
    app.step_fixed(STEP).unwrap();

    // Apply impulse of 16 N*s at origin (offset -0.25 from custom COM -> produces torque too!).
    app.world_mut()
        .unwrap()
        .entity_mut(ball)
        .insert(ExternalImpulseAtPoint2d {
            impulse: Vec2::new(0.0, 16.0),
            point: Vec2::ZERO,
        });
    app.step_fixed(STEP).unwrap();

    let vel = *app.world().get::<Velocity2d>(ball).unwrap();
    assert!(
        (vel.linear.y - 2.0).abs() < 0.05,
        "custom mass=8.0 must survive CollisionGroups edit (expected vy≈2.0, got {})",
        vel.linear.y
    );
    assert!(
        vel.angular.abs() > 0.5,
        "custom center_of_mass must survive CollisionGroups edit (expected nonzero angular vel, got {})",
        vel.angular
    );
}

#[test]
fn baryx_2d_same_frame_static_segment_to_dynamic_circle_succeeds() {
    let mut app = baryx_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Static,
            Collider2d::Segment {
                a: Vec2::new(-1.0, 0.0),
                b: Vec2::new(1.0, 0.0),
            },
            Transform::from_xy(0.0, 3.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld2d>().body_error(entity),
        None
    );

    // Switch body type AND geometry in the exact same frame.
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert((RigidBody2d::Dynamic, Collider2d::circle(0.5)));
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(entity), None);
    assert!(
        physics.body_pose(entity).unwrap().translation.y < 2.9,
        "dynamic circle should fall under gravity after same-frame transition"
    );
}

#[test]
fn baryx_2d_toggling_lock_rotation_preserves_velocity_and_reattaches_joint() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.2),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    let bob = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.4),
            Transform::from_xy(2.0, 0.0),
            Velocity2d::linear(Vec2::new(0.0, 4.0)),
        ))
        .id();
    // Prismatic rail along +Y at x=2.0: allows translation along Y even when rotation is locked,
    // while pulling X back to 2.0 to prove the joint stays bound.
    let joint = world
        .spawn(
            Joint2d::new(anchor, bob, JointKind2d::Prismatic { limits: None }).with_frames(
                PhysicsPose2d::new(Vec2::new(2.0, 0.0), FRAC_PI_2),
                PhysicsPose2d::new(Vec2::ZERO, FRAC_PI_2),
            ),
        )
        .id();
    app.step_fixed(STEP).unwrap();

    // Toggle rotation locking and apply an impulse on the same tick.
    app.world_mut().unwrap().entity_mut(bob).insert((
        LockedAxes2d {
            lock_rotation: true,
            ..Default::default()
        },
        ExternalImpulse2d {
            impulse: Vec2::new(3.0, 0.0),
            torque_impulse: 0.0,
        },
    ));
    for _ in 0..15 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(physics.contains_joint(joint));
    let pose = physics.body_pose(bob).unwrap();
    assert!(
        pose.translation.y > 0.7,
        "velocity should be preserved across lock_rotation toggle, got y={}",
        pose.translation.y
    );
    assert!(
        (pose.translation.x - 2.0).abs() < 0.15,
        "prismatic joint must stay bound and constrain x≈2.0, got x={}",
        pose.translation.x
    );
}

#[test]
fn teleport_and_rotation_lock_preserve_velocity_unless_overridden() {
    let backends: &[PhysicsBackend] = &[
        PhysicsBackend::Baryx,
        #[cfg(feature = "rapier")]
        PhysicsBackend::Rapier,
    ];
    for &backend in backends {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let body = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                Transform::IDENTITY,
                Velocity2d {
                    linear: Vec2::new(4., -3.),
                    angular: 2.,
                },
                Ccd2d,
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let before = *app.world().get::<Velocity2d>(body).unwrap();
        assert!(before.angular.abs() > 1.);
        let target = Vec2::new(11., 7.);
        app.world_mut().unwrap().entity_mut(body).insert((
            Teleport2d,
            Transform::from_xy(target.x, target.y),
            LockedAxes2d::ROTATION_LOCKED,
        ));
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        let after = world.get::<Velocity2d>(body).unwrap();
        assert!(
            (after.linear - before.linear).length() < 1e-5,
            "{backend:?}: {after:?}"
        );
        assert_eq!(after.angular, 0.);
        assert!(world.get::<Teleport2d>(body).is_none());
        let position = world
            .resource::<PhysicsWorld2d>()
            .body_pose(body)
            .unwrap()
            .translation;
        assert!(
            (position - target - before.linear * STEP.as_secs_f32()).length() < 1e-4,
            "{backend:?}: {position:?}"
        );
        let replacement = Velocity2d::linear(Vec2::new(-7., 3.));
        app.world_mut().unwrap().entity_mut(body).insert((
            Teleport2d,
            Transform::IDENTITY,
            LockedAxes2d::default(),
            replacement,
        ));
        app.step_fixed(STEP).unwrap();
        assert_eq!(app.world().get::<Velocity2d>(body), Some(&replacement));
    }
}

#[test]
fn baryx_2d_mixed_segment_compound_tracks_dynamic_transitions() {
    let mut app = baryx_app();
    let compound = CompoundCollider2d::from_parts(vec![
        part(
            PhysicsPose2d::IDENTITY,
            Collider2d::Segment {
                a: -Vec2::X,
                b: Vec2::X,
            },
        ),
        part(PhysicsPose2d::IDENTITY, Collider2d::circle(0.5)),
    ])
    .unwrap();
    let world = app.world_mut().unwrap();
    let converted = world
        .spawn((
            RigidBody2d::Static,
            compound.clone(),
            Transform::from_xy(-4., 3.),
            Ccd2d,
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(converted).insert(RigidBody2d::Dynamic);
    let direct = world
        .spawn((
            RigidBody2d::Dynamic,
            compound,
            Transform::from_xy(4., 3.),
            Ccd2d,
        ))
        .id();
    for _ in 0..4 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(converted), None);
    assert_eq!(physics.body_error(direct), None);
    let y = physics.body_pose(converted).unwrap().translation.y;
    assert!(y < 3.);
    assert!((y - physics.body_pose(direct).unwrap().translation.y).abs() < 1e-5);
    for mode in [
        RigidBody2d::KinematicPosition,
        RigidBody2d::Static,
        RigidBody2d::Dynamic,
    ] {
        app.world_mut().unwrap().entity_mut(converted).insert(mode);
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.body_error(converted), None, "{mode:?}");
        assert!(physics.body_pose(converted).is_some());
    }
}

#[test]
fn baryx_2d_dynamic_compound_segment_order_independent_and_clean_detach() {
    let run = |segment_first: bool| {
        let mut app = baryx_app();
        let seg = part(
            PhysicsPose2d::IDENTITY,
            Collider2d::Segment {
                a: Vec2::new(-1.0, 0.0),
                b: Vec2::new(1.0, 0.0),
            },
        );
        let circle = part(PhysicsPose2d::IDENTITY, Collider2d::circle(0.5));
        let parts = if segment_first {
            vec![seg, circle]
        } else {
            vec![circle, seg]
        };
        let compound = CompoundCollider2d::from_parts(parts).unwrap();
        let body = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody2d::Dynamic, compound, Transform::from_xy(0.0, 4.0)))
            .id();
        for _ in 0..10 {
            app.step_fixed(STEP).unwrap();
        }
        let y = {
            let physics = app.world().resource::<PhysicsWorld2d>();
            assert_eq!(physics.body_error(body), None);
            physics.body_pose(body).unwrap().translation.y
        };
        // Detaching the compound must succeed cleanly with zero leaked query shapes.
        app.world_mut()
            .unwrap()
            .entity_mut(body)
            .remove::<CompoundCollider2d>();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.body_error(body), None);
        assert!(
            physics
                .colliders_at_point(
                    physics.body_pose(body).unwrap().translation,
                    PhysicsQueryFilter2d::default(),
                )
                .unwrap()
                .is_empty()
        );
        y
    };

    let y_seg_first = run(true);
    let y_circle_first = run(false);
    assert!(y_seg_first < 3.9);
    assert!((y_seg_first - y_circle_first).abs() < 1e-4);
}

#[test]
fn baryx_2d_joint_nonzero_frame_rotation_uses_canonical_reference_angle() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.2),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    let child = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Box {
                half_extents: Vec2::new(0.5, 0.2),
            },
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    // `q_a * q_f1 == q_b * q_f2` with `q_a = 0`, `q_f1 = +PI/4`, `q_f2 = 0` => `q_b = +PI/4`.
    world.spawn(Joint2d::new(anchor, child, JointKind2d::Fixed).with_frames(
        PhysicsPose2d::new(Vec2::ZERO, FRAC_PI_4),
        PhysicsPose2d::IDENTITY,
    ));
    for _ in 0..45 {
        app.step_fixed(STEP).unwrap();
    }
    let rot = app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(child)
        .unwrap()
        .rotation;
    assert!(
        (rot - FRAC_PI_4).abs() < 0.08,
        "expected child rotation near +FRAC_PI_4 ({FRAC_PI_4}), got {rot}"
    );
}

#[test]
fn baryx_2d_damped_body_sleeps_in_zero_gravity() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Damping2d {
                linear: 2.0,
                angular: 1.5,
            },
            Transform::from_xy(0.0, 0.0),
            Velocity2d::default(),
        ))
        .id();
    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    let sample = app
        .world()
        .resource::<PhysicsWorld2d>()
        .committed_bodies()
        .into_iter()
        .find(|s| s.entity == body)
        .unwrap();
    assert!(
        sample.sleeping,
        "zero-gravity damped body at rest must fall asleep"
    );
}

#[test]
fn baryx_2d_nondefault_dominance_and_high_restitution_return_explicit_errors() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let ok_dom = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Dominance2d(0),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    let bad_dom = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Dominance2d(4),
            Transform::from_xy(4.0, 0.0),
        ))
        .id();
    let bad_rest = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            PhysicsMaterial {
                friction: 0.5,
                restitution: 1.5,
            },
            Transform::from_xy(8.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.body_error(ok_dom), None);
    assert_eq!(
        physics.body_error(bad_dom),
        Some(PhysicsError2d::UnsupportedDominance(4))
    );
    assert_eq!(
        physics.body_error(bad_rest),
        Some(PhysicsError2d::UnsupportedRestitution)
    );
}

#[test]
fn baryx_2d_compound_partial_subshape_exit_keeps_contact_and_sensor_active() {
    for is_sensor in [false, true] {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let compound = CompoundCollider2d::from_parts(vec![
            part(
                PhysicsPose2d::new(Vec2::new(-0.8, 0.0), 0.0),
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
            ),
            part(
                PhysicsPose2d::new(Vec2::new(0.8, 0.0), 0.0),
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
            ),
        ])
        .unwrap();
        let host = {
            let world = app.world_mut().unwrap();
            let mut cmd = world.spawn((RigidBody2d::Static, compound, Transform::IDENTITY));
            if is_sensor {
                cmd.insert(Sensor2d);
            }
            cmd.id()
        };
        // Wide box overlaps BOTH compound sub-shapes initially.
        let visitor = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::new(1.0, 0.4),
                },
                Transform::from_xy(0.0, 0.0),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .resource::<PhysicsWorld2d>()
                .contacts_with(visitor)
                .len(),
            1
        );

        // Slide right so visitor leaves left sub-shape (`x=-0.8`) while STILL overlapping right (`x=+0.8`).
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<CollisionEvent2d>>()
            .clear();
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<SensorEvent2d>>()
            .clear();
        app.world_mut()
            .unwrap()
            .entity_mut(visitor)
            .insert((Transform::from_xy(1.1, 0.0), Teleport2d));
        app.step_fixed(STEP).unwrap();

        let world = app.world();
        assert_eq!(
            world
                .resource::<PhysicsWorld2d>()
                .contacts_with(visitor)
                .len(),
            1,
            "is_sensor={is_sensor}: leaving only one sub-shape must keep entity contact active"
        );
        if is_sensor {
            assert!(
                MessageCursor::default()
                    .read(world.resource::<Messages<SensorEvent2d>>())
                    .next()
                    .is_none(),
                "must not prematurely emit SensorEvent2d::Exited"
            );
        } else {
            assert!(
                MessageCursor::default()
                    .read(world.resource::<Messages<CollisionEvent2d>>())
                    .next()
                    .is_none(),
                "must not prematurely emit CollisionEvent2d::Stopped"
            );
        }

        // Now move completely clear of BOTH sub-shapes -> must emit exactly one End/Exited!
        app.world_mut()
            .unwrap()
            .entity_mut(visitor)
            .insert((Transform::from_xy(5.0, 0.0), Teleport2d));
        app.step_fixed(STEP).unwrap();

        let world = app.world();
        assert!(
            world
                .resource::<PhysicsWorld2d>()
                .contacts_with(visitor)
                .is_empty()
        );
        if is_sensor {
            let evs: Vec<_> = MessageCursor::default()
                .read(world.resource::<Messages<SensorEvent2d>>())
                .copied()
                .collect();
            assert_eq!(evs.len(), 1);
            assert!(matches!(evs[0], SensorEvent2d::Exited { .. }));
            assert!(evs[0].matches_pair(host, visitor));
        } else {
            let evs: Vec<_> = MessageCursor::default()
                .read(world.resource::<Messages<CollisionEvent2d>>())
                .copied()
                .collect();
            assert_eq!(evs.len(), 1);
            assert!(matches!(evs[0], CollisionEvent2d::Stopped { .. }));
            assert!(evs[0].matches_pair(host, visitor));
        }
    }
}

#[test]
fn baryx_2d_motion_edits_preserve_native_contacts_without_duplicate_edges() {
    for (from, to) in [
        (RigidBody2d::Static, RigidBody2d::KinematicPosition),
        (
            RigidBody2d::KinematicPosition,
            RigidBody2d::KinematicVelocity,
        ),
        (RigidBody2d::Dynamic, RigidBody2d::KinematicPosition),
    ] {
        for sensor in [false, true] {
            let mut app = baryx_app();
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
            let a = world
                .spawn((from, Collider2d::circle(0.5), Transform::IDENTITY))
                .id();
            let b = world
                .spawn((
                    RigidBody2d::Dynamic,
                    Collider2d::circle(0.5),
                    Transform::from_xy(0.999, 0.),
                ))
                .id();
            if sensor {
                world.entity_mut(b).insert(Sensor2d);
            }
            let mut collisions = MessageCursor::default();
            let mut sensors = MessageCursor::default();
            for step in 0..3 {
                if step == 1 {
                    app.world_mut().unwrap().entity_mut(a).insert(to);
                }
                app.step_fixed(STEP).unwrap();
                let world = app.world();
                let contacts = world.resource::<PhysicsWorld2d>().contacts_with(a);
                assert_eq!(
                    contacts.len(),
                    1,
                    "{from:?} -> {to:?}, sensor={sensor}, step={step}"
                );
                assert_eq!(contacts[0].is_sensor, sensor);
                let solid: Vec<_> = collisions
                    .read(world.resource::<Messages<CollisionEvent2d>>())
                    .collect();
                let overlaps: Vec<_> = sensors
                    .read(world.resource::<Messages<SensorEvent2d>>())
                    .collect();
                assert_eq!(solid.len(), usize::from(step == 0 && !sensor));
                assert_eq!(overlaps.len(), usize::from(step == 0 && sensor));
                assert!(
                    solid
                        .iter()
                        .all(|e| matches!(e, CollisionEvent2d::Started { .. })
                            && e.matches_pair(a, b))
                );
                assert!(overlaps.iter().all(|e| matches!(e, SensorEvent2d::Entered { .. }) && e.matches_pair(a,b)));
            }
        }
    }
}

#[test]
fn baryx_2d_two_sensors_survive_uniform_rebase_and_cross_instance_restore() {
    fn scene(x: f32) -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let a = world
            .spawn((
                RigidBody2d::Static,
                Sensor2d,
                Collider2d::circle(1.),
                Transform::from_xy(x, 0.),
            ))
            .id();
        let b = world
            .spawn((
                RigidBody2d::Dynamic,
                Sensor2d,
                Collider2d::circle(1.),
                Transform::from_xy(x + 1., 0.),
            ))
            .id();
        (app, a, b)
    }
    let (mut app, a, b) = scene(130.);
    let check = |app: &App| {
        let physics = app.world().resource::<PhysicsWorld2d>();
        for entity in [a, b] {
            let contacts = physics.contacts_with(entity);
            assert_eq!(contacts.len(), 1);
            assert!(contacts[0].is_sensor);
        }
        let center = physics.body_pose(a).unwrap().translation;
        for include_sensors in [false, true] {
            let filter = PhysicsQueryFilter2d {
                include_sensors,
                exclude: Some(a),
                ..Default::default()
            };
            let hits = physics.overlap_circle(center, 0.5, filter).unwrap();
            if include_sensors {
                assert_eq!(hits, [b]);
            } else {
                assert!(hits.is_empty());
            }
        }
        assert!(physics.contact_manifolds(a, b).is_empty());
    };
    app.step_fixed(STEP).unwrap();
    check(&app);
    let mut cursor = MessageCursor::default();
    let mut events = cursor.read(app.world().resource::<Messages<SensorEvent2d>>());
    assert!(matches!(events.next(), Some(SensorEvent2d::Entered { .. })));
    assert!(events.next().is_none());
    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 64.;
    settings.grid_snap = 1.;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
    app.update_with_delta(STEP / 2).unwrap();
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().last_delta.x,
        128.
    );
    check(&app);
    app.step_fixed(STEP).unwrap();
    check(&app);
    assert_eq!(
        cursor
            .read(app.world().resource::<Messages<SensorEvent2d>>())
            .count(),
        0
    );
    let cp = app
        .world()
        .resource::<PhysicsWorld2d>()
        .capture_checkpoint();
    let (mut restored, c, d) = scene(2.);
    assert_eq!((a, b), (c, d));
    restored
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .try_restore_checkpoint(&cp)
        .unwrap();
    check(&restored);
    restored.step_fixed(STEP).unwrap();
    check(&restored);
    assert!(
        restored
            .world()
            .resource::<Messages<SensorEvent2d>>()
            .is_empty()
    );
}

#[test]
fn baryx_2d_kinematic_one_way_contacts_use_the_moving_support_face() {
    for angle in [0., FRAC_PI_2] {
        let rotation = Quat::from_rotation_z(angle);
        let outward = (rotation * nara_core::Vec3::Y).truncate();
        for (side, ignore) in [(1., false), (-1., false), (1., true)] {
            let mut app = baryx_app();
            let world = app.world_mut().unwrap();
            let platform = world
                .spawn((
                    RigidBody2d::Static,
                    Collider2d::Box {
                        half_extents: Vec2::new(2., 0.2),
                    },
                    OneWayCollider2d::default(),
                    Transform {
                        rotation,
                        ..Transform::IDENTITY
                    },
                ))
                .id();
            let pose = |distance: f32| {
                let p = outward * (distance * side);
                Transform::from_xy(p.x, p.y)
            };
            let actor = world
                .spawn((
                    RigidBody2d::KinematicPosition,
                    Collider2d::circle(0.5),
                    pose(0.8),
                ))
                .id();
            if ignore {
                world.entity_mut(actor).insert(OneWayPassThrough2d {
                    remaining_seconds: 0.,
                    ignored_platforms: vec![platform],
                });
            }
            app.step_fixed(STEP).unwrap();
            let mut cursor = MessageCursor::default();
            let landing = side > 0. && !ignore;
            let path = if landing {
                [0.68, 0.68, 0.69, 0.8]
            } else {
                [0.68, 0.1, -0.68, -0.8]
            };
            for (step, distance) in path.into_iter().enumerate() {
                app.world_mut()
                    .unwrap()
                    .entity_mut(actor)
                    .insert(pose(distance));
                app.step_fixed(STEP).unwrap();
                let physics = app.world().resource::<PhysicsWorld2d>();
                let active = landing && step < 2;
                assert_eq!(
                    physics.contacts_with(actor).len(),
                    usize::from(active),
                    "angle={angle} side={side} ignore={ignore} step={step}"
                );
                assert_eq!(
                    !physics.contact_manifolds(actor, platform).is_empty(),
                    active
                );
                let mut events = cursor.read(app.world().resource::<Messages<CollisionEvent2d>>());
                if landing && step == 0 {
                    assert!(matches!(
                        events.next(),
                        Some(CollisionEvent2d::Started { .. })
                    ));
                }
                if landing && step == 2 {
                    assert!(matches!(
                        events.next(),
                        Some(CollisionEvent2d::Stopped { .. })
                    ));
                }
                assert!(events.next().is_none());
            }
        }
    }
}

#[test]
fn baryx_2d_kinematic_contact_closes_when_both_bodies_become_static() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let a = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.5),
            Transform::IDENTITY,
        ))
        .id();
    let b = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(0.5),
            Transform::from_xy(0.5, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .contacts_with(a)
            .len(),
        1
    );
    let world = app.world_mut().unwrap();
    world.resource_mut::<Messages<CollisionEvent2d>>().clear();
    world.entity_mut(b).insert(RigidBody2d::Static);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    assert!(physics.contacts_with(a).is_empty());
    assert!(physics.contact_manifolds(a, b).is_empty());
    let mut cursor = MessageCursor::default();
    let mut events = cursor.read(world.resource::<Messages<CollisionEvent2d>>());
    let stopped = events.next().unwrap();
    assert!(matches!(stopped, CollisionEvent2d::Stopped { .. }) && stopped.matches_pair(a, b));
    assert!(events.next().is_none());
}

#[test]
fn baryx_2d_solid_to_sensor_switch_flushes_stale_solid_contact() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let world = app.world_mut().unwrap();
    let a = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::circle(0.5),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    let b = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(0.5),
            Transform::from_xy(0.5, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .contacts_with(a)
            .iter()
            .filter(|c| !c.is_sensor)
            .count(),
        1
    );

    // Switch `a` in-place to Sensor2d -> stale solid contact must close and sensor overlap must open.
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<CollisionEvent2d>>()
        .clear();
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent2d>>()
        .clear();
    app.world_mut().unwrap().entity_mut(a).insert(Sensor2d);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let contacts = world.resource::<PhysicsWorld2d>().contacts_with(a);
    assert_eq!(contacts.len(), 1);
    assert!(contacts[0].is_sensor);
    assert!(
        MessageCursor::default()
            .read(world.resource::<Messages<CollisionEvent2d>>())
            .any(|e| matches!(e, CollisionEvent2d::Stopped { .. }) && e.matches_pair(a, b))
    );
    assert!(
        MessageCursor::default()
            .read(world.resource::<Messages<SensorEvent2d>>())
            .any(|e| matches!(e, SensorEvent2d::Entered { .. }) && e.matches_pair(a, b))
    );

    // Switch `a` back to solid -> sensor overlap must close and solid contact must open.
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<CollisionEvent2d>>()
        .clear();
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SensorEvent2d>>()
        .clear();
    app.world_mut().unwrap().entity_mut(a).remove::<Sensor2d>();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let contacts = world.resource::<PhysicsWorld2d>().contacts_with(a);
    assert_eq!(contacts.len(), 1);
    assert!(!contacts[0].is_sensor);
    assert!(
        MessageCursor::default()
            .read(world.resource::<Messages<SensorEvent2d>>())
            .any(|e| matches!(e, SensorEvent2d::Exited { .. }) && e.matches_pair(a, b))
    );
    assert!(
        MessageCursor::default()
            .read(world.resource::<Messages<CollisionEvent2d>>())
            .any(|e| matches!(e, CollisionEvent2d::Started { .. }) && e.matches_pair(a, b))
    );
}

#[test]
fn baryx_2d_contact_manifolds_have_distinct_world_witnesses_and_collider_local_anchors() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let compound = CompoundCollider2d::from_parts(vec![part(
        PhysicsPose2d::new(Vec2::new(1.0, 0.0), 0.0),
        Collider2d::circle(0.5),
    )])
    .unwrap();
    let world = app.world_mut().unwrap();
    let a = world
        .spawn((RigidBody2d::Static, compound, Transform::from_xy(0.0, 0.0)))
        .id();
    let b = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(0.5),
            Transform::from_xy(1.8, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld2d>();
    let fwd = physics.contact_manifolds(a, b);
    let rev = physics.contact_manifolds(b, a);
    assert_eq!(fwd, rev);
    assert_eq!(fwd.len(), 1);
    let m = &fwd[0];
    assert_eq!(m.points.len(), 1);
    let p = m.points[0];
    assert!(
        (p.world_b - p.world_a).length() > 0.1,
        "penetrating circles must report distinct world witnesses: {p:?}"
    );
    assert!(
        ((p.world_b - p.world_a).dot(m.normal) - p.distance).abs() < 1e-4,
        "(world_b - world_a)·normal must equal distance: {p:?}, normal={:?}",
        m.normal
    );
    // Compound sub-shape is offset at x=+1.0, radius 0.5 -> local witness on `a` is near x=+1.5!
    let a_local = if m.a == a { p.local_a } else { p.local_b };
    assert!(
        (a_local.x - 1.5).abs() < 0.05,
        "compound local anchor must be in collider-local space near x=1.5, got {a_local:?}"
    );
}

#[test]
fn baryx_2d_elastic_bounce_publishes_consistent_impact_and_force() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let surface = PhysicsMaterial::new(0., 0.9);
    let floor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(4., 0.5),
            },
            Transform::from_xy(0., -0.5),
            surface,
        ))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(1., 0.5),
            surface,
            Velocity2d::linear(-Vec2::Y * 10.),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert!(world.get::<Velocity2d>(ball).unwrap().linear.y > 0.);
    let mut impact_cursor = MessageCursor::default();
    let mut force_cursor = MessageCursor::default();
    let mut impacts = impact_cursor.read(world.resource::<Messages<ImpactEvent2d>>());
    let mut forces = force_cursor.read(world.resource::<Messages<ContactForceEvent2d>>());
    let impact = impacts.next().unwrap();
    let force = forces.next().unwrap();
    assert!(impacts.next().is_none());
    assert!(forces.next().is_none());
    assert_eq!((impact.a, impact.b), (force.a, force.b));
    let direction = if impact.a == floor {
        assert_eq!(impact.b, ball);
        Vec2::Y
    } else {
        assert_eq!((impact.a, impact.b), (ball, floor));
        -Vec2::Y
    };
    assert!(impact.normal.dot(direction) > 0.99);
    assert!((impact.point.x - 1.).abs() < 0.01);
    assert!(impact.max_normal_impulse > 0.);
    assert!(impact.total_normal_impulse >= impact.max_normal_impulse);
    assert!(
        (force.total_force_magnitude * STEP.as_secs_f32() - impact.total_normal_impulse).abs()
            < 1e-4
    );
    assert!(
        (force.total_force * STEP.as_secs_f32() - impact.normal * impact.total_normal_impulse)
            .length()
            < 1e-4
    );
}

#[test]
fn baryx_2d_sleeping_contacts_emit_no_forces_and_multi_normal_forces_sum_as_vectors() {
    // Part A: Sleeping contact emits zero current-step forces/impacts.
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::new(6.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
        ))
        .id();
    let box_ent = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Box {
                half_extents: Vec2::splat(0.5),
            },
            Transform::from_xy(0.0, 0.5),
        ))
        .id();
    for _ in 0..120 {
        app.step_fixed(STEP).unwrap();
    }
    let sleeping = app
        .world()
        .resource::<PhysicsWorld2d>()
        .committed_bodies()
        .into_iter()
        .find(|s| s.entity == box_ent)
        .unwrap()
        .sleeping;
    assert!(sleeping, "resting box should fall asleep");
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<ContactForceEvent2d>>()
        .clear();
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<ImpactEvent2d>>()
        .clear();
    app.step_fixed(STEP).unwrap();
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ContactForceEvent2d>>())
            .next()
            .is_none(),
        "sleeping contact must not emit current-step ContactForceEvent2d"
    );
    assert!(
        MessageCursor::default()
            .read(app.world().resource::<Messages<ImpactEvent2d>>())
            .next()
            .is_none(),
        "sleeping contact must not emit current-step ImpactEvent2d"
    );
    assert!(
        !app.world()
            .resource::<PhysicsWorld2d>()
            .contact_manifolds(floor, box_ent)
            .is_empty(),
        "contact_manifolds should still retain sleeping manifold"
    );

    // Part B: Compound vise pinching a dynamic circle on both left and right faces simultaneously.
    let mut vise_app = baryx_app();
    vise_app
        .world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let vise_compound = CompoundCollider2d::from_parts(vec![
        part(
            PhysicsPose2d::new(Vec2::new(-0.95, 0.0), 0.0),
            Collider2d::Box {
                half_extents: Vec2::new(0.5, 1.5),
            },
        ),
        part(
            PhysicsPose2d::new(Vec2::new(0.95, 0.0), 0.0),
            Collider2d::Box {
                half_extents: Vec2::new(0.5, 1.5),
            },
        ),
    ])
    .unwrap();
    let world = vise_app.world_mut().unwrap();
    let vise = world
        .spawn((RigidBody2d::Static, vise_compound, Transform::IDENTITY))
        .id();
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    vise_app.step_fixed(STEP).unwrap();
    let force_ev = MessageCursor::default()
        .read(vise_app.world().resource::<Messages<ContactForceEvent2d>>())
        .find(|ev| (ev.a == vise && ev.b == ball) || (ev.a == ball && ev.b == vise))
        .copied()
        .expect("pinched circle should emit ContactForceEvent2d");
    assert!(force_ev.total_force_magnitude > 0.0);
    assert!(
        force_ev.total_force.length() < force_ev.total_force_magnitude * 0.25,
        "opposing manifolds must cancel in vector total_force ({:?}) while scalar magnitude={} stays positive",
        force_ev.total_force,
        force_ev.total_force_magnitude
    );
}

#[test]
fn baryx_2d_convex_polygon_points_returns_validated_hull() {
    let raw = vec![
        Vec2::new(1.0, 1.0),
        Vec2::new(0.0, 0.0), // strictly interior!
        Vec2::new(-1.0, -1.0),
        Vec2::new(1.0, -1.0),
        Vec2::new(-1.0, 1.0),
    ];
    let shape = StaticShape2d::new(&Collider2d::ConvexPolygon { points: raw.into() }).unwrap();
    let hull = shape.convex_polygon_points().unwrap();
    assert_eq!(
        hull.len(),
        4,
        "interior point must be excluded from hull: {hull:?}"
    );
    assert!(!hull.contains(&Vec2::ZERO));
}

#[test]
fn baryx_2d_small_inertia_preserves_ppm_scale_equivalence() {
    let run = |ppm: f32| {
        let mut app = App::new();
        app.insert_resource(Physics2dConfig::with_pixels_per_meter(ppm).unwrap())
            .unwrap();
        app.add_plugin(Physics2dPlugin::baryx()).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        // Tiny box: inertia at ppm=1 is (1/12)*m*(w^2+h^2) << 1e-6 when mass=0.001, half_extents=0.02!
        let box_ent = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Box {
                    half_extents: Vec2::splat(0.02 * ppm),
                },
                MassProperties2d::mass(0.001),
                Transform::IDENTITY,
                ExternalImpulse2d {
                    impulse: Vec2::ZERO,
                    torque_impulse: 1.0e-7 * ppm * ppm,
                },
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        app.world()
            .resource::<PhysicsWorld2d>()
            .committed_bodies()
            .into_iter()
            .find(|s| s.entity == box_ent)
            .unwrap()
            .velocity
            .angular
    };

    let w_meter = run(1.0);
    let w_pixel = run(100.0);
    assert!(
        w_meter > 0.1,
        "expected nonzero angular velocity, got {w_meter}"
    );
    assert!(
        (w_meter - w_pixel).abs() / w_meter.abs().max(1e-6) < 0.02,
        "small-inertia angular response must be ppm-scale invariant: meter={w_meter}, pixel={w_pixel}"
    );
}

#[test]
fn baryx_2d_locked_translation_off_center_impulse_applies_angular_impulse() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Box {
                half_extents: Vec2::splat(0.5),
            },
            LockedAxes2d {
                lock_translation_x: true,
                ..Default::default()
            },
            Transform::IDENTITY,
            Velocity2d::default(),
            ExternalImpulseAtPoint2d {
                impulse: Vec2::new(5.0, 0.0),
                point: Vec2::new(0.0, 0.5),
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let vel = *app.world().get::<Velocity2d>(body).unwrap();
    assert_eq!(vel.linear.x, 0.0);
    assert!(
        vel.angular.abs() > 1.0,
        "off-center impulse along locked translation axis must still apply angular impulse, got {}",
        vel.angular
    );
}

#[test]
fn baryx_2d_parented_kinematic_and_rotated_compound_one_way_platforms() {
    // P2-6: Parented kinematic one-way platform uses composed world target velocity.
    let mut app = baryx_app();
    let (parent, ball) = {
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::from_xy(0.0, 10.0)).id();
        world.spawn((
            ChildOf(parent),
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::new(3.0, 0.1),
            },
            OneWayCollider2d::default(),
            Transform::from_xy(0.0, 0.0),
        ));
        let ball = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.4),
                Transform::from_xy(0.0, 10.8),
            ))
            .id();
        (parent, ball)
    };
    for _ in 0..45 {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(parent)
            .unwrap()
            .translation
            .y += 0.01;
        app.step_fixed(STEP).unwrap();
    }
    let parent_y = app.world().get::<Transform>(parent).unwrap().translation.y;
    let ball_y = app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(ball)
        .unwrap()
        .translation
        .y;
    assert!(
        ball_y > parent_y + 0.3,
        "ball must remain supported atop parented rising one-way platform (parent_y={parent_y}, ball_y={ball_y})"
    );

    // P2-7: Compound one-way platform with a locally 90°-rotated sub-shape still uses body outward normal (+Y).
    let mut comp_app = baryx_app();
    let compound = CompoundCollider2d::from_parts(vec![part(
        PhysicsPose2d::new(Vec2::ZERO, FRAC_PI_2),
        Collider2d::Box {
            half_extents: Vec2::new(0.1, 3.0),
        },
    )])
    .unwrap();
    let ball2 = {
        let world = comp_app.world_mut().unwrap();
        world.spawn((
            RigidBody2d::Static,
            compound,
            OneWayCollider2d::default(),
            Transform::from_xy(0.0, 0.0),
        ));
        world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.4),
                Transform::from_xy(0.0, 1.0),
            ))
            .id()
    };
    for _ in 0..45 {
        comp_app.step_fixed(STEP).unwrap();
    }
    let y2 = comp_app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(ball2)
        .unwrap()
        .translation
        .y;
    assert!(
        (y2 - 0.5).abs() < 0.1,
        "compound one-way with locally rotated sub-shape must support landing along body +Y, got y={y2}"
    );
}

#[test]
fn baryx_2d_rotating_platform_uses_relative_rider_velocity() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let (platform, rider) = {
        let world = app.world_mut().unwrap();
        let platform = world
            .spawn((
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::new(3.0, 0.2),
                },
                Transform::IDENTITY,
            ))
            .id();
        // Rider rests on right side of platform while platform rotates clockwise (moving surface DOWN).
        // Rider moves down slower than platform surface -> separating relative to surface, must NOT be clamped!
        let rider = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.3),
                Transform::from_xy(2.0, 0.505),
                Velocity2d::linear(Vec2::new(0.0, -0.2)),
            ))
            .id();
        (platform, rider)
    };
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(platform)
        .insert(Transform {
            translation: Vec2::ZERO.extend(0.0),
            rotation: Quat::from_rotation_z(-0.08),
            scale: nara_core::Vec3::ONE,
        });
    app.step_fixed(STEP).unwrap();
    let vel = *app.world().get::<Velocity2d>(rider).unwrap();
    assert!(
        vel.linear.y < -0.1,
        "rider separating relative to downward-rotating surface must not have velocity zeroed, got vy={}",
        vel.linear.y
    );
}

#[test]
fn baryx_2d_rotating_support_respects_contact_disabled_joint() {
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let platform = world
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::Box {
                half_extents: Vec2::new(3., 0.2),
            },
            Transform::IDENTITY,
        ))
        .id();
    let rider = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.3),
            Transform::from_xy(2., 0.5),
            Velocity2d::default(),
        ))
        .id();
    // A very soft spring suppresses collision without carrying the rider.
    let spring = world
        .spawn(Joint2d::new(
            platform,
            rider,
            JointKind2d::Spring {
                rest_length: Vec2::new(2., 0.5).length(),
                stiffness: 0.01,
                damping: 0.,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .rotation = Quat::from_rotation_z(0.04);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    assert!(physics.contains_joint(spring));
    assert!(physics.contacts_with(rider).is_empty());
    assert!(world.get::<Velocity2d>(rider).unwrap().linear.length() < 0.01);
}

#[test]
fn baryx_2d_spring_joint_uses_inverse_mass_and_refreshes_on_mass_change() {
    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let (bob, _joint) = {
        let world = app.world_mut().unwrap();
        // Static anchor WITH a small collider (its cached_mass > 0 if not ignored via inverse mass!).
        let anchor = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::circle(0.1),
                Transform::from_xy(0.0, 0.0),
            ))
            .id();
        let bob = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                MassProperties2d::mass(10.0),
                Transform::from_xy(2.0, 0.0),
                Velocity2d::default(),
            ))
            .id();
        let joint = world
            .spawn(Joint2d::new(
                anchor,
                bob,
                JointKind2d::Spring {
                    rest_length: 1.0,
                    stiffness: 10.0,
                    damping: 0.0,
                },
            ))
            .id();
        (bob, joint)
    };
    // With true eff_mass = m_bob = 10.0 and k = 10.0, omega = 1.0 rad/s.
    // After 10 ticks (~0.16s), x should still be near 2.0 - 0.5*1*0.16^2 ≈ 1.987 (NOT snapped to 1.0!).
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let x_heavy = app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(bob)
        .unwrap()
        .translation
        .x;
    assert!(
        x_heavy > 1.85,
        "static anchor must contribute inv_mass=0 so heavy bob moves gently, got x={x_heavy}"
    );

    // Now reduce bob mass to 0.25 -> spring must refresh and pull much faster!
    app.world_mut().unwrap().entity_mut(bob).insert((
        Transform::from_xy(2.0, 0.0),
        Teleport2d,
        Velocity2d::default(),
        MassProperties2d::mass(0.25),
    ));
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let x_light = app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(bob)
        .unwrap()
        .translation
        .x;
    assert!(
        x_light < x_heavy - 0.15,
        "updating bob mass must refresh spring parameters (heavy={x_heavy}, light={x_light})"
    );
}

#[test]
fn baryx_2d_prismatic_velocity_motor_honors_damping() {
    let run = |damping: f32| {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let world = app.world_mut().unwrap();
        let anchor = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::circle(0.2),
                Transform::IDENTITY,
            ))
            .id();
        let slider = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::circle(0.5),
                MassProperties2d::mass(2.0),
                Transform::IDENTITY,
                Velocity2d::default(),
            ))
            .id();
        world.spawn((
            Joint2d::new(anchor, slider, JointKind2d::Prismatic { limits: None }),
            JointMotor2d {
                target_pos: 0.0,
                target_vel: 4.0,
                stiffness: 0.0,
                damping,
                max_force: 200.0,
            },
        ));
        for _ in 0..5 {
            app.step_fixed(STEP).unwrap();
        }
        app.world().get::<Velocity2d>(slider).unwrap().linear.x
    };

    let low = run(0.5);
    let high = run(50.0);
    assert!(
        high > low * 2.0,
        "higher prismatic velocity-motor damping must accelerate faster: low={low}, high={high}"
    );
}

#[test]
fn baryx_2d_rebase_preserves_exact_exempt_entity_position() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let exact_x = 1.25_f32;
    let exact_y = 0.375_f32;
    let exempt = world
        .spawn((
            OriginExempt,
            RigidBody2d::Static,
            Collider2d::circle(0.5),
            Transform::from_xy(exact_x, exact_y),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let world = app.world_mut().unwrap();
    let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
    settings.rebase_threshold = 100.0;
    settings.grid_snap = 1.0;
    world.spawn((FloatingOrigin3d, Transform::from_xyz(100_000.0, 0.0, 0.0)));
    app.update_with_delta(STEP / 2).unwrap();

    let pose = app
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(exempt)
        .unwrap();
    assert_eq!(pose.translation.x, exact_x);
    assert_eq!(pose.translation.y, exact_y);
}

#[test]
fn baryx_2d_zero_mask_collider_returned_by_unfiltered_queries() {
    let mut app = baryx_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Static,
            Collider2d::Box {
                half_extents: Vec2::splat(1.0),
            },
            CollisionGroups2d::new(0, 0),
            Transform::from_xy(4.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld2d>();
    let unfiltered = PhysicsQueryFilter2d::default();
    assert_eq!(unfiltered.groups, None);

    assert_eq!(
        physics
            .cast_ray(Vec2::ZERO, Vec2::X, 10.0, unfiltered)
            .unwrap()
            .unwrap()
            .entity,
        entity
    );
    assert!(
        physics
            .intersects_ray(Vec2::ZERO, Vec2::X, 10.0, unfiltered)
            .unwrap()
    );
    assert_eq!(
        physics
            .cast_ray_all(Vec2::ZERO, Vec2::X, 10.0, unfiltered)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        physics
            .colliders_at_point(Vec2::new(4.0, 0.0), unfiltered)
            .unwrap(),
        vec![entity]
    );
    assert_eq!(
        physics
            .project_point(Vec2::new(2.0, 0.0), true, unfiltered)
            .unwrap()
            .unwrap()
            .entity,
        entity
    );
    assert_eq!(
        physics
            .cast_shape(
                Collider2d::circle(0.5),
                PhysicsPose2d::IDENTITY,
                Vec2::new(5.0, 0.0),
                unfiltered,
            )
            .unwrap()
            .unwrap()
            .entity,
        entity
    );
    assert_eq!(
        physics
            .overlap_aabb(Vec2::new(2.5, -0.5), Vec2::new(5.0, 0.5), unfiltered)
            .unwrap(),
        vec![entity]
    );
    assert_eq!(
        physics
            .overlap_shape(
                Collider2d::circle(0.5),
                PhysicsPose2d::new(Vec2::new(4.0, 0.0), 0.0),
                unfiltered,
            )
            .unwrap(),
        vec![entity]
    );

    // Explicit collision groups still reject zero-mask colliders.
    let explicit = PhysicsQueryFilter2d {
        groups: Some(CollisionGroups2d::default()),
        ..Default::default()
    };
    assert!(
        physics
            .cast_ray(Vec2::ZERO, Vec2::X, 10.0, explicit)
            .unwrap()
            .is_none()
    );
    assert!(
        physics
            .colliders_at_point(Vec2::new(4.0, 0.0), explicit)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn baryx_2d_static_surface_ray_inside_shape_survives_huge_max_distance() {
    let box_col = shape_collider(
        &Collider2d::Box {
            half_extents: Vec2::splat(0.5),
        },
        PhysicsPose2d::IDENTITY,
    )
    .unwrap();
    let scene = StaticCollisionScene::new_baryx([box_col]).unwrap();
    let hit = scene
        .cast_ray(Vec2::ZERO, Vec2::X, 1.0e8, StaticQueryFilter::default())
        .unwrap()
        .expect("interior surface ray must find exit even with max_distance=1e8");
    assert!(
        (hit.distance - 0.5).abs() < 1e-4,
        "got distance={}",
        hit.distance
    );
    assert!((hit.point.x - 0.5).abs() < 1e-4);
    assert!(hit.normal.abs_diff_eq(Vec2::X, 1e-4));
}

#[test]
fn baryx_2d_committed_bodies_reports_kinematic_position_velocity() {
    let mut app = baryx_app();
    let mover = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::KinematicPosition,
            Collider2d::circle(0.5),
            Transform::from_xy(0.0, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(mover)
        .unwrap()
        .translation
        .x = 0.16;
    app.step_fixed(STEP).unwrap();

    let sample = app
        .world()
        .resource::<PhysicsWorld2d>()
        .committed_bodies()
        .into_iter()
        .find(|s| s.entity == mover)
        .unwrap();
    assert!(
        (sample.velocity.linear.x - 10.0).abs() < 0.05,
        "expected committed kinematic velocity near 10.0, got {:?}",
        sample.velocity
    );
}

#[cfg(feature = "debug-draw")]
#[test]
fn baryx_2d_debug_draw_honors_custom_colors_budget_and_rotated_geometry() {
    use nara_core::Color;
    use nara_physics2d::{PhysicsDebugDraw2dConfig, draw_physics_world_2d};
    use nara_render_frame::DebugDraw2d;

    let mut app = baryx_app();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody2d::Static,
        Collider2d::Box {
            half_extents: Vec2::new(2.0, 0.5),
        },
        Transform {
            translation: Vec2::ZERO.extend(0.0),
            rotation: Quat::from_rotation_z(FRAC_PI_4),
            scale: nara_core::Vec3::ONE,
        },
    ));
    world.spawn((
        RigidBody2d::Static,
        Sensor2d,
        Collider2d::circle(0.5),
        Transform::from_xy(5.0, 0.0),
    ));
    app.step_fixed(STEP).unwrap();

    let physics = app.world().resource::<PhysicsWorld2d>();
    let config = PhysicsDebugDraw2dConfig {
        static_color: Color::rgb(0.11, 0.22, 0.33),
        sensor_color: Color::rgb(0.88, 0.44, 0.22),
        ..Default::default()
    };
    let mut draw = DebugDraw2d::default();
    draw_physics_world_2d(physics, &config, &mut draw);
    let expected_static = [0.11, 0.22, 0.33, 1.0];
    let expected_sensor = [0.88, 0.44, 0.22, 1.0];
    assert!(draw.lines().iter().any(|l| l.color == expected_static));
    assert!(draw.lines().iter().any(|l| l.color == expected_sensor));
    // Verify rotated box outline is truly rotated (edges are diagonal, NOT axis-aligned AABB!).
    let static_lines: Vec<_> = draw
        .lines()
        .iter()
        .filter(|l| l.color == expected_static)
        .collect();
    assert_eq!(static_lines.len(), 4);
    assert!(static_lines.iter().all(|l| {
        let d = l.points[1] - l.points[0];
        d.x.abs() > 0.1 && d.y.abs() > 0.1
    }));

    // Verify line budget cap is strictly respected.
    let mut tiny = DebugDraw2d::with_max_lines(3);
    draw_physics_world_2d(physics, &config, &mut tiny);
    assert_eq!(tiny.lines().len(), 3);
    assert_eq!(tiny.remaining_lines(), 0);
}

#[test]
fn baryx_2d_tick_by_tick_rollback_with_contacts_sleep_compound_and_rebase() {
    let run = |rollback_at_tick: Option<usize>| {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let (floor, sleeper, compound_host, visitor) = {
            let world = app.world_mut().unwrap();
            let floor = world
                .spawn((
                    entity_id(1),
                    RigidBody2d::Static,
                    Collider2d::Box {
                        half_extents: Vec2::new(20.0, 0.5),
                    },
                    Transform::from_xy(0.0, -0.5),
                ))
                .id();
            let sleeper = world
                .spawn((
                    entity_id(2),
                    RigidBody2d::Dynamic,
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                    Damping2d {
                        linear: 0.5,
                        angular: 0.5,
                    },
                    Transform::from_xy(0.0, 0.55),
                    Velocity2d::default(),
                ))
                .id();
            let compound = CompoundCollider2d::from_parts(vec![
                part(
                    PhysicsPose2d::new(Vec2::new(-0.8, 0.0), 0.0),
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                ),
                part(
                    PhysicsPose2d::new(Vec2::new(0.8, 0.0), 0.0),
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                ),
            ])
            .unwrap();
            let compound_host = world
                .spawn((
                    entity_id(3),
                    RigidBody2d::Static,
                    Sensor2d,
                    compound,
                    Transform::from_xy(5.0, 3.0),
                ))
                .id();
            let visitor = world
                .spawn((
                    entity_id(4),
                    RigidBody2d::KinematicPosition,
                    Collider2d::Box {
                        half_extents: Vec2::new(1.0, 0.4),
                    },
                    Transform::from_xy(5.0, 3.0),
                ))
                .id();
            (floor, sleeper, compound_host, visitor)
        };
        let tracked = [floor, sleeper, compound_host, visitor];
        let mut trace = Vec::new();
        for tick in 0..80 {
            if tick == 20 {
                app.world_mut()
                    .unwrap()
                    .get_mut::<Transform>(visitor)
                    .unwrap()
                    .translation
                    .x += 1.0;
            }
            if tick == 25 {
                let world = app.world_mut().unwrap();
                let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
                settings.rebase_threshold = 64.0;
                settings.grid_snap = 1.0;
                world.spawn((FloatingOrigin3d, Transform::from_xyz(128.0, 0.0, 0.0)));
                app.update_with_delta(Duration::ZERO).unwrap();
                assert_eq!(
                    app.world().resource::<WorldOriginOffset3d>().last_delta.x,
                    128.0
                );
            }
            app.step_fixed(STEP).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            let digest = physics.baryx_state_digest().unwrap().unwrap();
            let solver_bytes = encode_solver_bytes(physics, &tracked);
            trace.push((digest, solver_bytes.clone()));

            if rollback_at_tick == Some(tick) {
                let cp = physics.capture_checkpoint();
                let timeline = app.capture_fixed_timeline().unwrap();
                let stf = *app.world().get::<Transform>(sleeper).unwrap();
                let svel = *app.world().get::<Velocity2d>(sleeper).unwrap();
                let vtf = *app.world().get::<Transform>(visitor).unwrap();
                let mid_digest = digest;
                let mid_bytes = solver_bytes;
                // Mutate along an alternate timeline, then roll back cleanly.
                app.world_mut()
                    .unwrap()
                    .entity_mut(sleeper)
                    .insert(Velocity2d::linear(Vec2::new(15.0, 12.0)));
                for _ in 0..10 {
                    app.step_fixed(STEP).unwrap();
                }
                app.restore_fixed_timeline(&timeline).unwrap();
                {
                    let world = app.world_mut().unwrap();
                    world.entity_mut(sleeper).insert((stf, svel));
                    world.entity_mut(visitor).insert(vtf);
                    world
                        .resource_mut::<PhysicsWorld2d>()
                        .try_restore_checkpoint(&cp)
                        .unwrap();
                }
                let physics = app.world().resource::<PhysicsWorld2d>();
                assert_eq!(physics.baryx_state_digest().unwrap().unwrap(), mid_digest);
                assert_eq!(encode_solver_bytes(physics, &tracked), mid_bytes);
            }
        }
        trace
    };

    let baseline = run(None);
    let rolled_back = run(Some(35));
    assert_eq!(baseline.len(), rolled_back.len());
    for (tick, (a, b)) in baseline.iter().zip(rolled_back.iter()).enumerate() {
        assert_eq!(a.0, b.0, "baryx_state_digest diverged at tick {tick}");
        assert_eq!(
            a.1, b.1,
            "encode_solver_state bytes diverged at tick {tick}"
        );
    }
}

#[test]
fn projection_ties_follow_authored_part_order_even_for_masked_shapes() {
    for first in [-2., 2.] {
        for masked in [false, true] {
            let mut app = baryx_app();
            let parts = [first, -first].map(|x| CompoundPart2d {
                pose: PhysicsPose2d::new(Vec2::X * x, 0.),
                shape: Collider2d::circle(0.5),
            });
            let compound = CompoundCollider2d::from_parts(parts.to_vec()).unwrap();
            let mut body = app
                .world_mut()
                .unwrap()
                .spawn((compound, Transform::IDENTITY));
            if masked {
                body.insert(CollisionGroups2d::new(1, 0));
            }
            app.step_fixed(STEP).unwrap();
            let hit = app
                .world()
                .resource::<PhysicsWorld2d>()
                .project_point(Vec2::ZERO, false, Default::default())
                .unwrap()
                .unwrap();
            assert_eq!(hit.point, Vec2::X * (first * 0.75));
            assert_eq!(hit.distance, 1.5);
        }
    }
}
