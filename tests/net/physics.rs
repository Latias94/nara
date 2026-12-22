use std::time::Duration;

use nara::{
    app::{App, CoreStage, FixedSimSet},
    ecs::{Entity, IntoScheduleConfigs, Res, World},
    input::{
        ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
        RecordedActions,
    },
    net::{
        NetTick,
        rollback::{RollbackConfig, RollbackSession, RollbackWorldRunner},
    },
};

const STEP: Duration = Duration::from_millis(16);
const SEAT: InputSeatId = InputSeatId::PRIMARY;

fn correction() -> RecordedActions {
    RecordedActions::from_parts(
        [(
            SEAT,
            ActionId::new("kick").unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn verify_rollback<P: std::fmt::Debug + PartialEq>(
    fixture: impl Fn() -> (App, Entity),
    body_state: impl Fn(&World, Entity) -> P,
) {
    let session = || {
        let (mut app, body) = fixture();
        app.add_plugins(InputPlugin).unwrap();
        let config = RollbackConfig {
            fixed_dt: STEP,
            max_rollback_ticks: 8,
            seat_count: 1,
            input_delay_ticks: 0,
        };
        (
            RollbackSession::new(config, RollbackWorldRunner::new(app).unwrap()).unwrap(),
            body,
        )
    };
    let (mut lockstep, expected_body) = session();
    let (mut delayed, predicted_body) = session();
    for tick in 1..=4 {
        lockstep
            .submit_input(
                SEAT,
                NetTick(tick),
                if tick == 2 {
                    correction()
                } else {
                    RecordedActions::default()
                },
            )
            .unwrap();
        if tick != 2 {
            delayed
                .submit_input(SEAT, NetTick(tick), RecordedActions::default())
                .unwrap();
        }
        lockstep.advance().unwrap();
        delayed.advance().unwrap();
    }
    let expected = body_state(lockstep.app().world(), expected_body);
    assert_ne!(body_state(delayed.app().world(), predicted_body), expected);
    assert_eq!(
        delayed
            .submit_input(SEAT, NetTick(2), correction())
            .unwrap(),
        Some(NetTick(2))
    );
    assert_eq!(body_state(delayed.app().world(), predicted_body), expected);
    assert_eq!(delayed.confirmed_through(), NetTick(4));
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
