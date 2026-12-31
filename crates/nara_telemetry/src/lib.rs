//! Portable frame measurements. All times are integer nanoseconds.
#![forbid(unsafe_code)]
mod budget;
mod gpu;
mod health;
pub use health::*;
mod profile;
mod span;
mod trace;
pub use budget::*;
pub use gpu::*;
pub use profile::*;
pub use span::*;
pub use trace::*;
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Hash, Ord, PartialOrd)]
pub enum FrameSource {
    Runtime(u64),
    Independent(u64),
    EditorViewport(u64),
}
impl Default for FrameSource {
    fn default() -> Self {
        Self::Independent(0)
    }
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default, Hash, Ord, PartialOrd)]
pub struct FrameKey {
    pub session_epoch: u64,
    pub source: FrameSource,
    pub sequence: u64,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Hash, Ord, PartialOrd)]
pub struct SubmissionTicket {
    pub epoch: u64,
    pub serial: u64,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Hash)]
pub struct RollbackStepKey {
    pub sim_tick: u64,
    pub attempt: u32,
    pub frame_key: FrameKey,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum TimeDomain {
    CpuWork,
    PresentWait,
    PresentInterval,
    FixedSim,
    GpuPass,
    AssetIo,
    Network,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum MeasurementStatus {
    Measured,
    Unavailable,
    Overflowed,
    Pending,
    Expired,
    Disabled,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum ReasonCode {
    UnsupportedAdapter,
    InvalidTimestampPeriod,
    MapFailed,
    DeviceLost,
    SlotExhausted,
    ScopeCapacity,
    SpanCapacity,
    HistoryEvicted,
    EpochReplaced,
    MissingProvider,
    InvalidSample,
    IncompleteCoverage,
}
/// A tagged union also enforces the status/value invariant on deserialization.
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum Measurement<T> {
    Measured(T),
    Unavailable(ReasonCode),
    Overflowed(ReasonCode),
    Pending,
    Expired(ReasonCode),
    Disabled,
}
impl<T> Default for Measurement<T> {
    fn default() -> Self {
        Self::Unavailable(ReasonCode::MissingProvider)
    }
}
impl<T> Measurement<T> {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
    pub fn status(&self) -> MeasurementStatus {
        match self {
            Self::Measured(_) => MeasurementStatus::Measured,
            Self::Unavailable(_) => MeasurementStatus::Unavailable,
            Self::Overflowed(_) => MeasurementStatus::Overflowed,
            Self::Pending => MeasurementStatus::Pending,
            Self::Expired(_) => MeasurementStatus::Expired,
            Self::Disabled => MeasurementStatus::Disabled,
        }
    }
    pub fn value(&self) -> Option<&T> {
        if let Self::Measured(v) = self {
            Some(v)
        } else {
            None
        }
    }
    pub fn reason(&self) -> Option<ReasonCode> {
        match self {
            Self::Unavailable(r) | Self::Overflowed(r) | Self::Expired(r) => Some(*r),
            _ => None,
        }
    }
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
pub enum BudgetSource {
    DeviceReported,
    EngineConfigured,
    #[default]
    Unavailable,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
pub enum TrackingCoverage {
    Complete,
    #[default]
    Partial,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
pub struct VramLedgerSnapshot {
    pub allocator_active: Measurement<u64>,
    pub allocator_reserved: Measurement<u64>,
    pub nara_tracked_bytes: Measurement<u64>,
    pub budget_bytes: Measurement<u64>,
    pub sampled_images: Measurement<u64>,
    pub transient_targets: Measurement<u64>,
    pub mesh_pool: Measurement<u64>,
    pub frame_ring: Measurement<u64>,
    pub idle_pool: Measurement<u64>,
    pub budget_source: BudgetSource,
    pub coverage: TrackingCoverage,
    pub sample_age_frames: u32,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
pub struct FrameSample {
    pub key: FrameKey,
    pub runtime_frame: u64,
    pub fixed_tick: u64,
    pub fixed_steps: u32,
    pub replay_steps: u32,
    #[cfg_attr(feature = "serde", serde(default))]
    pub replay_history_incomplete: bool,
    pub cpu_work_ns: Measurement<u64>,
    pub fixed_sim_ns: Measurement<u64>,
    pub gpu_ns: Measurement<u64>,
    pub present_wait_ns: Measurement<u64>,
    pub present_interval_ns: Measurement<u64>,
    pub entity_count: Measurement<u64>,
    pub resident_assets: Measurement<u64>,
    pub allocations: Measurement<u64>,
    pub uploaded_bytes: Measurement<u64>,
    pub draw_calls: Measurement<u64>,
    pub vram: VramLedgerSnapshot,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PerfCapture {
    pub capture_id: u64,
    pub revision: u64,
    pub frames: Vec<FrameSample>,
}

#[cfg(test)]
mod tests;

/// Only device-wide allocator reports are throttled. Pool counters are sampled live.
#[derive(Debug, Clone, Copy)]
pub struct AllocatorSample {
    pub epoch: u64,
    pub sequence: u64,
    pub bytes: Option<(u64, u64)>,
}
impl AllocatorSample {
    pub fn age(self, epoch: u64, sequence: u64) -> Option<u32> {
        let age = sequence.checked_sub(self.sequence)?;
        (self.epoch == epoch && age < 30).then_some(age as u32)
    }
}
