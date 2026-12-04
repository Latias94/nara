use std::{
    fmt,
    io::{self, Cursor},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use kira::{Decibels, PlaySoundError, Tween, sound::PlaybackState as KiraPlaybackState};
#[cfg(not(target_arch = "wasm32"))]
use kira::{
    Easing,
    sound::{
        PlaybackPosition, Region,
        streaming::{StreamingSoundData, StreamingSoundHandle, StreamingSoundSettings},
    },
};
#[cfg(not(target_family = "wasm"))]
use std::{fs::File, path::Path};
use symphonia::core::io::MediaSource;

use crate::{
    AudioBusId, AudioCodec, AudioError, AudioMixer, PlaybackState,
    clip::{NAUD_HEADER_BYTES, parse_cooked_header},
    mixer::{RoutedVoice, decibels, tween, validate_volume},
};

use self::decode::{StreamDecoder, StreamInfo};

#[cfg(any(target_arch = "wasm32", test))]
mod cooperative;
mod decode;
#[cfg(target_arch = "wasm32")]
use cooperative::{StreamSoundData, StreamSoundHandle};
#[cfg(not(target_arch = "wasm32"))]
type StreamSoundHandle = StreamingSoundHandle<AudioStreamError>;

/// The codec of a seekable Ogg audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioStreamFormat {
    Vorbis,
    Opus,
}

/// A reusable source of mono or stereo Ogg Vorbis or native Ogg Opus audio.
///
/// Opus uses channel mapping family 0.
/// Each playback holds a bounded PCM window. Native files read encoded data on demand. Browsers
/// decode from shared encoded bytes on the mixer thread and retain two adjacent PCM packets for
/// interpolation and short loops, without requiring a worker or shared memory.
#[derive(Clone)]
pub struct AudioStream {
    source: StreamSource,
    info: StreamInfo,
}

impl AudioStream {
    /// Opens a seekable Ogg file and reads its metadata. Playback reopens the file.
    #[cfg(not(target_family = "wasm"))]
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::File(std::path::absolute(path)?.into()))
    }

    /// Reads metadata from encoded bytes shared by all playbacks of this stream.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::Bytes(EncodedBytes {
            bytes: bytes.into(),
            offset: 0,
        }))
    }

    /// Opens a cooked NAUD Vorbis product without materializing PCM or copying its payload.
    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AudioStreamError> {
        let bytes = bytes.into();
        let (header, _) = parse_cooked_header(&bytes)
            .map_err(|error| AudioStreamError::Decode(error.to_string()))?;
        if header.codec != AudioCodec::OggVorbis {
            return Err(AudioStreamError::Decode("expected cooked Vorbis".into()));
        }
        let stream = Self::new(StreamSource::Bytes(EncodedBytes {
            bytes,
            offset: NAUD_HEADER_BYTES,
        }))?;
        if stream.info.format != AudioStreamFormat::Vorbis
            || stream.info.sample_rate != header.sample_rate
            || stream.info.channels != usize::from(header.channels)
            || stream.info.frames as u64 != header.frame_count
        {
            return Err(AudioStreamError::Decode(
                "NAUD metadata does not match the stream".into(),
            ));
        }
        Ok(stream)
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
    #[cfg(not(target_family = "wasm"))]
    File(Arc<Path>),
    Bytes(EncodedBytes),
}

#[derive(Clone)]
struct EncodedBytes {
    bytes: Arc<[u8]>,
    offset: usize,
}

impl AsRef<[u8]> for EncodedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[self.offset..]
    }
}

impl StreamSource {
    fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            #[cfg(not(target_family = "wasm"))]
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
    fn resolve(self, info: StreamInfo) -> Result<StreamSettings, AudioError> {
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
            Some(from..to)
        } else {
            None
        };
        Ok(StreamSettings {
            volume: decibels(self.volume),
            start,
            loop_region,
            fade_in: Duration::ZERO,
        })
    }
}

struct StreamSettings {
    volume: Decibels,
    start: usize,
    loop_region: Option<Range<usize>>,
    fade_in: Duration,
}

#[cfg(not(target_arch = "wasm32"))]
impl StreamSettings {
    fn into_kira(self) -> StreamingSoundSettings {
        StreamingSoundSettings::new()
            .volume(self.volume)
            .start_position(PlaybackPosition::Samples(self.start))
            .loop_region(self.loop_region.map(|region| {
                Region::from(
                    PlaybackPosition::Samples(region.start)..PlaybackPosition::Samples(region.end),
                )
            }))
            .fade_in_tween((!self.fade_in.is_zero()).then(|| Tween {
                easing: Easing::OutPowi(4),
                ..tween(self.fade_in)
            }))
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
    voice: RoutedVoice<StreamSoundHandle>,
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

    /// Takes a decoding error reported by the stream.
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
        settings.fade_in = duration;
        let incoming = self.start_stream(stream, &AudioBusId::BGM, settings)?;
        if let Some(mut outgoing) = self.bgm.replace(incoming) {
            outgoing.stop_with(Tween {
                easing: kira::Easing::InPowi(4),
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
        settings: StreamSettings,
    ) -> Result<StreamPlayback, AudioError> {
        let bus = self.sound_bus(id)?;
        let decoder = StreamDecoder::open(stream.source.open().map_err(AudioStreamError::from)?)?;
        if decoder.info() != stream.info {
            return Err(AudioStreamError::SourceChanged.into());
        }
        let decode_failed = decoder.failure_flag();
        #[cfg(not(target_arch = "wasm32"))]
        let data = StreamingSoundData::from_decoder(decoder).with_settings(settings.into_kira());
        #[cfg(target_arch = "wasm32")]
        let data = StreamSoundData { decoder, settings };
        let voice = bus.play(data).map_err(|error| match error {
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

#[cfg(test)]
pub(crate) mod test_ogg {
    use symphonia::core::{checksum::Crc32, io::Monitor};

    pub(crate) fn fixture() -> Vec<u8> {
        include_str!("../tests/fixtures/long-tone.ogg.hex")
            .split_whitespace()
            .flat_map(|line| {
                (0..line.len())
                    .step_by(2)
                    .map(move |index| u8::from_str_radix(&line[index..index + 2], 16).unwrap())
            })
            .collect()
    }

    pub(crate) fn pages(mut bytes: &[u8]) -> Vec<&[u8]> {
        let mut pages = Vec::new();
        while !bytes.is_empty() {
            let body = 27 + usize::from(bytes[26]);
            let length = body
                + bytes[27..body]
                    .iter()
                    .map(|&lace| usize::from(lace))
                    .sum::<usize>();
            let (page, rest) = bytes.split_at(length);
            pages.push(page);
            bytes = rest;
        }
        pages
    }

    pub(crate) fn update_crc(page: &mut [u8]) {
        page[22..26].fill(0);
        let mut checksum = Crc32::new(0);
        checksum.process_buf_bytes(page);
        page[22..26].copy_from_slice(&checksum.crc().to_le_bytes());
    }
}
