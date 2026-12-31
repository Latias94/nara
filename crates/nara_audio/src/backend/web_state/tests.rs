use super::*;

fn ready(lifecycle: &mut AudioLifecycle) -> AudioEpoch {
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Running));
    assert!(lifecycle.ready(epoch, 0.0, 0));
    assert!(lifecycle.can_pump());
    epoch
}

fn expected(epoch: AudioEpoch, op: ContextOp) -> Command {
    Command { epoch, op }
}

fn stall(lifecycle: &mut AudioLifecycle, epoch: AudioEpoch, start: f64) -> Option<Command> {
    for tick in 0..6 {
        assert_eq!(
            lifecycle.observe(epoch, true, start + f64::from(tick) * 250.0, 0, true),
            None
        );
    }
    lifecycle.observe(epoch, true, start + STALL_MS, 0, true)
}

#[test]
fn trusted_gestures_serialize_unlock_and_can_retry_a_rejected_resume() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    assert_eq!(lifecycle.observe(epoch, true, 0.0, 0, false), None);
    assert_eq!(lifecycle.gesture(false, 10.0, 0, true), None);

    // Unlock can run while addModule() is still pending.
    let resume = expected(epoch, ContextOp::Resume);
    assert_eq!(
        lifecycle.gesture(true, 20.0, 0, true),
        Some(GestureAction::Command(resume))
    );
    assert_eq!(lifecycle.gesture(true, 21.0, 0, true), None);
    assert_eq!(lifecycle.gesture(true, 22.0, 0, true), None);
    assert_eq!(
        lifecycle.playback_finished(resume, false, true, 30.0, 0),
        None
    );
    assert_eq!(lifecycle.gesture(false, 40.0, 0, true), None);
    assert_eq!(
        lifecycle.gesture(true, 50.0, 0, true),
        Some(GestureAction::Command(resume))
    );
    lifecycle.context_changed(epoch, ContextState::Running, 55.0, 0);
    assert!(lifecycle.ready(epoch, 56.0, 0));
    assert!(!lifecycle.can_pump());
    assert_eq!(lifecycle.gesture(true, 60.0, 0, true), None);
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 70.0, 0),
        None
    );
    assert!(lifecycle.can_pump());
    assert_eq!(lifecycle.gesture(true, 80.0, 0, true), None);
}

#[test]
fn initial_unlock_that_finishes_interrupted_can_recover_on_return() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    assert!(lifecycle.ready(epoch, 0.0, 0));
    let resume = expected(epoch, ContextOp::Resume);
    assert_eq!(
        lifecycle.gesture(true, 0.0, 0, true),
        Some(GestureAction::Command(resume))
    );
    lifecycle.context_changed(epoch, ContextState::Interrupted, 5.0, 0);
    assert_eq!(
        lifecycle.playback_finished(resume, true, false, 10.0, 0),
        None
    );
    assert_eq!(lifecycle.observe(epoch, false, 20.0, 0, false), None);
    assert_eq!(lifecycle.observe(epoch, true, 10_000.0, 0, false), None);
    for step in 1..6 {
        assert_eq!(
            lifecycle.observe(epoch, true, 10_000.0 + f64::from(step) * 250.0, 0, false),
            None
        );
    }
    assert_eq!(
        lifecycle.observe(epoch, true, 11_500.0, 0, false),
        Some(expected(epoch, ContextOp::Suspend))
    );
}

#[test]
fn interrupted_and_suspended_contexts_resume_during_the_gesture_before_probing() {
    for context in [ContextState::Suspended, ContextState::Interrupted] {
        let mut lifecycle = AudioLifecycle::new();
        let epoch = ready(&mut lifecycle);
        lifecycle.context_changed(epoch, context, 100.0, 128);
        let resume = expected(epoch, ContextOp::Resume);
        assert_eq!(
            lifecycle.gesture(true, 110.0, 128, true),
            Some(GestureAction::Command(resume))
        );
        assert_eq!(lifecycle.gesture(true, 112.0, 128, true), None);
        lifecycle.context_changed(epoch, ContextState::Running, 120.0, 128);
        assert_eq!(
            lifecycle.playback_finished(resume, true, true, 125.0, 128),
            None
        );
        assert!(matches!(
            lifecycle.playback,
            Playback::VerifyProgress { after_probe: false }
        ));
        assert_eq!(lifecycle.observe(epoch, true, 250.0, 256, true), None);
        assert!(matches!(lifecycle.playback, Playback::Idle));
    }
}

#[test]
fn gesture_resume_must_stall_before_the_suspend_resume_probe() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Suspended, 0.0, 0);
    let resume = expected(epoch, ContextOp::Resume);
    assert_eq!(
        lifecycle.gesture(true, 0.0, 0, true),
        Some(GestureAction::Command(resume))
    );
    lifecycle.context_changed(epoch, ContextState::Running, 1.0, 0);
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 10.0, 0),
        None
    );
    assert_eq!(
        stall(&mut lifecycle, epoch, 10.0),
        Some(expected(epoch, ContextOp::Suspend))
    );
}

#[test]
fn repeated_gestures_share_the_interrupted_playback_deadline() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
    let resume = expected(epoch, ContextOp::Resume);
    for step in 0..15 {
        let now = f64::from(step) * 100.0;
        assert_eq!(
            lifecycle.gesture(true, now, 0, true),
            Some(GestureAction::Command(resume))
        );
        assert_eq!(lifecycle.observe(epoch, true, now + 10.0, 0, true), None);
        // Safari can resolve resume while its context is still interrupted.
        assert_eq!(
            lifecycle.playback_finished(resume, true, true, now + 20.0, 0),
            None
        );
    }
    let suspend = expected(epoch, ContextOp::Suspend);
    assert_eq!(
        lifecycle.gesture(true, STALL_MS, 0, true),
        Some(GestureAction::Command(suspend))
    );
    assert_eq!(
        lifecycle.playback_finished(suspend, true, true, STALL_MS + 20.0, 0),
        Some(resume)
    );
}

#[test]
fn late_running_transition_gives_pcm_a_full_verification_window() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 128);
    let suspend = lifecycle.observe(epoch, true, 0.0, 128, true).unwrap();
    let resume = lifecycle
        .playback_finished(suspend, true, true, 10.0, 128)
        .unwrap();
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 20.0, 128),
        None
    );
    for step in 1..6 {
        assert_eq!(
            lifecycle.observe(epoch, true, f64::from(step) * 250.0, 128, true),
            None
        );
    }
    lifecycle.context_changed(epoch, ContextState::Running, 1_500.0, 256);
    for step in 0..6 {
        assert_eq!(
            lifecycle.observe(epoch, true, 1_500.0 + f64::from(step) * 250.0, 256, true),
            None
        );
    }
    assert!(matches!(
        lifecycle.playback,
        Playback::VerifyProgress { after_probe: true }
    ));
    assert_eq!(lifecycle.observe(epoch, true, 2_990.0, 384, true), None);
    assert!(matches!(lifecycle.playback, Playback::Idle));
}

#[test]
fn gesture_checks_credits_since_the_last_watchdog_sample() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.rebuilds = MAX_REBUILDS;
    assert_eq!(stall(&mut lifecycle, epoch, 0.0), None);
    assert_eq!(lifecycle.gesture(true, 1_600.0, 128, true), None);
    assert_eq!(lifecycle.probe.as_ref().unwrap().since, 1_600.0);
    assert_eq!(lifecycle.probe.as_ref().unwrap().consumed_frames, 128);
    assert_eq!(lifecycle.gesture(true, 1_700.0, 128, true), None);
}

#[test]
fn pending_worklet_load_times_out_only_in_foreground_and_closes_once() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    assert_eq!(lifecycle.pending_timeout(epoch, true, 0.0), None);
    assert_eq!(lifecycle.pending_timeout(epoch, false, 50_000.0), None);
    assert_eq!(lifecycle.pending_timeout(epoch, true, 100_000.0), None);
    assert_eq!(
        lifecycle.pending_timeout(epoch, true, 100_000.0 + WORKLET_TIMEOUT_MS - 1.0),
        None
    );
    assert_eq!(
        lifecycle.pending_timeout(epoch, true, 100_000.0 + WORKLET_TIMEOUT_MS),
        Some(PendingTimeout::WorkletLoad)
    );
    // The terminal error switches the mixer clock and fences the incomplete context.
    assert_eq!(
        lifecycle.shutdown(),
        Some(expected(epoch, ContextOp::Close))
    );
    assert_eq!(lifecycle.shutdown(), None);
    assert!(!lifecycle.ready(epoch, 120_000.0, 0));
    assert!(!lifecycle.can_pump());
    assert_eq!(lifecycle.gesture(true, 120_000.0, 0, true), None);
    assert!(lifecycle.close_finished(epoch, true));
    assert_eq!(lifecycle.phase, Phase::Closed);
}

#[test]
fn successful_worklet_load_disarms_the_deadline() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    assert_eq!(lifecycle.pending_timeout(epoch, true, 0.0), None);
    assert!(lifecycle.ready(epoch, WORKLET_TIMEOUT_MS - 1.0, 0));
    assert_eq!(
        lifecycle.pending_timeout(epoch, true, WORKLET_TIMEOUT_MS * 2.0),
        None
    );
}

#[test]
fn close_timeout_keeps_the_epoch_barrier_even_after_terminal_failure() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    assert_eq!(
        lifecycle.failed(epoch, 0.0),
        Some(expected(epoch, ContextOp::Close))
    );
    assert!(!lifecycle.accepts(epoch));
    assert_eq!(lifecycle.pending_timeout(epoch, true, 0.0), None);
    assert_eq!(lifecycle.pending_timeout(epoch, false, 10_000.0), None);
    assert_eq!(lifecycle.pending_timeout(epoch, true, 20_000.0), None);
    assert_eq!(
        lifecycle.pending_timeout(
            AudioEpoch::new(std::num::NonZeroU64::new(42).unwrap()),
            true,
            20_000.0 + CLOSE_TIMEOUT_MS
        ),
        None
    );
    assert_eq!(
        lifecycle.pending_timeout(epoch, true, 20_000.0 + CLOSE_TIMEOUT_MS - 1.0),
        None
    );
    assert_eq!(
        lifecycle.pending_timeout(epoch, true, 20_000.0 + CLOSE_TIMEOUT_MS),
        Some(PendingTimeout::ContextClose)
    );
    // A timed-out close must never issue another close or permit a replacement context.
    assert_eq!(lifecycle.shutdown(), None);
    assert_eq!(
        lifecycle.phase,
        Phase::Closing {
            epoch,
            retry: false
        }
    );
    assert_eq!(lifecycle.pending_timeout(epoch, true, 30_000.0), None);
    assert_eq!(lifecycle.gesture(true, 30_000.0, 0, true), None);
    assert!(!lifecycle.close_finished(
        AudioEpoch::new(std::num::NonZeroU64::new(42).unwrap()),
        true
    ));
    assert!(lifecycle.close_finished(epoch, true));
    assert_eq!(lifecycle.phase, Phase::Closed);
    assert_eq!(lifecycle.gesture(true, 30_001.0, 0, true), None);
}

#[test]
fn foreground_interruption_serializes_suspend_and_resume_across_visibility_changes() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
    assert!(!lifecycle.can_pump());
    assert_eq!(lifecycle.observe(epoch, false, 10.0, 0, true), None);
    let suspend = expected(epoch, ContextOp::Suspend);
    assert_eq!(
        lifecycle.observe(epoch, true, 10_000.0, 0, true),
        Some(suspend)
    );
    assert_eq!(lifecycle.observe(epoch, true, 10_250.0, 0, true), None);
    assert_eq!(lifecycle.gesture(true, 10_250.0, 0, true), None);

    let resume = expected(epoch, ContextOp::Resume);
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 10_300.0, 0),
        None
    );
    lifecycle.context_changed(epoch, ContextState::Suspended, 10_400.0, 0);
    assert_eq!(
        lifecycle.playback_finished(suspend, true, false, 10_500.0, 0),
        None
    );
    assert_eq!(lifecycle.observe(epoch, false, 20_000.0, 0, true), None);
    assert_eq!(
        lifecycle.observe(epoch, true, 30_000.0, 0, true),
        Some(resume)
    );
    assert_eq!(lifecycle.observe(epoch, true, 30_250.0, 0, true), None);
    assert_eq!(lifecycle.gesture(true, 30_250.0, 0, true), None);

    lifecycle.context_changed(epoch, ContextState::Running, 30_450.0, 0);
    assert!(!lifecycle.can_pump());
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 30_500.0, 0),
        None
    );
    assert!(lifecycle.can_pump());
    assert!(matches!(
        lifecycle.playback,
        Playback::VerifyProgress { .. }
    ));
    assert_eq!(lifecycle.observe(epoch, true, 30_750.0, 0, true), None);
    assert_eq!(lifecycle.observe(epoch, true, 31_000.0, 128, true), None);
    assert!(matches!(lifecycle.playback, Playback::Idle));
    assert_eq!(lifecycle.epoch(), epoch);
}

#[test]
fn stalled_pcm_first_probes_the_same_context_and_closes_if_playback_stays_stalled() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    let suspend = expected(epoch, ContextOp::Suspend);
    assert_eq!(stall(&mut lifecycle, epoch, 0.0), Some(suspend));
    assert!(!lifecycle.can_pump());
    assert!(lifecycle.accepts(epoch));
    let resume = expected(epoch, ContextOp::Resume);
    assert_eq!(
        lifecycle.playback_finished(suspend, true, true, 1_600.0, 0),
        Some(resume)
    );
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 1_700.0, 0),
        None
    );
    assert!(lifecycle.can_pump());
    assert_eq!(
        stall(&mut lifecycle, epoch, 1_750.0),
        Some(expected(epoch, ContextOp::Close))
    );
    assert!(!lifecycle.accepts(epoch));
    assert!(!lifecycle.can_pump());
    assert_eq!(lifecycle.epoch(), epoch);
}

#[test]
fn resume_resolution_without_a_running_context_still_requires_recovery() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
    let suspend = lifecycle.observe(epoch, true, 0.0, 0, false).unwrap();
    let resume = lifecycle
        .playback_finished(suspend, true, true, 10.0, 0)
        .unwrap();
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 20.0, 0),
        None
    );
    assert!(!lifecycle.can_pump());
    for step in 1..=6 {
        let now = f64::from(step) * 250.0;
        let state = if step % 2 == 0 {
            ContextState::Suspended
        } else {
            ContextState::Interrupted
        };
        lifecycle.context_changed(epoch, state, now, 0);
        assert_eq!(lifecycle.observe(epoch, true, now, 0, false), None);
    }
    assert_eq!(
        lifecycle.observe(epoch, true, 1_750.0, 0, false),
        Some(expected(epoch, ContextOp::Close))
    );
}

#[test]
fn replacement_waits_for_the_matching_close_and_a_new_trusted_gesture() {
    let mut lifecycle = AudioLifecycle::new();
    let old = ready(&mut lifecycle);
    let close = expected(old, ContextOp::Close);
    assert_eq!(lifecycle.failed(old, 10.0), Some(close));
    assert_eq!(lifecycle.failed(old, 11.0), None);
    assert_eq!(lifecycle.gesture(true, 20.0, 0, true), None);
    assert_eq!(lifecycle.observe(old, true, 30.0, 0, true), None);
    assert!(!lifecycle.attach(old, ContextState::Running));
    assert!(!lifecycle.ready(old, 0.0, 0));
    assert!(!lifecycle.close_finished(
        AudioEpoch::new(std::num::NonZeroU64::new(10).unwrap()),
        true
    ));
    assert_eq!(lifecycle.gesture(true, 35.0, 0, true), None);

    assert!(lifecycle.close_finished(old, true));
    assert_eq!(lifecycle.phase, Phase::AwaitingGesture);
    assert!(!lifecycle.close_finished(old, true));
    assert_eq!(lifecycle.observe(old, true, 40.0, 0, true), None);
    assert_eq!(lifecycle.gesture(false, 50.0, 0, true), None);
    let Some(GestureAction::Open(fresh)) = lifecycle.gesture(true, 60.0, 0, true) else {
        panic!("a fresh activation must open a new context");
    };
    assert_ne!(fresh, old);
    assert_eq!(lifecycle.gesture(true, 60.0, 0, true), None);
    assert!(!lifecycle.attach(old, ContextState::Running));
    assert!(lifecycle.attach(fresh, ContextState::Suspended));
    let new_resume = expected(fresh, ContextOp::Resume);
    assert_eq!(
        lifecycle.gesture(true, 60.0, 0, true),
        Some(GestureAction::Command(new_resume))
    );

    assert!(!lifecycle.close_finished(old, false));
    assert_eq!(
        lifecycle.playback_finished(expected(old, ContextOp::Resume), true, true, 70.0, 0),
        None
    );
    lifecycle.context_changed(old, ContextState::Closed, 0.0, 0);
    assert!(!lifecycle.ready(old, 0.0, 0));
    assert_eq!(lifecycle.gesture(true, 70.0, 0, true), None);
    assert!(lifecycle.ready(fresh, 75.0, 0));
    lifecycle.context_changed(fresh, ContextState::Running, 76.0, 0);
    assert_eq!(
        lifecycle.playback_finished(new_resume, true, true, 80.0, 0),
        None
    );
    assert!(lifecycle.can_pump());
}

#[test]
fn rejected_probe_operations_close_the_epoch_before_retrying() {
    for rejected in [ContextOp::Suspend, ContextOp::Resume] {
        let mut lifecycle = AudioLifecycle::new();
        let epoch = ready(&mut lifecycle);
        lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
        let suspend = lifecycle.observe(epoch, true, 0.0, 0, true).unwrap();
        let operation = if rejected == ContextOp::Resume {
            lifecycle
                .playback_finished(suspend, true, true, 10.0, 0)
                .unwrap()
        } else {
            suspend
        };
        assert_eq!(operation.op, rejected);
        assert_eq!(
            lifecycle.playback_finished(operation, false, true, 20.0, 0),
            Some(expected(epoch, ContextOp::Close))
        );
        assert_eq!(lifecycle.gesture(true, 30.0, 0, true), None);
        assert!(lifecycle.close_finished(epoch, true));
        assert_eq!(lifecycle.phase, Phase::AwaitingGesture);
    }
}

#[test]
fn timeouts_ignore_hidden_time_and_invalidate_late_playback_completions() {
    for (started, op) in [
        (false, ContextOp::Resume),
        (true, ContextOp::Suspend),
        (true, ContextOp::Resume),
    ] {
        let mut lifecycle = AudioLifecycle::new();
        let epoch = lifecycle.epoch();
        let pending = if started {
            ready(&mut lifecycle);
            lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
            let suspend = lifecycle.observe(epoch, true, 0.0, 0, true).unwrap();
            if op == ContextOp::Suspend {
                suspend
            } else {
                lifecycle
                    .playback_finished(suspend, true, true, 10.0, 0)
                    .unwrap()
            }
        } else {
            assert!(lifecycle.attach(epoch, ContextState::Suspended));
            let Some(GestureAction::Command(resume)) = lifecycle.gesture(true, 0.0, 0, true) else {
                panic!("expected initial resume");
            };
            resume
        };
        assert_eq!(pending.op, op);
        assert_eq!(lifecycle.observe(epoch, false, 500.0, 0, true), None);
        assert_eq!(lifecycle.observe(epoch, false, 10_000.0, 0, true), None);
        assert_eq!(lifecycle.observe(epoch, true, 20_000.0, 0, true), None);
        assert_eq!(lifecycle.observe(epoch, true, 22_750.0, 0, true), None);
        assert_eq!(
            lifecycle.observe(epoch, true, 23_000.0, 0, true),
            Some(expected(epoch, ContextOp::Close))
        );
        assert_eq!(
            lifecycle.playback_finished(pending, true, true, 23_100.0, 0),
            None
        );
        assert_eq!(lifecycle.gesture(true, 23_200.0, 0, true), None);
        assert!(lifecycle.close_finished(epoch, true));
        assert_eq!(lifecycle.phase, Phase::AwaitingGesture);
    }
}

#[test]
fn close_rejection_prevents_opening_another_context() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    assert_eq!(
        lifecycle.failed(epoch, 0.0),
        Some(expected(epoch, ContextOp::Close))
    );
    assert!(lifecycle.close_finished(epoch, false));
    assert_eq!(lifecycle.phase, Phase::Closed);
    assert_eq!(lifecycle.gesture(true, 10.0, 0, true), None);
    assert!(!lifecycle.close_finished(epoch, true));
    assert_eq!(lifecycle.shutdown(), None);
}

#[test]
fn shutdown_closes_once_even_if_replacement_was_planned() {
    for retiring in [true, false] {
        let mut lifecycle = AudioLifecycle::new();
        let epoch = ready(&mut lifecycle);
        if retiring {
            assert_eq!(
                lifecycle.failed(epoch, 0.0),
                Some(expected(epoch, ContextOp::Close))
            );
            assert_eq!(lifecycle.shutdown(), None);
        } else {
            assert_eq!(
                lifecycle.shutdown(),
                Some(expected(epoch, ContextOp::Close))
            );
        }
        assert_eq!(lifecycle.shutdown(), None);
        assert!(lifecycle.close_finished(epoch, true));
        assert_eq!(lifecycle.phase, Phase::Closed);
        assert_eq!(lifecycle.gesture(true, 10.0, 0, true), None);
    }
}

#[test]
fn observation_gaps_background_time_and_idle_queues_do_not_count_as_stalls() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    for tick in 0..100 {
        let now = f64::from(tick) * 250.0;
        assert_eq!(lifecycle.observe(epoch, false, now, 0, true), None);
    }
    assert_eq!(lifecycle.observe(epoch, true, 25_000.0, 0, true), None);
    assert_eq!(lifecycle.observe(epoch, true, 50_000.0, 0, true), None);
    for tick in 1..=20 {
        let now = 50_000.0 + f64::from(tick) * 250.0;
        assert_eq!(lifecycle.observe(epoch, true, now, 0, false), None);
    }
}

#[test]
fn context_that_already_resumed_on_foreground_can_continue_playing() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    lifecycle.context_changed(epoch, ContextState::Interrupted, 0.0, 0);
    assert_eq!(lifecycle.observe(epoch, false, 0.0, 0, true), None);
    lifecycle.context_changed(epoch, ContextState::Running, 99_999.0, 0);
    for step in 0..30_u32 {
        let now = 100_000.0 + f64::from(step) * 250.0;
        assert_eq!(
            lifecycle.observe(epoch, true, now, u64::from(step), true),
            None
        );
    }
    assert_eq!(lifecycle.epoch(), epoch);
    assert!(lifecycle.can_pump());
}

#[test]
fn automatic_recovery_is_rate_limited_and_real_progress_restores_the_budget() {
    let mut lifecycle = AudioLifecycle::new();
    for attempt in 0..MAX_REBUILDS {
        let epoch = ready(&mut lifecycle);
        let now = f64::from(attempt) * REBUILD_INTERVAL_MS;
        lifecycle.context_changed(epoch, ContextState::Interrupted, now, 0);
        if attempt > 0 {
            assert_eq!(lifecycle.observe(epoch, true, now - 1.0, 0, true), None);
        }
        let suspend = expected(epoch, ContextOp::Suspend);
        assert_eq!(lifecycle.observe(epoch, true, now, 0, true), Some(suspend));
        assert_eq!(
            lifecycle.playback_finished(suspend, false, true, now, 0),
            Some(expected(epoch, ContextOp::Close))
        );
        assert!(lifecycle.close_finished(epoch, true));
        assert!(matches!(
            lifecycle.gesture(true, now + 1.0, 0, true),
            Some(GestureAction::Open(_))
        ));
    }

    let epoch = ready(&mut lifecycle);
    assert!(!lifecycle.can_retry());
    assert_eq!(stall(&mut lifecycle, epoch, 20_000.0), None);
    let suspend = expected(epoch, ContextOp::Suspend);
    assert_eq!(
        lifecycle.gesture(true, 21_600.0, 0, true),
        Some(GestureAction::Command(suspend))
    );
    let resume = lifecycle
        .playback_finished(suspend, true, true, 21_700.0, 0)
        .unwrap();
    assert_eq!(
        lifecycle.playback_finished(resume, true, true, 21_800.0, 0),
        None
    );
    for step in 0..=16_u32 {
        let now = 22_000.0 + f64::from(step) * 250.0;
        assert_eq!(
            lifecycle.observe(epoch, true, now, u64::from(step), true),
            None
        );
    }
    assert!(lifecycle.can_retry());
    lifecycle.context_changed(epoch, ContextState::Interrupted, 26_200.0, 16);
    assert_eq!(
        lifecycle.observe(epoch, true, 26_250.0, 16, true),
        Some(suspend)
    );
}

#[test]
fn credits_reuse_slots_and_replay_only_unacknowledged_pcm_without_remixing() {
    let mut credits = PcmCredits::new();
    for index in 0..PCM_CHUNKS as u64 {
        let (sequence, offset, pcm) = credits.next(|pcm| pcm.fill(index as f32)).unwrap();
        assert_eq!(sequence, index);
        assert_eq!(offset, 0);
        assert!(
            pcm.iter()
                .all(|sample| (*sample - index as f32).abs() < f32::EPSILON)
        );
        credits.mark_sent();
    }
    assert!(credits.next(|_| unreachable!()).is_none());
    assert!(!credits.acknowledge(1));
    assert!(credits.acknowledge(0));
    assert!(!credits.acknowledge(0));
    assert_eq!(credits.consumed(), 1);
    assert!(credits.in_flight());
    credits.progress(1, 321);
    credits.progress(1, 320);
    credits.progress(2, 322);
    assert_eq!(credits.consumed_frames(), CHUNK_FRAMES as u64 + 321);
    credits.begin_epoch();
    assert!(!credits.in_flight());
    assert!(!credits.acknowledge(1));
    credits.progress(1, 900);
    for index in 1..PCM_CHUNKS as u64 {
        let (sequence, offset, pcm) = credits
            .next(|_| panic!("must not re-render queued PCM"))
            .unwrap();
        assert_eq!(sequence, index);
        assert_eq!(offset, if index == 1 { 321 } else { 0 });
        assert!(
            pcm.iter()
                .all(|sample| (*sample - index as f32).abs() < f32::EPSILON)
        );
        credits.mark_sent();
    }
    assert_eq!(
        credits.next(|pcm| pcm.fill(9.0)).unwrap().0,
        PCM_CHUNKS as u64
    );
    credits.mark_sent();
    assert!(credits.next(|_| unreachable!()).is_none());
    assert!(
        credits.sent * CHUNK_FRAMES as u64 - credits.consumed_frames()
            <= (PCM_CHUNKS * CHUNK_FRAMES) as u64
    );
}

#[test]
fn worklet_reports_track_fill_latency_starvation_and_reject_retired_epochs() {
    use crate::{AudioBackendDiagnostics, AudioOutput};
    let mut life = AudioLifecycle::new();
    let epoch = ready(&mut life);
    let mut credits = PcmCredits::new();
    let base = AudioBackendDiagnostics::new(AudioOutput::Device, 48_000, 1024);
    let initial = credits.snapshot(base, ContextState::Suspended, false, 0.0);
    assert_eq!(initial.context_state, Some(ContextState::Suspended));
    assert_eq!(initial.target_buffer_frames, 12_288);
    assert_eq!(initial.estimated_output_latency_ms, None);
    credits.next(|_| {}).unwrap();
    credits.mark_sent();
    let report = WorkletReport {
        sequence: 0,
        offset: 544,
        buffered_frames: 480,
        ..Default::default()
    };
    credits.observe_report(&life, epoch, report);
    let playing = credits.snapshot(base, ContextState::Running, true, 0.005);
    assert!(playing.worklet_active);
    assert_eq!(initial.measured_underruns(), None);
    assert_eq!(playing.measured_underruns(), Some(0));
    for state in [
        ContextState::Closed,
        ContextState::Interrupted,
        ContextState::Suspended,
    ] {
        assert_eq!(
            credits.snapshot(base, state, true, 0.).measured_underruns(),
            None
        );
    }
    assert_eq!(playing.buffered_frames, 480);
    assert!((playing.estimated_output_latency_ms.unwrap() - 15.0).abs() < 1e-6);
    assert!(credits.acknowledge(0));
    let empty = WorkletReport {
        sequence: 1,
        underrun_count: 1,
        underrun_frames: 128,
        ..Default::default()
    };
    credits.observe_report(&life, epoch, empty);
    credits.observe_report(&life, epoch, report);
    let silent = credits.snapshot(base, ContextState::Running, true, 0.005);
    assert_eq!(
        (
            silent.underrun_count,
            silent.underrun_frames,
            silent.buffered_frames
        ),
        (1, 128, 0)
    );
    assert_eq!(silent.estimated_output_latency_ms, Some(5.0));
    assert!(life.failed(epoch, 100.0).is_some());
    assert!(life.close_finished(epoch, true));
    let Some(GestureAction::Open(next)) = life.gesture(true, 101.0, 1024, false) else {
        panic!("expected a fresh context")
    };
    assert!(life.attach(next, ContextState::Running));
    credits.begin_epoch();
    credits.observe_report(&life, epoch, empty);
    let fresh = credits.snapshot(base, ContextState::Running, true, 0.0);
    assert_eq!(fresh.measured_underruns(), None);
    assert_eq!((fresh.underrun_count, fresh.underrun_frames), (0, 0));
    assert_eq!(credits.consumed_frames(), 1024);
}

#[test]
fn watermark_clamps_and_drains_without_dropping_credits() {
    let mut credits = PcmCredits::new();
    assert_eq!(credits.set_target(usize::MAX), 12_288);
    assert_eq!(credits.set_target(4097), 5120);
    for _ in 0..5 {
        credits.next(|_| {}).unwrap();
        credits.mark_sent();
    }
    assert_eq!(credits.set_target(0), 4096);
    assert!(credits.next(|_| unreachable!()).is_none());
    assert!(credits.acknowledge(0));
    assert!(credits.next(|_| unreachable!()).is_none());
    assert!(credits.acknowledge(1));
    assert_eq!(credits.next(|_| {}).unwrap().0, 5);
    credits.begin_epoch();
    assert_eq!(credits.target_chunks, 4);
}

#[test]
fn mock_health_counts_rendered_frames_without_claiming_device_timing() {
    let mut mixer = crate::AudioMixer::mock().unwrap();
    let initial = mixer.backend_diagnostics();
    assert_eq!(initial.output, crate::AudioOutput::Mock);
    assert_eq!(initial.sample_rate, 48_000);
    assert_eq!(initial.rendered_frames, 0);
    assert_eq!(initial.context_state, None);
    assert!(!initial.worklet_active);
    assert_eq!(initial.estimated_output_latency_ms, None);
    assert_eq!(mixer.set_web_target_buffer_frames(4096), None);
    mixer.advance_mock(std::time::Duration::from_millis(10));
    let current = mixer.backend_diagnostics();
    assert_eq!(current.rendered_frames, 480);
    assert_eq!(current.underrun_count, 0);
}

#[test]
fn first_empty_report_after_mid_chunk_rebuild_preserves_replay_offset_and_credit() {
    let mut lifecycle = AudioLifecycle::new();
    let old = ready(&mut lifecycle);
    let mut credits = PcmCredits::new();
    credits.next(|_| {}).unwrap();
    credits.mark_sent();
    credits.progress(0, 379);
    lifecycle.failed(old, 10.0).unwrap();
    assert!(lifecycle.close_finished(old, true));
    let Some(GestureAction::Open(epoch)) = lifecycle.gesture(true, 11.0, 379, false) else {
        panic!()
    };
    assert!(lifecycle.attach(epoch, ContextState::Running));
    credits.begin_epoch();
    let empty = WorkletReport {
        underrun_count: 1,
        underrun_frames: 128,
        ..Default::default()
    };
    credits.observe_report(&lifecycle, old, empty);
    assert!(credits.report.is_none());
    credits.observe_report(&lifecycle, epoch, empty);
    assert_eq!(credits.report.unwrap().underrun_count, 1);
    assert_eq!(credits.consumed_frames(), 379);
    assert!(!credits.in_flight());
    assert!(!credits.acknowledge(0));
    assert_eq!(credits.next(|_| unreachable!()).unwrap().1, 379);
    credits.mark_sent();
    credits.observe_report(
        &lifecycle,
        epoch,
        WorkletReport {
            underrun_frames: 256,
            ..empty
        },
    );
    assert_eq!(credits.report.unwrap().underrun_frames, 128);
    credits.observe_report(
        &lifecycle,
        epoch,
        WorkletReport {
            offset: 512,
            buffered_frames: 512,
            ..empty
        },
    );
    assert_eq!(credits.consumed_frames(), 512);
    assert!(credits.acknowledge(0));
}

#[test]
fn retired_worklet_exposes_no_stale_counters_or_queue_latency() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = ready(&mut lifecycle);
    let mut credits = PcmCredits::new();
    credits.observe_report(
        &lifecycle,
        epoch,
        WorkletReport {
            underrun_count: 2,
            underrun_frames: 256,
            ..Default::default()
        },
    );
    let base = crate::AudioBackendDiagnostics::new(crate::AudioOutput::Device, 48000, 0);
    assert_eq!(
        credits
            .snapshot(base, ContextState::Running, true, 0.0)
            .underrun_count,
        2
    );
    lifecycle.failed(epoch, 10.0).unwrap();
    let retired = credits.snapshot(base, ContextState::Closed, false, 0.0);
    assert_eq!(
        (
            retired.underrun_count,
            retired.underrun_frames,
            retired.buffered_frames
        ),
        (0, 0, 0)
    );
    assert_eq!(retired.estimated_output_latency_ms, None);
}
