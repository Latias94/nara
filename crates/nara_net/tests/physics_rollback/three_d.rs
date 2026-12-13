use std::collections::BTreeMap;

use nara_app::{App, CoreStage, FixedEventLog, FixedSimSet};
use nara_core::Vec3;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, World};
use nara_input::{FixedActionState, InputPlugin};
use nara_physics3d::prelude::*;
use nara_scene_data::spatial::Transform3d;

use super::*;

#[path = "three_d_boundaries.rs"]
mod boundaries;

#[derive(Component)]
struct Player(InputSeatId);

fn cuboid(x: f32, y: f32, z: f32) -> Collider3d {
    Collider3d::Cuboid {
        half_extents: Vec3::new(x, y, z),
    }
}

fn runner(reverse: bool) -> (RollbackWorldRunner, BTreeMap<u8, Entity>) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|input: Res<FixedActionState>,
          mut bodies: Query<(&Player, &mut ExternalForce3d, &mut ExternalImpulse3d)>| {
            for (player, mut force, mut impulse) in &mut bodies {
                let input = input.for_seat(player.0);
                force.force.x = if input.pressed("drive") { 7.0 } else { 0.0 };
                if input.just_pressed("shove") {
                    impulse.impulse.x = 0.7;
                }
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();

    // Assign every entity before giving any joint its endpoints, so joints also start in
    // opposite ECS orders across the two peers.
    let mut ids = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    if reverse {
        ids.reverse();
    }
    let world = app.world_mut().unwrap();
    let entities: BTreeMap<_, _> = ids
        .into_iter()
        .map(|id| (id, world.spawn(identity(id)).id()))
        .collect();
    let entity = |id| entities[&id];
    world.entity_mut(entity(1)).insert((
        Transform3d::from_xyz(0.0, -0.25, 0.0),
        cuboid(12.0, 0.25, 12.0),
    ));
    for (id, y, seat) in [(2, 0.49, LOCAL), (3, 1.49, REMOTE)] {
        world.entity_mut(entity(id)).insert((
            Player(seat),
            Transform3d::from_xyz(0.0, y, 0.0),
            cuboid(0.5, 0.5, 0.5),
            RigidBody3d::Dynamic,
            Velocity3d::default(),
            Sleeping3d::default(),
            ExternalForce3d::default(),
            ExternalImpulse3d::default(),
        ));
    }
    for (id, gravity) in [(4, -4.0), (5, 8.0)] {
        world.entity_mut(entity(id)).insert((
            Transform3d::IDENTITY,
            cuboid(16.0, 16.0, 16.0),
            Sensor3d,
            PhysicsArea3d {
                priority: 10,
                gravity: Some(Vec3::Y * gravity),
                gravity_mode: PhysicsAreaOverrideMode::ReplaceAndStop,
                ..Default::default()
            },
        ));
    }
    world.entity_mut(entity(6)).insert((
        Transform3d::from_xyz(4.0, 5.0, 0.0),
        cuboid(0.3, 0.3, 0.3),
        RigidBody3d::Dynamic,
        Velocity3d::default(),
    ));
    let mut stack_joint = Joint3d::new(entity(2), entity(3), JointKind3d::Fixed)
        .with_anchors(Vec3::Y * 0.5, Vec3::NEG_Y * 0.5);
    stack_joint.contacts_enabled = true;
    world.entity_mut(entity(7)).insert(stack_joint);
    world.entity_mut(entity(8)).insert((
        Transform3d::from_xyz(0.0, 0.5, -1.5),
        cuboid(0.3, 0.3, 0.3),
        RigidBody3d::Dynamic,
        Velocity3d::default(),
    ));
    world.entity_mut(entity(9)).insert(
        Joint3d::new(entity(2), entity(8), JointKind3d::Spherical)
            .with_anchors(Vec3::NEG_Z * 0.75, Vec3::Z * 0.75),
    );
    world.entity_mut(entity(10)).insert((
        Transform3d::from_xyz(-4.0, 2.0, 0.0),
        cuboid(0.3, 0.3, 0.3),
        CharacterMotor3d::default().with_gravity_scale(1.0),
    ));
    (RollbackWorldRunner::new(app).unwrap(), entities)
}

fn body_bits(world: &World) -> Vec<([u32; 13], bool)> {
    world
        .resource::<PhysicsWorld3d>()
        .committed_bodies()
        .into_iter()
        .map(|row| {
            let values: Vec<_> = row
                .pose
                .translation
                .to_array()
                .into_iter()
                .chain(row.pose.rotation.to_array())
                .chain(row.velocity.linear.to_array())
                .chain(row.velocity.angular.to_array())
                .map(f32::to_bits)
                .collect();
            (values.try_into().unwrap(), row.sleeping)
        })
        .collect()
}

#[test]
fn late_remote_input_replays_3d_stack_joints_and_tied_gravity_in_reverse_spawn_order() {
    let (reference, entities) = runner(false);
    let (peer, other_entities) = runner(true);
    assert!(entities[&4].index_u32() < entities[&5].index_u32());
    assert!(other_entities[&4].index_u32() > other_entities[&5].index_u32());
    let mut floor_ticks = 0;
    let mut area_enters = 0;
    let mut largest_speed = 0.0_f32;
    let (reference, peer) = compare_timeline(reference, peer, |tick, world| {
        let physics = world.resource::<PhysicsWorld3d>();
        assert!(physics.contains_joint(entities[&7]));
        assert!(physics.contains_joint(entities[&9]));
        floor_ticks += usize::from(
            physics
                .contacts_with(entities[&2])
                .iter()
                .any(|pair| !pair.is_sensor && (pair.a == entities[&1] || pair.b == entities[&1])),
        );
        area_enters += world.resource::<FixedEventLog<PhysicsAreaEvent3d>>().at(tick).iter().filter(|event| {
            matches!(event, PhysicsAreaEvent3d::Entered { area, body } if [entities[&4], entities[&5]].contains(area) && *body == entities[&6])
        }).count();
        let probe = world.get::<Velocity3d>(entities[&6]).unwrap();
        if tick <= 20 {
            assert!(
                (probe.linear.y + 4.0 * STEP.as_secs_f32() * tick as f32).abs() < 0.0001,
                "UUID-first ReplaceAndStop must choose downward gravity at {tick}, got {:?}",
                probe.linear
            );
        }
        let first = physics.body_pose(entities[&2]).unwrap();
        let second = physics.body_pose(entities[&3]).unwrap();
        assert!(((second.translation - first.translation).length() - 1.0).abs() < 0.03);
        largest_speed = largest_speed.max(
            world
                .get::<Velocity3d>(entities[&3])
                .unwrap()
                .linear
                .length(),
        );
    });
    assert!(
        floor_ticks > 50,
        "continuous contact held for {floor_ticks} ticks"
    );
    assert_eq!(area_enters, 2);
    assert!(largest_speed > 0.2);
    assert_eq!(
        body_bits(reference.app().world()),
        body_bits(peer.app().world())
    );
    let character = reference
        .app()
        .world()
        .get::<CharacterState3d>(entities[&10])
        .unwrap();
    let replayed = peer
        .app()
        .world()
        .get::<CharacterState3d>(other_entities[&10])
        .unwrap();
    assert_eq!(
        character.gravity_velocity().to_array().map(f32::to_bits),
        replayed.gravity_velocity().to_array().map(f32::to_bits)
    );
    assert!(replayed.movement.unwrap().unwrap().grounded);
}

#[test]
fn checkpoint_preserves_sleep_and_an_impulse_wakes_the_replayed_3d_body() {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let actor = world
        .spawn((
            identity(1),
            Transform3d::from_xyz(0.0, 1.0, 0.0),
            RigidBody3d::Dynamic,
            cuboid(0.5, 0.5, 0.5),
            Sleeping3d {
                sleeping: true,
                can_sleep: true,
            },
            Velocity3d::default(),
        ))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    for _ in 0..3 {
        runner.step(STEP, RecordedActions::default()).unwrap();
    }
    let sleeping = runner.capture_checkpoint().unwrap();
    let before = body_bits(runner.app().world());
    let asleep_digest = runner.canonical_digest().unwrap();
    assert!(before[0].1);
    let mut results = Vec::new();
    for pass in 0..2 {
        if pass == 1 {
            runner.restore_checkpoint(&sleeping).unwrap();
            assert_eq!(runner.canonical_digest().unwrap(), asleep_digest);
            assert_eq!(body_bits(runner.app().world()), before);
            assert!(
                runner
                    .app()
                    .world()
                    .get::<Sleeping3d>(actor)
                    .unwrap()
                    .sleeping
            );
        }
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .entity_mut(actor)
            .insert(ExternalImpulse3d {
                impulse: Vec3::X,
                torque_impulse: Vec3::ZERO,
            });
        runner.step(STEP, RecordedActions::default()).unwrap();
        let after = body_bits(runner.app().world());
        assert!(!after[0].1);
        assert!(
            runner
                .app()
                .world()
                .get::<Velocity3d>(actor)
                .unwrap()
                .linear
                .x
                > 0.1
        );
        assert!(
            !runner
                .app()
                .world()
                .get::<Sleeping3d>(actor)
                .unwrap()
                .sleeping
        );
        results.push((after, runner.canonical_digest().unwrap()));
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn equidistant_rays_and_sweeps_use_the_same_identity_in_both_3d_spawn_orders() {
    let mut observations = Vec::new();
    for order in [[2, 1], [1, 2]] {
        let mut app = App::new();
        app.add_plugins((InputPlugin, Physics3dPlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let mut preferred = None;
        for id in order {
            let actor = world
                .spawn((
                    identity(id),
                    Transform3d::from_xyz(2.0, 0.0, 0.0),
                    cuboid(0.5, 0.5, 0.5),
                ))
                .id();
            if id == 1 {
                preferred = Some(actor);
            }
        }
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        runner.step(STEP, RecordedActions::default()).unwrap();
        let physics = runner.app().world().resource::<PhysicsWorld3d>();
        let ray = physics
            .cast_ray(Vec3::ZERO, Vec3::X, 5.0, Default::default())
            .unwrap()
            .unwrap();
        let sweep = physics
            .cast_shape(
                &Collider3d::Sphere { radius: 0.25 },
                PhysicsPose3d::IDENTITY,
                Vec3::X * 5.0,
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
