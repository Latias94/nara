use crate::*;
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum HitchClass {
    CpuWork,
    FixedSimulation,
    GpuBound,
    PresentWait,
    Mixed,
    Unknown,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub struct HitchAttribution {
    pub frame_key: FrameKey,
    pub primary: HitchClass,
    pub excess_ns: u64,
}
impl HitchAttribution {
    /// Denominators are positive. Compare excess ratios without rounding or float ties.
    pub fn classify(f: &FrameSample, limits: [u64; 4]) -> Option<Self> {
        use HitchClass::*;
        let fixed = f.fixed_sim_ns.value().copied();
        let mut scores = [
            (
                CpuWork,
                f.cpu_work_ns
                    .value()
                    .map(|n| n.saturating_sub(fixed.unwrap_or(0))),
            ),
            (FixedSimulation, fixed),
            (GpuBound, f.gpu_ns.value().copied()),
            (PresentWait, f.present_wait_ns.value().copied()),
        ]
        .into_iter()
        .zip(limits)
        .filter_map(|((class, n), d)| {
            let x = n?.saturating_sub(d);
            (x > 0).then_some((class, x, d.max(1)))
        })
        .collect::<Vec<_>>();
        let cross = |a: u64, b: u64| u128::from(a) * u128::from(b);
        scores.sort_by(|a, b| cross(b.1, a.2).cmp(&cross(a.1, b.2)));
        let &(primary, excess_ns, d) = scores.first()?;
        let primary = if f.gpu_ns.value().is_none() {
            Unknown
        } else if scores.get(1).is_some_and(|&(_, x, e)| {
            let top = cross(excess_ns, e);
            top - cross(x, d) <= top / 10
        }) {
            Mixed
        } else {
            primary
        };
        Some(Self {
            frame_key: f.key,
            primary,
            excess_ns,
        })
    }
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum PerfMetric {
    CpuWork,
    Gpu,
    PresentWait,
    FixedSim,
    AllocatorActive,
    AllocatorReserved,
    Tracked,
    Entities,
    ResidentAssets,
    Allocations,
    UploadedBytes,
    DrawCalls,
    ReplaySteps,
}
impl PerfMetric {
    pub fn sample(self, f: &FrameSample) -> Measurement<u64> {
        use PerfMetric::*;
        match self {
            CpuWork => f.cpu_work_ns,
            Gpu => f.gpu_ns,
            PresentWait => f.present_wait_ns,
            FixedSim => f.fixed_sim_ns,
            AllocatorActive => f.vram.allocator_active,
            AllocatorReserved => f.vram.allocator_reserved,
            Tracked => f.vram.nara_tracked_bytes,
            Entities => f.entity_count,
            ResidentAssets => f.resident_assets,
            Allocations => f.allocations,
            UploadedBytes => f.uploaded_bytes,
            DrawCalls => f.draw_calls,
            ReplaySteps if f.replay_history_incomplete => {
                Measurement::Expired(ReasonCode::HistoryEvicted)
            }
            ReplaySteps => Measurement::Measured(f.replay_steps.into()),
        }
    }
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum Aggregation {
    Peak,
    P50,
    P95,
    P99,
    Sum,
    Count,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub struct MetricLimit {
    pub metric: PerfMetric,
    pub aggregation: Aggregation,
    pub maximum: u64,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct PerfBudgetSpec {
    pub warmup_frames: u32,
    pub sample_frames: u32,
    pub limits: Vec<MetricLimit>,
    pub min_gpu_coverage_bps: u16,
    pub max_hitches: Option<u32>,
    pub hitch_limits_ns: Option<[u64; 4]>,
}
impl PerfBudgetSpec {
    pub fn classify_hitch(&self, frame: &FrameSample) -> Option<HitchAttribution> {
        HitchAttribution::classify(frame, self.hitch_limits_ns.unwrap_or([16_666_667; 4]))
    }

    pub fn realtime() -> Self {
        Self {
            limits: vec![MetricLimit {
                metric: PerfMetric::CpuWork,
                aggregation: Aggregation::P95,
                maximum: 16_666_667,
            }],
            ..Default::default()
        }
    }
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum BudgetVerdict {
    Passed,
    Exceeded,
    InsufficientEvidence,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub struct BudgetCheck {
    pub limit: MetricLimit,
    pub observed: Option<u64>,
    pub verdict: BudgetVerdict,
}
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "snake_case")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfBudgetReport {
    pub capture_id: u64,
    pub revision: u64,
    pub measured_frames: u32,
    pub gpu_coverage_bps: u16,
    pub checks: Vec<BudgetCheck>,
    pub hitches: Vec<HitchAttribution>,
    pub verdict: BudgetVerdict,
}
/// Nearest rank on ascending observations.
pub fn percentile<T: Copy>(sorted: &[T], percent: usize) -> Option<T> {
    let i = (percent * sorted.len()).div_ceil(100).checked_sub(1)?;
    sorted.get(i).copied()
}
pub fn evaluate_budget(c: &PerfCapture, s: &PerfBudgetSpec) -> PerfBudgetReport {
    use BudgetVerdict::*;
    let frames = c.frames.get(s.warmup_frames as usize..).unwrap_or_default();
    let count = s.sample_frames as usize;
    let frames = if count == 0 {
        frames
    } else {
        &frames[..frames.len().min(count)]
    };
    let measured = frames.iter().filter(|f| f.gpu_ns.value().is_some()).count() as u64;
    let coverage = (measured * 10_000 / frames.len().max(1) as u64) as u16;
    let hitches: Vec<_> = frames.iter().filter_map(|f| s.classify_hitch(f)).collect();
    // A hitch limit covers every domain in every sampled frame, including measured zeroes.
    let missing_hitch_evidence = s.max_hitches.is_some()
        && frames.iter().any(|f| {
            [f.cpu_work_ns, f.fixed_sim_ns, f.gpu_ns, f.present_wait_ns]
                .iter()
                .any(|m| m.value().is_none())
        });
    let mut verdict = if missing_hitch_evidence
        || frames.is_empty()
        || frames.len() < count
        || coverage < s.min_gpu_coverage_bps
    {
        InsufficientEvidence
    } else if s.max_hitches.is_some_and(|n| hitches.len() > n as usize) {
        Exceeded
    } else {
        Passed
    };
    let checks = s
        .limits
        .iter()
        .map(|&limit| {
            let mut values: Vec<_> = frames
                .iter()
                .filter_map(|f| limit.metric.sample(f).value().copied())
                .collect();
            let observed =
                if values.is_empty() || values.len() != frames.len() || frames.len() < count {
                    None
                } else {
                    values.sort_unstable();
                    use Aggregation::*;
                    match limit.aggregation {
                        Peak => values.last().copied(),
                        P50 => percentile(&values, 50),
                        P95 => percentile(&values, 95),
                        P99 => percentile(&values, 99),
                        Count => Some(values.len() as u64),
                        Sum => values.into_iter().try_fold(0u64, u64::checked_add),
                    }
                };
            let result = match observed {
                None => InsufficientEvidence,
                Some(n) if n > limit.maximum => Exceeded,
                _ => Passed,
            };
            if result == InsufficientEvidence || verdict == Passed {
                verdict = result;
            }
            BudgetCheck {
                limit,
                observed,
                verdict: result,
            }
        })
        .collect();
    PerfBudgetReport {
        capture_id: c.capture_id,
        revision: c.revision,
        measured_frames: frames.len() as u32,
        gpu_coverage_bps: coverage,
        checks,
        hitches,
        verdict,
    }
}
