use std::time::Duration;

use nara_app::App;
use nara_ecs::{Disabled, Messages};

use super::*;
use crate::{
    CollisionEvent2d, ExternalForce2d, Physics2dPlugin, PhysicsArea2d, PhysicsAreaEvent2d,
    SensorEvent2d,
};

use rapier2d::{
    math::Vector,
    prelude::{ColliderHandle, RigidBodyHandle},
};

const STEP: Duration = Duration::from_millis(16);

fn handles(physics: &PhysicsWorld2d, entity: Entity) -> (RigidBodyHandle, ColliderHandle) {
    let entry = &physics.as_rapier().bodies[&entity];
    (entry.handle, entry.collider.as_ref().unwrap().handle)
}

#[test]
fn parked_body_reuses_both_handles_and_resets_history_across_rollback() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            PhysicsDisablePolicy2d::Sleep,
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            PhysicsInterpolation::Interpolate,
            Velocity2d::linear(Vec2::X),
            ExternalForce2d {
                force: Vec2::X,
                torque: 1.0,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let (rb, co) = handles(physics, entity);
    let initial = physics.body_pose(entity).unwrap();
    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    app.step_fixed(STEP).unwrap();
    let checkpoint = app
        .world()
        .resource::<PhysicsWorld2d>()
        .capture_checkpoint();
    let timeline = app.capture_fixed_timeline().unwrap();
    let destination = Vec2::new(80.0, 40.0);
    let mut result = None;
    for replay in [false, true] {
        if replay {
            app.world_mut()
                .unwrap()
                .entity_mut(entity)
                .remove::<PhysicsDisablePolicy2d>();
            app.restore_fixed_timeline(&timeline).unwrap();
            let world = app.world_mut().unwrap();
            assert_eq!(
                world.get::<PhysicsDisablePolicy2d>(entity),
                Some(&PhysicsDisablePolicy2d::Sleep)
            );
            world.entity_mut(entity).insert(Disabled);
            world
                .resource_mut::<PhysicsWorld2d>()
                .restore_checkpoint(&checkpoint);
        }
        app.world_mut().unwrap().entity_mut(entity).insert((
            Transform::from_translation((destination).extend(0.0)),
            Velocity2d::default(),
            ExternalForce2d::default(),
        ));
        for _ in 0..3 {
            app.step_fixed(STEP).unwrap();
            let world = app.world();
            let physics = world.resource::<PhysicsWorld2d>();
            assert_eq!(handles(physics, entity), (rb, co));
            assert_eq!(physics.body_pose(entity), Some(initial));
            let rapier = physics.as_rapier();
            let body = &rapier.native.bodies[rb];
            assert!(!body.is_enabled());
            assert!(body.is_sleeping());
            assert_eq!(Velocity2d::from_native(body), Velocity2d::default());
            assert_eq!(body.user_force(), Vector::ZERO);
            assert_eq!(body.user_torque(), 0.0);
            assert!(!rapier.native.colliders[co].is_enabled());
            assert_eq!(rapier.written_back_last_tick, 0);
            assert_eq!(
                world.get::<Transform>(entity).unwrap().translation,
                destination.extend(0.0)
            );
            assert!(physics.colliders().next().is_none());
            assert!(
                physics
                    .overlap_circle(initial.translation, 1.0, Default::default())
                    .unwrap()
                    .is_empty()
            );
        }
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<Disabled>();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(handles(physics, entity), (rb, co));
        let rapier = physics.as_rapier();
        assert!(rapier.native.bodies[rb].is_enabled());
        assert!(rapier.native.colliders[co].is_enabled());
        let pose = &rapier.bodies[&entity].pose;
        assert_eq!(pose.previous, pose.current);
        assert_eq!(pose.current.translation.x, destination.x);
        assert!(pose.current.translation.y < destination.y);
        assert_eq!(pose.current, *result.get_or_insert(pose.current));
        assert_eq!(
            physics
                .overlap_circle(destination, 1.0, Default::default())
                .unwrap(),
            [entity]
        );
    }
}

#[test]
fn repeated_parking_reuses_the_same_slots_and_applies_new_velocity_on_resume() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            PhysicsDisablePolicy2d::Sleep,
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let slots = handles(app.world().resource(), entity);
    for x in [10.0, -10.0, 0.0] {
        app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
        app.step_fixed(STEP).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::new(0.0, x))
            .unwrap();
        assert!(
            world.resource::<PhysicsWorld2d>().as_rapier().native.bodies[slots.0].is_sleeping()
        );
        world
            .entity_mut(entity)
            .insert((Transform::from_xy(x, 0.0), Velocity2d::linear(Vec2::X)));
        world.entity_mut(entity).remove::<Disabled>();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(handles(physics, entity), slots);
        let rapier = physics.as_rapier();
        assert_eq!(rapier.native.bodies.len(), 1);
        assert_eq!(rapier.native.colliders.len(), 1);
        let pose = &rapier.bodies[&entity].pose;
        assert_eq!(pose.previous, pose.current);
        assert!((pose.current.translation.x - x - STEP.as_secs_f32()).abs() < 1e-5);
    }
}

#[test]
fn parking_closes_contacts_sensors_and_areas_once() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let area = world
        .spawn((
            Collider2d::circle(5.0),
            PhysicsArea2d {
                wind_acceleration: Vec2::X,
                ..Default::default()
            },
        ))
        .id();
    let floor = world
        .spawn((Collider2d::circle(1.0), Transform::from_xy(0.0, -1.4)))
        .id();
    let body = world
        .spawn((
            PhysicsDisablePolicy2d::Sleep,
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world.resource::<PhysicsWorld2d>().contacts_with(body).len(),
        2
    );
    let mut collisions = world
        .resource::<Messages<CollisionEvent2d>>()
        .get_cursor_current();
    let mut sensors = world
        .resource::<Messages<SensorEvent2d>>()
        .get_cursor_current();
    let mut areas = world
        .resource::<Messages<PhysicsAreaEvent2d>>()
        .get_cursor();
    assert_eq!(
        areas.read(world.resource()).copied().collect::<Vec<_>>(),
        [PhysicsAreaEvent2d::Entered { area, body }]
    );
    app.world_mut().unwrap().entity_mut(body).insert(Disabled);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let physics = world.resource::<PhysicsWorld2d>();
    assert!(physics.contacts_with(body).is_empty());
    assert!(physics.committed_contacts().is_empty());
    let rapier = physics.as_rapier();
    assert!(rapier.native.bodies[rapier.bodies[&body].handle].is_sleeping());
    let stopped = collisions
        .read(world.resource())
        .copied()
        .collect::<Vec<_>>();
    assert!(matches!(
        stopped.as_slice(),
        [CollisionEvent2d::Stopped { .. }]
    ));
    assert!(stopped[0].matches_pair(body, floor));
    let exited = sensors.read(world.resource()).copied().collect::<Vec<_>>();
    assert!(matches!(exited.as_slice(), [SensorEvent2d::Exited { .. }]));
    assert!(exited[0].matches_pair(body, area));
    assert_eq!(
        areas.read(world.resource()).copied().collect::<Vec<_>>(),
        [PhysicsAreaEvent2d::Exited { area, body }]
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(collisions.read(app.world().resource()).count(), 0);
    assert_eq!(sensors.read(app.world().resource()).count(), 0);
    assert_eq!(areas.read(app.world().resource()).count(), 0);
}

#[test]
fn removing_pooled_components_or_despawning_retires_every_slot() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let ordinary = world.spawn(Collider2d::circle(0.5)).id();
    let pooled = [1.0, 2.0, 3.0, 4.0, 5.0].map(|x| {
        world
            .spawn((
                PhysicsDisablePolicy2d::Sleep,
                RigidBody2d::Dynamic,
                Transform::from_xy(x, 0.0),
                Collider2d::circle(0.25),
            ))
            .id()
    });
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    for entity in pooled.into_iter().chain([ordinary]) {
        world.entity_mut(entity).insert(Disabled);
    }
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let rapier = world.resource::<PhysicsWorld2d>().as_rapier();
    assert!(rapier.body_handle(ordinary).is_none());
    assert_eq!(rapier.native.bodies.len(), pooled.len());
    assert_eq!(rapier.native.colliders.len(), pooled.len());
    world.despawn(pooled[0]);
    world.entity_mut(pooled[1]).remove::<RigidBody2d>();
    world.entity_mut(pooled[2]).remove::<Collider2d>();
    world
        .entity_mut(pooled[3])
        .insert(PhysicsDisablePolicy2d::Retire);
    world
        .entity_mut(pooled[4])
        .remove::<PhysicsDisablePolicy2d>();
    app.step_fixed(STEP).unwrap();
    let rapier = app.world().resource::<PhysicsWorld2d>().as_rapier();
    assert!(rapier.bodies.is_empty());
    assert!(rapier.collider_entities.is_empty());
    assert!(rapier.native.bodies.is_empty());
    assert!(rapier.native.colliders.is_empty());
}
