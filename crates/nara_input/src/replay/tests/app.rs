use super::*;

#[test]
fn app_replay_applies_state_transitions_once_per_recorded_frame() {
    use nara_app::{FrameCleanup, NextState, State};

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Phase {
        Before,
        After,
    }

    #[derive(Default, Resource)]
    struct Cleanups(u32);

    let app = || {
        let mut app = fixture();
        app.insert_state(Phase::Before).unwrap();
        app.init_resource::<Cleanups>().unwrap();
        app.add_systems(FrameCleanup, |mut cleanups: ResMut<Cleanups>| {
            cleanups.0 += 1
        })
        .unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|time: Res<FixedTime>,
              state: Res<State<Phase>>,
              mut next: ResMut<NextState<Phase>>,
              mut score: ResMut<Score>| {
                if time.tick() == 1 {
                    next.set(Phase::After);
                }
                score.0 = u32::from(*state.get() == Phase::After);
            })
            .in_set(FixedUpdateSet::Finalize),
        )
        .unwrap();
        app
    };
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut recorder = app();
    edit(&mut recorder).start_recording(digest);
    assert_eq!(
        recorder
            .update_with_delta(step * 2)
            .unwrap()
            .status
            .fixed_steps,
        2
    );
    recorder.update_with_delta(step).unwrap();
    let expected = edit(&mut recorder).finish_recording().unwrap();
    assert!(
        expected
            .ticks()
            .iter()
            .map(|tick| tick.digest[0])
            .eq([0, 0, 1])
    );
    assert!(
        expected
            .ticks()
            .iter()
            .map(|tick| tick.same_frame_continuation)
            .eq([false, true, false])
    );
    #[cfg(feature = "serde")]
    let expected: ReplayLog =
        serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();

    let mut player = app();
    let observed = run_app_replay(
        &mut player,
        expected.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap();
    assert_eq!(
        expected.compare(&observed).status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(player.world().resource::<Cleanups>().0, 2);
}

#[test]
fn app_replay_stops_at_exit_and_returns_only_the_completed_ticks() {
    use nara_app::AppExitRequests;

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    recorder.update_with_delta(step * 3).unwrap();
    recorder.update_with_delta(step).unwrap();
    let expected = edit(&mut recorder).finish_recording().unwrap();

    let mut playback = fixture();
    playback
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>, mut exit: ResMut<AppExitRequests>| {
                if time.tick() == 2 {
                    exit.request_exit();
                }
            },
        )
        .unwrap();
    let observed = run_app_replay(
        &mut playback,
        expected.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap();
    assert_eq!(playback.world().resource::<FixedTime>().tick(), 2);
    assert_eq!(observed.ticks().len(), 2);
    let report = expected.compare(&observed);
    assert_eq!(report.status, ReplayVerificationStatus::LengthMismatch);
    assert_eq!(report.verified_ticks, 2);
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

#[test]
fn invalid_observations_report_an_attempted_tick_in_both_app_drivers() {
    fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        if world.resource::<FixedTime>().tick() == 2 {
            return Err(ReplaySampleError::MissingState("pilot velocity"));
        }
        digest(world)
    }
    let expected = sample_log();
    let mut live = fixture();
    edit(&mut live)
        .start_playback(expected.clone(), observe)
        .unwrap();
    live.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(live.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let live_report = edit(&mut live)
        .verification_report(ReplayMetadata::default())
        .unwrap();
    let error = run_app_replay(
        &mut fixture(),
        expected.clone(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap_err();
    let report = error
        .verification_report(&expected, &ReplayVerification::BitExact)
        .unwrap();
    assert_eq!(report, live_report);
    assert_eq!(report.status, ReplayVerificationStatus::InvalidSample);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.tick, Some(2));
    assert_eq!(
        entry.detail,
        Some(ReplayDivergenceDetail::InvalidSample {
            reason: "missing simulation state for pilot velocity".into()
        })
    );
}
