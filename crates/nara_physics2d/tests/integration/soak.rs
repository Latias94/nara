use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_ecs::Entity;
use nara_physics2d::{
    Collider2d, Physics2dPlugin, PhysicsQueryFilter2d, PhysicsWorld2d, RigidBody2d, Sensor2d,
    Velocity2d,
};
use nara_scene::spatial::Transform;

const BALL: Collider2d = Collider2d::Circle { radius: 0.25 };

fn advance(app: &mut App, entities: [Entity; 3], ticks: usize) -> [[u32; 3]; 3] {
    let mut bits = [[0; 3]; 3];
    for _ in 0..ticks {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let physics = world.resource::<PhysicsWorld2d>();
        assert_eq!(physics.committed_bodies().len(), entities.len());
        assert_eq!(physics.colliders().count(), entities.len());
        let sensor = physics.colliders().find(|c| c.sensor).unwrap();
        assert_eq!(sensor.entity, entities[2]);
        for (i, entity) in entities.into_iter().enumerate() {
            let transform = world.get::<Transform>(entity).unwrap();
            assert!(transform.translation.is_finite() && transform.rotation.is_finite());
            assert!(transform.scale.is_finite() && transform.translation.z.is_finite());
            let pose = physics.body_pose(entity).unwrap();
            assert!(pose.translation.is_finite() && pose.rotation.is_finite());
            bits[i] = [pose.translation.x, pose.translation.y, pose.rotation].map(f32::to_bits);
        }
    }
    bits
}

fn run() -> Vec<[[u32; 3]; 3]> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let mut poses = Vec::new();
    // Each wave uses six warmup ticks, four forward, four replay and one removal tick.
    for wave in 0..8 {
        let world = app.world_mut().unwrap();
        let x = wave as f32;
        let ball = world
            .spawn((
                RigidBody2d::Dynamic,
                BALL,
                Transform::from_xy(x, 2.0),
                Velocity2d::default(),
            ))
            .id();
        let mover = world
            .spawn((
                RigidBody2d::KinematicVelocity,
                BALL,
                Transform::from_xy(x, 0.0),
                Velocity2d::linear(Vec2::X),
            ))
            .id();
        let sensor = world
            .spawn((Sensor2d, BALL, Transform::from_xy(x, 2.0)))
            .id();
        let entities = [ball, mover, sensor];
        let initial = advance(&mut app, entities, 6);
        let timeline = app.capture_fixed_timeline().unwrap();
        let checkpoint = app
            .world()
            .resource::<PhysicsWorld2d>()
            .capture_checkpoint();
        let inputs = [ball, mover].map(|entity| {
            let world = app.world();
            (
                *world.get::<Transform>(entity).unwrap(),
                *world.get::<Velocity2d>(entity).unwrap(),
            )
        });
        let expected = advance(&mut app, entities, 4);
        assert_ne!(initial[0], expected[0]);
        assert_ne!(initial[1], expected[1]);

        app.restore_fixed_timeline(&timeline).unwrap();
        let world = app.world_mut().unwrap();
        for (entity, input) in [ball, mover].into_iter().zip(inputs) {
            world.entity_mut(entity).insert(input);
        }
        world
            .resource_mut::<PhysicsWorld2d>()
            .restore_checkpoint(&checkpoint);
        assert_eq!(advance(&mut app, entities, 4), expected);
        poses.push(expected);

        for entity in entities {
            assert!(app.world_mut().unwrap().despawn(entity));
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert!(physics.committed_bodies().is_empty());
        assert_eq!(physics.colliders().count(), 0);
        assert!(physics.committed_contacts().is_empty());
        assert!(entities.iter().all(|&id| physics.body_pose(id).is_none()));
        let filter = PhysicsQueryFilter2d {
            include_sensors: true,
            ..Default::default()
        };
        let hits = physics
            .overlap_circle(Vec2::new(x, 1.0), 2.0, filter)
            .unwrap();
        assert!(hits.is_empty());
    }
    poses
}

#[test]
fn sensor_and_body_churn_replays_bit_for_bit_over_120_ticks() {
    assert_eq!(run(), run());
}
