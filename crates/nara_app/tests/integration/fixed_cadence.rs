use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedCatchUpPolicy, FixedTime, FixedUpdateSet, NextState, OnEnter, State,
};
use nara_ecs::{Commands, IntoScheduleConfigs, Message, MessageReader, Res, ResMut, Resource};

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const TICKS: u32 = 24;

#[derive(Default, Resource)]
struct Digests(Vec<[u8; 32]>);

fn assert_frame_rate_invariance(build: fn() -> App, expected: Vec<[u8; 32]>) {
    let mut headless = build();
    for _ in 0..TICKS {
        headless.step_fixed(STEP).unwrap();
    }
    assert_eq!(headless.world().resource::<Digests>().0, expected);

    let hz = |rate| Duration::from_secs_f64(1.0 / rate);
    let mut saw_empty = false;
    let mut saw_catch_up = false;
    for (name, pattern) in [
        ("30 Hz", vec![hz(30.0)]),
        ("60 Hz", vec![hz(60.0)]),
        ("120 Hz", vec![hz(120.0)]),
        ("144 Hz", vec![hz(144.0)]),
        (
            "jitter",
            vec![STEP, STEP / 10, STEP * 2, STEP / 3, STEP * 3],
        ),
    ] {
        let mut app = build();
        let mut remaining = STEP * TICKS;
        for delta in pattern.into_iter().cycle() {
            let delta = delta.min(remaining);
            let steps = app.update_with_delta(delta).unwrap().status.fixed_steps;
            saw_empty |= steps == 0;
            saw_catch_up |= steps > 1;
            remaining -= delta;
            if remaining.is_zero() {
                break;
            }
        }
        assert_eq!(app.world().resource::<Digests>().0, expected, "{name}");
    }
    assert!(saw_empty && saw_catch_up);
}

#[derive(Message)]
struct Pulse(u8);

fn message_app() -> App {
    let mut app = App::new();
    app.add_fixed_message::<Pulse>()
        .unwrap()
        .add_fixed_message::<Pulse>()
        .unwrap()
        .init_resource::<Digests>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (
                (|mut messages: MessageReader<Pulse>, mut digests: ResMut<Digests>| {
                    let mut messages = messages.read();
                    let pulse = messages.next().map_or(0, |pulse| pulse.0);
                    assert_eq!(messages.count(), 0);
                    digests.0.push([pulse; 32]);
                })
                .in_set(FixedUpdateSet::Prepare),
                (|time: Res<FixedTime>, mut commands: Commands| {
                    commands.write_message(Pulse(time.tick() as u8));
                })
                .in_set(FixedUpdateSet::Finalize),
            ),
        )
        .unwrap();
    app
}

#[test]
fn fixed_messages_have_identical_tick_digests_across_frame_rates() {
    let expected = (0..TICKS as u8).map(|pulse| [pulse; 32]).collect();
    assert_frame_rate_invariance(message_app, expected);
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Phase {
    A,
    B,
    C,
}

fn state_app() -> App {
    let mut app = App::new();
    app.insert_fixed_state(Phase::A)
        .unwrap()
        .init_resource::<Digests>()
        .unwrap()
        .add_systems(
            OnEnter(Phase::B),
            |time: Res<FixedTime>, mut next: ResMut<NextState<Phase>>| {
                assert_eq!(time.tick(), 2);
                assert_eq!(time.delta(), STEP);
                next.set(Phase::C);
            },
        )
        .unwrap()
        .add_systems(OnEnter(Phase::C), |time: Res<FixedTime>| {
            assert_eq!(time.tick(), 3);
            assert_eq!(time.delta(), STEP);
        })
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>,
             state: Res<State<Phase>>,
             mut next: ResMut<NextState<Phase>>,
             mut digests: ResMut<Digests>| {
                if time.tick() == 1 {
                    next.set(Phase::B);
                }
                digests.0.push([*state.get() as u8; 32]);
            },
        )
        .unwrap();
    app
}

#[test]
fn chained_fixed_states_have_identical_tick_digests_across_frame_rates() {
    let expected = (0..TICKS).map(|tick| [tick.min(2) as u8; 32]).collect();
    assert_frame_rate_invariance(state_app, expected);
}

#[test]
fn display_boundaries_preserve_debt_and_run_no_fixed_ticks() {
    let mut app = state_app();
    let mut time = FixedTime::new(STEP).unwrap();
    time.set_catch_up_policy(FixedCatchUpPolicy::PreserveDebt)
        .unwrap();
    time.set_max_steps_per_frame(1).unwrap();
    app.insert_resource(time).unwrap();
    let outcome = app.update_with_delta(STEP * 3).unwrap();
    assert_eq!(outcome.status.fixed_steps, 1);
    assert_eq!(outcome.status.fixed_debt, STEP * 2);
    for paused in [false, true] {
        let outcome = app.update_display_boundary(paused).unwrap();
        assert_eq!(outcome.status.fixed_steps, 0);
        assert_eq!(outcome.status.fixed_tick, 1);
        assert_eq!(outcome.status.fixed_elapsed, STEP);
        assert_eq!(outcome.status.fixed_debt, STEP * 2);
        assert_eq!(outcome.status.simulation_paused, paused);
        assert_eq!(*app.world().resource::<State<Phase>>().get(), Phase::A);
    }
    assert_eq!(
        app.update_with_delta(Duration::ZERO)
            .unwrap()
            .status
            .fixed_steps,
        1
    );
    assert_eq!(*app.world().resource::<State<Phase>>().get(), Phase::B);
}
