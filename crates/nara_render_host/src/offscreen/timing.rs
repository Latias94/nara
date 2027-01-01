//! Steady-state budgets and bounded CPU and GPU timing histories.

use super::*;
#[cfg(feature = "timestamp-support")]
use nara_render_core::gpu::GpuPassTiming;

/// Inclusive limits across all targets in one steady-state submission. The default is unbounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteadyStateBudget {
    pub max_buffer_creations: u64,
    pub max_texture_creations: u64,
    pub max_bind_group_creations: u64,
    pub max_pipeline_creations: u64,
    pub max_uploaded_bytes_per_frame: u64,
    pub max_dirty_draw_slots: usize,
}

impl Default for SteadyStateBudget {
    fn default() -> Self {
        Self {
            max_buffer_creations: u64::MAX,
            max_texture_creations: u64::MAX,
            max_bind_group_creations: u64::MAX,
            max_pipeline_creations: u64::MAX,
            max_uploaded_bytes_per_frame: u64::MAX,
            max_dirty_draw_slots: usize::MAX,
        }
    }
}

#[cfg(all(test, not(feature = "gpu-resource-stats")))]
#[test]
fn disabled_stats_cannot_certify_a_finite_budget() {
    let budget = SteadyStateBudget {
        max_texture_creations: 0,
        ..Default::default()
    };
    assert!(matches!(
        budget.check(1, Default::default()),
        Err(OffscreenRunnerError::StatsUnavailable)
    ));
    SteadyStateBudget::default()
        .check(1, Default::default())
        .unwrap();
    assert!(!OffscreenRunnerConfig::default().collect_timings);
}

impl SteadyStateBudget {
    /// Checks a submission report at the given frame index.
    pub fn check(
        &self,
        frame_index: u64,
        work: WgpuNativeWorkStats,
    ) -> Result<(), OffscreenRunnerError> {
        if !cfg!(feature = "gpu-resource-stats") && *self != Self::default() {
            return Err(OffscreenRunnerError::StatsUnavailable);
        }
        for (metric, actual, max) in [
            (
                "buffer creations",
                work.created_buffer_calls,
                self.max_buffer_creations,
            ),
            (
                "texture creations",
                work.created_texture_calls,
                self.max_texture_creations,
            ),
            (
                "bind group creations",
                work.total_bind_group_calls(),
                self.max_bind_group_creations,
            ),
            (
                "pipeline creations",
                work.created_pipeline_calls,
                self.max_pipeline_creations,
            ),
            (
                "uploaded bytes",
                work.total_uploaded_bytes,
                self.max_uploaded_bytes_per_frame,
            ),
            (
                "dirty draw slots",
                work.dirty_draw_slots as u64,
                self.max_dirty_draw_slots as u64,
            ),
        ] {
            if actual > max {
                return Err(OffscreenRunnerError::SteadyBudgetExceeded {
                    frame_index,
                    metric,
                    actual,
                    max,
                });
            }
        }
        Ok(())
    }
}

impl OffscreenRunner {
    /// Controls sample collection for subsequent frames and preserves existing samples.
    pub fn set_collect_timings(&mut self, collect: bool) {
        self.config.collect_timings = collect;
    }

    /// Discards timing samples and frees their storage.
    pub fn clear_timings(&mut self) {
        self.samples = TimingSamples::default();
    }

    /// Summarizes successful steady submissions and their completed timestamp samples.
    pub fn timing_summary(&self) -> OffscreenTimingSummary {
        self.samples.summarize()
    }
}

pub use nara_render_settings::OffscreenDurationSummary;

#[cfg(feature = "timestamp-support")]
#[derive(Debug, Clone, PartialEq)]
pub struct OffscreenPassSummary {
    pub target: RenderTarget,
    pub id: PassId,
    pub duration: OffscreenDurationSummary,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct OffscreenTimingSummary {
    /// Number of steady samples evicted since the last explicit reset.
    pub dropped_timing_samples: u64,
    /// Zero-based steady sample indices, inclusive.
    pub retained_range: Option<std::ops::RangeInclusive<u64>>,
    /// CPU time includes submission and, for `step`, runtime update. GPU waits are excluded.
    pub cpu: Option<OffscreenDurationSummary>,
    #[cfg(feature = "timestamp-support")]
    pub gpu: Option<OffscreenDurationSummary>,
    /// Timings grouped by target and pass ID in order of first appearance in the compiled graph.
    #[cfg(feature = "timestamp-support")]
    pub passes: Vec<OffscreenPassSummary>,
    /// Inclusive GPU durations for subpasses and targetless submission passes, grouped by label.
    /// Each submission contributes one sum per label. Missing timestamps are skipped.
    #[cfg(feature = "timestamp-support")]
    pub scope_timings: BTreeMap<String, OffscreenDurationSummary>,
}

impl fmt::Display for OffscreenTimingSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn write_duration(
            f: &mut fmt::Formatter<'_>,
            summary: Option<OffscreenDurationSummary>,
        ) -> fmt::Result {
            match summary {
                Some(summary) => write!(f, "{summary}"),
                None => f.write_str("unavailable"),
            }
        }

        f.write_str("CPU frame: ")?;
        write_duration(f, self.cpu)?;
        #[cfg(feature = "timestamp-support")]
        {
            f.write_str(" | GPU total: ")?;
            write_duration(f, self.gpu)?;
            for pass in &self.passes {
                write!(
                    f,
                    "\n  {:?} / {:<30} {}",
                    pass.target, pass.id.0, pass.duration
                )?;
            }
            for (label, duration) in &self.scope_timings {
                write!(f, "\n    scope / {label:<30} {duration}")?;
            }
        }
        Ok(())
    }
}

const TIMING_CAPACITY: usize = 100_000;

#[cfg(feature = "timestamp-support")]
#[derive(Default)]
struct TimingSeries(VecDeque<(u64, Duration)>);
#[cfg(feature = "timestamp-support")]
impl TimingSeries {
    fn retain_from(&mut self, first: u64) -> bool {
        while self.0.front().is_some_and(|(index, _)| *index < first) {
            self.0.pop_front();
        }
        !self.0.is_empty()
    }
    fn summary(&self) -> Option<OffscreenDurationSummary> {
        OffscreenDurationSummary::from_samples(&self.0.iter().map(|(_, d)| *d).collect::<Vec<_>>())
    }
}
#[derive(Default)]
pub(super) struct TimingSamples {
    dropped: u64,
    cpu: VecDeque<Duration>,
    #[cfg(feature = "timestamp-support")]
    gpu: TimingSeries,
    #[cfg(feature = "timestamp-support")]
    scopes: BTreeMap<&'static str, TimingSeries>,
    #[cfg(feature = "timestamp-support")]
    passes: Vec<(RenderTarget, PassId, TimingSeries)>,
}

impl TimingSamples {
    pub(super) fn record_cpu(&mut self, elapsed: Duration) {
        if self.cpu.len() == TIMING_CAPACITY {
            self.cpu.pop_front();
            self.dropped += 1;
            #[cfg(feature = "timestamp-support")]
            {
                self.gpu.retain_from(self.dropped);
                self.scopes.retain(|_, s| s.retain_from(self.dropped));
                self.passes
                    .retain_mut(|(_, _, s)| s.retain_from(self.dropped));
            }
        }
        self.cpu.push_back(elapsed);
    }
    fn current_index(&self) -> u64 {
        self.dropped + self.cpu.len().saturating_sub(1) as u64
    }

    #[cfg(feature = "timestamp-support")]
    pub(super) fn record_gpu(&mut self, renderer: &Renderer, ticket: SubmissionTicket) {
        let Some((timing, passes)) = renderer.gpu_timings_for_submission(ticket) else {
            return;
        };
        let index = self.current_index();
        self.gpu.0.push_back((index, timing.duration));
        if let Some(timings) = passes {
            // Use this ticket's tree. The latest completed sample may belong to another frame.
            self.record_scopes(
                timings
                    .scopes()
                    .flat()
                    .iter()
                    .map(|scope| (scope.kind, scope.target, scope.gpu_duration)),
            );
            self.record_passes(&timings.passes);
        }
    }

    #[cfg(feature = "timestamp-support")]
    fn record_passes(&mut self, passes: &[GpuPassTiming]) {
        let index = self.current_index();
        for pass in passes {
            if let Some(duration) = pass.duration {
                if let Some((_, _, samples)) = self
                    .passes
                    .iter_mut()
                    .find(|(target, id, _)| *target == pass.target && *id == pass.id)
                {
                    samples.0.push_back((index, duration));
                } else {
                    self.passes.push((
                        pass.target,
                        pass.id,
                        TimingSeries(VecDeque::from([(index, duration)])),
                    ));
                }
            }
        }
    }

    #[cfg(feature = "timestamp-support")]
    fn record_scopes(
        &mut self,
        scopes: impl Iterator<Item = (GpuScopeKind, Option<RenderTarget>, Option<Duration>)>,
    ) {
        let mut frame = BTreeMap::<_, Duration>::new();
        for scope in scopes {
            match scope {
                (GpuScopeKind::Subpass(label), _, Some(elapsed))
                | (GpuScopeKind::Pass(PassId(label)), None, Some(elapsed)) => {
                    *frame.entry(label).or_default() += elapsed;
                }
                _ => {}
            }
        }
        for (label, elapsed) in frame {
            let index = self.current_index();
            self.scopes
                .entry(label)
                .or_default()
                .0
                .push_back((index, elapsed));
        }
    }

    fn summarize(&self) -> OffscreenTimingSummary {
        OffscreenTimingSummary {
            dropped_timing_samples: self.dropped,
            retained_range: (!self.cpu.is_empty()).then(|| self.dropped..=self.current_index()),
            cpu: OffscreenDurationSummary::from_samples(
                &self.cpu.iter().copied().collect::<Vec<_>>(),
            ),
            #[cfg(feature = "timestamp-support")]
            gpu: self.gpu.summary(),
            #[cfg(feature = "timestamp-support")]
            scope_timings: self
                .scopes
                .iter()
                .filter_map(|(&label, samples)| Some((label.to_owned(), samples.summary()?)))
                .collect(),
            #[cfg(feature = "timestamp-support")]
            passes: self
                .passes
                .iter()
                .filter_map(|(target, id, samples)| {
                    Some(OffscreenPassSummary {
                        target: *target,
                        id: *id,
                        duration: samples.summary()?,
                    })
                })
                .collect(),
        }
    }
}

#[cfg(all(test, feature = "timestamp-support"))]
mod scope_tests {
    use super::*;

    #[test]
    fn submission_passes_are_reported_once_without_duplicating_targeted_passes() {
        let mut samples = TimingSamples::default();
        let pass = GpuPassTiming {
            target: RenderTarget::PrimaryWindow,
            id: PassId("3d.decals"),
            start_offset: None,
            duration: Some(Duration::from_millis(3)),
        };
        let submission = GpuScopeKind::Pass(PassId("world.hydrology"));
        let elapsed = Duration::from_millis(2);
        samples.record_scopes(
            [
                (submission, None, Some(elapsed)),
                (GpuScopeKind::Pass(PassId("world.missing")), None, None),
                (
                    GpuScopeKind::Pass(pass.id),
                    Some(pass.target),
                    pass.duration,
                ),
            ]
            .into_iter(),
        );
        samples.record_passes(&[pass]);

        let summary = samples.summarize();
        assert_eq!(summary.scope_timings.len(), 1);
        assert_eq!(summary.scope_timings["world.hydrology"].median, elapsed);
        assert_eq!(summary.passes.len(), 1);
        assert_eq!(summary.passes[0].target, pass.target);
        assert_eq!(summary.passes[0].id, pass.id);
        assert_eq!(Some(summary.passes[0].duration.median), pass.duration);
    }

    #[test]
    fn nested_scopes_count_once_per_measured_frame() {
        let mut samples = TimingSamples::default();
        let empty = samples.summarize().to_string();
        assert_eq!(empty, "CPU frame: unavailable | GPU total: unavailable");
        for ms in 1..=20 {
            let scope = GpuScopeKind::Subpass("nara.test.child");
            samples.record_scopes(
                [
                    (GpuScopeKind::Frame, None, Some(Duration::from_secs(1))),
                    (
                        scope,
                        Some(RenderTarget::PrimaryWindow),
                        Some(Duration::from_millis(ms)),
                    ),
                    (scope, None, Some(Duration::from_millis(1))),
                    (GpuScopeKind::Subpass("nara.test.missing"), None, None),
                ]
                .into_iter(),
            );
        }
        let summary = samples.summarize();
        assert_eq!(summary.scope_timings.len(), 1);
        let stats = summary.scope_timings["nara.test.child"];
        assert_eq!(stats.samples, 20);
        assert_eq!(stats.median, Duration::from_micros(11500));
        assert_eq!(stats.p95, Duration::from_millis(20));
        assert!((stats.mean_ms - 11.5).abs() < 1e-9);
        assert!(
            summary
                .to_string()
                .starts_with(&format!("{empty}\n    scope / nara.test.child"))
        );
        assert!(summary.to_string().ends_with(&stats.to_string()));
    }
}

#[test]
fn steady_timings_slide_without_clearing_or_retaining_sparse_old_scopes() {
    let mut samples = TimingSamples::default();
    samples.record_cpu(Duration::from_secs(5));
    #[cfg(feature = "timestamp-support")]
    samples.record_scopes(std::iter::once((
        GpuScopeKind::Subpass("old"),
        None,
        Some(Duration::ZERO),
    )));
    for ns in 1..=100_001 {
        samples.record_cpu(Duration::from_nanos(ns));
    }
    let summary = samples.summarize();
    assert_eq!(summary.dropped_timing_samples, 2);
    assert_eq!(summary.retained_range, Some(2..=100_001));
    let cpu = summary.cpu.unwrap();
    assert_eq!(cpu.samples, 100_000);
    assert_eq!(cpu.min, Duration::from_nanos(2));
    assert_eq!(cpu.max, Duration::from_nanos(100_001));
    #[cfg(feature = "timestamp-support")]
    assert!(summary.scope_timings.is_empty());
}
