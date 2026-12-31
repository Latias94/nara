use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut};

mod app;
#[path = "../../tests/support/replay.rs"]
mod support;
use support::*;

use crate::{
    ActionBinding, ActionMap, ActionMaps, ButtonTransitionPhase, InputEdge, InputEdgeKind,
    InputPlugin, KeyCode,
};

use super::*;

#[test]
fn comparison_reports_the_first_difference_and_tick_counts() {
    let expected = sample_log();
    let matched = expected.compare(&expected);
    assert_eq!(matched.status, ReplayVerificationStatus::Matched);
    assert_eq!(matched.verified_ticks, 4);
    assert_eq!(matched.expected_metadata.seed, Some(31));
    assert!(matched.divergence.is_none());

    let mut actual = expected.clone();
    actual.ticks[1].digest[31] = 15;
    actual.ticks[3].digest[0] = 42;
    let report = expected.compare(&actual);
    assert_eq!(report.status, ReplayVerificationStatus::Diverged);
    assert_eq!(report.verified_ticks, 1);
    let difference = report.divergence.unwrap();
    assert_eq!(difference.tick, Some(2));
    assert_eq!(difference.kind, ReplayDivergenceKind::Digest);
    assert_eq!(difference.expected_digest.unwrap(), "00".repeat(32));
    assert_eq!(
        difference.actual_digest.unwrap(),
        format!("{}0f", "00".repeat(31))
    );

    actual = expected.clone();
    actual.ticks.truncate(2);
    let report = expected.compare(&actual);
    assert_eq!(report.status, ReplayVerificationStatus::LengthMismatch);
    assert_eq!(
        (report.expected_tick_count, report.actual_tick_count),
        (4, 2)
    );
    assert_eq!(report.divergence.unwrap().tick, Some(3));
}

#[test]
fn comparison_validates_tick_order_and_deltas() {
    let expected = sample_log();
    let mut actual = expected.clone();
    actual.ticks[2].delta = Duration::from_millis(20);
    let report = expected.compare(&actual);
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    let difference = report.divergence.unwrap();
    assert_eq!(difference.kind, ReplayDivergenceKind::Delta);
    assert_eq!(difference.tick, Some(3));
    assert_eq!(difference.actual_delta_ns, Some(20_000_000));

    for tick in &mut actual.ticks {
        tick.tick += 1;
    }
    let report = expected.compare(&actual);
    assert_eq!(report.divergence.unwrap().kind, ReplayDivergenceKind::Tick);
    actual.ticks.remove(1);
    let report = expected.compare(&actual);
    assert_eq!(report.status, ReplayVerificationStatus::InvalidLog);
    assert_eq!(report.divergence.unwrap().tick, Some(3));
    assert_eq!(
        ReplayLog::default().compare(&expected).status,
        ReplayVerificationStatus::InvalidLog
    );
}

#[test]
fn comparison_reports_a_different_frame_group_with_an_identical_fixed_clock() {
    let expected = sample_log();
    let mut actual = expected.clone();
    actual.ticks[1].same_frame_continuation = true;
    actual.validate().unwrap();

    let report = expected.compare(&actual);
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert_eq!(report.verified_ticks, 1);
    let difference = report.divergence.unwrap();
    assert_eq!(difference.tick, Some(2));
    assert_eq!(difference.expected_delta_ns, difference.actual_delta_ns);
    assert_eq!(
        difference.detail,
        Some(ReplayDivergenceDetail::FrameGrouping {
            expected_continuation: false,
            actual_continuation: true,
        })
    );
}

#[test]
fn comparison_checks_the_presence_and_order_of_empty_frames() {
    use ReplayEmptyFrame::{Active, Paused};

    for (first, second) in [
        (&[][..], &[Active][..]),
        (&[Active, Paused], &[Paused, Active]),
    ] {
        let mut expected = sample_log();
        let mut actual = expected.clone();
        expected.ticks[1].preceding_empty_frames = first.to_vec();
        actual.ticks[1].preceding_empty_frames = second.to_vec();

        let bit_exact = ReplayVerification::BitExact;
        let tolerance = ReplayVerification::CrossIsaTolerance(ReplayTolerancePolicy::default());
        for log in [&mut expected, &mut actual] {
            for tick in &mut log.ticks {
                tick.sample = Some(ReplaySample::default());
            }
        }
        for report in [
            expected.compare(&actual),
            expected.compare_with(&actual, &tolerance),
            expected.compare_execution(&actual, &bit_exact),
            expected.compare_execution(&actual, &tolerance),
        ] {
            assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
            assert_eq!(report.verified_ticks, 1);
            let difference = report.divergence.unwrap();
            assert_eq!(difference.tick, Some(2));
            assert_eq!(difference.expected_delta_ns, difference.actual_delta_ns);
            assert_eq!(
                difference.detail,
                Some(ReplayDivergenceDetail::EmptyFrames {
                    index: 0,
                    expected_count: first.len(),
                    actual_count: second.len(),
                    expected: first.first().copied(),
                    actual: second.first().copied(),
                })
            );
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn postcard_round_trips_single_multi_and_mixed_frame_logs() {
    let multi = sample_log();
    let mut single = multi.clone();
    single.ticks.truncate(1);
    let mut mixed = multi.clone();
    mixed.ticks[0].preceding_empty_frames = vec![ReplayEmptyFrame::Paused];
    mixed.ticks[0].actions.buffer_discards = vec![InputSeatId::PRIMARY, InputSeatId::new(1)];
    mixed.ticks[1].same_frame_continuation = true;
    mixed.ticks[2].preceding_empty_frames =
        vec![ReplayEmptyFrame::Active, ReplayEmptyFrame::Paused];
    mixed.ticks[2].sample = Some(ReplaySample {
        events: vec![ReplayCausalEvent::new("checkpoint")],
        quantities: vec![ReplayQuantity::new(
            "height",
            "m",
            ReplayQuantityValue::Scalar(2.0),
        )],
    });
    for log in [single, multi, mixed] {
        log.validate().unwrap();
        let mut storage = [0; 4096];
        let encoded = postcard::to_slice(&log, &mut storage).unwrap();
        let ticks: Vec<_> = log
            .ticks()
            .iter()
            .map(|tick| {
                (
                    tick.tick,
                    tick.delta,
                    tick.digest,
                    &tick.sample,
                    (
                        tick.actions.held(),
                        tick.actions.edges(),
                        tick.actions.progress(),
                        tick.actions.buffer_discards(),
                    ),
                    tick.same_frame_continuation,
                    &tick.preceding_empty_frames,
                )
            })
            .collect();
        let mut fixture = [0; 4096];
        let fields = (REPLAY_LOG_SCHEMA_VERSION, ticks, log.metadata());
        let fixture = postcard::to_slice(&fields, &mut fixture).unwrap();
        assert_eq!(encoded, fixture);
        let (decoded, trailing) = postcard::take_from_bytes::<ReplayLog>(fixture).unwrap();
        assert_eq!(decoded, log);
        assert!(trailing.is_empty());
    }
}

#[test]
fn invalid_baseline_has_no_actual_observations() {
    let mut log = sample_log();
    log.ticks.remove(1);
    let report = ReplayVerificationReport::invalid_expected(&log, ReplayVerificationTier::BitExact);
    assert_eq!(report.status, ReplayVerificationStatus::InvalidLog);
    assert_eq!(report.expected_metadata.seed, Some(31));
    assert_eq!(report.actual_metadata, ReplayMetadata::default());
    assert_eq!(report.actual_tick_count, 0);
    assert!(report.metadata_mismatches.is_empty());
    assert_eq!(report.divergence.unwrap().tick, Some(2));
}

#[test]
fn digest_only_playback_accepts_a_new_observer_with_causal_events() {
    fn checkpoint(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        let mut observation = digest(world)?;
        observation.sample = Some(ReplaySample {
            events: vec![ReplayCausalEvent::new("checkpoint")],
            quantities: Vec::new(),
        });
        Ok(observation)
    }

    let expected = sample_log();
    let observed = run_app_replay(
        &mut fixture(),
        expected.clone(),
        ReplayMetadata::default(),
        checkpoint,
    )
    .unwrap();
    let mut playback = fixture();
    edit(&mut playback)
        .start_playback(expected.clone(), checkpoint)
        .unwrap();
    playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        expected.compare(&observed).status,
        ReplayVerificationStatus::Matched
    );

    let mut expected = expected;
    expected.ticks[0].sample = Some(ReplaySample::default());
    let difference = expected.compare(&observed).divergence.unwrap();
    assert_eq!(difference.kind, ReplayDivergenceKind::CausalEvent);
    assert_eq!(difference.tick, Some(1));
}

#[test]
fn live_playback_detects_causal_mismatch_even_when_digests_match() {
    let mut expected = sample_log();
    expected.ticks[1].sample = Some(ReplaySample {
        events: vec![ReplayCausalEvent::new("checkpoint")],
        quantities: Vec::new(),
    });
    let mut app = fixture();
    edit(&mut app).start_playback(expected, digest).unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let replay = app.world().resource::<FixedInputReplay>();
    assert_eq!(
        replay.error(),
        Some(ReplayError::CausalMismatch { tick: 2 })
    );
    let report = replay
        .verification_report(ReplayMetadata::default())
        .unwrap();
    assert_eq!(report.verified_ticks, 1);
    let difference = report.divergence.unwrap();
    assert_eq!(difference.kind, ReplayDivergenceKind::CausalEvent);
    assert_eq!(difference.expected_digest, difference.actual_digest);
    assert!(matches!(
        difference.detail,
        Some(ReplayDivergenceDetail::CausalEvent {
            expected: Some(_),
            actual: None,
            ..
        })
    ));
}

#[test]
fn catch_up_records_edges_once_per_frame_and_stopping_clears_the_snapshot() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    send_space(&mut recorder, ButtonTransitionPhase::Released);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    recorder.update_with_delta(step * 3).unwrap();
    send_space(&mut recorder, ButtonTransitionPhase::Released);
    recorder.update_with_delta(step * 2).unwrap();
    assert_eq!(recorder.world().resource::<Score>().0, 13);

    let log = edit(&mut recorder).finish_recording().unwrap();
    assert!(
        log.ticks()
            .iter()
            .map(|tick| tick.actions.edges.len())
            .eq([3, 0, 0, 1, 0])
    );

    let mut playback = fixture();
    edit(&mut playback).start_playback(log, digest).unwrap();
    playback.step_fixed(step).unwrap();
    let snapshot = playback.world().resource::<FixedActionState>();
    assert!(snapshot.button("fire"));
    assert!(snapshot.just_pressed("fire"));

    playback.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    let snapshot = playback.world().resource::<FixedActionState>();
    assert!(!snapshot.button("fire"));
    assert!(snapshot.edges().is_empty());
    assert!(
        playback
            .world()
            .resource::<FixedInputReplay>()
            .playback_progress()
            .is_none()
    );
}

#[test]
fn replay_rejects_duplicate_held_keys_without_replacing_the_current_session() {
    let fire = ActionId::new("fire").unwrap();
    let gameplay = ActionContext::gameplay();
    let key = (
        InputSeatId::PRIMARY,
        fire.clone(),
        gameplay.clone(),
        ActionValue::pressed(),
    );
    let mut log = ReplayLog {
        ticks: vec![RecordedTick {
            tick: 1,
            delta: FixedTime::DEFAULT_TIMESTEP,
            digest: [0; 32],
            sample: None,
            same_frame_continuation: false,
            preceding_empty_frames: Vec::new(),
            actions: RecordedActions {
                continuous: None,
                buffer_discards: Vec::new(),
                progress: Vec::new(),
                held: vec![
                    key.clone(),
                    (
                        InputSeatId::new(1),
                        fire.clone(),
                        gameplay,
                        ActionValue::pressed(),
                    ),
                    (
                        InputSeatId::PRIMARY,
                        fire,
                        ActionContext::new("menu").unwrap(),
                        ActionValue::Axis(crate::AxisValue::ZERO),
                    ),
                ],
                edges: Vec::new(),
            },
        }],
        ..ReplayLog::default()
    };
    let mut replay = FixedInputReplay::default();
    assert_eq!(
        replay.start_playback(ReplayLog::default(), digest),
        Err(ReplayError::InvalidLog)
    );
    replay.start_playback(log.clone(), digest).unwrap();

    log.ticks[0].actions.held.push(key);
    assert_eq!(
        replay.start_playback(log, digest),
        Err(ReplayError::InvalidLog)
    );
    assert_eq!(replay.playback_progress(), Some((0, 1)));
}

#[test]
fn replay_rejects_a_tick_with_more_than_the_edge_limit() {
    let edge = ActionEdge {
        seat: InputSeatId::PRIMARY,
        action: ActionId::new("fire").unwrap(),
        context: ActionContext::gameplay(),
        phase: crate::ActionPhase::Started,
        value: ActionValue::pressed(),
        binding: None,
    };
    let log = ReplayLog {
        ticks: vec![RecordedTick {
            tick: 1,
            delta: FixedTime::DEFAULT_TIMESTEP,
            digest: [0; 32],
            sample: None,
            same_frame_continuation: false,
            preceding_empty_frames: Vec::new(),
            actions: RecordedActions {
                continuous: None,
                buffer_discards: Vec::new(),
                progress: Vec::new(),
                held: Vec::new(),
                edges: vec![edge; ReplayLog::MAX_EDGES_PER_TICK + 1],
            },
        }],
        ..ReplayLog::default()
    };
    assert_eq!(
        FixedInputReplay::default().start_playback(log, digest),
        Err(ReplayError::InvalidLog)
    );
}

#[cfg(feature = "serde")]
#[test]
fn fixed_vectors_canonicalize_signed_zero_on_both_axes() {
    use crate::{ActionContext, ActionId, ActionValue, InputSeatId, RecordedActions};
    use nara_core::Vec2;

    let seat = InputSeatId::PRIMARY;
    let snapshot = |value| {
        RecordedActions::from_parts(
            [(
                seat,
                ActionId::new("move").unwrap(),
                ActionContext::gameplay(),
                value,
            )],
            [],
            [],
        )
        .unwrap()
    };
    for (raw, canonical, json) in [
        (
            Vec2::new(-1.0, -0.0),
            Vec2::NEG_X,
            r#"{"Axis2d":[-1.0,-0.0]}"#,
        ),
        (
            Vec2::new(-0.0, -1.0),
            Vec2::NEG_Y,
            r#"{"Axis2d":[-0.0,-1.0]}"#,
        ),
    ] {
        let canonical = Vec2::new(canonical.x + 0.0, canonical.y + 0.0);
        let assert_bits = |value| {
            let ActionValue::Axis2d(vector) = value else {
                panic!("expected a vector")
            };
            assert_eq!(
                vector.to_array().map(f32::to_bits),
                canonical.to_array().map(f32::to_bits)
            );
        };
        assert_bits(ActionValue::axis2d(raw));
        assert_bits(serde_json::from_str(json).unwrap());
        let recorded = snapshot(ActionValue::Axis2d(raw));
        assert_bits(recorded.held()[0].3);
        let merged = RecordedActions::merge_seats([(seat, recorded)]).unwrap();
        assert_bits(merged.held()[0].3);
        let expected = snapshot(ActionValue::Axis2d(canonical));
        assert!(merged.matches(&expected));
        let mut storage = [0; 256];
        let bytes = postcard::to_slice(&merged, &mut storage).unwrap();
        assert_eq!(bytes, postcard::to_slice(&expected, &mut [0; 256]).unwrap());
        let restored: RecordedActions = postcard::from_bytes(bytes).unwrap();
        assert_bits(restored.held()[0].3);
    }
}

#[test]
fn discard_only_tick_round_trips_through_loaded_input() {
    let mut log = sample_log();
    let tick = &mut log.ticks[0];
    tick.actions = RecordedActions::default()
        .with_buffer_discards([InputSeatId::new(7)])
        .unwrap();
    let mut input = crate::ActionState::default();
    tick.load_input(&mut input);
    assert_eq!(RecordedActions::from_state(&input), tick.actions);
    RecordedActions::default().load_input(&mut input);
    assert_eq!(
        RecordedActions::from_state(&input),
        RecordedActions::default()
    );
}
