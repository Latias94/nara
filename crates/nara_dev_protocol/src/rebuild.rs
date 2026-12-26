//! Shared contracts for multi-generation candidate rebuild handover, resumable dual-mode
//! replay (`Regression` vs `Reconstruction`), stage latency telemetry, and codegen provenance.

use std::collections::BTreeMap;

/// The 8 canonical lifecycle stages of a Windows-safe candidate rebuild handover.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RebuildStage {
    /// Validate project workspace, capture replay checkpoint/history, and check dirty fences.
    Prepare,
    /// Compile the candidate game binary with Cargo without disturbing the live generation A.
    Compile,
    /// Stage the compiled executable into an immutable generation-keyed path (Windows-safe).
    StageBinary,
    /// Launch candidate generation B from the immutable staged binary.
    LaunchCandidate,
    /// Complete authenticated dev-channel handshake and wait for runtime readiness.
    HandshakeReady,
    /// Replay recorded inputs up to target tick `T` (in `Regression` or `Reconstruction` mode).
    ReplayCatchup,
    /// Promote candidate generation B as the active supervised generation and verify `T+1`.
    Cutover,
    /// Gracefully retire superseded generation A and reclaim stale candidate staging slots.
    RetirePrevious,
}

impl RebuildStage {
    pub const ALL: [Self; 8] = [
        Self::Prepare,
        Self::Compile,
        Self::StageBinary,
        Self::LaunchCandidate,
        Self::HandshakeReady,
        Self::ReplayCatchup,
        Self::Cutover,
        Self::RetirePrevious,
    ];
}

/// Measured elapsed time for one completed stage in a rebuild handover attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StageTimingMs {
    pub stage: RebuildStage,
    pub duration_ms: u64,
}

/// Aggregated latency summary (`p50` / `p95` / `max`) for one rebuild stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StageLatencySummary {
    pub stage: RebuildStage,
    pub samples: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

/// Bounded in-memory tracker computing deterministic nearest-rank p50/p95 stage latencies.
#[derive(Clone, Debug, Default)]
pub struct StageLatencyTracker {
    samples: BTreeMap<RebuildStage, Vec<u64>>,
}

impl StageLatencyTracker {
    const MAX_SAMPLES_PER_STAGE: usize = 256;

    pub fn record(&mut self, stage: RebuildStage, duration_ms: u64) {
        let bucket = self.samples.entry(stage).or_default();
        if bucket.len() >= Self::MAX_SAMPLES_PER_STAGE {
            bucket.remove(0);
        }
        bucket.push(duration_ms);
    }

    pub fn record_all(&mut self, timings: &[StageTimingMs]) {
        for timing in timings {
            self.record(timing.stage, timing.duration_ms);
        }
    }

    #[must_use]
    pub fn summarize(&self) -> Vec<StageLatencySummary> {
        let mut out = Vec::new();
        for stage in RebuildStage::ALL {
            let Some(raw) = self.samples.get(&stage) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            let mut sorted = raw.clone();
            sorted.sort_unstable();
            let max_ms = *sorted.last().unwrap_or(&0);
            out.push(StageLatencySummary {
                stage,
                samples: sorted.len(),
                p50_ms: nearest_rank(&sorted, 50),
                p95_ms: nearest_rank(&sorted, 95),
                max_ms,
            });
        }
        out
    }
}

fn nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    debug_assert!(!sorted.is_empty());
    let len = sorted.len();
    let rank = (len * percentile).div_ceil(100).clamp(1, len);
    sorted[rank - 1]
}

/// Replay execution semantics during verification or candidate rebuild catch-up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayExecutionMode {
    /// Strict regression verification: any digest/causal divergence fails the handover/verify.
    #[default]
    Regression,
    /// Rebuild state reconstruction: replays recorded inputs onto changed code to reach tick `T`,
    /// allowing expected gameplay-code digest deltas while requiring exact tick/input completion
    /// and clean `T+1` continuation.
    Reconstruction,
}

/// How recorded ticks are driven during resumable replay catch-up and continuation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayDriveMode {
    /// Advance recorded ticks in bounded deterministic batches.
    #[default]
    Batch,
    /// Advance one fixed simulation tick at a time.
    PerTick,
    /// Drive full host frames matching recorded frame-to-tick groupings.
    HostFrame,
}

/// Terminal outcome of an 8-stage candidate rebuild handover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RebuildHandoverStatus {
    /// Candidate binary compiled, launched, caught up, and replaced the previous generation.
    Switched,
    /// Candidate compilation failed; the previous live generation remains running and healthy.
    CompileFailedKeptPrevious,
    /// Candidate binary failed to launch or reach ready state; previous generation kept alive.
    LaunchFailedKeptPrevious,
    /// Replay catch-up diverged in `Regression` mode or failed; previous generation kept alive.
    ReplayDivergedKeptPrevious,
    /// Rebuild failed and the previously active generation also exited before recovery completed.
    FailedPreviousExited,
    /// Rebuild was cancelled before cutover; previous generation kept alive.
    Cancelled,
}

/// Machine-readable report emitted by a candidate rebuild handover.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RebuildHandoverReport {
    pub generation: u64,
    pub previous_session_epoch: Option<String>,
    pub active_session_epoch: Option<String>,
    pub candidate_binary: Option<String>,
    pub candidate_binary_digest: Option<String>,
    pub status: RebuildHandoverStatus,
    pub stages: Vec<StageTimingMs>,
    pub replay_mode: ReplayExecutionMode,
    pub drive_mode: ReplayDriveMode,
    pub target_tick: u64,
    pub resumed_tick: u64,
    pub t_plus_one_verified: bool,
    pub diagnostics_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latency_summary: Vec<StageLatencySummary>,
}

/// Deterministic provenance fingerprint emitted by `nara codegen` and verified by `--check`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodegenProvenance {
    pub generator_version: u32,
    /// BLAKE3 hex digest of the project schema catalog (or empty sentinel when absent).
    pub schema_digest: String,
    /// BLAKE3 hex digest of the declared plugin contract entries in `nara.toml`.
    pub plugin_contract_digest: String,
    /// BLAKE3 hex digest of the project asset inventory used for typed handles/constants.
    pub asset_inventory_digest: String,
    /// BLAKE3 hex digest of all generated output files (path-sorted).
    pub output_digest: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_tracker_computes_deterministic_p50_and_p95() {
        let mut tracker = StageLatencyTracker::default();
        for ms in 1..=20 {
            tracker.record(RebuildStage::Compile, ms * 10);
        }
        let summary = tracker.summarize();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].stage, RebuildStage::Compile);
        assert_eq!(summary[0].samples, 20);
        assert_eq!(summary[0].p50_ms, 100);
        assert_eq!(summary[0].p95_ms, 190);
        assert_eq!(summary[0].max_ms, 200);
    }

    #[test]
    fn rebuild_report_and_codegen_provenance_round_trip() {
        let report = RebuildHandoverReport {
            generation: 2,
            previous_session_epoch: Some("epoch-a".into()),
            active_session_epoch: Some("epoch-b".into()),
            candidate_binary: Some(".nara/derived/rebuild/gen-2/game.exe".into()),
            candidate_binary_digest: Some("ab".repeat(32)),
            status: RebuildHandoverStatus::Switched,
            stages: vec![StageTimingMs {
                stage: RebuildStage::Compile,
                duration_ms: 420,
            }],
            replay_mode: ReplayExecutionMode::Reconstruction,
            drive_mode: ReplayDriveMode::HostFrame,
            target_tick: 30,
            resumed_tick: 31,
            t_plus_one_verified: true,
            diagnostics_count: 0,
            latency_summary: vec![],
        };
        let encoded = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serde_json::from_str::<RebuildHandoverReport>(&encoded).unwrap(),
            report
        );

        let prov = CodegenProvenance {
            generator_version: 1,
            schema_digest: "11".repeat(32),
            plugin_contract_digest: "22".repeat(32),
            asset_inventory_digest: "33".repeat(32),
            output_digest: "44".repeat(32),
        };
        let encoded_prov = serde_json::to_string(&prov).unwrap();
        assert_eq!(
            serde_json::from_str::<CodegenProvenance>(&encoded_prov).unwrap(),
            prov
        );
    }
}
