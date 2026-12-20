use nara_app::{App, FixedTime};
use nara_core::Vec3;
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, CharacterMotor3d, CharacterState3d, Collider3d,
    Physics3dPlugin, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d,
};
use nara_scene::spatial::Transform3d;

const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };

#[test]
fn character_support_and_rays_follow_recycled_bodies_over_90_ticks() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let ray = |physics: &PhysicsWorld3d| {
        physics
            .cast_ray(
                Vec3::new(2.0, 5.0, 0.0),
                Vec3::NEG_Y,
                8.0,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap()
            .map(|hit| hit.entity)
    };

    for _ in 0..9 {
        let world = app.world_mut().unwrap();
        let floor = world
            .spawn((
                Collider3d::Cuboid {
                    half_extents: Vec3::new(5.0, 0.5, 5.0),
                },
                Transform3d::from_xyz(0.0, -0.5, 0.0),
            ))
            .id();
        let actor = world
            .spawn((
                CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap(),
                CharacterMotor3d {
                    velocity: Vec3::X,
                    ..Default::default()
                },
                BALL,
                Transform3d::from_xyz(0.0, 0.52, 0.0),
            ))
            .id();
        let ball = world
            .spawn((
                RigidBody3d::Dynamic,
                BALL,
                Transform3d::from_xyz(2.0, 3.0, 0.0),
            ))
            .id();

        for tick in 0..9 {
            if tick == 8 {
                assert!(app.world_mut().unwrap().despawn(ball));
            }
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world();
            let physics = world.resource::<PhysicsWorld3d>();
            let bodies = physics.committed_bodies();
            assert_eq!(bodies.len(), if tick == 8 { 2 } else { 3 });
            assert_eq!(physics.colliders().count(), bodies.len());
            assert_eq!(ray(physics), Some(if tick == 8 { floor } else { ball }));
            for body in bodies {
                let transform = world.get::<Transform3d>(body.entity).unwrap();
                assert!(transform.translation.is_finite() && transform.rotation.is_finite());
                assert!(transform.scale.is_finite());
                assert!(body.pose.translation.is_finite() && body.pose.rotation.is_finite());
            }
            if tick > 0 {
                let state = world.get::<CharacterState3d>(actor).unwrap();
                assert_eq!(state.ground_entity(), Some(floor));
                assert!(physics.body_pose(actor).unwrap().translation.x > 0.0);
            }
        }
        for entity in [actor, floor] {
            assert!(app.world_mut().unwrap().despawn(entity));
        }
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        assert!(physics.committed_bodies().is_empty());
        assert_eq!(physics.colliders().count(), 0);
        assert!(physics.committed_contacts().is_empty());
        assert_eq!(ray(physics), None);
    }
}
