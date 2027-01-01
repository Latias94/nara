use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
};

#[cfg(not(target_arch = "wasm32"))]
use kira::interpolate_frame;
use kira::{
    Decibels, Easing, Frame, Parameter, PlaybackRate, Tween,
    command::ValueChangeCommand,
    info::Info,
    sound::{Sound, SoundData},
};

use crate::{
    PlaybackState,
    dsp::set_parameter,
    mixer::{decibels, tween},
};

use super::{AudioStreamError, StreamDecoder, StreamSettings};

kira::command_writers_and_readers! {
    volume: ValueChangeCommand<Decibels>,
    pitch: ValueChangeCommand<PlaybackRate>,
    pause: bool,
    stop: Tween,
    seek: (usize, u64),
    looping: bool,
}

pub(super) struct StreamSoundHandle {
    startup: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub(super) lease: std::sync::Weak<()>,
    commands: CommandWriters,
    shared: Arc<Shared>,
    errors: crate::sync_cell::SyncCell<rtrb::Consumer<AudioStreamError>>,
    requested: u64,
    last_error: Option<AudioStreamError>,
}

impl StreamSoundHandle {
    pub(super) fn ready(&mut self) -> Result<bool, AudioStreamError> {
        if self
            .startup
            .as_ref()
            .is_none_or(|ready| ready.load(Ordering::Acquire))
        {
            return Ok(true);
        }
        self.collect_errors();
        if let Some(error) = self.last_error.take() {
            return Err(error);
        }
        Ok(false)
    }
    pub(super) fn position(&self) -> f64 {
        f64::from_bits(self.shared.position.load(Ordering::Relaxed))
    }

    pub(super) fn state(&self) -> PlaybackState {
        match self.shared.state.load(Ordering::Acquire) {
            state if state == PlaybackState::Paused as u8 => PlaybackState::Paused,
            state if state == PlaybackState::Stopped as u8 => PlaybackState::Stopped,
            state if state == PlaybackState::Finished as u8 => PlaybackState::Finished,
            state if state == PlaybackState::Failed as u8 => PlaybackState::Failed,
            _ => PlaybackState::Playing,
        }
    }

    pub(super) fn set_paused(&mut self, paused: bool) {
        self.commands.pause.write(paused);
    }

    pub(super) fn stop(&mut self, tween: Tween) {
        self.commands.stop.write(tween);
    }

    pub(super) fn set_volume(&mut self, target: Decibels, tween: Tween) {
        self.commands.volume.write(ValueChangeCommand {
            target: target.into(),
            tween,
        });
    }

    pub(super) fn set_pitch(&mut self, target: PlaybackRate, tween: Tween) {
        self.commands.pitch.write(ValueChangeCommand {
            target: target.into(),
            tween,
        });
    }

    pub(super) fn set_looping(&mut self, looping: bool) {
        self.collect_errors();
        self.commands.looping.write(looping);
    }

    pub(super) fn seek_to(&mut self, frame: usize) {
        self.collect_errors();
        self.requested = self
            .requested
            .checked_add(1)
            .expect("seek sequence exhausted");
        self.commands.seek.write((frame, self.requested));
    }
    pub(super) fn applied(&self) -> bool {
        self.shared.applied.load(Ordering::Acquire) == self.requested
    }

    // Preserve the newest error across a seek racing a terminal failure. Only a
    // current-generation failure sentinel (or a worker panic) can publish Failed.
    fn collect_errors(&mut self) {
        let errors = self.errors.get_mut();
        while let Ok(error) = errors.pop() {
            self.last_error = Some(error);
        }
    }

    pub(super) fn pop_error(&mut self) -> Option<AudioStreamError> {
        if self.state() == PlaybackState::Failed {
            self.collect_errors();
            self.last_error.take()
        } else {
            None
        }
    }
}

pub(super) struct Shared {
    applied: AtomicU64,
    position: AtomicU64,
    state: AtomicU8,
}

// Only seeks and loop edits can restart decoding, and both drain errors first.
// Between drains there can be one active read, a queued reset, a reset in
// progress, two unread commands, the new command and a terminal panic at most.
pub(super) struct DecodeErrors(pub(super) rtrb::Producer<AudioStreamError>);
impl DecodeErrors {
    pub(super) fn stage(&mut self, error: AudioStreamError) {
        // Preserve the first reported failures even during panic recovery.
        let _ = self.0.push(error);
    }
}

/// Translates sequential offsets in the current read into source frames, including loop wraps.
#[derive(Clone, Copy)]
pub(super) struct ReadRange {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) loop_start: Option<usize>,
}

impl ReadRange {
    pub(super) fn exhausted(self, offset: u64) -> bool {
        self.loop_start.is_none() && offset >= (self.end - self.start) as u64
    }

    pub(super) fn frame(self, offset: u64) -> Option<usize> {
        let first_pass = (self.end - self.start) as u64;
        if offset < first_pass {
            Some(self.start + offset as usize)
        } else {
            self.loop_start
                .map(|start| start + ((offset - first_pass) % (self.end - start) as u64) as usize)
        }
    }
}

#[derive(Debug)]
pub(super) enum DecodeFailure {
    Staged,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn cubic_sample<E>(
    range: ReadRange,
    offset: u64,
    fraction: f32,
    mut frame_at: impl FnMut(u64) -> Result<Option<Frame>, E>,
) -> Result<Option<Frame>, E> {
    let offsets = [
        offset.checked_sub(1),
        Some(offset),
        Some(offset + 1),
        Some(offset + 2),
    ];
    let mut frames = [Frame::ZERO; 4];
    for (frame, index) in frames.iter_mut().zip(offsets) {
        if let Some(index) = index.filter(|&index| !range.exhausted(index)) {
            let Some(sample) = frame_at(index)? else {
                return Ok(None);
            };
            *frame = sample;
        }
    }
    let [previous, current, next, lookahead] = frames;
    Ok(Some(interpolate_frame(
        previous, current, next, lookahead, fraction,
    )))
}

pub(super) trait SampleWindow: Send + 'static {
    fn new(
        decoder: StreamDecoder,
        range: ReadRange,
        errors: DecodeErrors,
        pump: &super::PcmPump,
    ) -> Result<Self, AudioStreamError>
    where
        Self: Sized;

    fn reset(&mut self, range: ReadRange);

    /// Returns `None` while waiting for samples from the native decoder.
    fn sample(&mut self, offset: u64, fraction: f32) -> Result<Option<Frame>, DecodeFailure>;

    fn startup(&self) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        None
    }
    fn decoder_lease(&self) -> std::sync::Weak<()> {
        Default::default()
    }
    fn stop(&self) {}
}

pub(super) struct StreamSoundData<W> {
    decoder: StreamDecoder,
    settings: StreamSettings,
    window: PhantomData<W>,
    pump: super::PcmPump,
}

impl<W> StreamSoundData<W> {
    pub(super) fn with_pump(mut self, pump: super::PcmPump) -> Self {
        self.pump = pump;
        self
    }
    pub(super) fn new(decoder: StreamDecoder, settings: StreamSettings) -> Self {
        Self {
            decoder,
            settings,
            window: PhantomData,
            pump: Default::default(),
        }
    }
}

impl<W: SampleWindow> StreamSoundData<W> {
    pub(super) fn into_stream(
        self,
    ) -> Result<(StreamSound<W>, StreamSoundHandle), AudioStreamError> {
        let info = self.decoder.info();
        let settings = self.settings;
        let range = ReadRange {
            start: settings.start,
            end: settings.loop_region.as_ref().map_or(info.frames, |r| r.end),
            loop_start: settings.loop_region.as_ref().map(|r| r.start),
        };
        let rate = f64::from(info.sample_rate);
        let phase = if settings.paused {
            Phase::Paused
        } else {
            Phase::Playing
        };
        let shared = Arc::new(Shared {
            applied: AtomicU64::new(0),
            position: AtomicU64::new((range.start as f64 / rate).to_bits()),
            state: AtomicU8::new(phase.state() as u8),
        });
        let (tx, errors) = rtrb::RingBuffer::new(8);
        let window = W::new(self.decoder, range, DecodeErrors(tx), &self.pump)?;
        let (commands, readers) = command_writers_and_readers();
        let volume = decibels(settings.volume);
        let pitch = PlaybackRate(f64::from(settings.pitch));
        let first_gain = if settings.fade_in.is_zero() {
            Decibels::IDENTITY
        } else {
            Decibels::SILENCE
        };
        let mut fade = Parameter::new(first_gain.into(), first_gain);
        if !settings.fade_in.is_zero() {
            fade.set(
                Decibels::IDENTITY.into(),
                Tween {
                    easing: Easing::OutPowi(4),
                    ..tween(settings.fade_in)
                },
            );
        }
        let startup = window.startup();
        let lease = window.decoder_lease();
        let sound = StreamSound {
            window,
            range,
            offset: 0,
            fraction: 0.0,
            rate,
            frames: info.frames,
            volume: Parameter::new(volume.into(), volume),
            pitch: Parameter::new(pitch.into(), pitch),
            fade,
            phase,
            commands: readers,
            shared: Arc::clone(&shared),
        };
        Ok((
            sound,
            StreamSoundHandle {
                startup,
                lease,
                commands,
                shared,
                errors: crate::sync_cell::SyncCell::new(errors),
                requested: 0,
                last_error: None,
            },
        ))
    }
}

impl<W: SampleWindow> SoundData for StreamSoundData<W> {
    type Error = AudioStreamError;
    type Handle = StreamSoundHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        let (sound, handle) = self.into_stream()?;
        Ok((Box::new(sound), handle))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Playing,
    Paused,
    Stopping,
    Ended(PlaybackState),
}

impl Phase {
    fn state(self) -> PlaybackState {
        match self {
            Self::Playing | Self::Stopping => PlaybackState::Playing,
            Self::Paused => PlaybackState::Paused,
            Self::Ended(state) => state,
        }
    }
}

pub(super) struct StreamSound<W: SampleWindow> {
    window: W,
    range: ReadRange,
    offset: u64,
    fraction: f64,
    rate: f64,
    frames: usize,
    volume: Parameter<Decibels>,
    pitch: Parameter<PlaybackRate>,
    fade: Parameter<Decibels>,
    phase: Phase,
    commands: CommandReaders,
    shared: Arc<Shared>,
}

impl<W: SampleWindow> StreamSound<W> {
    fn publish_position(&self) {
        let position = self
            .range
            .frame(self.offset)
            .map_or(self.range.end as f64, |frame| frame as f64 + self.fraction);
        self.shared
            .position
            .store((position / self.rate).to_bits(), Ordering::Relaxed);
    }

    fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
        if matches!(phase, Phase::Ended(_)) {
            self.window.stop();
        }
        self.publish_position();
        self.shared
            .state
            .store(phase.state() as u8, Ordering::Release);
    }

    pub(super) fn gain(&self) -> f32 {
        self.volume.value().as_amplitude() * self.fade.value().as_amplitude()
    }

    fn pause(&mut self, paused: bool) {
        match (paused, self.phase) {
            (true, Phase::Playing) => self.set_phase(Phase::Paused),
            (false, Phase::Paused) => self.set_phase(Phase::Playing),
            _ => (),
        }
    }

    fn stop(&mut self, tween: Tween) {
        if tween.duration.is_zero() || self.phase == Phase::Paused {
            self.set_phase(Phase::Ended(PlaybackState::Stopped));
        } else {
            self.fade_to(Decibels::SILENCE, tween);
            self.phase = Phase::Stopping;
        }
    }

    fn fade_to(&mut self, target: Decibels, tween: Tween) {
        set_parameter(&mut self.fade, target.into(), tween);
    }

    fn seek_or_set_looping(&mut self) {
        let seek = self.commands.seek.read();
        let looping = self.commands.looping.read();
        if seek.is_none() && looping.is_none() {
            return;
        }
        if let Some(looping) = looping {
            self.range.start = self.range.frame(self.offset).unwrap_or(self.frames - 1);
            self.range.end = self.frames;
            self.range.loop_start = looping.then_some(0);
        }
        if let Some((start, _)) = seek {
            self.range.start = start;
            self.fraction = 0.0;
        }
        self.offset = 0;
        self.window.reset(self.range);
        self.publish_position();
        if let Some((_, generation)) = seek {
            self.shared.applied.store(generation, Ordering::Release);
        }
    }
}

impl<W: SampleWindow> Sound for StreamSound<W> {
    fn on_start_processing(&mut self) {
        if self.finished() {
            return;
        }
        if let Some(command) = self.commands.volume.read() {
            set_parameter(&mut self.volume, command.target, command.tween);
        }
        if let Some(command) = self.commands.pitch.read() {
            set_parameter(&mut self.pitch, command.target, command.tween);
        }
        if let Some(paused) = self.commands.pause.read() {
            self.pause(paused);
        }
        if let Some(tween) = self.commands.stop.read() {
            self.stop(tween);
        }
        if !self.finished() {
            self.seek_or_set_looping();
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, info: &Info) {
        out.fill(Frame::ZERO);
        if matches!(self.phase, Phase::Paused | Phase::Ended(_)) {
            return;
        }
        for frame in out {
            match self.window.sample(self.offset, self.fraction as f32) {
                Ok(Some(sample)) => {
                    *frame = sample * self.gain();
                    self.fraction += dt * self.rate * self.pitch.value().0;
                    let whole_frames = self.fraction as u64;
                    self.offset += whole_frames;
                    self.fraction -= whole_frames as f64;
                }
                Ok(None) => (),
                Err(DecodeFailure::Staged) => {
                    self.set_phase(Phase::Ended(PlaybackState::Failed));
                    break;
                }
            }
            self.volume.update(dt, info);
            self.pitch.update(dt, info);
            let fade_finished = self.fade.update(dt, info);
            let exhausted = self.range.exhausted(self.offset);
            if exhausted || (self.phase == Phase::Stopping && fade_finished) {
                let result = if self.phase == Phase::Stopping {
                    PlaybackState::Stopped
                } else {
                    PlaybackState::Finished
                };
                self.set_phase(Phase::Ended(result));
                break;
            }
        }
        self.publish_position();
    }

    fn finished(&self) -> bool {
        matches!(self.phase, Phase::Ended(_))
    }
}

impl<W: SampleWindow> Drop for StreamSound<W> {
    fn drop(&mut self) {
        if !matches!(self.phase, Phase::Ended(_)) {
            self.set_phase(Phase::Ended(PlaybackState::Stopped));
        }
    }
}

#[test]
fn full_error_ring_preserves_the_first_failure_during_panic_recovery() {
    let (tx, mut rx) = rtrb::RingBuffer::new(1);
    let mut errors = DecodeErrors(tx);
    errors.stage(AudioStreamError::SourceChanged);
    errors.stage(AudioStreamError::DecoderPanicked);
    assert!(matches!(rx.pop(), Ok(AudioStreamError::SourceChanged)));
}
