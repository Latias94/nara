use std::{collections::TryReserveError, fmt, io, path::Path, time::Duration};

use kira::{Frame, sound::static_sound::StaticSoundData};
#[cfg(feature = "authoring")]
use nara_asset::{
    AUDIO_EXTENSIONS, AUDIO_IMPORTER, ImportError, ImportedBundle, ImporterRegistry,
    cooked::MAX_NPAK_ENTRY_BYTES,
};
use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};

mod decode;
#[cfg(test)]
mod tests;

const MAGIC: &[u8; 4] = b"NAUD";
const VERSION: u16 = 1;
const MAX_DECODED_BYTES: usize = 128 * 1024 * 1024;
pub(super) const MAX_DECODED_FRAMES: usize = MAX_DECODED_BYTES / size_of::<Frame>();
const MAX_PCM_SAMPLE_RATE: u32 = 192_000;

pub(super) fn pcm_frame_count(rate: u32, duration: Duration) -> Result<usize, AudioClipError> {
    validate_pcm_rate(rate)?;
    // Round to the nearest frame, including durations reconstructed from a sample count.
    // Even Duration::MAX times a u32 rate fits in u128 on all targets.
    let count = (duration.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000;
    if count > MAX_DECODED_FRAMES as u128 {
        return Err(AudioClipError::StaticPcmLimit);
    }
    Ok(count as usize)
}

fn frame_seconds(index: usize, sample_rate: u32) -> f64 {
    index as f64 / f64::from(sample_rate)
}

fn validate_pcm_rate(rate: u32) -> Result<(), AudioClipError> {
    if !(1..=MAX_PCM_SAMPLE_RATE).contains(&rate) {
        return Err(AudioClipError::InvalidSampleRate(rate));
    }
    Ok(())
}

/// Size in bytes of the fixed NAUD v1 header.
pub const NAUD_HEADER_BYTES: usize = 24;

/// The source encoding stored in a cooked audio clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum AudioCodec {
    OggVorbis = 1,
    PcmWav = 2,
    Opus = 3,
}

/// Shared, immutable stereo samples decoded from an asset or constructed from PCM.
#[derive(Clone)]
pub struct AudioClip(pub(super) StaticSoundData, [u8; 32]);

impl AudioClip {
    pub(super) fn from_data(data: StaticSoundData) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&data.sample_rate.to_le_bytes());
        let mut buffer = [0_u8; 1024];
        for frames in data.frames.chunks(buffer.len() / 8) {
            let bytes = &mut buffer[..frames.len() * 8];
            let samples = frames.iter().flat_map(|frame| [frame.left, frame.right]);
            for (dst, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
                let canonical = if sample == 0.0 { 0.0 } else { sample };
                *dst = canonical.to_le_bytes();
            }
            hasher.update(bytes);
        }
        Self(data, *hasher.finalize().as_bytes())
    }

    /// BLAKE3 of the little-endian sample rate followed by interleaved little-endian
    /// stereo f32 samples. Both signs of zero encode as positive zero.
    #[must_use]
    pub fn content_hash(&self) -> [u8; 32] {
        self.1
    }

    /// Keep fixed checkpoints at their original fingerprint width.
    pub(crate) fn content_hash_u64(&self) -> u64 {
        u64::from_le_bytes(*self.1.first_chunk().expect("32-byte digest"))
    }

    /// Copies finite mono samples into both channels at 1..=192,000 Hz.
    /// All PCM constructors require at least one frame and at most 128 MiB of stereo PCM.
    pub fn from_mono_f32(sample_rate: u32, samples: &[f32]) -> Result<Self, AudioClipError> {
        Self::from_pcm(sample_rate, samples.iter().map(|&sample| [sample; 2]))
    }

    /// Copies finite left/right PCM pairs without clipping or normalizing them.
    pub fn from_stereo_f32(sample_rate: u32, frames: &[[f32; 2]]) -> Result<Self, AudioClipError> {
        Self::from_pcm(sample_rate, frames.iter().copied())
    }

    /// Renders stereo frames from elapsed seconds, starting at zero. The duration is
    /// rounded to the nearest frame and checked before invoking the generator.
    pub fn from_fn(
        sample_rate: u32,
        duration: Duration,
        mut f: impl FnMut(f64) -> [f32; 2],
    ) -> Result<Self, AudioClipError> {
        let count = pcm_frame_count(sample_rate, duration)?;
        Self::from_pcm(
            sample_rate,
            (0..count).map(|i| f(frame_seconds(i, sample_rate))),
        )
    }

    fn from_pcm(
        sample_rate: u32,
        samples: impl ExactSizeIterator<Item = [f32; 2]>,
    ) -> Result<Self, AudioClipError> {
        validate_pcm_rate(sample_rate)?;
        decode::validate_static_frame_count(samples.len() as u64)?;
        if samples.len() == 0 {
            return Err(AudioClipError::Empty);
        }
        let mut frames = Vec::new();
        frames.try_reserve_exact(samples.len())?;
        for [left, right] in samples {
            if !left.is_finite() || !right.is_finite() {
                return Err(AudioClipError::NonFiniteSamples);
            }
            frames.push(Frame::new(left, right));
        }
        Ok(Self::from_frames(sample_rate, frames))
    }

    /// Decodes a complete clip from memory with up to 128 MiB of stereo PCM frames.
    pub fn from_bytes(bytes: impl AsRef<[u8]> + Send + Sync) -> Result<Self, AudioClipError> {
        Self::decode(bytes.as_ref(), None)
    }

    /// Reads and decodes a clip from a local path.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AudioClipError> {
        Self::from_bytes(std::fs::read(path)?)
    }

    /// Decodes a NAUD v1 clip and checks its header against the payload and decoded frames.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, AudioClipError> {
        let (header, payload) = parse_cooked_header(bytes)?;
        Self::decode(payload, Some(&header))
    }

    /// Validates a cooked static clip without retaining PCM. Long Ogg products can be
    /// opened with [`crate::AudioStream::from_cooked`] instead.
    pub fn validate_cooked(bytes: &[u8]) -> Result<AudioCodec, AudioClipError> {
        let (header, payload) = parse_cooked_header(bytes)?;
        decode::validate_static_frame_count(header.frame_count)?;
        decode::source(payload, Some(&header), None).map(|metadata| metadata.codec)
    }

    fn decode(bytes: &[u8], header: Option<&AudioMetadata>) -> Result<Self, AudioClipError> {
        let mut frames = Vec::new();
        let metadata = decode::source(bytes, header, Some(&mut frames))?;
        Ok(Self::from_frames(metadata.sample_rate, frames))
    }

    fn from_frames(sample_rate: u32, frames: Vec<Frame>) -> Self {
        Self::from_data(StaticSoundData {
            sample_rate,
            // Kira needs an Arc slice. The conversion can briefly hold two bounded PCM buffers.
            frames: frames.into(),
            settings: Default::default(),
            slice: None,
        })
    }

    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.0.sample_rate
    }

    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.0.frames.len()
    }

    pub(super) fn pcm_allocation(&self) -> (usize, u64) {
        (self.0.frames.as_ptr() as usize, self.pcm_byte_len())
    }

    /// Total decoded stereo f32 PCM bytes retained by this clip's shared sample buffer.
    #[must_use]
    pub fn pcm_byte_len(&self) -> u64 {
        (self.0.frames.len() as u64).saturating_mul(size_of::<Frame>() as u64)
    }

    /// Returns a copy of the left and right samples at a zero-based frame index.
    #[must_use]
    pub fn sample_frame(&self, index: usize) -> Option<[f32; 2]> {
        self.0
            .frames
            .get(index)
            .map(|frame| [frame.left, frame.right])
    }

    #[must_use]
    pub fn duration(&self) -> Duration {
        self.0.duration()
    }

    /// Compares decoded sample rates and stereo PCM, independent of the source encoding.
    #[must_use]
    pub fn same_content(&self, other: &Self) -> bool {
        self.0.sample_rate == other.0.sample_rate
            && self.frame_count() == other.frame_count()
            && self.content_hash() == other.content_hash()
    }
}

impl fmt::Debug for AudioClip {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioClip")
            .field("duration", &self.duration())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioClipError {
    #[error("could not read audio clip ({0})")]
    Io(#[from] io::Error),
    #[error("could not decode audio clip ({0})")]
    Decode(String),
    #[error("invalid cooked audio clip ({0})")]
    InvalidCooked(&'static str),
    #[error("could not allocate audio clip data ({0})")]
    Capacity(#[from] TryReserveError),
    #[error("decoded PCM exceeds the {MAX_DECODED_BYTES}-byte static clip limit")]
    StaticPcmLimit,
    #[error("PCM sample rate {0} Hz is outside 1..={MAX_PCM_SAMPLE_RATE} Hz")]
    InvalidSampleRate(u32),
    #[error("audio clip contains no playable samples")]
    Empty,
    #[error("audio clip contains non-finite samples")]
    NonFiniteSamples,
}

/// Registers the built-in source clip importer for NAUD products.
#[cfg(feature = "authoring")]
pub fn register_audio_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        AUDIO_IMPORTER,
        "nara.audio.naud.v1",
        MAX_NPAK_ENTRY_BYTES - NAUD_HEADER_BYTES,
        AUDIO_EXTENSIONS,
        |bytes, context| {
            let cooked = cook_audio(bytes).map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Audio,
                cooked,
                Vec::new(),
            ))
        },
    )
}

/// Validates a source clip one packet at a time, then prefixes its original bytes with a NAUD v1
/// header. The header stores the magic, version (`u16`), codec (`u16`), sample rate (`u32`),
/// channels (`u16`), zero flags (`u16`), and frame count (`u64`) in little-endian order.
pub fn cook_audio(bytes: &[u8]) -> Result<Vec<u8>, AudioClipError> {
    let metadata = decode::source(bytes, None, None)?;
    let mut cooked = Vec::new();
    cooked.try_reserve_exact(NAUD_HEADER_BYTES + bytes.len())?;
    cooked.extend_from_slice(MAGIC);
    cooked.extend_from_slice(&VERSION.to_le_bytes());
    cooked.extend_from_slice(&(metadata.codec as u16).to_le_bytes());
    cooked.extend_from_slice(&metadata.sample_rate.to_le_bytes());
    cooked.extend_from_slice(&metadata.channels.to_le_bytes());
    cooked.extend_from_slice(&0_u16.to_le_bytes());
    cooked.extend_from_slice(&metadata.frame_count.to_le_bytes());
    cooked.extend_from_slice(bytes);
    Ok(cooked)
}

/// Reads the codec from a validated NAUD v1 header without inspecting or decoding the payload.
pub fn cooked_audio_codec(bytes: &[u8]) -> Result<AudioCodec, AudioClipError> {
    parse_cooked_header(bytes).map(|(header, _)| header.codec)
}

/// Reports whether a NAUD v1 header's frame count fits within [`AudioClip`]'s static PCM budget.
pub fn cooked_audio_fits_static_limit(bytes: &[u8]) -> Result<bool, AudioClipError> {
    let (header, _) = parse_cooked_header(bytes)?;
    Ok(decode::validate_static_frame_count(header.frame_count).is_ok())
}

/// Validates a NAUD v1 header and its complete audio payload without retaining decoded frames.
pub fn validate_cooked_audio(bytes: &[u8]) -> Result<AudioCodec, AudioClipError> {
    let (header, payload) = parse_cooked_header(bytes)?;
    decode::source(payload, Some(&header), None).map(|metadata| metadata.codec)
}

pub(super) struct AudioMetadata {
    pub(super) codec: AudioCodec,
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
    pub(super) frame_count: u64,
}

pub(super) fn parse_cooked_header(bytes: &[u8]) -> Result<(AudioMetadata, &[u8]), AudioClipError> {
    let (header, payload) = bytes
        .split_first_chunk::<NAUD_HEADER_BYTES>()
        .ok_or(AudioClipError::InvalidCooked("truncated header"))?;
    if &header[..4] != MAGIC {
        return Err(AudioClipError::InvalidCooked("incorrect magic"));
    }
    if u16::from_le_bytes([header[4], header[5]]) != VERSION {
        return Err(AudioClipError::InvalidCooked("unsupported version"));
    }
    let codec = match u16::from_le_bytes([header[6], header[7]]) {
        1 => AudioCodec::OggVorbis,
        2 => AudioCodec::PcmWav,
        3 => AudioCodec::Opus,
        _ => return Err(AudioClipError::InvalidCooked("unknown codec")),
    };
    let sample_rate =
        u32::from_le_bytes(header[8..12].try_into().expect("fixed sample rate field"));
    let channels = u16::from_le_bytes([header[12], header[13]]);
    let frame_count =
        u64::from_le_bytes(header[16..24].try_into().expect("fixed frame count field"));
    if sample_rate == 0 || !matches!(channels, 1 | 2) || frame_count == 0 {
        return Err(AudioClipError::InvalidCooked("invalid sample metadata"));
    }
    if codec == AudioCodec::PcmWav && frame_count > MAX_DECODED_FRAMES as u64 {
        return Err(AudioClipError::InvalidCooked(
            "frame count exceeds the decoded PCM limit",
        ));
    }
    if header[14..16] != [0, 0] {
        return Err(AudioClipError::InvalidCooked("unknown flags"));
    }
    Ok((
        AudioMetadata {
            codec,
            sample_rate,
            channels,
            frame_count,
        },
        payload,
    ))
}

/// Loads source clips and NAUD v1 assets through the runtime asset server.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioClipLoader;

impl AssetLoader for AudioClipLoader {
    type Asset = AudioClip;
    type Error = AudioClipError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Audio)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<AudioClip, AudioClipError> {
        match context.mode() {
            RuntimeAssetMode::Source => AudioClip::from_bytes(bytes),
            RuntimeAssetMode::Cooked => AudioClip::from_cooked(bytes),
        }
    }
}

/// Tracks decoded PCM residency of `Assets<AudioClip>` inside [`nara_core::MemoryLedger`]
/// (`MemoryDomain::CpuAudioPcm`), deduplicated by underlying `Arc<[Frame]>` allocation identity
/// across assets, retained transports, direct voices and music stems.
///
/// Stores only raw pointer keys alongside [`nara_core::MemoryReservation`] (never `Weak<[Frame]>`)
/// so dropped clips release their PCM heap backing immediately instead of staying pinned until
/// the next tracker sync.
#[derive(Default, nara_ecs::Resource)]
pub struct AudioClipPcmTracker {
    tracked: std::collections::HashMap<usize, nara_core::MemoryReservation>,
}

impl AudioClipPcmTracker {
    /// Reconciles live clip allocations in `clips` against `ledger`.
    pub fn sync(
        &mut self,
        clips: &nara_asset::Assets<AudioClip>,
        ledger: &nara_core::MemoryLedger,
    ) {
        self.sync_live(clips, std::iter::empty(), ledger);
    }
    fn sync_live(
        &mut self,
        clips: &nara_asset::Assets<AudioClip>,
        retained: impl Iterator<Item = (usize, u64)>,
        ledger: &nara_core::MemoryLedger,
    ) -> bool {
        let mut live = std::collections::HashMap::new();
        live.extend(clips.iter().map(|(_, clip)| clip.pcm_allocation()));
        let resident = live.len();
        live.extend(retained);
        let orphan = live.len() != resident;
        // Release removed or resized reservations BEFORE recording replacements so transient
        // ledger totals never double-count dropped clips or same-address allocator reuse.
        self.tracked.retain(|ptr, reservation| {
            live.get(ptr)
                .is_some_and(|&bytes| reservation.bytes() == bytes)
        });
        for (ptr, bytes) in live {
            self.tracked.entry(ptr).or_insert_with(|| {
                ledger.record_unbounded(nara_core::MemoryDomain::CpuAudioPcm, bytes)
            });
        }
        orphan
    }

    pub fn clear(&mut self) {
        self.tracked.clear();
    }
}

pub(crate) fn sync_audio_clip_memory_ledger(
    clips: Option<nara_ecs::Res<nara_asset::Assets<AudioClip>>>,
    ledger: Option<nara_ecs::Res<nara_asset::MemoryLedgerResource>>,
    mut tracker: nara_ecs::ResMut<AudioClipPcmTracker>,
    playback: nara_ecs::Query<&crate::AudioPlayback>,
    mixer: Option<nara_ecs::Res<crate::AudioMixer>>,
    mut retained: nara_ecs::Local<bool>,
) {
    use nara_ecs::DetectChanges;
    let (Some(clips), Some(ledger)) = (clips, ledger) else {
        tracker.clear();
        return;
    };
    if ledger.is_changed() {
        // Re-bind all reservations if the mounted MemoryLedger resource was replaced.
        tracker.clear();
    }
    let voices = || mixer.iter().flat_map(|m| m.retained_pcm());
    // A direct voice can introduce PCM without changing Assets. Avoid a full
    // scan every frame when every playing allocation is already asset-backed.
    if !clips.is_changed()
        && !ledger.is_changed()
        && !*retained
        && voices().all(|(ptr, size)| tracker.tracked.get(&ptr).is_some_and(|r| r.bytes() == size))
    {
        return;
    }
    *retained = tracker.sync_live(
        &clips,
        playback
            .iter()
            .filter_map(crate::AudioPlayback::retained_clip)
            .map(AudioClip::pcm_allocation)
            .chain(voices()),
        ledger.ledger(),
    );
}
