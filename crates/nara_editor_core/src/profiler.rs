//! Rolling viewport telemetry. Statistics are computed only when requested.
use nara_telemetry::*;
use std::collections::VecDeque;

const CAPACITY: usize = 240;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuPassTimingSample {
    pub label: String,
    pub gpu_ms: f32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProfilerSource {
    #[default]
    EditorViewport,
    PlayProcess,
}
impl ProfilerSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::EditorViewport => "Editor Viewport",
            Self::PlayProcess => "Play Process",
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfilerFrameSample {
    pub evidence: FrameSample,
    pub runtime_window: Option<RuntimeWindow>,
    pub ticket: Option<SubmissionTicket>,
    pub simulation_paused: bool,
    pub source: ProfilerSource,
    pub cpu_work_ms: f32,
    pub present_interval_ms: Option<f32>,
    pub gpu_timestamps_supported: bool,
    pub gpu_passes: Vec<GpuPassTimingSample>,
    pub gpu_ms: Option<f32>,
    pub entities: usize,
    pub draw_calls: usize,
    pub uploaded_bytes: u64,
    pub vram_used_mb: f32,
    pub vram_budget_mb: f32,
    pub gpu_recoveries: u64,
}

/// Statistics over every runtime frame, including those between channel samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RuntimeWindow {
    pub p95: Option<u64>,
    pub coverage: u16,
    pub verdict: BudgetVerdict,
    pub hitch: Option<HitchClass>,
    pub dropped: u64,
}

#[cfg(any(unix, windows))]
impl From<nara_dev_protocol::dev_channel::PerfSummaryV2> for ProfilerFrameSample {
    fn from(p: nara_dev_protocol::dev_channel::PerfSummaryV2) -> Self {
        Self {
            source: ProfilerSource::PlayProcess,
            simulation_paused: p.paused,
            evidence: p.frame(),
            cpu_work_ms: p.cpu.value().map_or(f32::NAN, |x| *x as f32 / 1e6),
            gpu_ms: p.gpu.value().map(|x| *x as f32 / 1e6),
            gpu_timestamps_supported: !matches!(
                p.gpu,
                Measurement::Unavailable(_) | Measurement::Disabled
            ),
            present_interval_ms: p.interval.value().map(|x| *x as f32 / 1e6),
            runtime_window: Some(RuntimeWindow {
                p95: p.p95,
                coverage: p.coverage,
                verdict: p.verdict,
                hitch: p.hitch,
                dropped: p.dropped,
            }),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfilerSummary {
    pub sample_count: usize,
    pub completed_gpu: Option<(FrameKey, u64)>,
    pub source: ProfilerSource,
    pub avg_present_ms: Option<f32>,
    pub p95_present_ms: Option<f32>,
    pub measured_fps: Option<f32>,
    pub gpu_timestamps_supported: bool,
    pub gpu_passes: Vec<GpuPassTimingSample>,
    pub avg_cpu_ms: f32,
    pub p50_cpu_ms: f32,
    pub p95_cpu_ms: f32,
    pub p99_cpu_ms: f32,
    pub max_cpu_ms: f32,
    /// Throughput implied by CPU work, excluding idle time between redraws.
    pub cpu_headroom_fps: f32,
    pub avg_gpu_ms: Option<f32>,
    pub p95_gpu_ms: Option<f32>,
    pub latest_entities: usize,
    pub latest_draw_calls: usize,
    pub latest_uploaded_bytes: u64,
    pub vram_used_mb: f32,
    pub vram_budget_mb: f32,
    pub vram_ratio: f32,
    pub gpu_recoveries: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfilerSeverity {
    Ok,
    Warn,
    Over,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProfilerBar {
    pub cpu_ms: f32,
    pub height: f32,
    pub height_px: u8,
    pub severity: ProfilerSeverity,
}

#[derive(Debug)]
pub struct ProfilerState {
    other: VecDeque<ProfilerFrameSample>,
    source: ProfilerSource,
    revision: u64,
    sequence: u64,
    frames: VecDeque<ProfilerFrameSample>,
    paused: bool,
}

pub type ProfilerHistory = ProfilerState;
impl Default for ProfilerState {
    fn default() -> Self {
        Self {
            other: VecDeque::with_capacity(CAPACITY),
            source: ProfilerSource::default(),
            revision: 0,
            sequence: 0,
            frames: VecDeque::with_capacity(CAPACITY),
            paused: false,
        }
    }
}

fn nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn ratio(value: f32, total: f32) -> f32 {
    if total > 0.0 {
        (value / total).min(f32::MAX)
    } else {
        0.0
    }
}

fn mean(samples: &[f32]) -> f32 {
    (samples.iter().copied().map(f64::from).sum::<f64>() / samples.len() as f64) as f32
}

impl ProfilerState {
    pub fn select(&mut self, source: ProfilerSource) {
        if !self.paused && source != self.source {
            std::mem::swap(&mut self.frames, &mut self.other);
            self.source = source;
        }
    }
    pub fn source(&self) -> ProfilerSource {
        self.source
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn latest(&self) -> Option<&ProfilerFrameSample> {
        self.frames.back()
    }
    pub fn capture(&self) -> PerfCapture {
        PerfCapture {
            capture_id: self
                .frames
                .back()
                .map_or(0, |s| s.evidence.key.session_epoch),
            revision: self.revision,
            frames: self.frames.iter().map(|s| s.evidence).collect(),
        }
    }
    pub fn budget(&self, spec: &PerfBudgetSpec) -> PerfBudgetReport {
        evaluate_budget(&self.capture(), spec)
    }
    pub fn patch_gpu(
        &mut self,
        session: u64,
        ticket: SubmissionTicket,
        duration: Measurement<u64>,
        passes: Vec<GpuPassTimingSample>,
    ) -> bool {
        if self.paused || duration.is_pending() {
            return false;
        }
        let Some(sample) = self.frames.iter_mut().chain(&mut self.other).find(|s| {
            s.source == ProfilerSource::EditorViewport
                && s.evidence.key.session_epoch == session
                && s.ticket == Some(ticket)
                && s.evidence.gpu_ns == Measurement::Pending
        }) else {
            return false;
        };
        sample.evidence.gpu_ns = duration;
        sample.gpu_ms = duration.value().map(|v| *v as f32 / 1e6);
        sample.gpu_passes = passes;
        self.revision += 1;
        true
    }
    pub fn push(&mut self, mut sample: ProfilerFrameSample) {
        if self.paused {
            return;
        }
        self.select(sample.source);
        self.sequence += 1;
        self.revision += 1;
        let f = &mut sample.evidence;
        let synthesize = f.key.sequence == 0;
        if synthesize {
            f.key.sequence = self.sequence;
            f.key.source = match sample.source {
                ProfilerSource::EditorViewport => {
                    FrameSource::EditorViewport(sample.gpu_recoveries)
                }
                ProfilerSource::PlayProcess => FrameSource::Runtime(0),
            };
        }
        if self
            .frames
            .back()
            .is_some_and(|s| s.evidence.key.session_epoch != f.key.session_epoch)
        {
            self.frames.clear();
        }
        if let Some(i) = self.frames.iter().position(|s| s.evidence.key == f.key) {
            self.frames.remove(i);
        }
        if synthesize
            && f.cpu_work_ns == Measurement::default()
            && sample.cpu_work_ms.is_finite()
            && sample.cpu_work_ms >= 0.
        {
            f.cpu_work_ns = Measurement::Measured((sample.cpu_work_ms as f64 * 1e6).round() as u64);
        }
        sample.cpu_work_ms = nonnegative(sample.cpu_work_ms);
        sample.present_interval_ms = sample
            .present_interval_ms
            .filter(|ms| *ms > 0.0 && *ms <= 500.0);
        if !sample.gpu_timestamps_supported {
            sample.gpu_ms = None;
            sample.gpu_passes.clear();
        }
        sample.gpu_ms = sample.gpu_ms.filter(|ms| ms.is_finite() && *ms >= 0.0);
        sample
            .gpu_passes
            .retain(|pass| pass.gpu_ms.is_finite() && pass.gpu_ms >= 0.0);
        if let Some(ms) = sample.present_interval_ms
            && f.present_interval_ns.value().is_none()
        {
            f.present_interval_ns = Measurement::Measured((ms as f64 * 1e6).round() as u64);
        }
        if let Some(ms) = sample.gpu_ms
            && synthesize
            && f.gpu_ns == Measurement::default()
        {
            f.gpu_ns = Measurement::Measured((ms as f64 * 1e6).round() as u64);
        }
        sample.vram_used_mb = nonnegative(sample.vram_used_mb);
        sample.vram_budget_mb = nonnegative(sample.vram_budget_mb);
        if self.len() == CAPACITY {
            self.frames.pop_front();
        }
        self.frames.push_back(sample);
    }

    #[must_use]
    pub fn summary(&self) -> ProfilerSummary {
        let Some(last) = self.frames.back() else {
            return ProfilerSummary::default();
        };
        let mut cpu: Vec<_> = self.frames.iter().map(|s| s.cpu_work_ms).collect();
        let mut present: Vec<_> = self
            .frames
            .iter()
            .filter_map(|s| s.present_interval_ms)
            .collect();
        present.sort_unstable_by(f32::total_cmp);
        let avg_present_ms = (!present.is_empty()).then(|| mean(&present));
        let timed = self
            .frames
            .iter()
            .rev()
            .take_while(|s| s.gpu_timestamps_supported);
        let completed = timed.clone().find(|s| s.evidence.gpu_ns.value().is_some());
        let mut gpu: Vec<_> = timed.filter_map(|s| s.gpu_ms).collect();
        cpu.sort_unstable_by(f32::total_cmp);
        gpu.sort_unstable_by(f32::total_cmp);
        let avg_cpu_ms = mean(&cpu);
        ProfilerSummary {
            sample_count: cpu.len(),
            source: last.source,
            avg_present_ms,
            p95_present_ms: (!present.is_empty()).then(|| percentile(&present, 95).unwrap()),
            measured_fps: avg_present_ms.map(|ms| ratio(1000.0, ms)),
            gpu_timestamps_supported: last.gpu_timestamps_supported,
            completed_gpu: completed
                .and_then(|s| Some((s.evidence.key, *s.evidence.gpu_ns.value()?))),
            gpu_passes: completed.unwrap_or(last).gpu_passes.clone(),
            avg_cpu_ms,
            p50_cpu_ms: percentile(&cpu, 50).unwrap(),
            p95_cpu_ms: last.runtime_window.map_or_else(
                || percentile(&cpu, 95).unwrap(),
                |w| w.p95.map_or(0., |n| n as f32 / 1e6),
            ),
            p99_cpu_ms: percentile(&cpu, 99).unwrap(),
            max_cpu_ms: cpu[cpu.len() - 1],
            cpu_headroom_fps: ratio(1000.0, avg_cpu_ms),
            avg_gpu_ms: (!gpu.is_empty()).then(|| mean(&gpu)),
            p95_gpu_ms: (!gpu.is_empty()).then(|| percentile(&gpu, 95).unwrap()),
            latest_entities: last.entities,
            latest_draw_calls: last.draw_calls,
            latest_uploaded_bytes: last.uploaded_bytes,
            vram_used_mb: last.vram_used_mb,
            vram_budget_mb: last.vram_budget_mb,
            vram_ratio: ratio(last.vram_used_mb, last.vram_budget_mb),
            gpu_recoveries: last.gpu_recoveries,
        }
    }

    /// Oldest first. Two frame budgets fill the chart so spikes stay visible.
    #[must_use]
    pub fn bars(&self, max_bars: usize, frame_budget_ms: f32) -> Vec<ProfilerBar> {
        let budget = if nonnegative(frame_budget_ms) > 0.0 {
            frame_budget_ms
        } else {
            1000.0 / 60.0
        };
        self.frames
            .iter()
            .skip(self.len().saturating_sub(max_bars))
            .map(|sample| {
                let cpu_ms = sample.cpu_work_ms;
                let height = (cpu_ms / budget * 0.5).min(1.0);
                let severity = if cpu_ms <= budget * 0.75 {
                    ProfilerSeverity::Ok
                } else if cpu_ms <= budget {
                    ProfilerSeverity::Warn
                } else {
                    ProfilerSeverity::Over
                };
                ProfilerBar {
                    cpu_ms,
                    height,
                    height_px: 4 + (height * 44.0).round() as u8,
                    severity,
                }
            })
            .collect()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.other.clear();
        self.revision += 1;
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(cpu_ms: f32) -> ProfilerFrameSample {
        ProfilerFrameSample {
            cpu_work_ms: cpu_ms,
            ..Default::default()
        }
    }

    #[test]
    fn wrapped_history_uses_only_recent_samples_and_latest_counters() {
        let mut history = ProfilerHistory::default();
        for i in 1..=500 {
            history.push(ProfilerFrameSample {
                entities: i,
                draw_calls: i / 2,
                gpu_recoveries: 3,
                vram_used_mb: 32.0,
                vram_budget_mb: 128.0,
                ..sample(i as f32)
            });
        }
        let stats = history.summary();
        assert_eq!(stats.sample_count, 240);
        assert_eq!(stats.avg_cpu_ms, 380.5);
        assert_eq!(stats.max_cpu_ms, 500.0);
        assert_eq!(stats.latest_entities, 500);
        assert_eq!(stats.latest_draw_calls, 250);
        assert_eq!(stats.gpu_recoveries, 3);
        assert_eq!(stats.vram_ratio, 0.25);
        assert_eq!(stats.avg_gpu_ms, None);
        assert_eq!(history.bars(2, 16.0)[0].cpu_ms, 499.0);
    }

    #[test]
    fn nearest_rank_and_sparse_gpu_samples() {
        let mut history = ProfilerHistory::default();
        for i in (1..=100).rev() {
            history.push(ProfilerFrameSample {
                gpu_timestamps_supported: true,
                gpu_ms: (i % 5 == 0).then_some(i as f32),
                ..sample(i as f32)
            });
        }
        let stats = history.summary();
        assert_eq!(stats.p50_cpu_ms, 50.0);
        assert_eq!(stats.p95_cpu_ms, 95.0);
        assert_eq!(stats.p99_cpu_ms, 99.0);
        assert_eq!(stats.cpu_headroom_fps, 1000.0 / 50.5);
        assert_eq!(stats.avg_gpu_ms, Some(52.5));
        assert_eq!(stats.p95_gpu_ms, Some(95.0));
    }

    #[test]
    fn pause_clear_resume_and_invalid_measurements() {
        let mut history = ProfilerHistory::default();
        history.push(ProfilerFrameSample {
            gpu_ms: Some(f32::NAN),
            vram_used_mb: f32::INFINITY,
            vram_budget_mb: -1.0,
            ..sample(f32::NEG_INFINITY)
        });
        history.set_paused(true);
        history.push(sample(7.0));
        assert_eq!(
            history.summary(),
            ProfilerSummary {
                sample_count: 1,

                ..Default::default()
            }
        );
        assert_eq!(history.bars(1, f32::NAN)[0].height_px, 4);
        history.clear();
        assert!(history.is_paused());
        assert!(history.is_empty());
        assert_eq!(history.summary(), ProfilerSummary::default());
        history.set_paused(false);
        for ms in [12.0, 16.0, 45.0] {
            history.push(sample(ms));
        }
        let bars = history.bars(4, 16.0);
        assert_eq!(bars[0].severity, ProfilerSeverity::Ok);
        assert_eq!(bars[1].severity, ProfilerSeverity::Warn);
        assert_eq!(bars[2].severity, ProfilerSeverity::Over);
        assert_eq!(bars[2].height_px, 48);
        assert!(history.bars(0, 16.0).is_empty());
    }

    #[test]
    fn presentation_excludes_idle_and_is_independent_of_cpu() {
        let mut h = ProfilerHistory::default();
        for ms in [0., 10., 30., 501., f32::NAN] {
            h.push(ProfilerFrameSample {
                present_interval_ms: Some(ms),
                ..sample(2.)
            });
        }
        let s = h.summary();
        assert_eq!(s.measured_fps, Some(50.));
        assert_eq!(s.cpu_headroom_fps, 500.);
        assert_eq!(s.p95_present_ms, Some(30.));
        h.push(ProfilerFrameSample {
            source: ProfilerSource::PlayProcess,
            ..sample(4.)
        });
        assert_eq!(h.summary().measured_fps, None);
    }
    #[test]
    fn gpu_pass_order_and_capability_loss() {
        let mut h = ProfilerHistory::default();
        let passes: Vec<_> = ["sky", "mesh", "post"]
            .map(|label| GpuPassTimingSample {
                label: label.into(),
                gpu_ms: 1.,
            })
            .into();
        h.push(ProfilerFrameSample {
            gpu_timestamps_supported: true,
            gpu_passes: passes.clone(),
            gpu_ms: Some(3.),
            ..sample(2.)
        });
        assert_eq!(h.summary().gpu_passes, passes);
        h.push(ProfilerFrameSample {
            gpu_ms: Some(9.),
            ..sample(2.)
        });
        let s = h.summary();
        assert_eq!(s.avg_gpu_ms, None);
        assert_eq!(s.p95_gpu_ms, None);
        assert!(s.gpu_passes.is_empty());
    }
}

#[cfg(test)]
#[test]
fn keyed_evidence_preserves_disabled_and_failed_readbacks() {
    let mut history = ProfilerState::default();
    let ticket = SubmissionTicket {
        epoch: 4,
        serial: 20,
    };
    history.push(ProfilerFrameSample {
        ticket: Some(ticket),
        evidence: FrameSample {
            key: FrameKey {
                session_epoch: 7,
                sequence: 1,
                source: FrameSource::EditorViewport(1),
            },
            cpu_work_ns: Measurement::Disabled,
            gpu_ns: Measurement::Pending,
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(
        history.budget(&PerfBudgetSpec::realtime()).verdict,
        BudgetVerdict::InsufficientEvidence
    );
    assert!(!history.patch_gpu(7, ticket, Measurement::Pending, vec![]));
    let failed = Measurement::Unavailable(ReasonCode::MapFailed);
    assert!(history.patch_gpu(7, ticket, failed, vec![]));
    assert_eq!(history.latest().unwrap().evidence.gpu_ns, failed);
    assert!(!history.patch_gpu(7, ticket, Measurement::Measured(0), vec![]));
}

#[cfg(test)]
#[test]
fn editor_delayed_gpu_patch_and_canonical_perf_parity() {
    use nara_dev_protocol::session_rpc::{PerfObservation, PerfQuery};
    let mut h = ProfilerState::default();
    let ticket = SubmissionTicket {
        epoch: 5,
        serial: 7,
    };
    let key = FrameKey {
        session_epoch: 8,
        source: FrameSource::EditorViewport(2),
        sequence: 81,
    };
    h.push(ProfilerFrameSample {
        cpu_work_ms: 3.,
        gpu_timestamps_supported: true,
        evidence: FrameSample {
            key,
            gpu_ns: Measurement::Pending,
            ..Default::default()
        },
        ticket: Some(ticket),
        ..Default::default()
    });
    h.push(ProfilerFrameSample {
        source: ProfilerSource::PlayProcess,
        ..Default::default()
    });
    assert!(!h.patch_gpu(9, ticket, Measurement::Measured(42), vec![]));
    assert!(h.patch_gpu(8, ticket, Measurement::Measured(42), vec![]));
    assert_eq!(h.len(), 1);
    h.select(ProfilerSource::EditorViewport);
    assert_eq!(
        h.latest().unwrap().evidence.gpu_ns,
        Measurement::Measured(42)
    );
    let spec = PerfBudgetSpec::realtime();
    let c = h.capture();
    let mcp = PerfObservation::from_capture(&c, &PerfQuery::default()).unwrap();
    assert_eq!(mcp.report, h.budget(&spec));
    assert_eq!(mcp.report, evaluate_budget(&c, &spec));
    let rev = h.revision();
    h.clear();
    assert!(h.revision() > rev);
    assert!(!h.patch_gpu(8, ticket, Measurement::Measured(5), vec![]));
}
