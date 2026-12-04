use super::*;

fn ready(lifecycle: &mut AudioLifecycle, epoch: AudioEpoch) {
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    assert_eq!(lifecycle.state(), AudioState::StartingWorklet);
    assert!(lifecycle.ready(epoch));
    assert_eq!(lifecycle.state(), AudioState::Suspended);
    assert!(!lifecycle.gesture(epoch, false));
    assert!(lifecycle.gesture(epoch, true));
    lifecycle.context_changed(epoch, ContextState::Running);
    assert_eq!(lifecycle.state(), AudioState::Running);
}

#[test]
fn interruption_waits_for_a_real_gesture_and_does_not_rebuild() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    ready(&mut lifecycle, epoch);
    lifecycle.context_changed(epoch, ContextState::Interrupted);
    for step in 0..100 {
        assert_eq!(
            lifecycle.observe(epoch, true, f64::from(step) * 250.0, 0.0, 0),
            None
        );
    }
    lifecycle.context_changed(epoch, ContextState::Suspended);
    assert_eq!(lifecycle.state(), AudioState::Interrupted);
    assert!(!lifecycle.gesture(epoch, false));
    assert!(lifecycle.gesture(epoch, true));
    lifecycle.context_changed(epoch, ContextState::Running);
    assert_eq!(lifecycle.state(), AudioState::Running);
    lifecycle.context_changed(epoch, ContextState::Closed);
    assert!(!lifecycle.ready(epoch));
    lifecycle.close();
    assert_eq!(lifecycle.state(), AudioState::Closed);
    assert!(lifecycle.retry().is_none());
}

#[test]
fn foreground_stall_needs_both_clocks_and_restarts_are_rate_limited_and_capped() {
    let mut lifecycle = AudioLifecycle::new();
    let mut epoch = lifecycle.epoch();
    ready(&mut lifecycle, epoch);
    let mut rebuilds = Vec::new();
    for tick in 0..150 {
        let now = f64::from(tick) * 250.0;
        let visible = tick >= 20;
        let time = if tick < 40 { now / 1000.0 } else { 10.0 };
        let consumed = u64::try_from(tick.min(60)).unwrap() * CHUNK_FRAMES as u64;
        if let Some(fresh) = lifecycle.observe(epoch, visible, now, time, consumed) {
            assert!(tick >= 66);
            rebuilds.push(tick);
            assert_eq!(lifecycle.state(), AudioState::Rebuilding);
            assert_ne!(epoch, fresh);
            assert!(!lifecycle.ready(epoch));
            assert!(!lifecycle.gesture(epoch, true));
            lifecycle.context_changed(epoch, ContextState::Closed);
            assert_eq!(lifecycle.state(), AudioState::Rebuilding);
            epoch = fresh;
            ready(&mut lifecycle, epoch);
        }
    }
    assert_eq!(rebuilds, [66, 86, 106]);
    let fresh = lifecycle.gesture_rebuild(epoch, 149.0 * 250.0).unwrap();
    assert_ne!(fresh, epoch);
    assert!(lifecycle.gesture_rebuild(epoch, 149.0 * 250.0).is_none());
}

#[test]
fn sustained_progress_restores_the_rebuild_allowance() {
    let mut lifecycle = AudioLifecycle::new();
    let mut epoch = lifecycle.epoch();
    let mut now = 0.0;
    for _ in 0..4 {
        ready(&mut lifecycle, epoch);
        for step in 0..=24_u32 {
            assert_eq!(
                lifecycle.observe(
                    epoch,
                    true,
                    now,
                    f64::from(step) / 4.0,
                    u64::from(step) * 12_000
                ),
                None
            );
            now += 250.0;
        }
        assert_eq!(lifecycle.rebuilds, 0);
        for _ in 0..5 {
            assert_eq!(lifecycle.observe(epoch, true, now, 6.0, 288_000), None);
            now += 250.0;
        }
        epoch = lifecycle.observe(epoch, true, now, 6.0, 288_000).unwrap();
        now += 250.0;
    }
}

#[test]
fn interrupted_context_can_resume_on_its_own_with_confirmed_progress() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    ready(&mut lifecycle, epoch);
    lifecycle.context_changed(epoch, ContextState::Interrupted);
    assert!(!lifecycle.can_prime());
    lifecycle.context_changed(epoch, ContextState::Running);
    assert!(lifecycle.can_prime());
    lifecycle.observe(epoch, true, 500.0, 0.0, 0);
    lifecycle.observe(epoch, true, 750.0, 0.25, 0);
    assert_eq!(lifecycle.state(), AudioState::Interrupted);
    lifecycle.observe(epoch, true, 1_000.0, 0.5, 12_000);
    assert_eq!(lifecycle.state(), AudioState::Running);
    assert!(!lifecycle.can_prime());
    assert!(!lifecycle.gesture(epoch, true));
}

#[test]
fn background_time_and_delayed_observations_do_not_count_as_a_stall() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    ready(&mut lifecycle, epoch);
    for tick in 0..100 {
        assert_eq!(
            lifecycle.observe(epoch, false, f64::from(tick) * 250.0, 0.0, 0),
            None
        );
    }
    assert_eq!(lifecycle.observe(epoch, true, 25_000.0, 0.0, 0), None);
    assert_eq!(lifecycle.observe(epoch, true, 50_000.0, 0.0, 0), None);
    for tick in 1..=6 {
        assert_eq!(
            lifecycle.observe(
                epoch,
                true,
                50_000.0 + f64::from(tick) * 250.0,
                f64::from(tick),
                0
            ),
            None
        );
    }
}

#[test]
fn failed_start_only_retries_in_a_new_epoch() {
    let mut lifecycle = AudioLifecycle::new();
    let epoch = lifecycle.epoch();
    assert!(lifecycle.attach(epoch, ContextState::Suspended));
    lifecycle.failed(epoch);
    assert!(!lifecycle.ready(epoch));
    let fresh = lifecycle.retry().unwrap();
    assert!(!lifecycle.attach(epoch, ContextState::Running));
    assert!(lifecycle.attach(fresh, ContextState::Suspended));
    lifecycle.close();
    assert!(lifecycle.retry().is_none());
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
