use std::{
    fmt,
    fs::File,
    io::{self, Cursor},
    ops::Range,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kira::{
    Easing, PlaySoundError, Tween,
    sound::{
        PlaybackPosition, PlaybackState as KiraPlaybackState, Region,
        streaming::{StreamingSoundData, StreamingSoundHandle, StreamingSoundSettings},
    },
};
use symphonia::core::io::MediaSource;

use crate::{
    AudioBusId, AudioError, AudioMixer, PlaybackState,
    mixer::{RoutedVoice, decibels, tween, validate_volume},
};

use self::decode::{StreamDecoder, StreamInfo};

mod decode;

/// The codec of a seekable Ogg audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioStreamFormat {
    Vorbis,
    Opus,
}

/// A reusable source of mono or stereo Ogg Vorbis or Opus audio.
///
/// Opus uses channel mapping family 0.
/// Each playback owns its decoder. Only the current decode packet and a bounded playback buffer
/// hold decoded samples. File sources read encoded data on demand.
#[derive(Clone)]
pub struct AudioStream {
    source: StreamSource,
    info: StreamInfo,
}

impl AudioStream {
    /// Opens a seekable Ogg file and reads its metadata. Playback reopens the file.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::File(std::path::absolute(path)?.into()))
    }

    /// Reads metadata from encoded bytes shared by all playbacks of this stream.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::Bytes(bytes.into()))
    }

    fn new(source: StreamSource) -> Result<Self, AudioStreamError> {
        let info = StreamDecoder::open(source.open()?)?.info();
        Ok(Self { source, info })
    }

    #[must_use]
    pub fn format(&self) -> AudioStreamFormat {
        self.info.format
    }

    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.info.sample_rate
    }

    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.info.frames as f64 / f64::from(self.info.sample_rate))
    }
}

impl fmt::Debug for AudioStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioStream")
            .field("format", &self.format())
            .field("sample_rate", &self.sample_rate())
            .field("duration", &self.duration())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
enum StreamSource {
    File(Arc<Path>),
    Bytes(Arc<[u8]>),
}

impl StreamSource {
    fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            Self::File(path) => Ok(Box::new(File::open(path)?)),
            Self::Bytes(bytes) => Ok(Box::new(Cursor::new(bytes.clone()))),
        }
    }
}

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
}

impl Default for AudioStreamSettings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            start_position: Duration::ZERO,
            loop_region: None,
        }
    }
}

impl AudioStreamSettings {
    fn resolve(self, info: StreamInfo) -> Result<StreamingSoundSettings, AudioError> {
        validate_volume(self.volume)?;
        let source_frame = |time: Duration| {
            let nanos_per_second = 1_000_000_000;
            usize::try_from(
                (time.as_nanos() * u128::from(info.sample_rate) + nanos_per_second / 2)
                    / nanos_per_second,
            )
        };
        let start = source_frame(self.start_position)
            .ok()
            .filter(|&frame| frame < info.frames)
            .ok_or(AudioStreamError::InvalidStart)?;
        let loop_region = if let Some(region) = self.loop_region {
            let from = source_frame(region.start).map_err(|_| AudioStreamError::InvalidLoop)?;
            let to = source_frame(region.end).map_err(|_| AudioStreamError::InvalidLoop)?;
            if from >= to || start >= to || to > info.frames {
                return Err(AudioStreamError::InvalidLoop.into());
            }
            Some(Region::from(
                PlaybackPosition::Samples(from)..PlaybackPosition::Samples(to),
            ))
        } else {
            None
        };
        Ok(StreamingSoundSettings::new()
            .volume(decibels(self.volume))
            .start_position(PlaybackPosition::Samples(start))
            .loop_region(loop_region))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioStreamError {
    #[error("could not read audio stream ({0})")]
    Io(#[from] io::Error),
    #[error("could not decode audio stream ({0})")]
    Decode(String),
    #[error("audio stream metadata changed since opening")]
    SourceChanged,
    #[error("stream start must be before the end of the audio")]
    InvalidStart,
    #[error(
        "stream loop must contain at least one source frame, fit the audio, and end after the initial position"
    )]
    InvalidLoop,
}

/// Owns playback of a stream. Dropping the handle stops it unless a stop fade is already pending.
pub struct StreamPlayback {
    voice: RoutedVoice<StreamingSoundHandle<AudioStreamError>>,
    decode_failed: Arc<AtomicBool>,
    stopped: bool,
}

impl StreamPlayback {
    #[must_use]
    pub fn state(&self) -> PlaybackState {
        if self.decode_failed.load(Ordering::Relaxed) {
            return PlaybackState::Failed;
        }
        match self.voice.handle.state() {
            KiraPlaybackState::Stopped if self.stopped => PlaybackState::Stopped,
            KiraPlaybackState::Stopped => PlaybackState::Finished,
            _ if self.voice.is_paused() => PlaybackState::Paused,
            _ => PlaybackState::Playing,
        }
    }

    /// Returns the last published source position, which wraps to the loop start on each repeat.
    #[must_use]
    pub fn position(&self) -> Duration {
        Duration::from_secs_f64(self.voice.handle.position())
    }

    /// Stops playback. A nonzero fade follows the bus playback clock.
    pub fn stop(&mut self, duration: Duration) {
        self.stop_with(tween(duration));
    }

    /// Takes a decoding error reported by the playback worker.
    pub fn take_error(&mut self) -> Option<AudioStreamError> {
        self.voice.handle.pop_error()
    }

    fn stop_with(&mut self, fade: Tween) {
        self.stopped = true;
        self.voice.handle.stop(fade);
    }
}

impl Drop for StreamPlayback {
    fn drop(&mut self) {
        if !self.stopped && self.voice.handle.state() != KiraPlaybackState::Stopped {
            self.stop(Duration::ZERO);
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
        self.start_stream(stream, bus, settings.resolve(stream.info)?)
    }

    /// Starts a mixer-owned stream on the BGM bus and fades out the previous mixer-owned stream.
    /// A zero duration switches immediately. A failure to start leaves the current music playing.
    pub fn crossfade_bgm(
        &mut self,
        stream: &AudioStream,
        settings: AudioStreamSettings,
        duration: Duration,
    ) -> Result<(), AudioError> {
        let mut settings = settings.resolve(stream.info)?;
        if !duration.is_zero() {
            // Kira tweens are in decibels. These curves keep both voices audible at the midpoint.
            settings = settings.fade_in_tween(Tween {
                easing: Easing::OutPowi(4),
                ..tween(duration)
            });
        }
        let incoming = self.start_stream(stream, &AudioBusId::BGM, settings)?;
        if let Some(mut outgoing) = self.bgm.replace(incoming) {
            outgoing.stop_with(Tween {
                easing: Easing::InPowi(4),
                ..tween(duration)
            });
        }
        Ok(())
    }

    /// Returns the most recent stream started by [`Self::crossfade_bgm`].
    #[must_use]
    pub fn bgm_playback(&self) -> Option<&StreamPlayback> {
        self.bgm.as_ref()
    }

    pub fn bgm_playback_mut(&mut self) -> Option<&mut StreamPlayback> {
        self.bgm.as_mut()
    }

    fn start_stream(
        &mut self,
        stream: &AudioStream,
        id: &AudioBusId,
        settings: StreamingSoundSettings,
    ) -> Result<StreamPlayback, AudioError> {
        let bus = self.sound_bus(id)?;
        let decoder = StreamDecoder::open(stream.source.open().map_err(AudioStreamError::from)?)?;
        if decoder.info() != stream.info {
            return Err(AudioStreamError::SourceChanged.into());
        }
        let decode_failed = decoder.failure_flag();
        let voice = bus
            .play(StreamingSoundData::from_decoder(decoder).with_settings(settings))
            .map_err(|error| match error {
                PlaySoundError::SoundLimitReached => AudioError::SoundCapacity(id.clone()),
                PlaySoundError::IntoSoundError(error) => error.into(),
            })?;
        Ok(StreamPlayback {
            voice,
            decode_failed,
            stopped: false,
        })
    }
}
