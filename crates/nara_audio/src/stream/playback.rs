//! Stream transport controls and admission of prepared decoder windows.
#[cfg(not(target_arch = "wasm32"))]
use super::native;
use super::{
    AudioStream, AudioStreamError, PcmPump, StreamDecoder, StreamInfo, cooperative, open_decoder,
    transport::{self, StreamSoundHandle},
};
use crate::{
    AudioBusId, AudioError, AudioMixer, AudioOutput, PlaybackState,
    mixer::{RoutedVoice, VoiceError, decibels, tween, validate_pitch, validate_volume},
};
use kira::{
    PlaybackRate, Tween,
    sound::{Sound, SoundData},
};
use std::{ops::Range, time::Duration};

/// Playback settings for a stream. Default playback runs once from the beginning at unity gain.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioStreamSettings {
    /// Linear gain in `0.0..=2.0`.
    pub volume: f32,
    /// Initial playback position. The part before the loop start plays as an intro.
    pub start_position: Duration,
    /// Optional half-open loop region. The initial position must be before its end. Positions
    /// are rounded to the nearest source frame before validation.
    pub loop_region: Option<Range<Duration>>,
    /// Repeats the entire stream when no explicit loop region is set.
    pub loop_full_track: bool,
}

impl Default for AudioStreamSettings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            start_position: Duration::ZERO,
            loop_region: None,
            loop_full_track: false,
        }
    }
}

impl AudioStreamSettings {
    /// Replaces any explicit loop region with a loop from the first to the last source frame.
    #[must_use]
    pub const fn with_full_loop(mut self) -> Self {
        self.loop_region = None;
        self.loop_full_track = true;
        self
    }

    pub(super) fn resolve(self, info: StreamInfo) -> Result<StreamSettings, AudioError> {
        validate_volume(self.volume)?;
        let frame = |time| usize::try_from(source_frame(time, info.sample_rate)).ok();
        let start = frame(self.start_position)
            .filter(|&frame| frame < info.frames)
            .ok_or(AudioStreamError::InvalidStart)?;
        let loop_region = if let Some(region) = self.loop_region {
            let from = frame(region.start).ok_or(AudioStreamError::InvalidLoop)?;
            let to = frame(region.end).ok_or(AudioStreamError::InvalidLoop)?;
            if from >= to || start >= to || to > info.frames {
                return Err(AudioStreamError::InvalidLoop.into());
            }
            Some(from..to)
        } else {
            self.loop_full_track.then_some(0..info.frames)
        };
        Ok(StreamSettings {
            volume: self.volume,
            pitch: 1.0,
            paused: false,
            start,
            loop_region,
            fade_in: Duration::ZERO,
        })
    }
}

fn source_frame(position: Duration, sample_rate: u32) -> u128 {
    let nanos_per_second = 1_000_000_000;
    (position.as_nanos() * u128::from(sample_rate) + nanos_per_second / 2) / nanos_per_second
}

/// Additional controls applied before a stream renders its first sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioStreamOptions {
    /// Playback rate and pitch multiplier in `0.25..=4.0`.
    pub pitch: f32,
    /// Hold the stream at the initial position until resumed.
    pub paused: bool,
}

impl Default for AudioStreamOptions {
    fn default() -> Self {
        Self {
            pitch: 1.0,
            paused: false,
        }
    }
}

#[derive(Clone)]
pub(super) struct StreamSettings {
    pub(super) volume: f32,
    pub(super) pitch: f32,
    pub(super) paused: bool,
    pub(super) start: usize,
    pub(super) loop_region: Option<Range<usize>>,
    pub(super) fade_in: Duration,
}

impl StreamSettings {
    pub(super) fn with_options(mut self, options: AudioStreamOptions) -> Result<Self, AudioError> {
        validate_pitch(options.pitch)?;
        self.pitch = options.pitch;
        self.paused = options.paused;
        Ok(self)
    }
}

/// Owns playback of a stream. Dropping the handle stops it unless a stop fade is already pending.
pub struct StreamPlayback {
    pub(super) voice: RoutedVoice<StreamSoundHandle>,
    sample_rate: u32,
    pub(super) frames: usize,
    pub(super) loop_region: Option<Range<usize>>,
    volume: f32,
    pitch: f32,
    paused: bool,
    pub(super) stopping: bool,
}

impl StreamPlayback {
    /// Returns the local transport state combined with the bus and mixer pause gates.
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if self.voice.was_stolen() || (self.stopping && !self.voice.current()) {
            return PlaybackState::Stopped;
        }
        match self.voice.handle.state() {
            PlaybackState::Playing | PlaybackState::Paused => {
                if self.paused || self.voice.is_paused() {
                    PlaybackState::Paused
                } else {
                    PlaybackState::Playing
                }
            }
            ended => ended,
        }
    }

    /// Returns the requested local pause. [`Self::state`] includes mixer and bus pauses.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns the target linear gain.
    #[must_use]
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Returns the target playback rate and pitch multiplier.
    #[must_use]
    pub fn pitch(&self) -> f32 {
        self.pitch
    }

    /// Returns the last published source position, which wraps to the loop start on each repeat.
    #[must_use]
    pub fn position(&self) -> Duration {
        Duration::from_secs_f64(self.voice.handle.position())
    }

    /// Holds the source position at the next rendering boundary.
    pub fn pause(&mut self) {
        self.set_paused(true);
    }

    /// Releases the local pause at the next rendering boundary.
    pub fn resume(&mut self) {
        self.set_paused(false);
    }

    pub(super) fn set_paused(&mut self, paused: bool) {
        if !self.stopping && self.paused != paused {
            self.paused = paused;
            self.voice.handle.set_paused(paused);
        }
    }

    /// Tweens to a linear gain in `0.0..=2.0` while the voice is advancing.
    /// A zero duration applies at the next rendering boundary.
    pub fn set_volume(&mut self, volume: f32, duration: Duration) -> Result<(), AudioError> {
        validate_volume(volume)?;
        self.volume = volume;
        self.voice
            .handle
            .set_volume(decibels(volume), tween(duration));
        Ok(())
    }

    /// Tweens to a playback rate and pitch multiplier in `0.25..=4.0` while advancing.
    /// A zero duration applies at the next rendering boundary.
    pub fn set_pitch(&mut self, pitch: f32, duration: Duration) -> Result<(), AudioError> {
        validate_pitch(pitch)?;
        self.pitch = pitch;
        self.voice
            .handle
            .set_pitch(PlaybackRate(f64::from(pitch)), tween(duration));
        Ok(())
    }

    /// Seeks a live voice to an absolute source position, rounded to the nearest frame.
    /// Seeks within the intro play it again. Seeks at or beyond a loop end wrap into that loop.
    /// A non-looping stream requires a position before the end. The renderer applies the most
    /// recent seek at its next processing boundary, including while paused.
    pub fn seek(&mut self, position: Duration) -> Result<(), AudioStreamError> {
        let requested = source_frame(position, self.sample_rate);
        let frame = if let Some(region) = self
            .loop_region
            .as_ref()
            .filter(|region| requested >= region.end as u128)
        {
            region.start + ((requested - region.end as u128) % region.len() as u128) as usize
        } else {
            usize::try_from(requested)
                .ok()
                .filter(|&frame| frame < self.frames)
                .ok_or(AudioStreamError::InvalidSeek)?
        };
        if !self.stopping && self.voice.current() {
            self.voice.handle.seek_to(frame);
        }
        Ok(())
    }

    /// Stops playback. A nonzero fade follows the bus playback clock.
    pub fn stop(&mut self, duration: Duration) {
        self.stop_with(tween(duration));
    }

    /// Takes a decoding error reported by the stream.
    pub fn take_error(&mut self) -> Option<AudioStreamError> {
        self.voice.handle.pop_error()
    }

    pub(super) fn stop_with(&mut self, fade: Tween) {
        self.stopping = true;
        if self.voice.current() {
            self.voice.handle.stop(fade);
            if fade.duration.is_zero() {
                self.voice.release();
            }
        }
    }
}

impl Drop for StreamPlayback {
    fn drop(&mut self) {
        if !self.stopping {
            if matches!(
                self.voice.handle.state(),
                PlaybackState::Playing | PlaybackState::Paused
            ) {
                self.stop(Duration::ZERO);
            }
            self.voice.release();
        }
    }
}

impl AudioMixer {
    /// Starts a stream on a child bus using a bounded decode buffer.
    pub fn play_stream(
        &mut self,
        stream: &AudioStream,
        bus: &AudioBusId,
        settings: AudioStreamSettings,
    ) -> Result<StreamPlayback, AudioError> {
        self.play_stream_with_options(stream, bus, settings, AudioStreamOptions::default())
    }

    /// Starts a stream with checked initial pitch and pause controls.
    pub fn play_stream_with_options(
        &mut self,
        stream: &AudioStream,
        bus: &AudioBusId,
        settings: AudioStreamSettings,
        options: AudioStreamOptions,
    ) -> Result<StreamPlayback, AudioError> {
        let settings = settings
            .resolve(stream.info)
            .and_then(|s| s.with_options(options))
            .inspect_err(|_| {
                self.rejected(bus, crate::VoiceDecisionReason::InvalidStreamSettings)
            })?;
        if self.backend.waiting() {
            self.rejected(bus, crate::VoiceDecisionReason::PendingGesture);
            return Err(AudioError::PendingGesture);
        }
        let output = (self.backend.stream_output(), self.pump.clone());
        let gain = settings.volume * self.voice_route(bus).map_or(0., |(_, g)| g);
        let route = self.sound_bus(bus)?;
        start_stream(
            StreamInput::Open(stream.clone()),
            bus,
            settings,
            output,
            |data| route.play_stream(data, gain),
        )
    }
}
impl StreamInput {
    pub(super) fn ready(&mut self) -> Result<bool, AudioStreamError> {
        match self {
            Self::Open(_) => Ok(true),
            Self::Ready(_, _, handle) => handle.ready(),
        }
    }
}
pub(super) enum StreamInput {
    Open(AudioStream),
    Ready(StreamInfo, Box<dyn Sound>, StreamSoundHandle),
}
pub(super) enum StreamSoundData {
    Prepared(Box<dyn Sound>, StreamSoundHandle),
    Open(AudioStream, StreamSettings, (AudioOutput, PcmPump)),
    Cooperative(transport::StreamSoundData<cooperative::CooperativeWindow>),
    #[cfg(not(target_arch = "wasm32"))]
    Native(transport::StreamSoundData<native::NativeWindow>),
}

impl StreamSoundData {
    pub(super) fn new(
        decoder: StreamDecoder,
        settings: StreamSettings,
        (output, pump): (AudioOutput, PcmPump),
    ) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if output == AudioOutput::Device {
            return Self::Native(
                transport::StreamSoundData::new(decoder, settings).with_pump(pump),
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = output;
        Self::Cooperative(transport::StreamSoundData::new(decoder, settings).with_pump(pump))
    }
}

impl SoundData for StreamSoundData {
    type Error = AudioStreamError;
    type Handle = StreamSoundHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        match self {
            Self::Prepared(sound, handle) => Ok((sound, handle)),
            Self::Open(stream, settings, output) => {
                let (sound, mut handle) =
                    Self::new(open_decoder(&stream)?, settings, output).into_sound()?;
                if !handle.ready()? {
                    return Err(AudioStreamError::DecodeYield);
                }
                Ok((sound, handle))
            }
            Self::Cooperative(data) => data.into_sound(),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Native(data) => data.into_sound(),
        }
    }
}

pub(super) fn start_stream(
    input: StreamInput,
    id: &AudioBusId,
    settings: StreamSettings,
    output: (AudioOutput, PcmPump),
    play: impl FnOnce(
        StreamSoundData,
    ) -> Result<RoutedVoice<StreamSoundHandle>, VoiceError<AudioStreamError>>,
) -> Result<StreamPlayback, AudioError> {
    let info = match &input {
        StreamInput::Ready(info, ..) => *info,
        StreamInput::Open(stream) => stream.info,
    };
    let loop_region = settings.loop_region.clone();
    let (volume, pitch, paused) = (settings.volume, settings.pitch, settings.paused);
    let voice = play(match input {
        StreamInput::Ready(_, sound, handle) => StreamSoundData::Prepared(sound, handle),
        StreamInput::Open(stream) => StreamSoundData::Open(stream, settings, output),
    })
    .map_err(|error| match error {
        VoiceError::Output(error) => error,
        VoiceError::SoundLimitReached => AudioError::SoundCapacity(id.clone()),
        VoiceError::IntoSoundError(error) => error.into(),
    })?;
    voice.track_decoder(voice.handle.lease.clone());
    Ok(StreamPlayback {
        voice,
        sample_rate: info.sample_rate,
        frames: info.frames,
        loop_region,
        volume,
        pitch,
        paused,
        stopping: false,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn renderer_audits_native_cooperative_starvation_and_recovery() {
    use crate::{
        backend::OutputBackend,
        realtime::AudioRenderEffect,
        test_allocations::{CallbackCounts, measure_callback},
    };
    use kira::track::MainTrackBuilder;
    for output in [AudioOutput::Mock, AudioOutput::Device] {
        let mut main = MainTrackBuilder::new();
        let mut control = AudioRenderEffect::install(&mut main);
        let mut backend = OutputBackend::mock(main, 0);
        let stream = AudioStream::from_bytes(super::test_ogg::fixture()).unwrap();
        let pump = PcmPump::default();
        let settings = AudioStreamSettings {
            start_position: Duration::from_millis(2100),
            ..Default::default()
        }
        .resolve(stream.info)
        .unwrap();
        let (sound, handle) = StreamSoundData::new(
            open_decoder(&stream).unwrap(),
            settings,
            (output, pump.clone()),
        )
        .into_sound()
        .unwrap();
        control.test_sound(sound).unwrap();
        let renderer = backend.mock_renderer();
        let mut out = [0.; 256];
        let mut cycle = || {
            let counts = measure_callback(|| {
                renderer.on_start_processing();
                renderer.process(&mut out, 2);
                renderer.on_start_processing();
            });
            assert_eq!(counts, CallbackCounts::default());
            out.iter().any(|sample| sample.abs() > 1e-5)
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cycle() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        if output == AudioOutput::Mock {
            for _ in 0..256 {
                cycle();
            }
            let stalled = handle.position();
            assert!(!cycle());
            assert_eq!(handle.position(), stalled);
            pump.fill();
            assert!(cycle());
            assert!(handle.position() > stalled);
        }
    }
}
