//! Encoded sources, resident asset resolution and decoder probing.
use super::{AudioStreamError, StreamDecoder, StreamInfo};
use crate::{
    AudioCodec, AudioError,
    clip::{NAUD_HEADER_BYTES, parse_cooked_header},
    sync_cell::SyncCell,
};
use nara_asset::{
    AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
};
use nara_core::{ReopenableBytes, SeekableRead, SubRangeReopenable};
use std::{
    fmt,
    io::{self, Cursor, Read, Seek},
    sync::Arc,
    time::Duration,
};
#[cfg(not(target_family = "wasm"))]
use std::{
    fs::File,
    path::{Path, PathBuf},
};
use symphonia::core::io::MediaSource;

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
    pub(super) source: Arc<StreamSource>,
    pub(super) info: StreamInfo,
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
    pub fn frame_count(&self) -> usize {
        self.info.frames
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

pub(super) enum StreamSource {
    #[cfg(not(target_family = "wasm"))]
    File(PathBuf),
    Bytes(EncodedBytes),
    AssetSlice(Arc<dyn ReopenableBytes>),
}

#[derive(Clone)]
pub(super) struct EncodedBytes {
    pub(super) bytes: Arc<[u8]>,
    pub(super) offset: usize,
}

impl AsRef<[u8]> for EncodedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[self.offset..]
    }
}

/// Adapts one exclusively owned [`SeekableRead`] into Symphonia's `MediaSource` without `unsafe`.
/// Because `Read` and `Seek` take `&mut self`, `SyncCell::get_mut` avoids all atomic lock overhead.
struct ReopenableMediaSource {
    inner: SyncCell<Box<dyn SeekableRead>>,
    len: u64,
}

impl Read for ReopenableMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.get_mut().read(buf)
    }
}

impl Seek for ReopenableMediaSource {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.get_mut().seek(pos)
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
    pub(super) fn open(&self) -> io::Result<Box<dyn MediaSource>> {
        match self {
            #[cfg(not(target_family = "wasm"))]
            Self::File(path) => Ok(Box::new(File::open(path)?)),
            Self::Bytes(bytes) => Ok(Box::new(Cursor::new(bytes.clone()))),
            Self::AssetSlice(slice) => Ok(Box::new(ReopenableMediaSource {
                len: slice.byte_len(),
                inner: SyncCell::new(slice.open_reader()?),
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
pub(super) fn open_decoder(stream: &AudioStream) -> Result<StreamDecoder, AudioStreamError> {
    decode_source(&stream.source, Some(stream.info))
}
pub(super) fn probe_decoder(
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
