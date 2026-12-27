use std::time::Duration;

use super::rollback::{Peer, pressed};
use nara::{
    app::{App, CoreStage, FixedSimSet},
    ecs::{Entity, IntoScheduleConfigs, Res, World},
    input::FixedActionState,
    net::reelback_core::{BeforeFrame, CompletedTick},
};

fn verify_rollback<P: std::fmt::Debug + PartialEq>(
    fixture: impl Fn() -> (App, Entity),
    body_state: impl Fn(&World, Entity) -> P,
) {
    let peer = || {
        let (app, body) = fixture();
        (Peer::new(app, Duration::from_millis(16)), body)
    };
    let (mut lockstep, expected_body) = peer();
    let (mut delayed, predicted_body) = peer();
    let kick = pressed("kick");
    for frame in 0..4 {
        if frame == 1 {
            lockstep.advance(Some(kick.clone()));
            delayed.advance(None);
        } else {
            lockstep.advance(Some(Default::default()));
            delayed.advance(Some(Default::default()));
        }
    }
    let expected = body_state(lockstep.world(), expected_body);
    assert_ne!(body_state(delayed.world(), predicted_body), expected);
    delayed.correct(BeforeFrame(1), kick, 3);
    assert_eq!(body_state(delayed.world(), predicted_body), expected);
    delayed.assert_settled_like(&lockstep, CompletedTick(3));
}

#[cfg(feature = "physics-2d")]
#[test]
fn headless_facade_restores_dynamic_rapier_2d() {
    use nara::{core::Vec2, physics2d::prelude::*, scene::spatial::Transform};

    verify_rollback(
        || {
            let mut app = App::new();
            app.add_plugins(Physics2dPlugin).unwrap();
            let body = app
                .world_mut()
                .unwrap()
                .spawn((
                    super::rollback::actor_identity(),
                    RigidBody2d::Dynamic,
                    Collider2d::Circle { radius: 0.5 },
                    Transform::from_translation((Vec2::Y * 5.0).extend(0.0)),
                    Velocity2d::default(),
                ))
                .id();
            app.add_systems(
                CoreStage::FixedUpdate,
                (move |actions: Res<FixedActionState>,
                       mut bodies: nara::ecs::Query<&mut Velocity2d>| {
                    if actions.pressed("kick") {
                        bodies.get_mut(body).unwrap().linear.x = 10.0;
                    }
                })
                .in_set(FixedSimSet::GameplayIntent),
            )
            .unwrap();
            (app, body)
        },
        |world, body| {
            let state = world
                .resource::<PhysicsWorld2d>()
                .committed_bodies()
                .into_iter()
                .find(|row| row.entity == body)
                .unwrap();
            assert!(state.pose.translation.y < 5.0);
            (state.pose, state.velocity)
        },
    );
}

#[cfg(feature = "physics-3d")]
#[test]
fn headless_facade_restores_dynamic_rapier_3d() {
    use nara::{core::Vec3, physics3d::prelude::*, scene::spatial::Transform};

    verify_rollback(
        || {
            let mut app = App::new();
            app.add_plugins(Physics3dPlugin).unwrap();
            let body = app
                .world_mut()
                .unwrap()
                .spawn((
                    super::rollback::actor_identity(),
                    RigidBody3d::Dynamic,
                    Collider3d::Sphere { radius: 0.5 },
                    Transform::from_translation(Vec3::Y * 5.0),
                    Velocity3d::default(),
                ))
                .id();
            app.add_systems(
                CoreStage::FixedUpdate,
                (move |actions: Res<FixedActionState>,
                       mut bodies: nara::ecs::Query<&mut Velocity3d>| {
                    if actions.pressed("kick") {
                        bodies.get_mut(body).unwrap().linear.x = 10.0;
                    }
                })
                .in_set(FixedSimSet::GameplayIntent),
            )
            .unwrap();
            (app, body)
        },
        |world, body| {
            let state = world
                .resource::<PhysicsWorld3d>()
                .committed_bodies()
                .into_iter()
                .find(|row| row.entity == body)
                .unwrap();
            assert!(state.pose.translation.y < 5.0);
            (state.pose, state.velocity)
        },
    );
}
