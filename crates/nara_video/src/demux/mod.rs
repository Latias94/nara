//! Cooperative WebM parsing. A reader may return WouldBlock at any byte.
mod block;
mod cues;
mod ebml;
mod webm;
pub use cues::*;
pub use webm::*;
#[derive(Clone, Copy, Debug)]
pub struct DemuxLimits {
    pub depth: usize,
    pub tracks: usize,
    pub private: usize,
    pub cues: usize,
    pub packet: usize,
}
impl Default for DemuxLimits {
    fn default() -> Self {
        Self {
            depth: 12,
            tracks: 16,
            private: 65536,
            cues: 65536,
            packet: 8 << 20,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum DemuxError {
    Malformed(u64),
    Limit(u64),
    UnsupportedAudio(String),
    UnsupportedCodec(String),
    UnsupportedEncoding,
    NeedSegment(u64),
    Io(std::io::ErrorKind),
    Timestamp,
    InvalidCue,
}
impl std::fmt::Display for DemuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WebM {self:?}")
    }
}
impl std::error::Error for DemuxError {}
type Result<T> = std::result::Result<T, DemuxError>;
pub fn rescale(timestamp: u64, delta: i16, scale: u64) -> Result<i64> {
    (i128::from(timestamp) + i128::from(delta))
        .checked_mul(i128::from(scale))
        .and_then(|v| i64::try_from(v / 1000).ok())
        .ok_or(DemuxError::Timestamp)
}
