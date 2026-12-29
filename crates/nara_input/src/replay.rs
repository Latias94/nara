//! Fixed-tick action capture and deterministic replay validation.

#[cfg(feature = "serde")]
pub(crate) mod bounded;
mod comparison;
mod digest;
#[cfg(all(feature = "serde", any(unix, windows)))]
mod files;
mod headless;
mod log;
mod metadata;
mod policy;
mod report;
mod sample;
mod session;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod verification_tests;

use std::time::Duration;

use nara_ecs::{Resource, World};

#[cfg(test)]
use crate::{ActionContext, ActionEdge, ActionId, ActionValue, InputSeatId};

pub use crate::fixed::{FixedActionState, RecordedActions};

pub use digest::{CanonicalDigest, CanonicalDigestError};
#[cfg(all(feature = "serde", any(unix, windows)))]
pub use files::read_replay_json;
pub use headless::{
    HeadlessReplayError, HeadlessReplayStep, ReplayAppError, run_app_replay, run_headless_replay,
};
pub use metadata::{ReplayMetadata, ReplayMetadataError};
pub use policy::{
    ReplayToleranceError, ReplayTolerancePolicy, ReplayVerification, ReplayVerificationTier,
};
pub use report::{
    REPLAY_REPORT_SCHEMA_VERSION, ReplayDivergence, ReplayDivergenceDetail, ReplayDivergenceKind,
    ReplayQuantityMismatch, ReplayVerificationReport, ReplayVerificationStatus, digest_hex,
};
pub use sample::{
    ReplayCausalEvent, ReplayObservation, ReplayQuantity, ReplayQuantityValue, ReplaySample,
    ReplaySampleError,
};

pub const REPLAY_LOG_SCHEMA_VERSION: u32 = 1;
pub const MAX_REPLAY_JSON_BYTES: u32 = 64 * 1024 * 1024;

pub const NARA_REPLAY_LOG_ENV: &str = "NARA_REPLAY_LOG";
pub const NARA_REPLAY_REPORT_ENV: &str = "NARA_REPLAY_REPORT_OUT";
pub const NARA_REPLAY_VERIFICATION_ENV: &str = "NARA_REPLAY_VERIFICATION";

/// The lifecycle of a display frame in which no fixed tick ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ReplayEmptyFrame {
    Active,
    Paused,
}

/// A captured fixed tick with its simulation checksum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub struct RecordedTick {
    pub tick: u64,
    pub delta: Duration,
    pub digest: [u8; 32],
    #[cfg_attr(feature = "serde", serde(default))]
    pub sample: Option<ReplaySample>,
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "log::deserialize_tick_input")
    )]
    actions: RecordedActions,
    /// True when this tick shared an elapsed frame or exact batch with the previous tick,
    /// including when that tick is in the checkpoint that precedes this log.
    #[cfg_attr(feature = "serde", serde(default))]
    pub same_frame_continuation: bool,
    /// Zero-step display frames since the previous recorded tick or the start of recording.
    #[cfg_attr(
        feature = "serde",
        serde(
            default,
            deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_EMPTY_FRAMES }>"
        )
    )]
    pub preceding_empty_frames: Vec<ReplayEmptyFrame>,
}

impl RecordedTick {
    /// Complete resolved input, including per-seat buffered-action discards.
    pub fn recorded_actions(&self) -> &RecordedActions {
        &self.actions
    }
}

/// The input and observation sequence for one contiguous stretch of fixed simulation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ReplayLog {
    #[cfg_attr(
        feature = "serde",
        serde(
            serialize_with = "log::serialize_version",
            deserialize_with = "log::deserialize_version"
        )
    )]
    pub schema_version: u32,
    #[cfg_attr(
        feature = "serde",
        serde(deserialize_with = "bounded::vec::<_, _, { ReplayLog::MAX_TICKS }>")
    )]
    ticks: Vec<RecordedTick>,
    #[cfg_attr(feature = "serde", serde(default))]
    metadata: ReplayMetadata,
}

/// Observes the authoritative simulation after finalization. Include gameplay state that
/// affects future ticks and order entity data by stable game identity.
pub type SimulationObserver = fn(&World) -> Result<ReplayObservation, ReplaySampleError>;

/// Switches between live fixed input, recording, and playback. A game supplies its own simulation
/// observer and recreates the initial world state before replaying a recorded sequence.
///
/// [`run_app_replay`] reproduces fixed simulation and the recorded display-frame state and cleanup
/// boundaries, including zero-step frames. Gameplay that depends on display-frame
/// [`nara_app::VirtualTime::delta`] or mutations in `PreUpdate` and `Update` is outside this
/// contract. Use [`nara_app::App::add_fixed_message`] and [`nara_app::App::insert_fixed_state`]
/// for simulation that must match across display frame rates or rollback.
#[derive(Default, Resource)]
pub struct FixedInputReplay {
    mode: Mode,
    error: Option<ReplayError>,
    causal_divergence: Option<Box<ReplayDivergence>>,
    clear_buffer: bool,
    reset_sequence: u64,
    published: Option<crate::fixed::PublishedInput>,
}

#[derive(Default)]
enum Mode {
    #[default]
    Live,
    Recording {
        log: ReplayLog,
        observe: SimulationObserver,
        empty_frames: EmptyFrames,
    },
    Playing {
        log: ReplayLog,
        observe: SimulationObserver,
        cursor: usize,
    },
    Reproducing {
        log: ReplayLog,
        observe: SimulationObserver,
        cursor: usize,
        empty_frames: EmptyFrames,
    },
}

#[derive(Default)]
struct EmptyFrames {
    preceding: Vec<ReplayEmptyFrame>,
    total: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReplayError {
    #[error("unsupported replay schema_version {0}, expected {REPLAY_LOG_SCHEMA_VERSION}")]
    UnsupportedSchemaVersion(u32),
    #[error(transparent)]
    InvalidMetadata(#[from] ReplayMetadataError),
    #[error(
        "a replay log requires contiguous positive ticks, positive deltas, valid frame groups, bounded counts, unique action keys, and valid samples"
    )]
    InvalidLog,
    #[error("tick {tick} is outside the replay log")]
    TickNotRecorded { tick: u64 },
    #[error("invalid replay observation at tick {tick}: {source}")]
    InvalidSample {
        tick: u64,
        source: ReplaySampleError,
    },
    #[error("fixed input replay observed different causal events at tick {tick}")]
    CausalMismatch { tick: u64 },
    #[error("fixed input recording exceeded a log size limit at tick {tick}")]
    RecordingLimitExceeded { tick: u64 },
    #[error("pending fixed input exceeded its event limit before tick {tick}")]
    PendingInputLimitExceeded { tick: u64 },
    #[error("fixed input replay ran past the end of its log at tick {tick}")]
    Exhausted { tick: u64 },
    #[error(
        "fixed input replay expected tick {expected} at {expected_delta:?}, got {tick} at {delta:?}"
    )]
    TimeMismatch {
        expected: u64,
        expected_delta: Duration,
        tick: u64,
        delta: Duration,
    },
    #[error("fixed input replay diverged at tick {tick}: expected {expected:x?}, got {actual:x?}")]
    Diverged {
        tick: u64,
        expected: [u8; 32],
        actual: [u8; 32],
    },
}

/// Captures input before fixed gameplay and checks simulation digests after finalization.
#[derive(Debug, Default)]
pub struct FixedInputReplayPlugin;
