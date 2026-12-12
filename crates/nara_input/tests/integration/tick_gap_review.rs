use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, NextState, OnEnter, RuntimeTimeSettings, State,
};
use nara_ecs::{
    IntoScheduleConfigs, Message, MessageReader, MessageWriter, Res, ResMut, Resource, World,
};
use nara_input::{
    InputPlugin,
    replay::{
        FixedInputReplay, FixedInputReplayPlugin, ReplayEmptyFrame, ReplayLog, ReplayMetadata,
        ReplayObservation, ReplaySampleError, ReplayVerificationStatus, run_app_replay,
    },
};

#[derive(Message)]
struct Pulse;

#[derive(Default, Resource)]
struct Count(u8);

fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    Ok(ReplayObservation::digest_only(
        [world.resource::<Count>().0; 32],
    ))
}

fn base() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app.init_resource::<Count>().unwrap();
    app
}

fn message_case() -> App {
    let mut app = base();
    app.add_message::<Pulse>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (
                (|mut incoming: MessageReader<Pulse>, mut seen: ResMut<Count>| {
                    seen.0 += incoming.read().count() as u8;
                })
                .in_set(FixedUpdateSet::Prepare),
                (|time: Res<FixedTime>, mut out: MessageWriter<Pulse>| {
                    if time.tick() == 1 {
                        out.write(Pulse);
                    }
                })
                .in_set(FixedUpdateSet::Finalize),
            ),
        )
        .unwrap();
    app
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
enum Phase {
    A,
    B,
    C,
}

fn transition_case() -> App {
    let mut app = base();
    app.insert_state(Phase::A)
        .unwrap()
        .add_systems(OnEnter(Phase::B), |mut next: ResMut<NextState<Phase>>| {
            next.set(Phase::C)
        })
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (|time: Res<FixedTime>,
              phase: Res<State<Phase>>,
              mut next: ResMut<NextState<Phase>>,
              mut seen: ResMut<Count>| {
                if time.tick() == 1 {
                    next.set(Phase::B);
                }
                seen.0 = *phase.get() as u8;
            })
            .in_set(FixedUpdateSet::Simulate),
        )
        .unwrap();
    app
}

fn replay(app: &mut App) -> nara_ecs::Mut<'_, FixedInputReplay> {
    app.world_mut().unwrap().resource_mut::<FixedInputReplay>()
}

fn check_replay(build: fn() -> App, log: ReplayLog, values: &[u8]) {
    assert!(
        log.ticks()
            .iter()
            .map(|tick| tick.digest[0])
            .eq(values.iter().copied())
    );
    #[cfg(feature = "serde")]
    let log = {
        let json = serde_json::to_value(&log).unwrap();
        for (entry, tick) in json["ticks"].as_array().unwrap().iter().zip(log.ticks()) {
            assert_eq!(
                entry.get("preceding_empty_frames").is_none(),
                tick.preceding_empty_frames.is_empty()
            );
        }
        let decoded: ReplayLog = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, log);
        decoded
    };
    let actual = run_app_replay(
        &mut build(),
        log.clone(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap();
    let report = log.compare(&actual);
    assert_eq!(
        report.status,
        ReplayVerificationStatus::Matched,
        "{report:?}"
    );
    assert_eq!(actual, log);
}

fn check(build: fn() -> App, gap: bool, values: [u8; 2]) {
    let mut live = build();
    replay(&mut live).start_recording(observe);
    let step = FixedTime::DEFAULT_TIMESTEP;
    let half = step / 2;
    assert_eq!(live.update_with_delta(step).unwrap().status.fixed_steps, 1);
    if gap {
        assert_eq!(live.update_with_delta(half).unwrap().status.fixed_steps, 0);
    }
    let delta = if gap { step - half } else { step };
    assert_eq!(live.update_with_delta(delta).unwrap().status.fixed_steps, 1);
    let log = replay(&mut live).finish_recording().unwrap();
    assert!(log.ticks()[0].preceding_empty_frames.is_empty());
    let frames: &[_] = if gap {
        &[ReplayEmptyFrame::Active]
    } else {
        &[]
    };
    assert_eq!(log.ticks()[1].preceding_empty_frames, frames);
    check_replay(build, log, &values);
}

#[test]
fn control_no_display_gap() {
    check(message_case, false, [0, 1]);
    check(transition_case, false, [0, 1]);
}

#[test]
fn fixed_message_survives_display_gap_on_replay() {
    check(message_case, true, [0, 0]);
}

#[test]
fn chained_transition_matches_with_display_gap() {
    check(transition_case, true, [0, 2]);
}

#[test]
fn paused_empty_frames_age_messages_and_keep_pending_frame_states() {
    for (build, values) in [
        (message_case as fn() -> App, [0, 0]),
        (transition_case, [0, 1]),
    ] {
        let mut live = build();
        replay(&mut live).start_recording(observe);
        let step = FixedTime::DEFAULT_TIMESTEP;
        live.update_with_delta(step).unwrap();
        live.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        assert!(
            live.update_with_delta(step)
                .unwrap()
                .status
                .simulation_paused
        );
        live.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
        live.update_with_delta(step).unwrap();
        let log = replay(&mut live).finish_recording().unwrap();
        assert_eq!(
            log.ticks()[1].preceding_empty_frames,
            [ReplayEmptyFrame::Paused]
        );
        check_replay(build, log, &values);
    }
}

#[test]
fn leading_empty_frames_attach_to_the_first_tick_of_a_catch_up_batch() {
    let mut live = message_case();
    replay(&mut live).start_recording(observe);
    for paused in [false, true, false] {
        let outcome = live.update_display_boundary(paused).unwrap();
        assert_eq!(outcome.status.fixed_steps, 0);
    }
    assert_eq!(
        live.update_with_delta(FixedTime::DEFAULT_TIMESTEP * 2)
            .unwrap()
            .status
            .fixed_steps,
        2
    );
    live.update_with_delta(Duration::ZERO).unwrap();
    let log = replay(&mut live).finish_recording().unwrap();
    assert_eq!(
        log.ticks()[0].preceding_empty_frames,
        [
            ReplayEmptyFrame::Active,
            ReplayEmptyFrame::Paused,
            ReplayEmptyFrame::Active
        ]
    );
    assert!(log.ticks()[1].same_frame_continuation);
    assert!(log.ticks()[1].preceding_empty_frames.is_empty());
    check_replay(message_case, log, &[0, 1]);
}
