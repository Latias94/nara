use std::time::Duration;

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, NextState, OnEnter, State};
use nara_ecs::{
    IntoScheduleConfigs, Message, MessageReader, MessageWriter, Messages, Res, ResMut, Resource,
    World,
};
use nara_input::{
    ActionState, InputPlugin,
    replay::{
        CanonicalDigest, FixedInputReplay, FixedInputReplayPlugin, RecordedActions, ReplayLog,
        ReplayMetadata, ReplayObservation, ReplaySampleError, ReplayVerificationStatus,
        run_app_replay,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    A,
    B,
    C,
}

#[derive(Clone, Copy, Message)]
struct Pulse(u64);

#[derive(Clone, Copy, Default, Resource)]
struct Score(u64);

#[derive(Resource)]
struct Checkpoint {
    time: FixedTime,
    phase: State<Phase>,
    next: NextState<Phase>,
    score: Score,
    unread: Vec<Pulse>,
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app.add_fixed_message::<Pulse>()
        .unwrap()
        .insert_fixed_state(Phase::A)
        .unwrap()
        .init_resource::<Score>()
        .unwrap()
        .add_systems(OnEnter(Phase::B), |mut next: ResMut<NextState<Phase>>| {
            next.set(Phase::C)
        })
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
                  mut next: ResMut<NextState<Phase>>,
                  mut out: MessageWriter<Pulse>| {
                    if time.tick() == 1 {
                        next.set(Phase::B);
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
    digest.push_u64(world.resource::<Score>().0);
    Ok(ReplayObservation::digest_only(digest.finish()))
}

#[test]
fn restoring_a_tick_inside_a_display_frame_matches_replaying_the_suffix() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut live = app();
    live.add_systems(
        CoreStage::FixedUpdate,
        (|world: &mut World| {
            let time = *world.resource::<FixedTime>();
            if time.tick() == 2 {
                world.insert_resource(Checkpoint {
                    time,
                    phase: world.resource::<State<Phase>>().clone(),
                    next: world.resource::<NextState<Phase>>().clone(),
                    score: *world.resource::<Score>(),
                    unread: world
                        .resource::<Messages<Pulse>>()
                        .iter_current_update_messages()
                        .copied()
                        .collect(),
                });
            }
        })
        .in_set(FixedUpdateSet::Finalize),
    )
    .unwrap();
    live.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(observe);
    assert_eq!(
        live.update_with_delta(step * 5).unwrap().status.fixed_steps,
        5
    );
    let world = live.world_mut().unwrap();
    let log = world
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let checkpoint = world.remove_resource::<Checkpoint>().unwrap();
    assert_eq!(checkpoint.time.steps_this_frame(), 2);
    assert_eq!(*checkpoint.phase.get(), Phase::B);
    assert_eq!(checkpoint.unread.len(), 1);

    let mut resumed = app();
    resumed.update_with_delta(Duration::ZERO).unwrap();
    let world = resumed.world_mut().unwrap();
    world.insert_resource(checkpoint.time);
    world.insert_resource(checkpoint.phase);
    world.insert_resource(checkpoint.next);
    world.insert_resource(checkpoint.score);
    let mut messages = world.resource_mut::<Messages<Pulse>>();
    messages.write_batch(checkpoint.unread);
    // The checkpoint runs in Finalize, just before the message buffers rotate.
    messages.update();

    let mut suffix = ReplayLog::default();
    for entry in &log.ticks()[2..] {
        let mut actions = ActionState::default();
        entry.load_input(&mut actions);
        suffix
            .push_tick(
                entry.tick,
                entry.delta,
                RecordedActions::from_state(&actions),
                ReplayObservation::digest_only(entry.digest),
            )
            .unwrap();
    }
    let observed = run_app_replay(
        &mut resumed,
        suffix.clone(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap();
    assert_eq!(
        suffix.compare(&observed).status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(
        resumed.world().resource::<Score>().0,
        live.world().resource::<Score>().0
    );
    assert_eq!(*resumed.world().resource::<State<Phase>>().get(), Phase::C);
}
