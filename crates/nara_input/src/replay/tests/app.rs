use super::*;

#[test]
fn publication_owns_reset_and_verification_across_driver_changes() {
    use crate::FixedInputOverride;
    #[derive(Clone, Copy, Debug)]
    enum Driver {
        Session,
        NewTick,
        History(bool),
    }
    impl Driver {
        fn install(self, world: &mut World) {
            let input = FixedInputOverride::new(1, RecordedActions::default()).unwrap();
            match self {
                Self::Session => {
                    world.remove_resource::<FixedInputOverride>();
                }
                Self::NewTick => world.insert_resource(input),
                Self::History(clear) => {
                    world.insert_resource(input.with_replay_buffer_clear(clear))
                }
            }
        }
    }
    use Driver::*;
    let log = sample_log();
    let drivers = [Session, NewTick, History(false), History(true)];
    for pending in [false, true] {
        for playback in [false, true] {
            for original in drivers {
                for replacement in drivers {
                    let mut app = fixture();
                    if pending {
                        edit(&mut app).start_playback(log.clone(), digest).unwrap();
                        app.world_mut().unwrap().resource_scope(
                            |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
                                replay.stop(&mut world.resource_mut::<FixedActionState>());
                            },
                        );
                    }
                    if playback {
                        edit(&mut app).start_playback(log.clone(), digest).unwrap();
                    } else {
                        edit(&mut app).start_recording(digest);
                    }
                    original.install(app.world_mut().unwrap());
                    app.add_systems(
                        CoreStage::FixedUpdate,
                        (move |world: &mut World| {
                            replacement.install(world);
                        })
                        .in_set(FixedUpdateSet::Simulate),
                    )
                    .unwrap();
                    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
                    let (clear, remaining) = match original {
                        Session if playback => (false, pending),
                        Session | NewTick => (pending, false),
                        History(clear) => (clear, pending),
                    };
                    let published = app
                        .world()
                        .resource::<FixedActionState>()
                        .buffer_reset()
                        .all;
                    let mut replay = edit(&mut app);
                    let verified = if playback {
                        replay.playback_progress().unwrap().0
                    } else {
                        replay.finish_recording().unwrap().ticks().len()
                    };
                    assert_eq!(
                        (published, replay.buffer_clear_pending(), verified),
                        (clear, remaining, usize::from(matches!(original, Session))),
                        "{original:?} -> {replacement:?}, playback={playback}, pending={pending}"
                    );
                }
            }
        }
    }
}

#[test]
fn completed_and_interrupted_app_replays_clear_buffered_actions_before_live_ticks() {
    use nara_app::AppExitRequests;

    let log = recording_with_buffered_press();
    for exit_early in [false, true] {
        let mut app = app_with_buffer();
        app.add_systems(
            CoreStage::FixedUpdate,
            move |time: Res<FixedTime>, mut exit: ResMut<AppExitRequests>| {
                if exit_early && time.tick() == 2 {
                    exit.request_exit();
                }
            },
        )
        .unwrap();
        let observed =
            run_app_replay(&mut app, log.clone(), ReplayMetadata::default(), digest).unwrap();
        assert_eq!(observed.ticks().len(), if exit_early { 2 } else { 3 });
        assert!(
            app.world()
                .resource::<FixedInputReplay>()
                .accepts_live_input()
        );
        check_first_live_tick(&mut app);
    }
}

#[test]
fn failed_app_replay_clears_buffered_actions_before_reusing_input_in_a_live_app() {
    fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        if world.resource::<FixedTime>().tick() == 2 {
            return Err(ReplaySampleError::MissingState("test observation"));
        }
        digest(world)
    }

    let mut app = app_with_buffer();
    let error = run_app_replay(
        &mut app,
        recording_with_buffered_press(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ReplayAppError::FixedStep {
            source: ReplayError::InvalidSample { tick: 2, .. },
            ..
        }
    ));
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let world = app.world_mut().unwrap();
    let mut buffer = world.remove_resource::<crate::ActionBuffer>().unwrap();
    assert!(!buffer.consume("fire"));
    let replay = world.remove_resource::<FixedInputReplay>().unwrap();
    assert!(replay.accepts_live_input());

    // A system fault stops the original app. Reuse its input resources on the next live tick.
    let mut recovered = fixture();
    recovered.insert_resource(buffer).unwrap();
    recovered.insert_resource(replay).unwrap();
    check_first_live_tick(&mut recovered);
}

fn app_with_buffer() -> App {
    use crate::ActionBuffer;

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut app = fixture();
    app.insert_resource(ActionBuffer::default().with_window("fire", step * 10))
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        move |time: Res<FixedTime>, mut buffer: ResMut<ActionBuffer>| {
            if time.tick() == 1 {
                assert!(buffer.consume("fire"));
                buffer.record("fire", step * 10);
            }
        },
    )
    .unwrap();
    app
}

#[test]
fn early_stop_survives_a_fault_after_publication() {
    let mut app = fixture();
    edit(&mut app)
        .start_playback(recording_with_buffered_press(), digest)
        .unwrap();
    app.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    app.add_systems(
        CoreStage::FixedUpdate,
        || -> Result<(), nara_ecs::error::BevyError> {
            Err(nara_ecs::error::BevyError::error(std::io::Error::other(
                "failed step",
            )))
        },
    )
    .unwrap();
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .buffer_reset()
            .all
    );
    assert!(edit(&mut app).buffer_clear_pending());
    let mut recovered = fixture();
    recovered
        .insert_resource(
            app.world_mut()
                .unwrap()
                .remove_resource::<FixedInputReplay>()
                .unwrap(),
        )
        .unwrap();
    // A replay step may intervene before recovery reaches the first live tick.
    edit(&mut recovered)
        .start_playback(sample_log(), digest)
        .unwrap();
    recovered.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !recovered
            .world()
            .resource::<FixedActionState>()
            .buffer_reset()
            .all
    );
    assert!(edit(&mut recovered).buffer_clear_pending());
    recovered.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    check_first_live_tick(&mut recovered);
}

fn check_first_live_tick(app: &mut App) {
    assert!(edit(app).buffer_clear_pending());
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .edges()
            .is_empty()
    );
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .buffer_reset()
            .all
    );
    assert!(!edit(app).buffer_clear_pending());
    assert!(
        !app.world_mut()
            .unwrap()
            .resource_mut::<crate::ActionBuffer>()
            .consume("fire")
    );
    // An unchanged live snapshot must not republish the previous clear.
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !app.world()
            .resource::<FixedActionState>()
            .buffer_reset()
            .all
    );
}

#[test]
fn step_failure_reports_keep_the_clock_and_verified_prefix() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let expected = sample_log();
    let mut live = fixture();
    edit(&mut live)
        .start_playback(expected.clone(), digest)
        .unwrap();
    live.step_fixed(step).unwrap();
    assert!(live.step_fixed(step * 2).is_err());
    let report = edit(&mut live)
        .verification_report(ReplayMetadata::default())
        .unwrap();
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.kind, ReplayDivergenceKind::Delta);
    assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(2)));
    assert_eq!(entry.expected_delta_ns, Some(step.as_nanos()));
    assert_eq!(entry.actual_delta_ns, Some((step * 2).as_nanos()));

    let mut offset = expected;
    for entry in &mut offset.ticks {
        entry.tick += 1;
    }
    let error = run_app_replay(
        &mut fixture(),
        offset.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap_err();
    let report = error
        .verification_report(&offset, &ReplayVerification::BitExact)
        .unwrap();
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (0, 1));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.kind, ReplayDivergenceKind::Tick);
    assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(1)));
    assert_eq!(entry.actual_delta_ns, Some(step.as_nanos()));
}
