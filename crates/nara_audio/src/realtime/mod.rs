//! Main-track prototype. Only prebuilt sources cross the control/render boundary.
//! Keep the control endpoint alive until the renderer has stopped and been reclaimed.
use crate::{MasterMeterSnapshot, backend::BLOCK_FRAMES};
use kira::{
    Frame,
    effect::Effect,
    info::Info,
    sound::{
        Sound, SoundData,
        static_sound::{StaticSoundData, StaticSoundHandle},
    },
    track::MainTrackBuilder,
};
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, Ordering},
};

pub const COMMAND_CAPACITY: usize = 512;

pub const RETIREMENT_CAPACITY: usize = 256;
const VOICES: usize = 128;
const COMMANDS_PER_BOUNDARY: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RenderAdmissionError {
    #[error("invalid render slot")]
    InvalidSlot,
    #[error("invalid prepared sound")]
    InvalidSound,
    #[error("audio command queue full")]
    CommandFull,
    #[error("audio retirement capacity reserved")]
    RetirementFull,
}

/// One ownership tree consumes one retirement credit, including while queued.
struct RetiredAudioResource {
    sound: Box<dyn Sound>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    sentinel: Option<tests::DropSentinel>,
}

impl RetiredAudioResource {
    fn new(sound: Box<dyn Sound>) -> Self {
        Self {
            sound,
            #[cfg(all(test, not(target_arch = "wasm32")))]
            sentinel: None,
        }
    }
}

struct Replace {
    slot: usize,
    source: RetiredAudioResource,
}

/// An already decoded, output-rate PCM block. Native workers supply an owned buffer.
/// Cooperative decoders finish their bounded fill before calling replace_pcm.
struct PreparedPcm {
    frames: Box<[Frame]>,
    cursor: usize,
}

impl Sound for PreparedPcm {
    fn process(&mut self, out: &mut [Frame], _: f64, _: &Info) {
        let count = (self.frames.len() - self.cursor).min(out.len());
        out[..count].copy_from_slice(&self.frames[self.cursor..self.cursor + count]);
        out[count..].fill(Frame::ZERO);
        self.cursor += count;
    }

    fn finished(&self) -> bool {
        self.cursor == self.frames.len()
    }
}

#[derive(Default)]
struct Meter {
    peak: AtomicU32,
    nonfinite: AtomicU64,
    frames: AtomicU64,
}

pub struct AudioRenderControl {
    commands: Producer<Replace>,
    retired: Consumer<RetiredAudioResource>,
    outstanding: usize,
    meter: Arc<Meter>,
}

impl AudioRenderControl {
    /// Construct Kira's handle, resampler and command channels entirely on the control side.
    pub fn replace_static(
        &mut self,
        slot: usize,
        data: StaticSoundData,
    ) -> Result<StaticSoundHandle, RenderAdmissionError> {
        if data.sample_rate == 0 || data.num_frames() == 0 {
            return Err(RenderAdmissionError::InvalidSound);
        }
        let (sound, handle) = data
            .into_sound()
            .map_err(|()| RenderAdmissionError::InvalidSound)?;
        self.submit(slot, RetiredAudioResource::new(sound))?;
        Ok(handle)
    }

    pub fn replace_pcm(
        &mut self,
        slot: usize,
        frames: Box<[Frame]>,
    ) -> Result<(), RenderAdmissionError> {
        if frames.is_empty() {
            return Err(RenderAdmissionError::InvalidSound);
        }
        self.submit(
            slot,
            RetiredAudioResource::new(Box::new(PreparedPcm { frames, cursor: 0 })),
        )
    }

    fn submit(
        &mut self,
        slot: usize,
        source: RetiredAudioResource,
    ) -> Result<(), RenderAdmissionError> {
        if slot >= VOICES {
            return Err(RenderAdmissionError::InvalidSlot);
        }
        if self.outstanding == RETIREMENT_CAPACITY {
            return Err(RenderAdmissionError::RetirementFull);
        }
        self.commands
            .push(Replace { slot, source })
            .map_err(|_| RenderAdmissionError::CommandFull)?;
        self.outstanding += 1;
        Ok(())
    }

    /// Return credit only after destruction on the control thread.
    pub fn reclaim(&mut self) -> usize {
        let mut count = 0;
        while let Ok(resource) = self.retired.pop() {
            drop(resource);
            self.outstanding -= 1;
            count += 1;
        }
        count
    }

    /// Cumulative measurement before Kira clamps channels. This prototype runs at unity gain.
    pub fn meter(&self) -> MasterMeterSnapshot {
        let rendered_frame = self.meter.frames.load(Ordering::Acquire);
        let peak = f32::from_bits(self.meter.peak.load(Ordering::Relaxed));
        MasterMeterSnapshot {
            pre_limiter_peak: peak,
            post_limiter_peak: peak,
            rendered_frame,
            nonfinite_samples: self.meter.nonfinite.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

/// Frame plan for the prototype's mock renderer. Fixed ticks update logical gameplay time.
/// The display boundary supplies the single output delta, even on zero-tick or paused frames.
/// A direct mixer drive supplies its own output delta instead of invoking both phases.
#[derive(Default)]
pub struct MockOutputTimeline {
    gameplay_elapsed: std::time::Duration,
}

impl MockOutputTimeline {
    /// Pass the result to the mock backend even when zero so it can maintain and retire sources.
    pub fn advance_clock(
        &mut self,
        clock: crate::AudioClockMode,
        elapsed: std::time::Duration,
    ) -> std::time::Duration {
        match clock {
            crate::AudioClockMode::Gameplay => {
                self.gameplay_elapsed = self.gameplay_elapsed.saturating_add(elapsed);
                std::time::Duration::ZERO
            }
            crate::AudioClockMode::Realtime => elapsed,
        }
    }

    pub fn gameplay_elapsed(&self) -> std::time::Duration {
        self.gameplay_elapsed
    }
}

pub struct AudioRenderEffect {
    commands: Consumer<Replace>,
    retired: Producer<RetiredAudioResource>,
    slots: [Option<RetiredAudioResource>; VOICES],
    scratch: [Frame; BLOCK_FRAMES],
    meter: Arc<Meter>,
    // A failed return must retain ownership even if credit accounting changes in the future.
    pending: Option<RetiredAudioResource>,
}

impl AudioRenderEffect {
    pub fn install(main: &mut MainTrackBuilder) -> AudioRenderControl {
        let (commands, rx) = RingBuffer::new(COMMAND_CAPACITY);
        let (tx, retired) = RingBuffer::new(RETIREMENT_CAPACITY);
        let meter = Arc::new(Meter::default());
        main.add_built_effect(Box::new(Self {
            commands: rx,
            retired: tx,
            slots: std::array::from_fn(|_| None),
            scratch: [Frame::ZERO; BLOCK_FRAMES],
            meter: Arc::clone(&meter),
            pending: None,
        }));
        AudioRenderControl {
            commands,
            retired,
            meter,
            outstanding: 0,
        }
    }

    fn retire(&mut self, resource: RetiredAudioResource) {
        if let Err(PushError::Full(resource)) = self.retired.push(resource) {
            self.pending = Some(resource);
        }
    }
}

impl Effect for AudioRenderEffect {
    fn on_start_processing(&mut self) {
        if let Some(resource) = self.pending.take() {
            self.retire(resource);
        }
        for _ in 0..COMMANDS_PER_BOUNDARY {
            if self.pending.is_some() {
                break;
            }
            let Ok(Replace { slot, source }) = self.commands.pop() else {
                break;
            };
            if let Some(previous) = self.slots[slot].replace(source) {
                self.retire(previous);
            }
        }
        for index in 0..VOICES {
            let Some(source) = &mut self.slots[index] else {
                continue;
            };
            if !source.sound.finished() {
                source.sound.on_start_processing();
            }
            if source.sound.finished()
                && self.pending.is_none()
                && let Some(resource) = self.slots[index].take()
            {
                self.retire(resource);
            }
        }
    }

    fn process(&mut self, input: &mut [Frame], dt: f64, info: &Info) {
        // Only physical output frames advance transport. Maintenance boundaries consume no time.
        for block in input.chunks_mut(BLOCK_FRAMES) {
            let scratch = &mut self.scratch[..block.len()];
            for voice in self.slots.iter_mut().flatten() {
                if voice.sound.finished() {
                    continue;
                }
                scratch.fill(Frame::ZERO);
                voice.sound.process(scratch, dt, info);
                for (out, frame) in block.iter_mut().zip(scratch.iter()) {
                    *out += *frame;
                }
            }
        }
        let mut peak = 0f32;
        let mut nonfinite = 0;
        for frame in input.iter_mut() {
            for sample in [&mut frame.left, &mut frame.right] {
                if sample.is_finite() {
                    peak = peak.max(sample.abs());
                } else {
                    nonfinite += 1;
                    *sample = 0.;
                }
            }
        }
        self.meter.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
        self.meter.nonfinite.fetch_add(nonfinite, Ordering::Relaxed);
        self.meter
            .frames
            .fetch_add(input.len() as u64, Ordering::Release);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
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
        let tracked = |sound| {
            let mut resource = RetiredAudioResource::new(sound);
            resource.sentinel = Some(DropSentinel {
                control: thread::current().id(),
                dropped: dropped.clone(),
                wrong_thread: wrong_thread.clone(),
            });
            resource
        };
        let (sound, handle) = data(1024, 1.5).into_sound().unwrap();
        control.submit(0, tracked(sound)).unwrap();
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
                .submit(slot, tracked(Box::new(PreparedPcm { frames, cursor: 0 })))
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
                scheduled.advance_mock(delta, Gameplay);
            }
            let delta = timeline.advance_clock(Realtime, Duration::from_millis(ms));
            scheduled.advance_mock(delta, Realtime);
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
}
