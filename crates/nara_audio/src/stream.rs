use std::{
    fmt,
    io::{self, Cursor, Read, Seek},
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::mixer::VoiceError;
use kira::{
    PlaybackRate, Tween,
    sound::{Sound, SoundData},
};
use nara_asset::{
    AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
};
use nara_core::{ReopenableBytes, SeekableRead, SubRangeReopenable};
#[cfg(not(target_family = "wasm"))]
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use symphonia::core::io::MediaSource;

use crate::{
    AudioBusId, AudioCodec, AudioError, AudioMixer, AudioOutput, PlaybackState,
    clip::{NAUD_HEADER_BYTES, parse_cooked_header},
    mixer::{RoutedVoice, decibels, tween, validate_pitch, validate_volume},
};

use self::decode::{StreamDecoder, StreamInfo};
use self::transport::StreamSoundHandle;

pub(crate) struct MusicDecoder(MusicSource);
enum MusicSource {
    Cooperative(Box<cooperative::DecodedWindow>),
    #[cfg(not(target_arch = "wasm32"))]
    Worker(Box<native::MusicWorker>),
}
impl MusicDecoder {
    pub(crate) fn open(
        stream: &AudioStream,
        start: usize,
        end: usize,
        mixer: &AudioMixer,
        lease: &Arc<()>,
    ) -> Result<Self, AudioError> {
        if start >= end || end > stream.info.frames {
            return Err(AudioStreamError::SourceChanged.into());
        }
        let range = transport::ReadRange {
            start,
            end,
            loop_start: Some(start),
        };
        #[cfg(not(target_arch = "wasm32"))]
        if mixer.backend.stream_output() == AudioOutput::Device
            || matches!(&*stream.source, StreamSource::File(_))
        {
            return Ok(Self(MusicSource::Worker(Box::new(
                native::MusicWorker::open(stream.clone(), range, &mixer.pump, lease.clone())?,
            ))));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (mixer, lease);
        Ok(Self(MusicSource::Cooperative(Box::new(
            cooperative::DecodedWindow::deferred(open_decoder(stream)?, range),
        ))))
    }
    pub(crate) fn begin_tick(&mut self, phase: u64) {
        match &mut self.0 {
            MusicSource::Cooperative(w) => w.begin_tick(phase),
            #[cfg(not(target_arch = "wasm32"))]
            MusicSource::Worker(w) => w.request(phase),
        }
    }
    pub(crate) fn frame(&mut self, phase: u64) -> Result<Option<kira::Frame>, AudioStreamError> {
        match &mut self.0 {
            MusicSource::Cooperative(w) => w.frame(phase),
            #[cfg(not(target_arch = "wasm32"))]
            MusicSource::Worker(w) => w.frame(phase),
        }
    }
}
impl AudioStream {
    pub fn frame_count(&self) -> usize {
        self.info.frames
    }
}
mod cooperative;
pub(crate) use cooperative::PcmPump;
pub(crate) use decode::Work as DecodeBudget;
mod decode;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod player;
mod transport;

pub use player::{AudioStreamPlayback, AudioStreamPlayer};
pub(crate) use player::{sync_stream_clocks, update_gameplay_streams, update_realtime_streams};

/// The codec of a seekable Ogg audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioStreamFormat {
    Vorbis,
    Opus,
}

/// A reusable source of mono or stereo Ogg Vorbis or Ogg Opus audio.
///
/// Opus uses channel mapping family 0.
/// Each playback holds a bounded PCM window. Native device playback prefetches on a decoder
/// thread. Native playback has a process-wide decoder budget that includes retiring workers.
/// Browsers and mock output prepare PCM before mixing and retain two adjacent PCM packets
/// for interpolation and short loops.
#[derive(Clone)]
pub struct AudioStream {
    source: Arc<StreamSource>,
    info: StreamInfo,
}

impl AudioStream {
    /// Opens a seekable Ogg file and reads its metadata. Playback reopens the file.
    #[cfg(not(target_family = "wasm"))]
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::File(std::path::absolute(path)?))
    }

    /// Reads metadata from encoded bytes shared by all playbacks of this stream.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::Bytes(EncodedBytes {
            bytes: bytes.into(),
            offset: 0,
        }))
    }

    /// Opens a cooked NAUD Vorbis or Opus product without materializing PCM or copying its payload.
    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AudioStreamError> {
        let bytes = bytes.into();
        let (header, _) = parse_cooked_header(&bytes)
            .map_err(|error| AudioStreamError::Decode(error.to_string()))?;
        let expected_format = match header.codec {
            AudioCodec::OggVorbis => AudioStreamFormat::Vorbis,
            AudioCodec::Opus => AudioStreamFormat::Opus,
            AudioCodec::PcmWav => {
                return Err(AudioStreamError::Decode(
                    "expected cooked Vorbis or Opus".into(),
                ));
            }
        };
        let stream = Self::new(StreamSource::Bytes(EncodedBytes {
            bytes,
            offset: NAUD_HEADER_BYTES,
        }))?;
        if stream.info.format != expected_format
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

    /// Opens a raw seekable Ogg Vorbis or Opus stream from a reopenable byte source.
    pub fn from_reopenable(reopenable: Arc<dyn ReopenableBytes>) -> Result<Self, AudioStreamError> {
        Self::new(StreamSource::AssetSlice(reopenable))
    }

    /// Opens a cooked NAUD v1 Vorbis or Opus product directly from a reopenable byte slice without
    /// reading the full payload into memory.
    ///
    /// Reads only the 24-byte `NAUD v1` header, wraps `[24..byte_len)` in a bounded
    /// [`SubRangeReopenable`] with logical zero at byte `24`, and validates real Symphonia codec,
    /// sample rate, channel count, and playable frame count (honoring Opus pre-skip).
    pub fn from_reopenable_naud(
        reopenable: Arc<dyn ReopenableBytes>,
    ) -> Result<Self, AudioStreamError> {
        let total_len = reopenable.byte_len();
        if total_len < NAUD_HEADER_BYTES as u64 {
            return Err(AudioStreamError::Decode(
                "invalid cooked audio clip (truncated header)".into(),
            ));
        }
        let mut header_bytes = [0u8; NAUD_HEADER_BYTES];
        {
            let mut reader = reopenable.open_reader()?;
            reader.read_exact(&mut header_bytes)?;
        }
        let (header, _) = parse_cooked_header(&header_bytes)
            .map_err(|error| AudioStreamError::Decode(error.to_string()))?;
        let expected_format = match header.codec {
            AudioCodec::OggVorbis => AudioStreamFormat::Vorbis,
            AudioCodec::Opus => AudioStreamFormat::Opus,
            AudioCodec::PcmWav => {
                return Err(AudioStreamError::Decode(
                    "expected cooked Vorbis or Opus".into(),
                ));
            }
        };
        let payload_len = total_len - NAUD_HEADER_BYTES as u64;
        let payload_slice: Arc<dyn ReopenableBytes> = Arc::new(SubRangeReopenable::new(
            reopenable,
            NAUD_HEADER_BYTES as u64,
            payload_len,
        )?);
        let stream = Self::new(StreamSource::AssetSlice(payload_slice))?;
        if stream.info.format != expected_format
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

    /// Opens a Vorbis or Opus stream from a mounted [`RuntimeAssetSource`], using zero-whole-read
    /// reopenable slicing whenever the backing product is uncompressed and resident, and falling
    /// back cleanly to a full resident read only when outer-compressed or unsliced.
    pub fn from_asset_source(
        source: &RuntimeAssetSource,
        product: AssetProductRef,
    ) -> Result<Self, AudioStreamError> {
        match open_resident_stream(source, product) {
            Ok(stream) => Ok(stream),
            Err(ResidentStreamOpenError::NotResident) => {
                Err(asset_load_to_stream_error(AssetLoadError::NotResident {
                    reference: product,
                }))
            }
            Err(ResidentStreamOpenError::Load(error)) => Err(asset_load_to_stream_error(error)),
            Err(ResidentStreamOpenError::Stream(error)) => Err(error),
        }
    }

    fn new(source: StreamSource) -> Result<Self, AudioStreamError> {
        let info = StreamDecoder::open(source.open()?)?.info();
        Ok(Self {
            source: Arc::new(source),
            info,
        })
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

enum StreamSource {
    #[cfg(not(target_family = "wasm"))]
    File(PathBuf),
    Bytes(EncodedBytes),
    AssetSlice(Arc<dyn ReopenableBytes>),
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

/// Adapts one exclusively owned [`SeekableRead`] into Symphonia's `MediaSource` without `unsafe`.
/// Because `Read` and `Seek` take `&mut self`, `Mutex::get_mut` avoids all atomic lock overhead.
struct ReopenableMediaSource {
    inner: Mutex<Box<dyn SeekableRead>>,
    len: u64,
}

impl Read for ReopenableMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read(buf)
    }
}

impl Seek for ReopenableMediaSource {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .seek(pos)
    }
}

impl MediaSource for ReopenableMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl StreamSource {
    fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::File(path) => Ok(Box::new(File::open(path)?)),
            Self::Bytes(bytes) => Ok(Box::new(Cursor::new(bytes.clone()))),
            Self::AssetSlice(slice) => Ok(Box::new(ReopenableMediaSource {
                len: slice.byte_len(),
                inner: Mutex::new(slice.open_reader()?),
            })),
        }
    }
}

pub(super) enum ResidentStreamOpenError {
    NotResident,
    Load(AssetLoadError),
    Stream(AudioStreamError),
}

pub(super) fn open_resident_stream(
    source: &RuntimeAssetSource,
    product: AssetProductRef,
) -> Result<AudioStream, ResidentStreamOpenError> {
    match source.resolve_product_snapshot(product, Some(NpakEntryKind::Audio)) {
        Ok(Some(snapshot)) => {
            let slice = snapshot
                .open_slice()
                .map_err(|io_err| ResidentStreamOpenError::Stream(AudioStreamError::Io(io_err)))?;
            if let Some(reopenable) = slice {
                return match snapshot.mode() {
                    RuntimeAssetMode::Cooked => AudioStream::from_reopenable_naud(reopenable),
                    RuntimeAssetMode::Source => AudioStream::from_reopenable(reopenable),
                }
                .map_err(ResidentStreamOpenError::Stream);
            }
        }
        Ok(None) => {}
        Err(AssetLoadError::NotResident { .. }) => {
            return Err(ResidentStreamOpenError::NotResident);
        }
        Err(error) => return Err(ResidentStreamOpenError::Load(error)),
    }
    match source
        .backend()
        .read_resident(product, Some(NpakEntryKind::Audio))
    {
        Ok(payload) => match payload.mode {
            RuntimeAssetMode::Cooked => AudioStream::from_cooked(payload.bytes),
            RuntimeAssetMode::Source => AudioStream::from_bytes(payload.bytes),
        }
        .map_err(ResidentStreamOpenError::Stream),
        Err(AssetLoadError::NotResident { .. }) => Err(ResidentStreamOpenError::NotResident),
        Err(error) => Err(ResidentStreamOpenError::Load(error)),
    }
}

fn asset_load_to_stream_error(error: AssetLoadError) -> AudioStreamError {
    match error {
        AssetLoadError::Io(source)
        | AssetLoadError::Read { source, .. }
        | AssetLoadError::ReadProduct { source, .. } => AudioStreamError::Io(source),
        AssetLoadError::NotFound { reference } => AudioStreamError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("asset product '{reference}' not found"),
        )),
        AssetLoadError::NotResident { reference } => AudioStreamError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("asset product '{reference}' is not resident"),
        )),
        other => AudioStreamError::Decode(other.to_string()),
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

    fn resolve(self, info: StreamInfo) -> Result<StreamSettings, AudioError> {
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
struct StreamSettings {
    volume: f32,
    pitch: f32,
    paused: bool,
    start: usize,
    loop_region: Option<Range<usize>>,
    fade_in: Duration,
}

impl StreamSettings {
    fn with_options(mut self, options: AudioStreamOptions) -> Result<Self, AudioError> {
        validate_pitch(options.pitch)?;
        self.pitch = options.pitch;
        self.paused = options.paused;
        Ok(self)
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
    #[error("stream seek must be before the end of non-looping audio")]
    InvalidSeek,
    #[error(
        "stream loop must contain at least one source frame, fit the audio, and end after the initial position"
    )]
    InvalidLoop,
    #[error("could not start the audio stream decoder ({0})")]
    DecoderThread(#[source] io::Error),
    #[error("native audio stream decoder capacity reached ({limit})")]
    DecoderCapacity { limit: usize },
    #[error("audio stream decoder panicked")]
    DecoderPanicked,
    #[error("cooperative decoder yielded to the next service tick")]
    DecodeYield,
    #[error(transparent)]
    PrefetchFailed(Arc<AudioStreamError>),
}

impl AudioStreamError {
    pub(crate) fn rejection(&self) -> crate::VoiceDecisionReason {
        use crate::VoiceDecisionReason as R;
        match self {
            Self::PrefetchFailed(cause) => cause.rejection(),
            Self::Io(_) => R::StreamOpenFailed,
            Self::SourceChanged => R::StreamSourceChanged,
            Self::Decode(_) | Self::DecodeYield => R::StreamDecodeFailed,
            Self::DecoderCapacity { .. } | Self::DecoderThread(_) | Self::DecoderPanicked => {
                R::StreamWorkerFailed
            }
            Self::InvalidStart | Self::InvalidSeek | Self::InvalidLoop => R::InvalidStreamSettings,
        }
    }
}

/// Owns playback of a stream. Dropping the handle stops it unless a stop fade is already pending.
pub struct StreamPlayback {
    voice: RoutedVoice<StreamSoundHandle>,
    sample_rate: u32,
    frames: usize,
    loop_region: Option<Range<usize>>,
    volume: f32,
    pitch: f32,
    paused: bool,
    stopping: bool,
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

    fn set_paused(&mut self, paused: bool) {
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

    fn stop_with(&mut self, fade: Tween) {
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

    /// Starts a mixer-owned stream on the BGM bus and fades out the previous mixer-owned stream.
    /// A zero duration switches as soon as PCM is verified. A yielded decoder
    /// resumes on the host pump and commits on the next mixer control update.
    /// A failure to start leaves the current music playing.
    pub fn crossfade_bgm(
        &mut self,
        stream: &AudioStream,
        settings: AudioStreamSettings,
        duration: Duration,
    ) -> Result<(), AudioError> {
        if self.pcm_pressure() == nara_core::MemoryPressureLevel::Critical && self.has_active_bgm()
        {
            return Err(AudioError::PrefetchCancelled);
        }
        let mut resolved = settings.clone().resolve(stream.info).inspect_err(|_| {
            self.rejected(
                &AudioBusId::BGM,
                crate::VoiceDecisionReason::InvalidStreamSettings,
            )
        })?;
        if self.backend.waiting() {
            self.queue_intent(
                self.audio_epoch(),
                crate::PendingAudioIntent {
                    key: crate::IntentKey {
                        emitter: crate::AudioSourceId(0),
                        channel: 0,
                    },
                    class: crate::IntentClass::Music,
                    at_ms: self.backend.now_ms(),
                    target: crate::IntentTarget::Bgm {
                        stream: stream.clone(),
                        settings,
                        fade: duration,
                    },
                },
            );
            return Ok(());
        }
        resolved.fade_in = duration;
        self.cancel_bgm_preparation();
        self.bgm_error = None;
        let id = &AudioBusId::BGM;
        let (input, lease) = if cfg!(not(target_arch = "wasm32"))
            && self.backend.stream_output() == AudioOutput::Device
        {
            (StreamInput::Open(stream.clone()), None)
        } else {
            let lease = self.reserve_music_decoder()?;
            let mut pump = self.pump.clone();
            pump.reservation = Some(lease.clone());
            let (sound, handle) = open_decoder(stream)
                .and_then(|decoder| {
                    StreamSoundData::new(
                        decoder,
                        resolved.clone(),
                        (self.backend.stream_output(), pump),
                    )
                    .into_sound()
                })
                .inspect_err(|e| self.rejected(id, e.rejection()))?;
            (StreamInput::Ready(stream.info, sound, handle), Some(lease))
        };
        self.start_bgm(PreparingBgm {
            input,
            settings: resolved,
            lease,
            epoch: self.audio_epoch(),
        })
    }
    pub(crate) fn has_active_bgm(&self) -> bool {
        self.bgm
            .as_ref()
            // An audible stop fade remains active until the transport retires.
            .is_some_and(|track| {
                matches!(
                    track.state(),
                    PlaybackState::Playing | PlaybackState::Paused
                )
            })
    }
    /// Cancel a yielded crossfade without stopping the active song.
    pub fn cancel_bgm_preparation(&mut self) {
        self.preparing_bgm = None;
    }
    /// Terminal error from a deferred crossfade, retained until the next request.
    pub fn bgm_preparation_error(&self) -> Option<&AudioError> {
        self.bgm_error.as_ref()
    }
    pub(crate) fn service_bgm(&mut self) {
        if let Some(candidate) = self.preparing_bgm.take() {
            self.bgm_error = self.start_bgm(candidate.into_inner().unwrap()).err();
        }
    }
    fn start_bgm(&mut self, mut candidate: PreparingBgm) -> Result<(), AudioError> {
        if candidate.epoch != self.audio_epoch() {
            return Err(AudioError::OutputChanged);
        }
        if !candidate.input.ready()? {
            self.preparing_bgm = Some(Mutex::new(candidate));
            return Ok(());
        }
        let PreparingBgm {
            input,
            settings,
            lease,
            ..
        } = candidate;
        let duration = settings.fade_in;
        let id = &AudioBusId::BGM;
        let output = (self.backend.stream_output(), self.pump.clone());
        let gain = settings.volume * self.voice_route(id).map_or(0., |(_, g)| g);
        let route = self.sound_bus(id)?;
        let incoming = start_stream(input, id, settings, output, |data| {
            route.play_reserved_stream(data, gain, lease)
        })?;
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
}

pub(crate) struct PreparingBgm {
    epoch: crate::AudioEpoch,
    input: StreamInput,
    settings: StreamSettings,
    lease: Option<Arc<()>>,
}
impl StreamInput {
    fn ready(&mut self) -> Result<bool, AudioStreamError> {
        match self {
            Self::Open(_) => Ok(true),
            Self::Ready(_, _, handle) => handle.ready(),
        }
    }
}
enum StreamInput {
    Open(AudioStream),
    Ready(StreamInfo, Box<dyn Sound>, StreamSoundHandle),
}
enum StreamSoundData {
    Prepared(Box<dyn Sound>, StreamSoundHandle),
    Open(AudioStream, StreamSettings, (AudioOutput, PcmPump)),
    Cooperative(transport::StreamSoundData<cooperative::CooperativeWindow>),
    #[cfg(not(target_arch = "wasm32"))]
    Native(transport::StreamSoundData<native::NativeWindow>),
}

impl StreamSoundData {
    fn new(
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

fn open_decoder(stream: &AudioStream) -> Result<StreamDecoder, AudioStreamError> {
    decode_source(&stream.source, Some(stream.info))
}
fn probe_decoder(
    source: &StreamSource,
    expected: Option<StreamInfo>,
) -> Result<StreamDecoder, AudioError> {
    Ok(decode_source(source, expected)?)
}
fn decode_source(
    source: &StreamSource,
    expected: Option<StreamInfo>,
) -> Result<StreamDecoder, AudioStreamError> {
    let decoder = StreamDecoder::open(source.open()?)?;
    if expected.is_some_and(|info| decoder.info() != info) {
        return Err(AudioStreamError::SourceChanged);
    }
    Ok(decoder)
}

fn start_stream(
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

#[cfg(test)]
pub(crate) mod test_ogg {
    use symphonia::core::{checksum::Crc32, io::Monitor};

    pub(crate) fn fixture() -> Vec<u8> {
        hex_bytes(include_str!("../tests/fixtures/long-tone.ogg.hex"))
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) struct OggFile(Option<std::path::PathBuf>);

    #[cfg(not(target_family = "wasm"))]
    impl OggFile {
        pub(crate) fn new() -> Self {
            use std::hash::{BuildHasher, RandomState};
            use std::io::Write;
            let root = std::env::temp_dir();
            for _ in 0..16 {
                let nonce = RandomState::new().hash_one(());
                let path = root.join(format!("nara-fixture-{nonce:016x}.ogg"));
                match std::fs::File::create_new(&path) {
                    Ok(file) => {
                        let guard = Self(Some(path));
                        let mut file = file;
                        file.write_all(&fixture()).unwrap();
                        return guard;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create audio fixture: {e}"),
                }
            }
            panic!("no free audio fixture path");
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            self.0.as_deref().expect("live fixture")
        }

        pub(crate) fn cleanup(mut self) -> std::io::Result<()> {
            std::fs::remove_file(self.0.take().expect("live fixture"))
        }
    }

    #[cfg(not(target_family = "wasm"))]
    impl Drop for OggFile {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[cfg(all(not(target_family = "wasm"), panic = "unwind"))]
    #[test]
    fn fixture_cleanup_survives_unwind_without_removing_other_files() {
        let first = OggFile::new();
        let mut retired = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let second = OggFile::new();
            retired = Some(second.path().to_owned());
            panic!("simulated test failure");
        }));
        assert!(result.is_err());
        assert!(!retired.unwrap().try_exists().unwrap());
        assert_eq!(std::fs::read(first.path()).unwrap(), fixture());
        first.cleanup().unwrap();
    }

    pub(crate) fn opus_fixture() -> Vec<u8> {
        hex_bytes(include_str!("../tests/fixtures/stereo.opus.hex"))
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        text.split_whitespace()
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

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn corrupt_middle_page() -> Vec<u8> {
        let bytes = fixture();
        let pages = pages(&bytes);
        let mut long = pages[..15].concat();
        // Keep the corrupt page outside the demuxer's EOF metadata probe.
        let repeats = 512_u32;
        for repeat in 1..=repeats {
            let mut page = pages[14].to_vec();
            page[6..14].copy_from_slice(&(23_040 + u64::from(repeat) * 1_792).to_le_bytes());
            page[18..22].copy_from_slice(&(14 + repeat).to_le_bytes());
            update_crc(&mut page);
            long.extend(page);
        }
        let mut tail = pages[15].to_vec();
        tail[6..14].copy_from_slice(&(24_000 + u64::from(repeats) * 1_792).to_le_bytes());
        tail[18..22].copy_from_slice(&(15 + repeats).to_le_bytes());
        update_crc(&mut tail);
        long.extend(tail);
        let corrupt_checksum = pages[..6].iter().map(|page| page.len()).sum::<usize>() + 22;
        long[corrupt_checksum] ^= 1;
        long
    }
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
        let stream = AudioStream::from_bytes(test_ogg::fixture()).unwrap();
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

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn critical_crossfade_only_blocks_playing_or_paused_tracks() {
    use PlaybackState::{Failed, Finished, Paused, Playing, Stopped};
    let next = AudioStream::from_bytes(test_ogg::fixture()).unwrap();
    for expected in [Finished, Failed, Stopped, Paused, Playing] {
        let mut mixer = AudioMixer::mock().unwrap();
        let prior = if expected == Failed {
            AudioStream::from_bytes(test_ogg::corrupt_middle_page()).unwrap()
        } else {
            next.clone()
        };
        mixer
            .crossfade_bgm(&prior, Default::default(), Duration::ZERO)
            .unwrap();
        match expected {
            Finished | Failed => {
                for _ in 0..400 {
                    mixer.advance_mock(Duration::from_millis(10));
                    if mixer.bgm_playback().unwrap().state() == expected {
                        break;
                    }
                }
            }
            Stopped => mixer.bgm_playback_mut().unwrap().stop(Duration::ZERO),
            Paused => mixer.bgm_playback_mut().unwrap().pause(),
            _ => {}
        }
        assert_eq!(mixer.bgm_playback().unwrap().state(), expected);
        mixer
            .pump
            .pressure
            .set(nara_core::MemoryPressureLevel::Critical);
        let result = mixer.crossfade_bgm(&next, Default::default(), Duration::ZERO);
        if matches!(expected, Playing | Paused) {
            assert!(matches!(result, Err(AudioError::PrefetchCancelled)));
        } else {
            result.unwrap();
            assert_eq!(mixer.bgm_playback().unwrap().state(), Playing);
        }
    }
}
