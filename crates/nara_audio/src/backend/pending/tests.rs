use super::*;
use crate::backend::web_state::{
    AudioLifecycle, ContextState, GestureAction, PcmCredits, WorkletReport,
};
use IntentClass::*;
fn intent(class: IntentClass, channel: u64) -> PendingAudioIntent {
    PendingAudioIntent {
        class,
        key: IntentKey {
            emitter: AudioSourceId(12),
            channel,
        },
        at_ms: 0,
        target: if class == Music {
            IntentTarget::State(channel as u32)
        } else {
            IntentTarget::Clip {
                handle: nara_asset::allocate_anonymous_handle().unwrap(),
                bus: AudioBusId::SFX,
                priority: 1,
            }
        },
    }
}
fn setup() -> (AudioMixer, Assets<AudioClip>, PendingAudioIntent) {
    let mut clips = Assets::default();
    let i = intent(Loop, 1);
    if let IntentTarget::Clip { handle, .. } = i.target {
        clips.insert(
            handle,
            AudioClip::from_mono_f32(48000, &[0.1; 1024]).unwrap(),
        );
    }
    (AudioMixer::mock().unwrap(), clips, i)
}
#[test]
fn thirty_second_gesture_delay_expires_transients() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    for class in [Ui, Combat] {
        q.push(PendingAudioIntent { class, ..i.clone() });
    }
    q.update(30000, true, &mut m, &c, None);
    assert_eq!(q.stats.expired, 2);
    assert_eq!(m.voice_totals().voices.physical, 0);
    assert!(m.causal_why(1).is_some());
}
#[test]
fn latest_bgm() {
    let mut q = PendingAudioIntents::default();
    for id in 0..100 {
        assert!(q.push(intent(Music, id)));
    }
    assert_eq!(q.len(), 1);
    assert!(matches!(
        q.queue[0],
        Request::Intent(PendingAudioIntent {
            target: IntentTarget::State(99),
            ..
        })
    ));
}
#[test]
fn stable_loop_coalesces() {
    let mut q = PendingAudioIntents::default();
    for _ in 0..100 {
        assert!(q.push(intent(Loop, 0)));
    }
    assert_eq!(q.len(), 1);
    assert_eq!(q.stats.coalesced, 99);
}
#[test]
fn stop_before_unlock() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    for class in [Loop, Ui, Combat, Announcement, Music] {
        q.push(intent(class, 1));
    }
    q.stop(i.key, None);
    q.update(1, true, &mut m, &c, None);
    assert!(q.is_empty());
    assert_eq!(q.stats.realized, 0);
}
#[test]
fn despawn_clears_channels() {
    let mut q = PendingAudioIntents::default();
    for id in 0..128 {
        q.push(intent(Loop, id));
    }
    q.despawn(AudioSourceId(12), None);
    assert!(q.is_empty());
}
#[test]
fn interruption_does_not_duplicate_loop() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    q.push(i.clone());
    q.update(1, true, &mut m, &c, None);
    q.update(2, false, &mut m, &c, None);
    q.push(i);
    q.update(3, true, &mut m, &c, None);
    assert_eq!(q.stats.realized, 1);
    assert_eq!(m.voice_totals().voices.physical, 1);
}
#[test]
fn rejected_resume_keeps_semantics_only() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    q.push(i);
    q.update(1, false, &mut m, &c, None);
    assert_eq!(q.len(), 1);
    assert_eq!(m.voice_totals().voices.physical, 0);
    assert_eq!(m.voice_totals().streaming, 0);
    q.update(2, true, &mut m, &c, None);
    assert_eq!(q.stats.realized, 1);
}
#[test]
fn stale_epoch_and_receipts() {
    use nara_app::{AudioOutputPhase, AudioRecoveryDirective, PlatformLifecycleBridge};
    use std::num::NonZeroU64;
    let (mut m, _, i) = setup();
    let old = AudioEpoch::new(NonZeroU64::new(2).unwrap());
    assert!(!m.queue_intent(old, i));
    let mut b = PlatformLifecycleBridge::default();
    for (n, epoch) in [old, m.audio_epoch()].into_iter().enumerate() {
        b.request_recovery(AudioRecoveryDirective {
            sequence: n as u64,
            request_serial: NonZeroU64::new(n as u64 + 1).unwrap(),
            source_epoch: epoch,
        })
        .unwrap();
    }
    m.service_audio_lifecycle(&mut b);
    assert_eq!(b.pop_audio().unwrap().epoch.get(), 1);
    assert_eq!(b.pop_receipt().unwrap().phase, AudioOutputPhase::Failed);
    assert_eq!(b.pop_receipt().unwrap().phase, AudioOutputPhase::Running);
}
#[test]
fn mid_chunk_epoch_rebuild_keeps_pcm() {
    let mut life = AudioLifecycle::new();
    let old = life.epoch();
    assert_eq!(old.get(), 1);
    life.attach(old, ContextState::Running);
    let mut credits = PcmCredits::new();
    credits.next(|pcm| pcm.fill(0.21)).unwrap();
    credits.mark_sent();
    credits.progress(0, 311);
    life.failed(old, 10.).unwrap();
    life.close_finished(old, true);
    let Some(GestureAction::Open(new)) = life.gesture(true, 11., 311, false) else {
        panic!()
    };
    life.attach(new, ContextState::Running);
    credits.begin_epoch();
    credits.observe_report(
        &life,
        old,
        WorkletReport {
            offset: 400,
            ..Default::default()
        },
    );
    let (_, offset, data) = credits.next(|_| panic!()).unwrap();
    assert_eq!(offset, 311);
    assert_eq!(data[622], 0.21);
}
#[test]
fn bounded_queues_and_realization() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    for class in [Loop, Announcement, Ui, Combat] {
        for id in 0..class.capacity() {
            let mut req = i.clone();
            req.class = class;
            req.key.channel = id as u64;
            assert!(q.push(req));
        }
        assert!(!q.push(intent(class, 300)));
    }
    q.update(1, true, &mut m, &c, None);
    assert_eq!(q.stats.realized, 16);
    assert_eq!(q.stats.rejected, 4);
}
#[test]
fn sustained_starvation_credits_are_bounded() {
    let mut c = PcmCredits::new();
    for _ in 0..12 {
        c.next(|_| {}).unwrap();
        c.mark_sent();
    }
    for _ in 0..200 {
        assert!(c.next(|_| panic!()).is_none());
    }
}
#[test]
fn terminal_fallback_progresses_once() {
    let (mut m, c, i) = setup();
    let mut q = PendingAudioIntents::default();
    q.push(PendingAudioIntent {
        class: Announcement,
        ..i
    });
    q.update(30000, true, &mut m, &c, None);
    m.advance_mock(std::time::Duration::from_secs(1));
    q.update(31000, true, &mut m, &c, None);
    assert_eq!(q.stats.realized, 1);
    assert_eq!(m.voice_totals().voices.physical, 0);
}

fn gesture(m: &mut AudioMixer, waiting: bool) {
    use crate::backend::OutputBackend;
    m.backend = match std::mem::replace(
        &mut m.backend,
        OutputBackend::mock(kira::track::MainTrackBuilder::new(), 0),
    ) {
        OutputBackend::Mock(manager) if waiting => {
            OutputBackend::StartingWebAudio(manager, Default::default())
        }
        OutputBackend::StartingWebAudio(manager, _) if !waiting => OutputBackend::Mock(manager),
        _ => unreachable!(),
    };
}
#[test]
fn waiting_bank_reserves_polyphony_and_expiry_does_not_commit_selection() {
    let (mut m, mut clips, i) = setup();
    let IntentTarget::Clip { handle, .. } = i.target else {
        unreachable!()
    };
    let other = nara_asset::allocate_anonymous_handle().unwrap();
    clips.insert(
        other,
        AudioClip::from_mono_f32(48000, &[0.3; 1024]).unwrap(),
    );
    let mut bank = crate::AudioClipBank::new([handle, other]).with_max_polyphony(1);
    gesture(&mut m, true);
    let shot = bank.play_one_shot(&mut m, &clips).unwrap().unwrap();
    assert!(bank.play_one_shot(&mut m, &clips).unwrap().is_none());
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        Reason::EmitterLimit
    );
    std::mem::take(&mut m.intents).update(300, false, &mut m, &clips, None);
    assert_eq!(shot.state(), crate::PlaybackState::Stopped);
    assert_eq!(bank.clone().select().unwrap().unwrap().0, handle);
    bank.cooldown_secs = 0.2;
    let pending = bank.play_one_shot(&mut m, &clips).unwrap().unwrap();
    m.advance_logical(std::time::Duration::from_secs(1));
    gesture(&mut m, false);
    std::mem::take(&mut m.intents).update(1, true, &mut m, &clips, None);
    assert!(pending.is_playing());
    assert!(bank.play_one_shot(&mut m, &clips).unwrap().is_none());
    assert_eq!(bank.select().unwrap().unwrap().0, other);
    pending.stop();
    m.advance_logical(std::time::Duration::from_secs(1));
    assert!(bank.play_one_shot(&mut m, &clips).unwrap().is_some());
}
#[test]
fn cancelling_a_later_waiting_shot_releases_its_bank_slot() {
    let (mut m, clips, i) = setup();
    let IntentTarget::Clip { handle, .. } = i.target else {
        unreachable!()
    };
    let mut bank = crate::AudioClipBank::new([handle]).with_max_polyphony(2);
    gesture(&mut m, true);
    let _first = bank.play_one_shot(&mut m, &clips).unwrap().unwrap();
    let later = bank.play_one_shot(&mut m, &clips).unwrap().unwrap();
    later.stop();
    assert!(bank.play_one_shot(&mut m, &clips).unwrap().is_some());
    assert!(bank.play_one_shot(&mut m, &clips).unwrap().is_none());
}
#[test]
fn speculative_wait_revoke_and_restore_before_unlock_plays_once() {
    use crate::{
        AudioConfirmationPolicy, AudioCueIntent, AudioCueKey, AudioRollbackReconciler, CueId,
    };
    let (mut m, clips, i) = setup();
    let IntentTarget::Clip { handle, .. } = i.target else {
        unreachable!()
    };
    let key = AudioCueKey {
        sim_tick: 1,
        source: AudioSourceId(1),
        cue: CueId(2),
    };
    let cue = AudioCueIntent {
        volume: 1.0,
        pitch: 1.0,
        key,
        clip: handle,
        bus: AudioBusId::SFX,
        priority: 1,
        payload_fingerprint: 3,
        policy: AudioConfirmationPolicy::Speculative {
            grace_frames: 12,
            fade_frames: 12,
        },
    };
    let mut ledger = AudioRollbackReconciler::default();
    gesture(&mut m, true);
    for batch in [vec![cue.clone()], vec![], vec![cue]] {
        ledger.begin_replay_batch(1, 1, 0).unwrap();
        ledger.record_tick_cues(1, &batch).unwrap();
        ledger.finish_replay_batch(&mut m, &clips).unwrap();
        assert_eq!(ledger.physical_starts(key), 0);
    }
    gesture(&mut m, false);
    std::mem::take(&mut m.intents).update(1, true, &mut m, &clips, None);
    let mut pcm = [0.; 128];
    assert!(m.render_mock_pcm(&mut pcm));
    assert!((pcm[120] - 0.1).abs() < 1e-5);
    assert_eq!(ledger.physical_starts(key), 1);
    assert_eq!(ledger.snapshot().duplicate_starts, 0);
}

#[test]
fn unavailable_loops_do_not_spend_start_credits() {
    for n in [16, 17, 128] {
        let (mut m, clips, i) = setup();
        let IntentTarget::Clip { handle, .. } = i.target else {
            unreachable!()
        };
        let mut q = PendingAudioIntents::default();
        for k in 0..n {
            assert!(q.push(intent(Loop, k)));
        }
        for (channel, class) in [(202, Combat), (201, Ui), (200, Announcement), (203, Ui)] {
            let mut ready = i.clone();
            ready.class = class;
            ready.key.channel = channel;
            assert!(q.push(ready));
        }
        let direct = DeferredShot::default();
        let ui = AudioBusId::new("ui");
        m.add_bus(ui.clone()).unwrap();
        assert!(q.defer(
            clips.get(handle).unwrap(),
            &ui,
            VoiceSettings::default(),
            direct.clone(),
            0
        ));
        q.update(50, true, &mut m, &clips, None);
        assert_eq!(q.len(), n as usize);
        assert_eq!(q.stats.realized, 5);
        assert_eq!(q.stats.expired, 0);
        assert_eq!(
            m.voice_decisions()
                .iter()
                .map(|d| d.source.0)
                .collect::<Vec<_>>(),
            [200, 201, 203, 4, 202]
        );
        assert!(m.render_mock_pcm(&mut [0.; 128]));
        assert_eq!(direct.gate().state(), nara_app::CueState::Started);
    }
}

#[test]
fn deferred_rollback_capacity_retries_until_ttl_then_stays_silent() {
    use crate::{
        AudioConfirmationPolicy, AudioCueIntent, AudioCueKey, AudioRollbackReconciler, CueId,
    };
    for expired in [false, true] {
        let (mut m, clips, i) = setup();
        let IntentTarget::Clip { handle, .. } = i.target else {
            unreachable!()
        };
        let key = AudioCueKey {
            sim_tick: 1,
            source: AudioSourceId(7),
            cue: CueId(1),
        };
        let cue = AudioCueIntent {
            volume: 1.0,
            pitch: 1.0,
            key,
            clip: handle,
            bus: AudioBusId::SFX,
            priority: 1,
            payload_fingerprint: 9,
            policy: AudioConfirmationPolicy::Speculative {
                grace_frames: 12,
                fade_frames: 12,
            },
        };
        let mut ledger = AudioRollbackReconciler::default();
        gesture(&mut m, true);
        ledger.begin_replay_batch(1, 1, 0).unwrap();
        ledger
            .record_tick_cues(1, std::slice::from_ref(&cue))
            .unwrap();
        ledger.finish_replay_batch(&mut m, &clips).unwrap();
        gesture(&mut m, false);
        let limits = m.voice_limits();
        m.set_voice_limits(crate::VoiceAdmissionLimits {
            physical: 0,
            ..limits
        })
        .unwrap();
        let mut queue = std::mem::take(&mut m.intents);
        queue.update(1, true, &mut m, &clips, None);
        assert_eq!(queue.len(), 1);
        assert_eq!(ledger.physical_starts(key), 0);
        m.set_voice_limits(limits).unwrap();
        queue.update(if expired { 200 } else { 2 }, true, &mut m, &clips, None);
        assert!(queue.is_empty());
        assert_eq!(queue.stats.expired, u64::from(expired));
        if expired {
            assert_eq!(
                ledger.state(key),
                Some(nara_app::CueState::ExpiredTombstone)
            );
        }
        ledger.begin_replay_batch(1, 1, 1).unwrap();
        ledger
            .record_tick_cues(1, std::slice::from_ref(&cue))
            .unwrap();
        ledger.finish_replay_batch(&mut m, &clips).unwrap();
        let mut pcm = [0.; 256];
        m.render_mock_pcm(&mut pcm);
        assert_eq!(pcm.iter().any(|v| *v != 0.), !expired);
        assert_eq!(ledger.snapshot().admissions, 1);
        assert_eq!(ledger.physical_starts(key), u32::from(!expired));
        if expired {
            for batch in [&[][..], std::slice::from_ref(&cue)] {
                ledger.begin_replay_batch(1, 1, 2).unwrap();
                ledger.record_tick_cues(1, batch).unwrap();
                ledger.finish_replay_batch(&mut m, &clips).unwrap();
            }
            assert_eq!(
                ledger.state(key),
                Some(nara_app::CueState::ExpiredTombstone)
            );
            assert_eq!(ledger.snapshot().admissions, 1);
            let mut changed = cue;
            changed.payload_fingerprint += 1;
            ledger.begin_replay_batch(1, 1, 3).unwrap();
            ledger.record_tick_cues(1, &[changed]).unwrap();
            ledger.finish_replay_batch(&mut m, &clips).unwrap();
            m.render_mock_pcm(&mut pcm);
            assert_eq!(ledger.physical_starts(key), 1);
        }
    }
}

#[test]
fn deferred_requests_stay_sorted_across_updates_and_new_arrivals() {
    let (mut mixer, clips, _) = setup();
    let mut q = PendingAudioIntents::default();
    for class in [Combat, Music, Loop, Ui] {
        assert!(q.push(intent(class, class as u64)));
    }
    q.update(1, true, &mut mixer, &clips, None);
    assert!(q.push(intent(Announcement, 10)));
    q.update(2, true, &mut mixer, &clips, None);
    assert_eq!(
        q.queue.iter().map(Request::class).collect::<Vec<_>>(),
        [Music, Loop, Announcement, Ui, Combat]
    );
}
