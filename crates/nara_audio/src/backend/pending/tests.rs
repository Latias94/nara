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
    assert!(matches!(q.queue[0].target, IntentTarget::State(99)));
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
