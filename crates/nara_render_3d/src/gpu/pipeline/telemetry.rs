use super::{DrawLayer, PassPipeline};
use crate::gpu::reflectance::SurfaceReplay;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Default)]
pub struct PassPsoStats {
    /// Calls to create a render pipeline. Queueing and layout errors are not attempts.
    pub attempts: usize,
    pub validated: usize,
    pub failed: usize,
    /// Successful physical cache lookups, excluding validation polling and inventory checks.
    pub cache_hits: usize,
    /// Time in pipeline creation, excluding asynchronous error-scope latency.
    pub compile_ns: u128,
    pub longest_compile_ns: u128,
}

type Counts = BTreeMap<&'static str, usize>;
type ByPass = BTreeMap<&'static str, PassPsoStats>;

#[derive(Clone, Debug, Default)]
pub struct FramePsoStats {
    /// Most recent capability rejection for each pass in this frame.
    pub skipped: BTreeMap<&'static str, super::PipelineSkip3d>,
    pub stock_draw_misses: usize,
    pub custom_missing_keys: usize,
    pub replay_missing_keys: usize,
    pub unexpected_fallback_draws: usize,
    pub prewarm_creations_by_pass: Counts,
    pub creations_by_pass: Counts,
    /// Events observed this frame, including completions dispatched in earlier frames.
    pub frame: ByPass,
    /// Events since creation of the current device pipelines, including offline prewarm.
    pub epoch: ByPass,
}

impl crate::gpu::Gpu3dPass {
    pub fn frame_pso_stats(&self) -> FramePsoStats {
        let mut stats = self
            .gpu
            .as_ref()
            .map(|gpu| {
                let pipelines = &gpu.pipelines;
                let mut stats = pipelines.stats.clone();
                let totals = pipelines
                    .telemetry
                    .ledger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                stats.epoch.clone_from(&totals.epoch);
                stats.frame.clone_from(&totals.frame);
                stats.creations_by_pass.clone_from(&totals.draw);
                stats.prewarm_creations_by_pass.clone_from(&totals.warm);
                stats
            })
            .unwrap_or_default();
        stats.skipped.extend(&*self.view_skips.borrow());
        stats
    }
}

#[derive(Default)]
struct Ledger {
    epoch: ByPass,
    frame: ByPass,
    warm: Counts,
    draw: Counts,
}

impl Ledger {
    fn update(&mut self, name: &'static str, event: impl Fn(&mut PassPsoStats)) {
        event(self.frame.entry(name).or_default());
        event(self.epoch.entry(name).or_default());
    }
}

#[derive(Default, Clone)]
pub(super) struct Telemetry {
    ledger: Arc<Mutex<Ledger>>,
    probes: Arc<HashSet<super::ProbeDemand>>,
}

impl Telemetry {
    pub(super) fn name(&self, pass: PassPipeline, digest: Option<[u8; 32]>) -> &'static str {
        match pass {
            PassPipeline::Mesh(_, _, _, DrawLayer::Oit, ..) => "oit",
            PassPipeline::Mesh(..) if self.probes.contains(&(pass, digest)) => "probe",
            PassPipeline::Mesh(..) => "mesh",
            PassPipeline::Depth(..) => "depth",
            PassPipeline::Shadow(..) => "shadow",
            PassPipeline::SurfaceReplay(_, _, SurfaceReplay::Reactive, _) => "reactive",
            PassPipeline::SurfaceReplay(_, _, SurfaceReplay::Normals, _) => "normals",
            PassPipeline::SurfaceReplay(
                _,
                _,
                SurfaceReplay::Reflectance | SurfaceReplay::Center,
                _,
            ) => "reflectance",
            PassPipeline::Motion(..) => "motion",
            PassPipeline::Outline(..) => "outline",
            PassPipeline::MToonOutline(..) => "mtoon_outline",
            PassPipeline::XRaySilhouette(..) => "xray_silhouette",
            PassPipeline::BloomMask(..) => "bloom_mask",
            PassPipeline::Wireframe(..) => "wireframe",
            PassPipeline::Sky(..) => "sky",
        }
    }
    pub(super) fn begin_frame(&mut self) {
        self.probes = Default::default();
        let mut totals = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        totals.frame.clear();
        totals.draw.clear();
        totals.warm.clear();
    }
    pub(super) fn hit(&self, pass: PassPipeline, digest: Option<[u8; 32]>) {
        let name = self.name(pass, digest);
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(name, |s| s.cache_hits += 1);
    }
    pub(super) fn batch(&self, warm: bool, digest: Option<[u8; 32]>) -> Batch {
        Batch {
            telemetry: self.clone(),
            warm,
            digest,
            attempted: Default::default(),
        }
    }
}

impl super::Pipelines {
    pub(in crate::gpu) fn effect_outcome(
        &self,
        name: &'static str,
        cold: bool,
        outcome: crate::PsoPrewarmOutcome,
        ns: u128,
    ) {
        use crate::PsoPrewarmOutcome::*;
        let mut ledger = self
            .telemetry
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let hit = cold && matches!(outcome, Resident { cache_hit: true });
        let created = cold && !hit && !matches!(outcome, Unsupported | WaitingAssets);
        if created {
            *ledger.warm.entry(name).or_default() += 1;
        }
        ledger.update(name, |stats| {
            if created {
                stats.attempts += 1;
                stats.compile_ns += ns;
                stats.longest_compile_ns = stats.longest_compile_ns.max(ns);
            }
            if hit {
                stats.cache_hits += 1;
            } else if matches!(outcome, Resident { .. }) {
                stats.validated += 1;
            } else if outcome == Failed {
                stats.failed += 1;
            }
        });
    }

    pub(in crate::gpu) fn probe_demands(
        &mut self,
        demands: impl Iterator<Item = super::ProbeDemand>,
    ) {
        let mut demands = demands.peekable();
        if demands.peek().is_some() {
            Arc::make_mut(&mut self.telemetry.probes).extend(demands);
        }
    }
}

// A validation scope may fail before any pipeline is created. Associate only actual
// device calls with its result, including calls made by a native replacement worker.
#[derive(Clone)]
pub(super) struct Batch {
    telemetry: Telemetry,
    warm: bool,
    digest: Option<[u8; 32]>,
    attempted: Arc<Mutex<Vec<&'static str>>>,
}

impl Batch {
    pub(super) fn create<T>(&self, pass: PassPipeline, create: impl FnOnce() -> T) -> T {
        let name = self.telemetry.name(pass, self.digest);
        let start = nara_app::profiling::TraceInstant::now();
        let result = create();
        let ns = start.elapsed().as_nanos();
        self.attempted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(name);
        let mut totals = self
            .telemetry
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let counts = if self.warm {
            &mut totals.warm
        } else {
            &mut totals.draw
        };
        *counts.entry(name).or_default() += 1;
        totals.update(name, |s| {
            s.attempts += 1;
            s.compile_ns += ns;
            s.longest_compile_ns = s.longest_compile_ns.max(ns);
        });
        result
    }
    pub(super) fn settle(&self, success: bool) {
        let mut attempts = self.attempted.lock().unwrap_or_else(|e| e.into_inner());
        let mut totals = self
            .telemetry
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for name in attempts.drain(..) {
            totals.update(name, |s| {
                if success {
                    s.validated += 1
                } else {
                    s.failed += 1
                }
            });
        }
    }
}
