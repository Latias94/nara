//! Speculative state is visible to the next encoder, but only a completed,
//! published candidate may replace the protected sample.
use super::*;
use crate::{
    RenderFramePacket, RenderPresentationStamp, SamplingPoint,
    gpu::{
        HistoryTransactionId as Id, HistoryTransactionState as State, HistoryTransactions,
        HistoryVersionPoolConfig, ReconstructionMode, RenderPassRegistry, ResolvedAdmissionReport,
        TemporalReset, TemporalViewId,
    },
};

/// Reuse a budget fallback while only the active density changes. A warm history
/// must not fund a quality promotion that would replace its own protected versions.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct AdmittedCapacity {
    pub requested: crate::gpu::AdmissionOutcome,
    pub resolved: crate::gpu::AdmissionOutcome,
    pub budget: RenderMemoryBudget,
    pub max_scale: f32,
    pub min_scale: f32,
    pub bloom: Option<bool>,
}
#[derive(Clone, Copy)]
pub(in crate::gpu) struct Sample {
    pub capacity: Option<AdmittedCapacity>,
    pub point: SamplingPoint,
    pub mode: ReconstructionMode,
    pub ordinal: u64,
    pub cuts: ViewTemporalCuts,
    pub camera: ViewTemporalCamera,
    pub origin: [f64; 3],
    pub camera_origin_exempt: bool,
    pub entity: Entity,
    pub layers: RenderLayerMask,
}
impl Sample {
    pub fn reset(self, prev: Option<Self>) -> TemporalReset {
        let Some(p) = prev else {
            return TemporalReset::ALL;
        };
        if self.entity != p.entity
            || self.layers != p.layers
            || continuous_camera(
                (p.camera, p.origin, p.camera_origin_exempt),
                (self.camera, self.origin, self.camera_origin_exempt),
            )
            .is_none()
        {
            return TemporalReset::ALL;
        }
        let mut reset = TemporalReset::between(p.cuts, self.cuts);
        let spatial = |mode| {
            matches!(
                mode,
                ReconstructionMode::Identity | ReconstructionMode::Spatial
            )
        };
        reset.upscaler |= p.mode != self.mode && !(spatial(p.mode) && spatial(self.mode));
        reset
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Writer(TemporalViewId, Id);
struct Undo {
    textures: Vec<(PersistentTextureKey, Option<PersistentTextures>)>,
    camera: Option<TemporalState>,
    clock: Option<TargetCommit>,
}
struct HistoryLease {
    write: Arc<TextureLease>,
    committed: Arc<std::sync::atomic::AtomicUsize>,
    slot: usize,
}
struct Attempt {
    outcome: Arc<std::sync::atomic::AtomicU8>,
    id: Id,
    view: TemporalViewId,
    sample: Option<Sample>,
    reset: TemporalReset,
    stamp: RenderPresentationStamp,
    window: Option<nara_window::WindowId>,
    gpu: Option<GpuSubmission>,
    retired: bool,
    published: Option<bool>,
    registration: Option<crate::RenderImageRegistration>,
    undo: Option<Undo>,
    reads: Vec<Arc<TextureLease>>,
    leases: Vec<HistoryLease>,
}
pub(in crate::gpu) struct Journal {
    pub transactions: HistoryTransactions,
    live: Vec<Attempt>,
    accepted: HashMap<TemporalViewId, (Id, Sample)>,
    pub reports: Vec<ResolvedAdmissionReport>,
    pub steps: HashMap<RenderViewId, Vec<crate::gpu::AdmissionStep>>,
    pub pools: HashMap<RenderViewId, HistoryVersionPoolConfig>,
}
impl Journal {
    pub(super) fn new(epoch: GpuEpoch) -> Self {
        Self {
            transactions: HistoryTransactions::new(epoch),
            live: vec![],
            accepted: HashMap::new(),
            reports: vec![],
            steps: HashMap::new(),
            pools: HashMap::new(),
        }
    }
    pub fn previous(&self, view: TemporalViewId) -> Option<Sample> {
        self.live
            .iter()
            .rev()
            .find(|a| {
                !a.retired
                    && a.view == view
                    && self
                        .transactions
                        .get(a.id)
                        .is_some_and(|t| matches!(t.state, State::Pending(_)))
            })
            .and_then(|a| a.sample)
            .or_else(|| self.accepted.get(&view).map(|(_, s)| *s))
    }
    pub fn stage(
        &mut self,
        id: Id,
        view: TemporalViewId,
        sample: Option<Sample>,
        reset: TemporalReset,
        packet: &RenderFramePacket,
        outcome: Arc<std::sync::atomic::AtomicU8>,
    ) {
        self.live.push(Attempt {
            outcome,
            id,
            view,
            sample,
            reset,
            stamp: packet.presentation_stamp(),
            window: packet.presentation_window().map(|w| w.id),
            gpu: None,
            retired: false,
            published: None,
            registration: packet.image_registration().cloned(),
            undo: None,
            reads: vec![],
            leases: vec![],
        });
    }
    pub(super) fn writer(&self, gpu: &GpuSubmission, target: RenderTarget) -> Option<Writer> {
        self.live
            .iter()
            .rev()
            .find(|a| {
                a.view.target == target
                    && a.gpu.as_ref().is_some_and(|g| g.ticket() == gpu.ticket())
            })
            .map(|a| Writer(a.view, a.id))
    }
    fn active(&self, view: RenderViewId) -> Option<&Attempt> {
        self.live
            .iter()
            .rev()
            .find(|a| a.gpu.is_none() && a.view.view_id == view)
    }
    pub(super) fn identity(&self, view: RenderViewId) -> Option<TemporalViewId> {
        self.active(view).map(|a| a.view)
    }
    pub(super) fn reset(&self, view: RenderViewId) -> TemporalReset {
        self.active(view).map_or(TemporalReset::NONE, |a| a.reset)
    }
    pub(super) fn versions(&self, view: RenderViewId) -> usize {
        self.pools
            .get(&view)
            .map_or(2, |p| usize::from(p.version_count()))
    }
    pub(super) fn retire_targets(&mut self, predicate: &impl Fn(RenderTarget) -> bool) {
        self.retire_views(&|v| predicate(v.target));
    }
    pub(in crate::gpu) fn retire_views(&mut self, predicate: &impl Fn(TemporalViewId) -> bool) {
        self.accepted.retain(|v, _| !predicate(*v));
        for a in &mut self.live {
            if predicate(a.view) && a.gpu.is_some() {
                a.retired = true;
                a.published = Some(false);
                a.undo = None;
            }
        }
    }
    pub(super) fn writable(&self, lease: &Arc<TextureLease>) -> bool {
        !self.live.iter().any(|a| {
            a.leases.iter().any(|l| Arc::ptr_eq(lease, &l.write))
                || a.reads.iter().any(|l| Arc::ptr_eq(lease, l))
        })
    }
    pub fn reject_submission(&mut self, gpu: &GpuSubmission) {
        for a in &mut self.live {
            if a.gpu.as_ref().is_some_and(|g| g.ticket() == gpu.ticket()) {
                a.published = Some(false);
            }
        }
    }
    pub fn recorded(&mut self) {
        for a in &self.live {
            if a.gpu.is_none() {
                self.transactions.record(a.id);
            }
        }
    }
    pub fn submitted(
        &mut self,
        gpu: &GpuSubmission,
        targets: impl Iterator<Item = RenderTarget>,
        hooks: &mut dyn crate::gpu::HistoryHook,
    ) {
        let targets = targets.collect::<HashSet<_>>();
        for a in &mut self.live {
            if a.gpu.is_none() && targets.contains(&a.view.target) {
                if self.transactions.submit(a.id, gpu.ticket()) {
                    hooks.submitted(a.id, gpu.ticket());
                }
                a.gpu = Some(gpu.clone());
            }
        }
    }
    // Reused image producers report the original production stamp. Keep the new
    // receipt on this submission so late registration loss still reaches consumers.
    pub fn reuse_production(&mut self, packet: &RenderFramePacket) {
        for a in &mut self.live {
            if a.gpu.is_none()
                && a.view.target == packet.temporal_target()
                && packet.view_settlement(a.view.view_id).is_some()
            {
                a.stamp = packet.presentation_stamp();
            }
        }
    }
    pub fn publish(&mut self, frame: &RenderFramePacket, success: bool) {
        for a in &mut self.live {
            if a.stamp == frame.presentation_stamp()
                && a.view.target == frame.temporal_target()
                && frame.view_settlement(a.view.view_id).is_some()
                && (!success || a.window.is_none())
            {
                a.published = Some(success);
            }
        }
    }
}
impl GpuFrameResources {
    // Capture leases immediately after submit, even if a later device check fails
    // before the provisional state is installed by finish_history.
    pub(super) fn checkpoint_history(&mut self, submission: &GpuSubmission, provisional: bool) {
        for a in &mut self.journal.live {
            if a.gpu
                .as_ref()
                .is_none_or(|g| g.ticket() != submission.ticket())
            {
                continue;
            }
            let writer = Some(Writer(a.view, a.id));
            let mut textures = Vec::new();
            for (key, entry) in &mut self.pending_persistent {
                if key.target != a.view.target || key.view != a.view.view_id {
                    continue;
                }
                if entry.last_written != 0 {
                    a.reads.push(entry.textures[entry.previous].clone());
                }
                if entry.written {
                    entry.writer = writer;
                    a.leases.push(HistoryLease {
                        write: entry.textures[entry.current].clone(),
                        committed: entry.committed.clone(),
                        slot: entry.current,
                    });
                    textures.push((*key, self.persistent.get(key).cloned()));
                }
            }
            if provisional {
                if let Some(camera) = self.pending_temporal.get_mut(&a.view.view_id) {
                    camera.writer = writer;
                }
                a.undo = Some(Undo {
                    textures,
                    camera: self.temporal.get(&a.view.view_id).cloned(),
                    clock: self.target_commits.get(&a.view.target).cloned(),
                });
            }
        }
    }
    pub(in crate::gpu) fn settle_views(
        &mut self,
        passes: &mut RenderPassRegistry,
        cancel_recording: bool,
        lost: bool,
    ) {
        let j = &mut self.journal;
        for (window, stamp, ok) in passes.receipts.drain(..) {
            for a in &mut j.live {
                if a.window == Some(window) && a.stamp == stamp {
                    a.published = Some(ok);
                }
            }
        }
        for a in &j.live {
            let status = a.gpu.as_ref().map(GpuSubmission::status);
            if lost
                || a.retired
                || (cancel_recording && status.is_none())
                || a.published == Some(false)
                || a.registration.as_ref().is_some_and(|r| !r.is_live())
                || matches!(
                    status,
                    Some(GpuWorkStatus::Cancelled | GpuWorkStatus::Failed)
                )
            {
                j.transactions.abort(a.id, passes);
            } else if status == Some(GpuWorkStatus::Complete)
                && a.published == Some(true)
                && j.transactions.commit(a.id, passes)
            {
                for lease in &a.leases {
                    lease
                        .committed
                        .store(lease.slot, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(sample) = a.sample {
                    let same = |v: &TemporalViewId| {
                        v.view_id == a.view.view_id && v.target == a.view.target
                    };
                    if !j
                        .accepted
                        .iter()
                        .any(|(v, (id, _))| same(v) && id.serial > a.id.serial)
                    {
                        j.accepted.retain(|v, _| !same(v));
                        j.accepted.insert(a.view, (a.id, sample));
                    }
                }
                a.outcome.store(1, std::sync::atomic::Ordering::Release);
            }
        }
        // Unwind speculative descendants first, even when the GPU still owns their leases.
        for a in j.live.iter_mut().rev() {
            if !matches!(
                j.transactions.get(a.id).map(|t| t.state),
                Some(State::Aborted(_))
            ) {
                continue;
            }
            a.outcome.store(2, std::sync::atomic::Ordering::Release);
            if let Some(undo) = a.undo.take() {
                let writer = Some(Writer(a.view, a.id));
                for (key, entry) in undo.textures {
                    if self
                        .persistent
                        .get(&key)
                        .is_some_and(|v| v.writer == writer)
                    {
                        self.persistent.remove(&key);
                        if let Some(entry) = entry {
                            self.persistent.insert(key, entry);
                        }
                    }
                }
                if self
                    .temporal
                    .get(&a.view.view_id)
                    .is_some_and(|c| c.writer == writer)
                {
                    self.temporal.remove(&a.view.view_id);
                    if let Some(camera) = undo.camera {
                        self.temporal.insert(a.view.view_id, camera);
                    }
                }
                if let Some(commit) = self.target_commits.get_mut(&a.view.target)
                    && commit.writer == writer
                {
                    let seq = commit.sequence;
                    let survivor =
                        self.persistent
                            .iter()
                            .find_map(|(key, entry)| {
                                (key.target == a.view.target && entry.last_written >= seq)
                                    .then_some(if entry.last_written == seq {
                                        entry.writer
                                    } else {
                                        None
                                    })
                            })
                            .or_else(|| {
                                self.temporal.values().find_map(|state| {
                                    (state.sample.target == a.view.target
                                        && state.sample.submission_sequence >= seq)
                                        .then_some(if state.sample.submission_sequence == seq {
                                            state.writer
                                        } else {
                                            None
                                        })
                                })
                            });
                    if let Some(next_writer) = survivor {
                        commit.writer = next_writer;
                    } else {
                        self.target_commits.remove(&a.view.target);
                        if let Some(clock) = undo.clock {
                            self.target_commits.insert(a.view.target, clock);
                        }
                    }
                }
            }
        }
        #[cfg(not(target_family = "wasm"))]
        for a in &j.live {
            if let Some(t) = j.transactions.get(a.id) {
                passes.settle_native(
                    a.id,
                    t.state,
                    lost || a.gpu.as_ref().is_none_or(GpuSubmission::retired),
                );
            }
        }
        j.live.retain(|a| {
            (!lost && a.gpu.as_ref().is_some_and(|g| !g.retired()))
                || !j.transactions.retire(a.id, passes)
        });
        if lost {
            j.accepted.clear();
        }
    }
}
