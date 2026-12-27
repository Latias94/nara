//! Bounded network trace recorder backed by `reelback-trace`.
//! Implemented in Track 112-C.

use reelback_trace as _;

use crate::telemetry::NET_TRACE_DEFAULT_CAPACITY_FRAMES;

/// Placeholder handle populated in Track 112-C.
#[derive(Debug)]
pub struct NetTraceConfig {
    pub capacity_frames: usize,
}

impl Default for NetTraceConfig {
    fn default() -> Self {
        Self {
            capacity_frames: NET_TRACE_DEFAULT_CAPACITY_FRAMES,
        }
    }
}
