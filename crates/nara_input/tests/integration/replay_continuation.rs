use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedCatchUpPolicy, FixedTime, FixedUpdateSet, FrameCleanup, FrameIntent,
    NextState, OnEnter, RealTime, RuntimeFrameStatus, RuntimeTimeSettings, State, StateTransition,
    VirtualTime,
};
use nara_ecs::{
    IntoScheduleConfigs, Message, MessageReader, MessageWriter, Messages, Res, ResMut, Resource,
    World,
};
use nara_input::{
    InputPlugin,
    replay::{
        CanonicalDigest, FixedInputReplay, FixedInputReplayPlugin, ReplayEmptyFrame, ReplayError,
        ReplayLog, ReplayMetadata, ReplayObservation, ReplaySampleError, ReplayVerificationStatus,
        run_app_replay,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    A,
    B,
    C,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DisplayPhase {
    A,
    B,
    C,
}

#[derive(Clone, Copy, Message)]
struct Pulse(u64);

#[derive(Clone, Copy, Message)]
struct DisplayPulse(u64);

#[derive(Clone, Copy, Default, Resource)]
struct Score(u64);

#[derive(Clone, Debug, Default, PartialEq, Eq, Resource)]
struct FrameHooks {
    intents: u32,
    transitions: u32,
    cleanups: Vec<(u64, u32)>,
}

#[derive(Resource)]
struct Checkpoint {
    time: FixedTime,
    real: RealTime,
    virtual_time: VirtualTime,
    phase: State<Phase>,
    next: NextState<Phase>,
    display_phase: State<DisplayPhase>,
    next_display: NextState<DisplayPhase>,
    score: Score,
    unread: Vec<Pulse>,
    unread_display: Vec<DisplayPulse>,
    hooks: FrameHooks,
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    let settings = RuntimeTimeSettings::default().with_time_scale(0.5).unwrap();
    app.insert_resource(settings)
        .unwrap()
        .add_fixed_message::<Pulse>()
        .unwrap()
        .add_message::<DisplayPulse>()
        .unwrap()
        .insert_fixed_state(Phase::A)
        .unwrap()
        .insert_state(DisplayPhase::A)
        .unwrap()
        .init_resource::<Score>()
        .unwrap()
        .init_resource::<FrameHooks>()
        .unwrap()
        .add_systems(FrameIntent, |mut hooks: ResMut<FrameHooks>| {
            hooks.intents += 1
        })
        .unwrap()
        .add_systems(StateTransition, |mut hooks: ResMut<FrameHooks>| {
            hooks.transitions += 1;
        })
        .unwrap()
        .add_systems(
            FrameCleanup,
            |status: Res<RuntimeFrameStatus>, mut hooks: ResMut<FrameHooks>| {
                hooks.cleanups.push((status.fixed_tick, status.fixed_steps));
            },
        )
        .unwrap()
        .add_systems(OnEnter(Phase::B), |mut next: ResMut<NextState<Phase>>| {
            next.set(Phase::C)
        })
        .unwrap()
        .add_systems(
            OnEnter(DisplayPhase::B),
            |mut next: ResMut<NextState<DisplayPhase>>| next.set(DisplayPhase::C),
        )
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (
                (|phase: Res<State<Phase>>,
                  mut messages: MessageReader<Pulse>,
                  mut score: ResMut<Score>| {
                    score.0 += (1 + *phase.get() as u64)
                        * messages.read().map(|pulse| pulse.0).sum::<u64>();
                })
                .in_set(FixedUpdateSet::Prepare),
                (|time: Res<FixedTime>,
                  display: Res<State<DisplayPhase>>,
                  mut pulses: MessageReader<DisplayPulse>,
                  mut score: ResMut<Score>| {
                    if time.tick() >= 5 {
                        score.0 += (1 + *display.get() as u64)
                            * pulses.read().map(|pulse| pulse.0).sum::<u64>();
                    }
                })
                .in_set(FixedUpdateSet::Prepare),
                (|time: Res<FixedTime>,
                  mut next: ResMut<NextState<Phase>>,
                  mut next_display: ResMut<NextState<DisplayPhase>>,
                  mut out: MessageWriter<Pulse>,
                  mut display_out: MessageWriter<DisplayPulse>| {
                    if time.tick() == 1 {
                        next.set(Phase::B);
                    }
                    if time.tick() == 2 {
                        next_display.set(DisplayPhase::B);
                        display_out.write(DisplayPulse(100));
                    }
                    out.write(Pulse(time.tick()));
                })
                .in_set(FixedUpdateSet::Simulate),
            ),
        )
        .unwrap();
    app
}

fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let mut digest = CanonicalDigest::new("fixed-continuation.v1");
    digest.push_u64(world.resource::<FixedTime>().tick());
    digest.push_u8(*world.resource::<State<Phase>>().get() as u8);
    digest.push_u8(*world.resource::<State<DisplayPhase>>().get() as u8);
    digest.push_u64(world.resource::<Score>().0);
    Ok(ReplayObservation::digest_only(digest.finish()))
}

fn recording_app() -> App {
    let mut live = app();
    live.add_systems(
        CoreStage::FixedUpdate,
        (|world: &mut World| {
            let time = *world.resource::<FixedTime>();
            if time.tick() == 2 {
                world.insert_resource(Checkpoint {
                    time,
                    real: *world.resource::<RealTime>(),
                    virtual_time: *world.resource::<VirtualTime>(),
                    phase: world.resource::<State<Phase>>().clone(),
                    next: world.resource::<NextState<Phase>>().clone(),
                    display_phase: world.resource::<State<DisplayPhase>>().clone(),
                    next_display: world.resource::<NextState<DisplayPhase>>().clone(),
                    score: *world.resource::<Score>(),
                    unread: world
                        .resource::<Messages<Pulse>>()
                        .iter_current_update_messages()
                        .copied()
                        .collect(),
                    unread_display: world
                        .resource::<Messages<DisplayPulse>>()
                        .iter_current_update_messages()
                        .copied()
                        .collect(),
                    hooks: world.resource::<FrameHooks>().clone(),
                });
            }
        })
        .in_set(FixedUpdateSet::Finalize),
    )
    .unwrap();
    live.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording_with_metadata(
            observe,
            ReplayMetadata {
                seed: Some(7),
                ..Default::default()
            },
        )
        .unwrap();
    live
}

fn recording(live: &mut App) -> (Checkpoint, ReplayLog) {
    let world = live.world_mut().unwrap();
    let log = world
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let checkpoint = world.remove_resource::<Checkpoint>().unwrap();
    assert_eq!(checkpoint.time.steps_this_frame(), 2);
    assert_eq!(*checkpoint.phase.get(), Phase::B);
    assert_eq!(*checkpoint.display_phase.get(), DisplayPhase::A);
    assert_eq!(checkpoint.unread.len(), 1);
    assert_eq!(checkpoint.unread_display.len(), 1);
    (checkpoint, log)
}

fn restore(checkpoint: Checkpoint) -> App {
    let mut resumed = app();
    resumed.update_with_delta(Duration::ZERO).unwrap();
    let world = resumed.world_mut().unwrap();
    world.insert_resource(checkpoint.time);
    world.insert_resource(checkpoint.real);
    world.insert_resource(checkpoint.virtual_time);
    world.insert_resource(checkpoint.phase);
    world.insert_resource(checkpoint.next);
    world.insert_resource(checkpoint.display_phase);
    world.insert_resource(checkpoint.next_display);
    world.insert_resource(checkpoint.score);
    world.insert_resource(checkpoint.hooks);
    world
        .resource_mut::<Messages<DisplayPulse>>()
        .write_batch(checkpoint.unread_display);
    let mut messages = world.resource_mut::<Messages<Pulse>>();
    messages.write_batch(checkpoint.unread);
    // The checkpoint runs in Finalize, just before the message buffers rotate.
    messages.update();
    resumed
}

fn replay_suffix(resumed: &mut App, suffix: ReplayLog) {
    let observed =
        run_app_replay(resumed, suffix.clone(), suffix.metadata().clone(), observe).unwrap();
    assert_eq!(
        suffix.compare(&observed).status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(observed, suffix);
}

fn assert_matches(live: &App, resumed: &App) {
    assert_eq!(
        resumed.world().resource::<FixedTime>(),
        live.world().resource::<FixedTime>()
    );
    assert_eq!(
        resumed.world().resource::<Score>().0,
        live.world().resource::<Score>().0
    );
    assert_eq!(
        resumed.world().resource::<FrameHooks>(),
        live.world().resource::<FrameHooks>()
    );
    assert_eq!(
        resumed.world().resource::<State<DisplayPhase>>().get(),
        live.world().resource::<State<DisplayPhase>>().get()
    );
    assert_eq!(*resumed.world().resource::<State<Phase>>().get(), Phase::C);
}

#[test]
fn restoring_a_tick_inside_a_display_frame_matches_replaying_the_suffix() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let fractional_delta = Duration::from_nanos(35);
    let mut live = recording_app();
    assert_eq!(
        live.update_with_delta(step * 10 + fractional_delta)
            .unwrap()
            .status
            .fixed_steps,
        5
    );
    assert_eq!(
        *live.world().resource::<State<DisplayPhase>>().get(),
        DisplayPhase::A
    );
    assert_eq!(live.world().resource::<Score>().0, 129);
    live.update_display_boundary(true).unwrap();
    live.update_display_boundary(false).unwrap();
    assert_eq!(
        live.update_with_delta(step * 4).unwrap().status.fixed_steps,
        2
    );
    assert_eq!(
        *live.world().resource::<State<DisplayPhase>>().get(),
        DisplayPhase::C
    );

    let (checkpoint, log) = recording(&mut live);
    let suffix = log.slice_from_tick(3).unwrap();
    assert_eq!(suffix.ticks(), &log.ticks()[2..]);
    assert_eq!(suffix.metadata(), log.metadata());
    assert_eq!(
        log.slice_from_tick(8),
        Err(ReplayError::TickNotRecorded { tick: 8 })
    );
    assert_eq!(
        suffix.ticks()[3].preceding_empty_frames,
        [ReplayEmptyFrame::Paused, ReplayEmptyFrame::Active]
    );
    assert!(!log.slice_from_tick(6).unwrap().ticks()[0].same_frame_continuation);
    #[cfg(feature = "serde")]
    let suffix = serde_json::from_slice(&serde_json::to_vec(&suffix).unwrap()).unwrap();

    let mut resumed = restore(checkpoint);
    replay_suffix(&mut resumed, suffix);
    assert_matches(&live, &resumed);
    assert_eq!(
        resumed.world().resource::<FrameHooks>().cleanups,
        [(5, 5), (5, 0), (5, 0), (7, 2)]
    );
    assert_eq!(
        resumed.world().resource::<FixedTime>().remainder(),
        fractional_delta / 2
    );
    for app in [&mut live, &mut resumed] {
        let frame = app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!((frame.status.fixed_tick, frame.status.fixed_steps), (7, 0));
    }
    assert_matches(&live, &resumed);
    for app in [&mut live, &mut resumed] {
        assert_eq!(
            app.update_with_delta(step * 2).unwrap().status.fixed_tick,
            8
        );
    }
    assert_matches(&live, &resumed);
}

#[test]
fn resuming_a_capped_frame_settles_only_the_original_frame_budget() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    for (policy, whole_pending_after) in [
        (FixedCatchUpPolicy::PreserveDebt, 2),
        (FixedCatchUpPolicy::DiscardExcess, 0),
    ] {
        let mut live = recording_app();
        live.world_mut()
            .unwrap()
            .resource_mut::<FixedTime>()
            .set_catch_up_policy(policy)
            .unwrap();
        let frame = live
            .update_with_delta(step * 14 + Duration::from_nanos(35))
            .unwrap();
        assert_eq!(frame.status.fixed_steps, 5);
        assert!(frame.status.fixed_steps_capped);
        let (checkpoint, log) = recording(&mut live);
        assert_eq!(checkpoint.time.debt(), step * 5);

        let mut resumed = restore(checkpoint);
        replay_suffix(&mut resumed, log.slice_from_tick(3).unwrap());
        assert_matches(&live, &resumed);
        assert_eq!(
            resumed.world().resource::<FixedTime>().debt(),
            step * whole_pending_after
        );
        for app in [&mut live, &mut resumed] {
            let frame = app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(frame.status.fixed_steps, whole_pending_after);
            assert_eq!(frame.status.fixed_tick, 5 + u64::from(whole_pending_after));
        }
        assert_matches(&live, &resumed);
    }
}
