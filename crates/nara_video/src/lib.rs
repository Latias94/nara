//! Portable, host-clocked video playback. No thread affinity is imposed on leases.
#![forbid(unsafe_code)]
mod clock;
pub mod demux;
mod player;
mod reference;
pub use clock::*;
pub use player::*;
pub use reference::*;
use std::{sync::Arc, time::Duration};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, PartialOrd, Ord)]
pub struct MediaTime(pub i64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, PartialOrd, Ord)]
pub struct StreamGeneration(pub u64);
impl StreamGeneration {
    /// Instance zero is reserved for standalone frames.
    pub fn instance(self) -> u32 {
        (self.0 >> 32) as u32
    }
    pub fn sequence(self) -> u32 {
        self.0 as u32
    }
    fn allocate() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1));
        Self(id.map_or(u64::MAX, |n| u64::from(n) << 32))
    }
    pub fn next(self) -> Result<Self, VideoError> {
        if self.sequence() == u32::MAX {
            return Err(VideoError::GenerationExhausted);
        }
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(VideoError::GenerationExhausted)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum VideoError {
    InvalidState,
    GenerationExhausted,
    Budget,
    InvalidFrame,
    UnsupportedCodec,
    UnsupportedColorTransfer,
    Decoder,
    DecoderStalled,
    InsufficientOutputWindow { required: usize },
    InsufficientInputWindow { required: usize },
    StaleGeneration,
    InvalidPacket,
}
impl std::fmt::Display for VideoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "video error {self:?}")
    }
}
impl std::error::Error for VideoError {}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Vp9,
    Av1,
    Intra,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    Rgba8,
    I420,
    Nv12,
    P010,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum Rotation {
    #[default]
    R0,
    R90 = 90,
    R180 = 180,
    R270 = 270,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MatrixCoefficients {
    Bt601,
    #[default]
    Bt709,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorRange {
    Full,
    #[default]
    Limited,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TransferFunction {
    Srgb,
    #[default]
    Bt709,
    Pq,
    Hlg,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorPrimaries {
    #[default]
    Bt709,
    Bt2020,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ColorInfo {
    pub matrix: MatrixCoefficients,
    pub range: ColorRange,
    pub transfer: TransferFunction,
    pub primaries: ColorPrimaries,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
impl VisibleRect {
    pub fn full([width, height]: [u32; 2]) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
    pub fn size(self, r: Rotation) -> [u32; 2] {
        if matches!(r, Rotation::R90 | Rotation::R270) {
            [self.height, self.width]
        } else {
            [self.width, self.height]
        }
    }
}
#[derive(Clone, Debug)]
pub struct Plane {
    pub bytes: Arc<[u8]>,
    pub offset: usize,
    pub stride: usize,
    pub row_bytes: usize,
    pub rows: usize,
}
impl Plane {
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        let at = self.offset.checked_add(y.checked_mul(self.stride)?)?;
        self.bytes.get(at..at.checked_add(self.row_bytes)?)
    }
}
#[derive(Clone, Debug)]
pub struct CpuPlanes(pub Vec<Plane>);
#[derive(Debug)]
pub enum FrameStorage<L> {
    Cpu(CpuPlanes),
    External(L),
}
#[derive(Debug)]
pub struct DecodedVideoFrame<L = ()> {
    pub stream_generation: StreamGeneration,
    pub pts: MediaTime,
    pub duration: Duration,
    pub coded_size: [u32; 2],
    pub display_size: [u32; 2],
    pub visible_rect: VisibleRect,
    pub rotation: Rotation,
    pub pixel_format: PixelFormat,
    pub color: ColorInfo,
    pub storage: FrameStorage<L>,
}
impl PixelFormat {
    pub fn layout(self, [w, h]: [u32; 2]) -> Result<Vec<(usize, usize)>, VideoError> {
        if !(1..=16384).contains(&w) || !(1..=16384).contains(&h) {
            return Err(VideoError::InvalidFrame);
        }
        let (w, h) = (w as usize, h as usize);
        let (c, r) = (w.div_ceil(2), h.div_ceil(2));
        Ok(match self {
            Self::Rgba8 => vec![(4 * w, h)],
            Self::I420 => vec![(w, h), (c, r), (c, r)],
            Self::Nv12 => vec![(w, h), (2 * c, r)],
            Self::P010 => vec![(2 * w, h), (4 * c, r)],
        })
    }
}
fn expanded_bytes(layout: &[(usize, usize)]) -> usize {
    // Dimensions are capped at 16K by PixelFormat::layout, even on wasm32.
    layout.iter().map(|(w, h)| w * h).sum()
}
pub(crate) fn validate_frame_geometry(
    coded_size: [u32; 2],
    visible_rect: VisibleRect,
    display_size: [u32; 2],
) -> Result<(), VideoError> {
    let v = visible_rect;
    if v.width == 0
        || v.height == 0
        || v.x.checked_add(v.width).is_none_or(|x| x > coded_size[0])
        || v.y.checked_add(v.height).is_none_or(|y| y > coded_size[1])
        || display_size.contains(&0)
    {
        return Err(VideoError::InvalidFrame);
    }
    Ok(())
}
impl<L> DecodedVideoFrame<L> {
    pub fn validate(&self) -> Result<usize, VideoError> {
        let layout = self.pixel_format.layout(self.coded_size)?;
        validate_frame_geometry(self.coded_size, self.visible_rect, self.display_size)?;
        if let FrameStorage::Cpu(p) = &self.storage {
            if p.0.len() != layout.len() {
                return Err(VideoError::InvalidFrame);
            }
            let mut bytes = 0usize;
            for (i, (plane, (w, h))) in p.0.iter().zip(layout).enumerate() {
                if (plane.row_bytes, plane.rows) != (w, h)
                    || plane.stride < w
                    || plane.row(h - 1).is_none()
                {
                    return Err(VideoError::InvalidFrame);
                }
                if p.0[..i].iter().any(|q| Arc::ptr_eq(&plane.bytes, &q.bytes)) {
                    continue;
                }
                bytes = bytes
                    .checked_add(plane.bytes.len())
                    .ok_or(VideoError::Budget)?;
            }
            Ok(bytes)
        } else {
            Ok(expanded_bytes(&layout))
        }
    }
}
#[derive(Clone, Debug)]
pub struct VideoStreamConfig {
    pub codec: VideoCodec,
    pub coded_size: [u32; 2],
    pub format: PixelFormat,
    pub color: ColorInfo,
    pub profile: u8,
    pub bit_depth: u8,
    pub codec_private: Vec<u8>,
}
#[derive(Clone, Debug)]
pub struct EncodedVideoPacket {
    pub generation: StreamGeneration,
    pub track: u32,
    pub pts: MediaTime,
    pub dts: Option<MediaTime>,
    pub duration: Duration,
    pub keyframe: bool,
    pub data: Arc<[u8]>,
}
#[derive(Debug)]
pub enum EnqueueResult {
    Accepted,
    Backpressure(EncodedVideoPacket),
}
#[derive(Clone, Copy, Debug)]
pub struct DecoderCapabilities {
    pub codecs: &'static [VideoCodec],
    pub formats: &'static [PixelFormat],
    pub external: bool,
    pub max_size: u32,
    pub max_frames: usize,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecoderWait {
    #[default]
    NoProgress,
    Input,
    ExternalLease,
    Callback,
}
/// Output credit covers callbacks and buffered output. Each delivered frame consumes
/// one credit. Buffered frames beyond a reduced grant wait for more credit.
pub trait VideoDecoder {
    type Lease;
    fn capabilities(&self) -> DecoderCapabilities;
    fn configure(&mut self, config: &VideoStreamConfig) -> Result<(), VideoError>;
    /// Replaces the remaining number of frames that may be delivered by `poll_frame`.
    fn set_output_credit(&mut self, frames: usize);
    /// A backend with a pending callback must provide its own bounded timeout.
    fn wait_reason(&self) -> DecoderWait {
        DecoderWait::NoProgress
    }
    fn minimum_output_window(&self) -> usize {
        1
    }
    /// Compressed packets required to make progress before any output is available.
    fn minimum_input_window(&self) -> usize {
        1
    }
    /// Compressed packets still waiting inside the decoder (count, bytes).
    fn pending_packets(&self) -> (usize, usize) {
        (0, 0)
    }
    fn enqueue(&mut self, packet: EncodedVideoPacket) -> Result<EnqueueResult, VideoError>;
    /// Non-display pictures still update decoder references but consume no presentation credit.
    fn enqueue_picture(
        &mut self,
        packet: EncodedVideoPacket,
        invisible: bool,
    ) -> Result<EnqueueResult, VideoError> {
        if invisible {
            return Err(VideoError::UnsupportedCodec);
        }
        self.enqueue(packet)
    }
    fn poll_frame(&mut self) -> Result<Option<DecodedVideoFrame<Self::Lease>>, VideoError>;
    fn drain_eos(&mut self) -> Result<bool, VideoError>;
    fn reset(&mut self, generation: StreamGeneration) -> Result<(), VideoError>;
}
