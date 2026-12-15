use nara_app::{App, CoreStage, FixedEventLog, FixedSimSet};
use nara_core::Vec2;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, World};
use nara_input::{FixedActionState, InputPlugin};
use nara_physics2d::prelude::*;
use nara_scene_data::spatial::Transform2d;

use super::*;

#[path = "two_d_boundaries.rs"]
mod boundaries;

#[derive(Component)]
struct Player(InputSeatId);

#[derive(Component)]
struct LocalCamera;

fn runner(extra_entities: bool) -> (RollbackWorldRunner, [Entity; 4]) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|input: Res<FixedActionState>,
          mut bodies: Query<(&Player, &mut ExternalForce2d, &mut ExternalImpulse2d)>| {
            for (player, mut force, mut impulse) in &mut bodies {
                let input = input.for_seat(player.0);
                force.force.x = if input.pressed("drive") { 8.0 } else { 0.0 };
                if input.just_pressed("shove") {
                    impulse.impulse.x = 0.9;
                }
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            identity(1),
            Transform2d::from_xy(0.0, -0.25),
            Collider2d::rect(Vec2::new(20.0, 0.5)),
        ))
        .id();
    if extra_entities {
        for index in 0..13 {
            world.spawn((LocalCamera, Transform2d::from_xy(index as f32, 30.0)));
        }
    }
    let wall = world
        .spawn((
            identity(2),
            Transform2d::from_xy(2.0, 1.0),
            Collider2d::rect(Vec2::new(0.5, 5.0)),
        ))
        .id();
    let player = |world: &mut World, id, seat, x| {
        world
            .spawn((
                identity(id),
                Player(seat),
                Transform2d::from_xy(x, 0.39),
                Collider2d::circle(0.4),
                RigidBody2d::Dynamic,
                Velocity2d::default(),
                ExternalForce2d::default(),
                ExternalImpulse2d::default(),
            ))
            .id()
    };
    let local = player(world, 3, LOCAL, 1.36);
    let remote = player(world, 4, REMOTE, -0.55);
    world.spawn((
        identity(5),
        Transform2d::from_xy(-5.0, 1.0),
        Collider2d::circle(0.25),
        CharacterMotor2d {
            velocity: Vec2::new(0.2, 0.0),
            ..Default::default()
        },
    ));
    (
        RollbackWorldRunner::new(app).unwrap(),
        [floor, wall, local, remote],
    )
}

fn body_bits(world: &World) -> Vec<([u32; 6], bool)> {
    world
        .resource::<PhysicsWorld2d>()
        .committed_bodies()
        .into_iter()
        .map(|row| {
            (
                [
                    row.pose.translation.x,
                    row.pose.translation.y,
                    row.pose.rotation,
                    row.velocity.linear.x,
                    row.velocity.linear.y,
                    row.velocity.angular,
                ]
                .map(f32::to_bits),
                row.sleeping,
            )
        })
        .collect()
}

#[test]
fn late_remote_input_replays_dynamic_2d_contacts_with_unrelated_ecs_entities() {
    let (reference, [floor, wall, local, remote]) = runner(false);
    let (peer, peer_entities) = runner(true);
    assert_ne!(remote, peer_entities[3]);
    let mut simultaneous_contact_ticks = 0;
    let mut largest_force = 0.0_f32;
    let mut largest_speed = 0.0_f32;
    let (reference, peer) = compare_timeline(reference, peer, |tick, world| {
        let physics = world.resource::<PhysicsWorld2d>();
        let contacts = physics.contacts_with(local);
        let touches = |entity| {
            contacts
                .iter()
                .any(|pair| !pair.is_sensor && (pair.a == entity || pair.b == entity))
        };
        simultaneous_contact_ticks += usize::from(touches(floor) && touches(wall));
        for force in world
            .resource::<FixedEventLog<ContactForceEvent2d>>()
            .at(tick)
        {
            assert!(force.total_force.is_finite());
            if force.a == wall || force.b == wall {
                largest_force = largest_force.max(force.total_force_magnitude);
            }
        }
        largest_speed = largest_speed.max(world.get::<Velocity2d>(remote).unwrap().linear.length());
    });
    assert!(
        simultaneous_contact_ticks > 30,
        "floor and wall contact persisted for {simultaneous_contact_ticks} ticks"
    );
    assert!(largest_force > 10.0, "collision force {largest_force}");
    assert!(
        largest_speed > 0.5,
        "remote player moved at {largest_speed}"
    );
    assert_eq!(
        body_bits(reference.app().world()),
        body_bits(peer.app().world())
    );
}

#[test]
fn checkpoint_replays_a_one_way_passage_and_restores_initial_solver_scale() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    app.insert_resource(Physics2dConfig::with_pixels_per_meter(2.0).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let platform = world
        .spawn((
            identity(1),
            Transform2d::IDENTITY,
            Collider2d::rect(Vec2::new(4.0, 0.2)),
            OneWayCollider2d::default(),
        ))
        .id();
    let actor = world
        .spawn((
            identity(2),
            Transform2d::from_xy(0.0, 0.49),
            RigidBody2d::Dynamic,
            Collider2d::circle(0.4),
            OneWayPassThrough2d::default(),
        ))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let initial = runner.capture_checkpoint().unwrap();
    runner
        .app_mut()
        .insert_resource(Physics2dConfig::with_pixels_per_meter(3.0).unwrap())
        .unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(
        runner
            .app()
            .world()
            .resource::<PhysicsWorld2d>()
            .pixels_per_meter(),
        3.0
    );
    runner.restore_checkpoint(&initial).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let first = runner.canonical_digest().unwrap();
    assert_eq!(
        runner
            .app()
            .world()
            .resource::<PhysicsWorld2d>()
            .pixels_per_meter(),
        2.0
    );
    runner.restore_checkpoint(&initial).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), first);
    for _ in 0..15 {
        runner.step(STEP, RecordedActions::default()).unwrap();
    }
    let physics = runner.app().world().resource::<PhysicsWorld2d>();
    assert!(
        physics
            .contacts_with(actor)
            .iter()
            .any(|pair| pair.a == platform || pair.b == platform)
    );

    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .get_mut::<OneWayPassThrough2d>(actor)
        .unwrap()
        .ignored_platforms
        .push(platform);
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(
        runner
            .app()
            .world()
            .get::<OneWayPassThrough2d>(actor)
            .unwrap()
            .ignored_platforms,
        [platform]
    );
    let during_drop = runner.capture_checkpoint().unwrap();
    let mut trace = Vec::new();
    for _ in 0..32 {
        runner.step(STEP, RecordedActions::default()).unwrap();
        trace.push((
            runner.canonical_digest().unwrap(),
            body_bits(runner.app().world()),
        ));
    }
    let height = runner
        .app()
        .world()
        .resource::<PhysicsWorld2d>()
        .body_pose(actor)
        .unwrap()
        .translation
        .y;
    assert!(height < -1.0, "body descended to {height}");
    assert!(
        runner
            .app()
            .world()
            .get::<OneWayPassThrough2d>(actor)
            .unwrap()
            .ignored_platforms
            .is_empty()
    );
    runner.restore_checkpoint(&during_drop).unwrap();
    assert_eq!(
        runner
            .app()
            .world()
            .get::<OneWayPassThrough2d>(actor)
            .unwrap()
            .ignored_platforms,
        [platform]
    );
    for (digest, bits) in trace {
        runner.step(STEP, RecordedActions::default()).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), digest);
        assert_eq!(body_bits(runner.app().world()), bits);
    }
}

#[test]
fn equidistant_rays_and_sweeps_use_the_same_identity_in_both_2d_spawn_orders() {
    let mut observations = Vec::new();
    for order in [[2, 1], [1, 2]] {
        let mut app = App::new();
        app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let mut preferred = None;
        for id in order {
            let actor = world
                .spawn((
                    identity(id),
                    Transform2d::from_xy(2.0, 0.0),
                    Collider2d::rect(Vec2::ONE),
                ))
                .id();
            if id == 1 {
                preferred = Some(actor);
            }
        }
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner.step(STEP, RecordedActions::default()).unwrap();
        let physics = runner.app().world().resource::<PhysicsWorld2d>();
        let ray = physics
            .cast_ray(Vec2::ZERO, Vec2::X, 5.0, Default::default())
            .unwrap()
            .unwrap();
        let sweep = physics
            .cast_shape(
                Collider2d::circle(0.25),
                PhysicsPose2d::new(Vec2::ZERO, 0.0),
                Vec2::X * 5.0,
                Default::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(Some(ray.entity), preferred);
        assert_eq!(Some(sweep.entity), preferred);
        observations.push((
            ray.distance.to_bits(),
            sweep.fraction.to_bits(),
            runner.canonical_digest().unwrap(),
        ));
    }
    assert_eq!(observations[0], observations[1]);
}

#[test]
fn replacing_a_polyline_during_passage_replays_after_checkpoint_restore() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let platform = world
        .spawn((
            identity(1),
            Collider2d::polyline([0.0, 1.0, 2.0, 3.0, 4.0, 5.0].map(|x| Vec2::new(x, 0.0))),
            OneWayCollider2d::default(),
        ))
        .id();
    let body = world
        .spawn((
            identity(2),
            Transform2d::from_xy(4.5, -0.2),
            Collider2d::circle(0.25),
            RigidBody2d::Dynamic,
            Velocity2d {
                linear: Vec2::Y,
                angular: 0.0,
            },
        ))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let replace = |runner: &mut RollbackWorldRunner| {
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(platform)
            .insert(Collider2d::polyline([Vec2::ZERO, Vec2::X]));
        runner.step(STEP, RecordedActions::default()).unwrap();
        let world = runner.app().world();
        let physics = world.resource::<PhysicsWorld2d>();
        assert_eq!(physics.body_error(platform), None);
        assert_eq!(physics.body_error(body), None);
        assert!(physics.contacts_with(body).is_empty());
        let y = world.get::<Transform2d>(body).unwrap().translation.y;
        assert!((y - (-0.2 + 2.0 * STEP.as_secs_f32())).abs() < 1e-5, "{y}");
        runner.canonical_digest().unwrap()
    };
    let expected = replace(&mut runner);
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(replace(&mut runner), expected);
}

#[test]
fn every_collider_restores_both_committed_and_pending_geometry() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin)).unwrap();
    let e = app
        .world_mut()
        .unwrap()
        .spawn((identity(1), RigidBody2d::Static))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let points = [Vec2::NEG_X, Vec2::X, Vec2::Y];
    let shapes = [
        Collider2d::rect(Vec2::ONE),
        Collider2d::circle(0.5),
        Collider2d::capsule_x(0.25, 0.25),
        Collider2d::capsule_y(0.25, 0.25),
        Collider2d::segment(Vec2::NEG_X, Vec2::X),
        Collider2d::polyline(points),
        Collider2d::convex_polygon(points),
    ];
    for (i, shape) in shapes.iter().enumerate() {
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(e)
            .insert(shape.clone());
        runner.step(STEP, RecordedActions::default()).unwrap();
        let committed = runner.canonical_digest().unwrap();
        let next = &shapes[(i + 1) % shapes.len()];
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(e)
            .insert(next.clone());
        let pending = runner.canonical_digest().unwrap();
        assert_ne!(pending, committed);
        let checkpoint = runner.capture_checkpoint().unwrap();
        runner.step(STEP, RecordedActions::default()).unwrap();
        let advanced = runner.canonical_digest().unwrap();
        runner.restore_checkpoint(&checkpoint).unwrap();
        let world = runner.app().world();
        assert_eq!(world.get::<Collider2d>(e), Some(next));
        assert_eq!(
            world
                .resource::<PhysicsWorld2d>()
                .colliders()
                .next()
                .unwrap()
                .shape,
            shape
        );
        assert_eq!(runner.canonical_digest().unwrap(), pending);
        runner.step(STEP, RecordedActions::default()).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), advanced);
    }
}
