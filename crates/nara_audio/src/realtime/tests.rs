use super::retirement::{Resource, Source};
use crate::VoiceId;
use crate::backend::BLOCK_FRAMES;
use kira::{
    Frame,
    sound::{SoundData, static_sound::StaticSoundData},
    track::MainTrackBuilder,
};
use std::sync::{Arc, atomic::Ordering};

use super::*;
use crate::{
    backend::OutputBackend,
    test_allocations::{CallbackCounts, measure_callback},
};
use std::{sync::atomic::AtomicUsize, thread};
pub(super) struct DropSentinel {
    control: thread::ThreadId,
    dropped: Arc<AtomicUsize>,
    wrong_thread: Arc<AtomicUsize>,
}

impl Drop for DropSentinel {
    fn drop(&mut self) {
        if thread::current().id() != self.control {
            self.wrong_thread.fetch_add(1, Ordering::Relaxed);
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn mock() -> (OutputBackend, AudioRenderControl) {
    let mut main = MainTrackBuilder::new();
    let control = AudioRenderEffect::install(&mut main);
    (OutputBackend::mock(main, 0), control)
}

fn data(frames: usize, value: f32) -> StaticSoundData {
    StaticSoundData {
        sample_rate: 48000,
        frames: vec![Frame::from_mono(value); frames].into(),
        settings: Default::default(),
        slice: None,
    }
}

fn cycle(backend: &mut OutputBackend, samples: &mut [f32]) {
    let renderer = backend.mock_renderer();
    let counts = thread::scope(|scope| {
        scope
            .spawn(move || {
                measure_callback(|| {
                    renderer.on_start_processing();
                    renderer.process(samples, 2);
                    renderer.on_start_processing();
                })
            })
            .join()
            .unwrap()
    });
    assert_eq!(
        counts,
        CallbackCounts {
            allocations: 0,
            deallocations: 0,
            reallocations: 0
        }
    );
}

#[test]
fn kira_main_track_zero_alloc_replaces_finishes_and_retires_on_control() {
    let (mut backend, mut control) = mock();
    let dropped = Arc::new(AtomicUsize::new(0));
    let wrong_thread = Arc::new(AtomicUsize::new(0));
    let tracked = |mut resource: Resource| {
        resource.sentinel = Some(DropSentinel {
            control: thread::current().id(),
            dropped: dropped.clone(),
            wrong_thread: wrong_thread.clone(),
        });
        resource
    };
    let (sound, handle) = data(1024, 1.5).into_sound().unwrap();
    control
        .start(tracked(Resource::new(
            VoiceId {
                slot: 0,
                generation: 1,
            },
            Source::Sound(sound),
            None,
        )))
        .unwrap();
    let mut samples = [0.; BLOCK_FRAMES * 2];
    cycle(&mut backend, &mut samples);
    assert_eq!(samples[64], 1.);
    assert_eq!(control.meter().pre_limiter_peak, 1.5);
    assert!(handle.position() > 0.);
    let native = thread::spawn(|| vec![Frame::from_mono(0.25); 16].into_boxed_slice())
        .join()
        .unwrap();
    let cooperative = (0..16)
        .map(|_| Frame::from_mono(0.125))
        .collect::<Box<[_]>>();
    for (slot, frames) in [native, cooperative].into_iter().enumerate() {
        control
            .start(tracked(Resource::pcm(
                VoiceId {
                    slot: slot as u16,
                    generation: 2,
                },
                frames,
            )))
            .unwrap();
    }
    cycle(&mut backend, &mut samples);
    assert_eq!(samples[0], 0.375);
    assert_eq!(samples[32], 0.);
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
    assert_eq!(control.reclaim(), 3);
    assert_eq!(dropped.load(Ordering::Relaxed), 3);
    assert_eq!(wrong_thread.load(Ordering::Relaxed), 0);
    assert_eq!(control.meter().rendered_frame, 256);
}

#[test]
fn mock_dual_clock_matches_single_renderer_timeline_and_limiter() {
    use crate::{
        AudioClockMode::{Gameplay, Realtime},
        dsp::LookaheadLimiterBuilder,
    };
    use std::time::Duration;
    let build = || {
        let mut main = MainTrackBuilder::new();
        let mut control = AudioRenderEffect::install(&mut main);
        let limiter = main.add_effect(LookaheadLimiterBuilder::new(Some(Default::default())));
        let voice = control.replace_static(0, data(4096, 1.5)).unwrap();
        (OutputBackend::mock(main, 0), control, voice, limiter)
    };
    let (mut scheduled, control, voice, limiter) = build();
    let (mut device, reference, source, expected) = build();
    let mut timeline = MockOutputTimeline::default();
    for (ticks, ms) in [(2, 10), (0, 5), (1, 0), (0, 7)] {
        for _ in 0..ticks {
            let delta = timeline.advance_clock(Gameplay, Duration::from_millis(5));
            scheduled.advance_mock(delta, 48000);
        }
        let delta = timeline.advance_clock(Realtime, Duration::from_millis(ms));
        scheduled.advance_mock(delta, 48000);
        let mut samples = vec![0.; ms as usize * 48 * 2];
        cycle(&mut device, &mut samples);
        assert_eq!(control.meter(), reference.meter());
        assert_eq!(voice.position(), source.position());
        assert_eq!(limiter.gain_reduction_db(), expected.gain_reduction_db());
    }
    assert_eq!(timeline.gameplay_elapsed(), Duration::from_millis(15));
    assert_eq!(control.meter().rendered_frame, 22 * 48);
}

#[test]
fn failed_replacement_and_full_retirement_keep_callback_heap_silent() {
    let (mut backend, mut control) = mock();
    for _ in 0..RETIREMENT_CAPACITY {
        control
            .replace_pcm(0, vec![Frame::new(f32::NAN, 0.5)].into())
            .unwrap();
    }
    assert!(matches!(
        control.replace_static(0, data(64, 0.9)),
        Err(RenderAdmissionError::RetirementFull)
    ));
    let mut samples = [0.; 18];
    cycle(&mut backend, &mut samples);
    assert_eq!(samples[..2], [0., 0.5]);
    cycle(&mut backend, &mut samples);
    assert_eq!(control.reclaim(), RETIREMENT_CAPACITY);
    assert_eq!(control.meter().nonfinite_samples, 2);
}

#[test]
fn shutdown_receipt_transfers_live_queued_and_retired_trees_to_control() {
    let (mut backend, mut control) = mock();
    let dropped = Arc::new(AtomicUsize::new(0));
    let wrong_thread = Arc::new(AtomicUsize::new(0));
    for i in 0..RETIREMENT_CAPACITY {
        let mut resource = Resource::pcm(
            VoiceId {
                slot: (i % 64) as u16,
                generation: (i / 64 + 1) as u32,
            },
            vec![Frame::from_mono(0.1); 256].into(),
        );
        resource.sentinel = Some(DropSentinel {
            control: thread::current().id(),
            dropped: dropped.clone(),
            wrong_thread: wrong_thread.clone(),
        });
        if i == 127 {
            control
                .publish(
                    vec![(control.stamp(1024), super::command::Op::Start(resource))],
                    false,
                )
                .unwrap();
        } else {
            control.start(resource).unwrap();
        }
    }
    cycle(&mut backend, &mut [0.; 256]);
    assert_eq!(control.physical_voices(), 64);
    assert_eq!(control.snapshot().command_backlog, 128);
    assert_eq!(control.snapshot().retirement_backlog, 63); // One tree is scheduled.
    assert!(!control.try_finish_shutdown());
    thread::spawn(move || drop(backend)).join().unwrap();
    assert_eq!(dropped.load(Ordering::Acquire), 0);
    assert!(control.try_finish_shutdown());
    assert_eq!(dropped.load(Ordering::Acquire), 256);
    assert_eq!(wrong_thread.load(Ordering::Acquire), 0);
    assert_eq!(control.outstanding_resources(), 0);
}

#[test]
fn full_callback_burst_mastering_nonfinite_recovery_and_format_change() {
    let mut main = MainTrackBuilder::new();
    let mut control =
        AudioRenderEffect::install_with_profile(&mut main, crate::MasteringProfile::ProductionSafe)
            .unwrap();
    let mut backend = OutputBackend::mock(main, 0);
    for slot in 0..128 {
        control
            .replace_pcm(slot, vec![Frame::from_mono(0.5); 512].into())
            .unwrap();
    }
    let mut out = [0.; 1024];
    cycle(&mut backend, &mut out);
    assert_eq!(control.meter().pre_limiter_peak, 64.);
    assert!(control.meter().gain_reduction_db > 0.);
    assert_eq!(control.reclaim(), 128);
    for rate in [96000, 44100] {
        let counts = measure_callback(|| backend.mock_renderer().on_change_sample_rate(rate));
        assert_eq!(counts, CallbackCounts::default());
    }
    control
        .replace_pcm(
            0,
            vec![
                Frame::new(f32::NAN, f32::INFINITY),
                Frame::new(f32::NEG_INFINITY, 0.),
            ]
            .into(),
        )
        .unwrap();
    cycle(&mut backend, &mut out);
    assert!(out.iter().all(|s| s.is_finite()));
    assert_eq!(control.meter().nonfinite_samples, 3);
    control
        .replace_pcm(0, vec![Frame::from_mono(0.375); 512].into())
        .unwrap();
    cycle(&mut backend, &mut out);
    assert_eq!(out[1023], 0.375);
    assert_eq!(control.meter().nonfinite_samples, 3);
    assert_eq!(control.meter().hard_clip_samples, 0);
}

/// Bracket Nara's effect on the actual CPAL thread. The full Kira call sequence
/// is measured separately by cycle(), where we own the backend call site.
#[cfg(feature = "device")]
#[test]
#[ignore = "requires a working default audio output"]
fn native_cpal_main_track_callback_has_no_heap_traffic() {
    use crate::test_allocations::COUNTS;
    use std::time::{Duration, Instant};
    struct Probe(Option<Arc<AtomicUsize>>, thread::Thread);
    impl Probe {
        fn boundary(&self) {
            if let Some(errors) = &self.0 {
                let counts = COUNTS.take().unwrap();
                errors.fetch_add(
                    counts.allocations + counts.deallocations + counts.reallocations,
                    Ordering::Relaxed,
                );
                self.1.unpark();
            } else {
                COUNTS.set(Some(CallbackCounts::default()));
            }
        }
    }
    impl kira::effect::Effect for Probe {
        fn on_start_processing(&mut self) {
            self.boundary();
        }
        fn process(&mut self, _: &mut [Frame], _: f64, _: &kira::info::Info) {
            self.boundary();
        }
    }
    let errors = Arc::new(AtomicUsize::new(0));
    let mut main = MainTrackBuilder::new();
    main.add_built_effect(Box::new(Probe(None, thread::current())));
    let mut control =
        AudioRenderEffect::install_with_profile(&mut main, crate::MasteringProfile::ProductionSafe)
            .unwrap();
    main.add_built_effect(Box::new(Probe(Some(errors.clone()), thread::current())));
    control.emergency_silence(true);
    for index in 0..128 {
        control
            .replace_pcm(index, vec![Frame::from_mono(0.25); 512].into())
            .unwrap();
    }
    control.notify_exit(thread::current());
    let backend = OutputBackend::device(main, 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while control.meter().rendered_frame < 1024 {
        assert!(Instant::now() < deadline);
        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    drop(backend);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !control.try_finish_shutdown() {
        assert!(Instant::now() < deadline);
        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    assert_eq!(errors.load(Ordering::Acquire), 0);
    assert!(control.meter().gain_reduction_db > 0.);
    assert_eq!(control.outstanding_resources(), 0);
}
