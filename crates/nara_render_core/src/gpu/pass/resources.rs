pub(in crate::gpu) mod journal;
use crate::gpu::GpuAllocationId;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use glam::{DVec2, DVec3};
use nara_core::{Mat4, RenderLayerMask, Vec3};
use nara_ecs::{Entity, bevy_ecs::world::WorldId};

use crate::{RenderFrameSourceGeneration, RenderTarget, RenderViewId};

use crate::gpu::{
    FrameRingBuffer, GpuContext, GpuEpoch, GpuImageCache, GpuMeshCache, GpuSubmission,
    GpuWorkStatus, PooledTextureDescriptor, RenderMemoryBudget, ResidencyBindGroupCache,
    SamplerCache, TextureCache, TextureLease, ViewFrameContext3d, WgpuNativeWorkStats,
    WgpuRenderError,
    mesh_asset::{MeshKey, Vertex},
    work::GpuBoundary,
};

use super::fields::SubmissionFields;

const HISTORY_IDLE_FRAMES: u64 = 4;
const SAFETY_MAX_HISTORY_PAIRS: usize = 1024;
pub(super) const ACTIVE_ASSET_CEILING: usize = 16_384;

#[derive(Hash, Clone, Debug, PartialEq, Eq)]
pub(in crate::gpu) struct HistoryGroup {
    pub requests: Vec<(PersistentTextureKey, PooledTextureDescriptor)>,
    pub optional: bool,
}

/// A named history allocation within one render view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PersistentTextureKey {
    pub view: RenderViewId,
    pub slot: &'static str,
    pub target: RenderTarget,
}

/// The last submitted history and this frame's writable destination.
pub struct PersistentTexturePair<'a> {
    pub prev: Option<&'a wgpu::TextureView>,
    pub current: &'a wgpu::TextureView,
    pub prev_residency: Option<GpuAllocationId>,
    pub current_residency: GpuAllocationId,
    pub history_valid: bool,
}

#[derive(Clone)]
struct PersistentTextures {
    writer: Option<journal::Writer>,
    textures: Vec<Arc<TextureLease>>,
    // Shared by speculative copies and Undo snapshots of this exact allocation set.
    committed: Arc<std::sync::atomic::AtomicUsize>,
    previous: usize,
    identity: Option<crate::gpu::TemporalViewId>,
    current: usize,
    temporal_generation: u64,
    last_written: u64,
    optional: bool,
    written: bool,
}

impl PersistentTextures {
    fn discard(self) {
        for lease in self.textures {
            lease.discard();
        }
    }
}

/// Temporal inputs for the current view, based on its last submitted frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTemporalContext {
    pub prev_world_to_clip: Mat4,
    pub prev_relative_world_to_clip: Mat4,
    pub prev_origin: Vec3,
    pub prev_forward: Vec3,
    /// Absolute world coordinate of the current local frame origin.
    pub world_origin_offset: [f64; 3],
    /// Elapsed simulation seconds retained at full clock precision.
    pub time_seconds: f64,
    pub delta_seconds: f32,
    /// Advances with consecutive view samples, including camera cuts.
    pub frame_index: u32,
    /// Previous geometry and camera samples are discontinuous.
    pub reset_geometry: bool,
    /// Previous lighting samples are discontinuous. Also set on geometry resets.
    pub reset_lighting: bool,
    /// Logical destination whose camera and texture history this view uses.
    pub target: RenderTarget,
    /// Consecutive commits of this target, independent of queue submission order.
    pub target_sequence: u64,
}

impl ViewTemporalContext {
    /// Expresses the prior camera in the shifted local basis while preserving its relative
    /// projection and history validity.
    pub fn apply_origin_rebase(&mut self, delta: Vec3) {
        let delta = delta.as_dvec3();
        self.prev_origin = (self.prev_origin.as_dvec3() - delta).as_vec3();
        self.prev_world_to_clip = absolute_clip(self.prev_relative_world_to_clip, self.prev_origin);
        self.world_origin_offset = (DVec3::from_array(self.world_origin_offset) + delta).to_array();
    }

    #[must_use]
    pub fn world_position_f64(&self, local: Vec3) -> DVec3 {
        DVec3::from_array(self.world_origin_offset) + local.as_dvec3()
    }

    #[must_use]
    pub fn world_xz_f64(&self, local: Vec3) -> DVec2 {
        let position = self.world_position_f64(local);
        DVec2::new(position.x, position.z)
    }
}

fn absolute_clip(relative: Mat4, origin: Vec3) -> Mat4 {
    let mut clip = relative;
    clip.w_axis = (relative.as_dmat4() * (-origin.as_dvec3()).extend(1.0)).as_vec4();
    clip
}

pub use nara_render_settings::{ViewTemporalCamera, ViewTemporalCuts};

#[derive(Clone, Copy)]
pub(super) struct TemporalSample {
    pub(super) window_generation: Option<(u64, Option<u64>, u64)>,
    pub(super) source: RenderFrameSourceGeneration,
    pub(super) target: RenderTarget,
    pub(super) submission_sequence: u64,
    pub(super) camera_entity: Entity,
    pub(super) layers: RenderLayerMask,
    pub(super) camera: ViewTemporalCamera,
    pub(super) camera_origin_exempt: bool,
    pub(super) world_origin_offset: [f64; 3],
    pub(super) cuts: ViewTemporalCuts,
    pub(super) time_seconds: f64,
    pub(super) delta_seconds: f32,
    pub(super) has_clock: bool,
}

#[derive(Clone)]
struct TemporalState {
    writer: Option<journal::Writer>,
    sample: TemporalSample,
    context: ViewTemporalContext,
    reset_generation: u64,
    dejittered: bool,
}

fn continuous_camera(
    (mut prev, prior_origin, was_exempt): (ViewTemporalCamera, [f64; 3], bool),
    (current, origin, exempt): (ViewTemporalCamera, [f64; 3], bool),
) -> Option<ViewTemporalCamera> {
    let delta = if exempt {
        DVec3::ZERO
    } else {
        DVec3::from_array(origin) - DVec3::from_array(prior_origin)
    };
    if was_exempt != exempt
        || prev.viewport != current.viewport
        || prev.extent != current.extent
        || prev.projection_changed(&current, delta.to_array())
        || prev.forward.dot(current.forward) < 0.5
        || prev.right.dot(current.right) < 0.5
    {
        return None;
    }
    if delta != DVec3::ZERO {
        prev.position = (prev.position.as_dvec3() - delta).as_vec3();
        prev.world_to_clip = absolute_clip(prev.relative_world_to_clip, prev.position);
    }
    (prev.position.distance_squared(current.position) <= 1024.).then_some(prev)
}
impl TemporalSample {
    fn context(&self, previous: Option<&Self>, frame_index: u32) -> ViewTemporalContext {
        let previous_camera = previous
            .filter(|p| p.window_generation == self.window_generation)
            .and_then(|p| {
                continuous_camera(
                    (p.camera, p.world_origin_offset, p.camera_origin_exempt),
                    (
                        self.camera,
                        self.world_origin_offset,
                        self.camera_origin_exempt,
                    ),
                )
            });
        let reset_geometry = previous_camera.is_none()
            || previous.is_some_and(|p| p.cuts.geometry != self.cuts.geometry);
        let previous_camera = previous_camera
            .filter(|_| !reset_geometry)
            .unwrap_or(self.camera);
        let time_seconds = self.time_seconds;
        let delta_seconds = match previous {
            Some(prev) if self.has_clock && prev.has_clock => {
                (time_seconds - prev.time_seconds).max(0.0) as f32
            }
            _ => self.delta_seconds.max(0.0),
        };
        ViewTemporalContext {
            prev_world_to_clip: previous_camera.world_to_clip,
            prev_relative_world_to_clip: previous_camera.relative_world_to_clip,
            prev_origin: previous_camera.position,
            prev_forward: previous_camera.forward,
            world_origin_offset: self.world_origin_offset,
            time_seconds,
            delta_seconds,
            frame_index,
            reset_geometry,
            reset_lighting: reset_geometry
                || previous.is_some_and(|prev| self.cuts.lighting != prev.cuts.lighting),
            target: self.target,
            target_sequence: self.submission_sequence,
        }
    }
}

type HistoryPlan = HashMap<PersistentTextureKey, PooledTextureDescriptor>;

#[derive(Default, Clone)]
struct TargetDemand {
    bytes: u64,
    surface_pixels: u64,
}

#[derive(Default, Clone)]
struct TargetCommit {
    writer: Option<journal::Writer>,
    sequence: u64,
    count: u64,
    demand: TargetDemand,
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    pub(in crate::gpu) journal: journal::Journal,
    pub(in crate::gpu) uploads: FrameRingBuffer,
    pub(in crate::gpu) images: GpuImageCache,
    pub(super) samplers: SamplerCache,
    pub(super) meshes: Option<GpuMeshCache<MeshKey>>,
    pub(super) mesh_vertices: Vec<Vertex>,
    pub(in crate::gpu) residency_bind_groups: ResidencyBindGroupCache,
    pub(in crate::gpu) frame: u64,
    pub(super) view_frame_context_3d: HashMap<RenderViewId, ViewFrameContext3d>,
    pub(in crate::gpu) textures: TextureCache,
    persistent_textures: TextureCache,
    pub(in crate::gpu) submission_fields: SubmissionFields,
    transients: Vec<Arc<TextureLease>>,
    // Queue writes survive encoder rollback, including the empty error flush.
    pub(in crate::gpu) queue_charges: Vec<Box<dyn Send + Sync>>,
    pub(in crate::gpu) retained: Vec<Box<dyn Send + Sync>>,
    history_world: Option<WorldId>,
    committed_frames: u64,
    #[cfg(test)]
    pub(in crate::gpu) history_visits: std::cell::Cell<usize>,
    target_commits: HashMap<RenderTarget, TargetCommit>,
    staged_targets: HashMap<RenderTarget, TargetDemand>,
    persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    pending_persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    idle_budget_bytes: u64,
    budget: RenderMemoryBudget,
    pressure: nara_core::MemoryPressureLevel,
    optional_history: HashSet<PersistentTextureKey>,
    planned_history: HistoryPlan,
    history_scratch: HistoryPlan,
    staged_pairs: Vec<(PersistentTextureKey, PersistentTextures)>,
    skipped_history: HashSet<PersistentTextureKey>,
    temporal: HashMap<RenderViewId, TemporalState>,
    pending_temporal: HashMap<RenderViewId, TemporalState>,
    in_flight_history: VecDeque<(u64, GpuSubmission)>,
    pub(super) view_exposure: HashMap<RenderViewId, wgpu::TextureView>,
    pub(super) view_pre_exposure: HashMap<RenderViewId, f32>,
}

impl GpuFrameResources {
    pub fn new(context: &GpuContext) -> Self {
        let (textures, persistent_textures) = TextureCache::frame_pools();
        let mut resources = Self {
            journal: journal::Journal::new(context.epoch()),
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(context, "nara_sampled_image", 1024)
                .with_dynamic_ceiling(ACTIVE_ASSET_CEILING),
            samplers: SamplerCache::new(context.device()),
            meshes: None,
            mesh_vertices: Vec::new(),
            residency_bind_groups: ResidencyBindGroupCache::default(),
            frame: 0,
            view_frame_context_3d: HashMap::new(),
            textures,
            persistent_textures,
            submission_fields: SubmissionFields::default(),
            transients: Vec::new(),
            queue_charges: Vec::new(),
            retained: Vec::new(),
            history_world: None,
            committed_frames: 0,
            #[cfg(test)]
            history_visits: Default::default(),
            target_commits: HashMap::new(),
            staged_targets: HashMap::new(),
            persistent: HashMap::new(),
            pending_persistent: HashMap::new(),
            idle_budget_bytes: 0,
            budget: RenderMemoryBudget::for_target(),
            pressure: Default::default(),
            optional_history: HashSet::new(),
            planned_history: HashMap::new(),
            history_scratch: HashMap::new(),
            staged_pairs: Vec::new(),
            skipped_history: HashSet::new(),
            temporal: HashMap::new(),
            pending_temporal: HashMap::new(),
            in_flight_history: VecDeque::new(),
            view_exposure: HashMap::new(),
            view_pre_exposure: HashMap::new(),
        };
        resources.apply_budget(resources.budget);
        resources
    }

    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        self.settle_in_flight_history();
        self.staged_targets.clear();
        self.view_frame_context_3d.clear();
        self.view_exposure.clear();
        self.view_pre_exposure.clear();
        self.pending_temporal.clear();
        self.pending_persistent.clear();
        self.retained.clear();
        self.frame = self.frame.saturating_add(1);
        self.images.retain_for_frame(self.frame);
        if let Some(meshes) = &mut self.meshes {
            // A probe-only mesh can be visible in just one face of an amortized cube capture.
            meshes.prune(self.frame, 6);
        }
        self.residency_bind_groups.begin_frame();
        self.uploads.begin_frame(epoch);
    }

    pub(in crate::gpu) fn stage_target(
        &mut self,
        target: RenderTarget,
        bytes: u64,
        surface_pixels: u64,
    ) {
        self.staged_targets.insert(
            target,
            TargetDemand {
                bytes,
                surface_pixels,
            },
        );
    }

    pub(super) fn next_submission_sequence(&self) -> u64 {
        self.committed_frames.saturating_add(1)
    }

    pub(in crate::gpu) fn texture_residency(&self) -> (u64, usize) {
        let (idle, active) = self.textures.combined_residency();
        (idle, active + self.submission_fields.active_textures())
    }

    pub(in crate::gpu) fn set_pressure(&mut self, pressure: nara_core::MemoryPressureLevel) {
        use nara_core::MemoryPressureLevel::*;
        if pressure > self.pressure {
            self.residency_bind_groups.clear();
            self.textures
                .set_idle_budget_bytes(self.texture_residency().0 / 2);
        }
        self.pressure = pressure;
        self.images.set_memory_pressure(pressure);
        self.uploads.set_pressure(pressure);
        if pressure == Critical {
            // Submissions own independent Arc leases until completion.
            self.persistent.retain(|_, pair| !pair.optional);
        }
    }

    pub(in crate::gpu) fn apply_budget(&mut self, budget: RenderMemoryBudget) {
        self.uploads.set_budget(
            budget.resolved_frame_ring_budget_bytes(),
            budget.resolved_frame_ring_max_single_bytes(),
            budget.resolved_frame_ring_max_slots(),
        );
        self.images
            .set_staging_budget(budget.staging_bytes_per_frame);
        self.images.set_mip_streaming_config(budget.mip_streaming);
        self.images
            .set_sampled_image_budget_bytes(budget.resolved_sampled_image_budget_bytes());
        self.textures.set_max_active(budget.max_active_textures);
        let pairs = budget
            .max_history_pairs
            .unwrap_or(SAFETY_MAX_HISTORY_PAIRS)
            .clamp(1, SAFETY_MAX_HISTORY_PAIRS);
        self.persistent_textures.set_max_active(Some(2 * pairs));
        self.budget = budget;
        self.sync_idle_budget();
    }

    fn sync_idle_budget(&mut self) {
        // Keep demand for as long as an idle lease can survive. Alternating destinations
        // need their own slots even when the most recent submission was small.
        let mut bytes = 0u64;
        let mut pixels = 0;
        for commit in self.target_commits.values() {
            if self.committed_frames.saturating_sub(commit.sequence)
                < crate::gpu::texture_cache::IDLE_EVICTION_FRAMES
            {
                bytes = bytes.saturating_add(commit.demand.bytes);
                pixels = pixels.max(commit.demand.surface_pixels);
            }
        }
        let target = self
            .budget
            .for_surfaces(pixels)
            .max(bytes.saturating_add(self.persistent_textures.estimated_idle_bytes()))
            .min(self.budget.idle_texture_budget_bytes);
        self.idle_budget_bytes = match self.pressure {
            nara_core::MemoryPressureLevel::Nominal => target,
            nara_core::MemoryPressureLevel::Elevated => target / 4,
            nara_core::MemoryPressureLevel::Critical => 0,
        };
        self.textures.set_idle_budget_bytes(self.idle_budget_bytes);
    }

    #[cfg(test)]
    pub(in crate::gpu) fn has_target_commit(&self, target: RenderTarget) -> bool {
        self.target_commits.contains_key(&target)
    }

    pub(in crate::gpu) fn retire_history(&mut self, target: impl Fn(RenderTarget) -> bool) {
        self.journal.retire_targets(&target);
        self.target_commits.retain(|key, _| {
            #[cfg(test)]
            self.history_visits.set(self.history_visits.get() + 1);
            !target(*key)
        });
        self.persistent.retain(|key, _| !target(key.target));
        self.temporal
            .retain(|_, state| !target(state.sample.target));
        self.sync_idle_budget();
    }

    pub(in crate::gpu) fn switching_world(&self, world: WorldId) -> bool {
        self.history_world.is_some_and(|id| id != world)
    }

    pub(in crate::gpu) fn scope_history(&mut self, world: WorldId) {
        if self.history_world.replace(world) != Some(world) {
            self.retire_history(|_| true);
            self.in_flight_history.clear();
        }
    }

    pub(in crate::gpu) fn discard_caches(&mut self) {
        self.images.clear();
        self.samplers.clear();
        self.meshes = None;
        self.mesh_vertices = Vec::new();
        self.residency_bind_groups.clear();
        self.uploads = FrameRingBuffer::default();
        for lease in &self.transients {
            lease.discard();
        }
        self.transients.clear();
        self.retained.clear();
        self.textures
            .reset_frame_pools(&mut self.persistent_textures);
        self.retire_history(|_| true);
        // Recoverable recording errors must preserve committed world fields.
        self.pending_persistent.clear();
        self.pending_temporal.clear();
        self.planned_history.clear();
        self.skipped_history.clear();
        self.optional_history.clear();
        self.history_scratch.clear();
        self.staged_pairs.clear();
        self.in_flight_history.clear();
        self.view_exposure.clear();
        self.view_pre_exposure.clear();
        self.staged_targets.clear();
        self.view_frame_context_3d.clear();
        self.committed_frames = 0;
    }

    pub(in crate::gpu) fn retain_transients(&self, retained: &mut Vec<Box<dyn Send + Sync>>) {
        // A submitted ping-pong pair outlives any slot eviction until the GPU finishes.
        retained.extend(
            // The texture pool reuses the most recently returned lease first. Release
            // in reverse slot order so transient bindings stay paired with each view.
            self.transients
                .iter()
                .rev()
                .chain(
                    self.pending_persistent
                        .values()
                        .flat_map(|entry| &entry.textures),
                )
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>),
        );
    }

    pub(in crate::gpu) fn discard_target_history(&mut self, frame: &crate::RenderFramePacket) {
        let target = frame.temporal_target();
        self.pending_persistent
            .retain(|key, _| key.target != target);
        for view in frame.views() {
            self.pending_temporal.remove(&view.id);
            self.view_exposure.remove(&view.id);
            self.view_pre_exposure.remove(&view.id);
            self.view_frame_context_3d.remove(&view.id);
        }
    }

    pub(in crate::gpu) fn end_frame(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: Option<&GpuSubmission>,
        upload_retirement: Option<&GpuSubmission>,
    ) {
        if submission.is_none() {
            self.images.rollback_pending_migrations();
        }
        self.uploads
            .end_frame(context, owner, submission.or(upload_retirement));
        if submission.is_none() {
            for lease in &self.transients {
                lease.discard();
            }
        }
        self.submission_fields.finish(submission);
        if let Some(ticket) = submission.or(upload_retirement) {
            self.checkpoint_history(ticket, submission.is_some());
        }
        self.finish_history(submission);
        if submission.is_some() {
            self.textures.advance_frame();
            self.persistent_textures.advance_frame();
            self.sync_idle_budget();
        }
        // Completion may already have released the GPU's retained references.
        while self.transients.pop().is_some() {}
        self.retained.clear();
        self.planned_history.clear();
        self.skipped_history.clear();
        self.optional_history.clear();
    }

    pub(in crate::gpu) fn settle_in_flight_history(&mut self) -> bool {
        let mut dropped = false;
        while let Some((_, ready)) = self
            .in_flight_history
            .pop_front_if(|(_, ticket)| ticket.status() != GpuWorkStatus::Pending)
        {
            // Per-view journals own rollback. Never invalidate an unrelated chain.
            dropped |= ready.status() != GpuWorkStatus::Complete;
        }
        dropped
    }

    fn finish_history(&mut self, submission: Option<&GpuSubmission>) {
        self.settle_in_flight_history();
        let Some(submission) = submission.filter(|submission| {
            matches!(
                submission.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        }) else {
            self.pending_persistent.clear();
            self.pending_temporal.clear();
            return;
        };

        let sequence = self.next_submission_sequence();
        // FIFO execution allows the next encoding to sample provisional history.
        if submission.status() == GpuWorkStatus::Pending
            && (!self.pending_persistent.is_empty() || !self.pending_temporal.is_empty())
        {
            self.in_flight_history
                .push_back((sequence, submission.clone()));
        }
        self.committed_frames = sequence;
        for target in self
            .pending_temporal
            .values()
            .map(|state| state.sample.target)
            .chain(self.pending_persistent.keys().map(|key| key.target))
        {
            self.staged_targets.entry(target).or_default();
        }
        for (target, demand) in self.staged_targets.drain() {
            let commit = self.target_commits.entry(target).or_default();
            commit.writer = self.journal.writer(submission, target);
            commit.sequence = sequence;
            commit.count = commit.count.saturating_add(1);
            commit.demand = demand;
        }
        for (key, mut entry) in self.pending_persistent.drain() {
            if !entry.written {
                continue;
            }
            entry.previous = entry.current;
            entry.current = (entry.current + 1) % entry.textures.len();
            entry.last_written = sequence;
            self.persistent.insert(key, entry);
        }
        self.temporal.extend(self.pending_temporal.drain());
        self.persistent.retain(|key, entry| {
            self.target_commits.get(&key.target).is_some_and(|commit| {
                commit.sequence.saturating_sub(entry.last_written) <= HISTORY_IDLE_FRAMES
            })
        });
        self.temporal.retain(|_, entry| {
            self.target_commits
                .get(&entry.sample.target)
                .is_some_and(|commit| {
                    commit
                        .sequence
                        .saturating_sub(entry.sample.submission_sequence)
                        <= HISTORY_IDLE_FRAMES
                })
        });
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(in crate::gpu) fn history_ids_for_test(
        &self,
        view: RenderViewId,
    ) -> HashSet<GpuAllocationId> {
        self.persistent
            .iter()
            .filter(|(k, _)| k.view == view)
            .flat_map(|(_, e)| e.textures.iter().map(|l| l.allocation_id()))
            .collect()
    }
    pub(in crate::gpu) fn history_charges(&self, base: u64) -> u64 {
        let history = self.images.attachments.as_ref().map_or_else(
            || {
                self.history_pressure(&self.planned_history, false)
                    .map_or(0, |x| x.0)
            },
            |b| b.history,
        );
        base.saturating_add(history)
    }

    /// Reserve the non-history part of the active budget before evaluating history groups.
    pub(in crate::gpu) fn admit_submission_bytes(
        &mut self,
        bytes: u64,
        limit: Option<u64>,
    ) -> Result<(), WgpuRenderError> {
        Self::check_backing(bytes, limit)?;
        self.images.attachments =
            limit.map(|limit| crate::gpu::cache::AttachmentBudget::new(limit, bytes));
        Ok(())
    }

    pub(in crate::gpu) fn check_backing(
        requested: u64,
        limit: Option<u64>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(limit) = limit
            && requested > limit
        {
            return Err(WgpuRenderError::ByteBudget {
                resource: "active render graph attachments",
                requested,
                used: 0,
                limit,
            });
        }
        Ok(())
    }

    /// Plans the union of declared histories before any target records commands.
    pub(in crate::gpu) fn plan_history<'a>(
        &mut self,
        gpu: &GpuContext,
        world: WorldId,
        groups: impl Iterator<Item = &'a HistoryGroup> + Clone,
    ) -> Result<(), WgpuRenderError> {
        self.settle_in_flight_history();
        self.planned_history.clear();
        self.skipped_history.clear();
        self.optional_history.clear();
        let add = |plan: &mut HistoryPlan, group: &HistoryGroup| {
            let mut valid = true;
            for &(key, desc) in &group.requests {
                let desc = desc.normalized();
                if plan.insert(key, desc).is_some_and(|old| old != desc) {
                    return Err(WgpuRenderError::InvalidTarget(
                        "conflicting graph history descriptors",
                    ));
                }
                if group.optional {
                    valid &= desc.validate_on(gpu).is_ok();
                } else {
                    desc.validate_on(gpu)?;
                }
            }
            Ok(valid)
        };
        for group in groups.clone().filter(|g| !g.optional) {
            add(&mut self.planned_history, group)?;
        }
        let switching = self.switching_world(world);
        let (mut history, _) = self.history_pressure(&self.planned_history, switching)?;
        for group in groups.filter(|g| g.optional) {
            self.history_scratch.clone_from(&self.planned_history);
            if self.pressure != nara_core::MemoryPressureLevel::Critical
                && add(&mut self.history_scratch, group)?
                && let Ok((bytes, _)) = self.history_pressure(&self.history_scratch, switching)
            {
                history = bytes;
                self.optional_history.extend(
                    group
                        .requests
                        .iter()
                        .map(|(key, _)| *key)
                        .filter(|key| !self.planned_history.contains_key(key)),
                );
                std::mem::swap(&mut self.planned_history, &mut self.history_scratch);
            } else {
                self.skipped_history
                    .extend(group.requests.iter().map(|(key, _)| *key));
            }
        }
        if let Some(budget) = &mut self.images.attachments {
            budget.history = history;
        }
        self.skipped_history
            .retain(|key| !self.planned_history.contains_key(key));
        Ok(())
    }

    // Only rank eviction candidates under pressure. Leases still held by a submission
    // cannot fund another pair, even if its view has disappeared.
    fn history_pressure(
        &self,
        plan: &HistoryPlan,
        switching: bool,
    ) -> Result<(u64, Vec<PersistentTextureKey>), WgpuRenderError> {
        let (active, limit) = self.persistent_textures.active_limits();
        // Keep planned originals available for rollback until the resize commits.
        let mut bytes = 0u64;
        let mut peak = 0;
        let mut needed = 0;
        for (key, desc) in plan {
            let versions = self.journal.versions(key.view);
            // Every planned version belongs to the active set, even on a cache hit.
            // Only checkout pressure below depends on previous residency.
            bytes = bytes.saturating_add(desc.backing_bytes(false).saturating_mul(versions as u64));
            peak += versions;
            if !switching && let Some(entry) = self.persistent.get(key) {
                if entry.textures[0].descriptor() == *desc
                    && entry.textures.len() == versions
                    && entry.identity == self.journal.identity(key.view)
                {
                    continue;
                }
                peak += entry.textures.len();
            }
            needed += versions * usize::from(!self.pending_persistent.contains_key(key));
        }
        if let Some(budget) = &self.images.attachments {
            Self::check_backing(
                bytes
                    .saturating_add(budget.used)
                    .saturating_add(budget.decoded.used()),
                Some(budget.limit),
            )?;
        }
        if peak > limit {
            return Err(WgpuRenderError::Capacity(
                "render submission history texture pairs",
            ));
        }
        let excess = (active + needed).saturating_sub(limit);
        if excess == 0 {
            return Ok((bytes, Vec::new()));
        }
        let frontier = self
            .in_flight_history
            .front()
            .map(|(sequence, _)| *sequence);
        let mut victims: Vec<_> = self
            .persistent
            .iter()
            .filter_map(|(&key, entry)| {
                ((switching || !plan.contains_key(&key))
                    && entry
                        .textures
                        .iter()
                        .all(|lease| Arc::strong_count(lease) == 1)
                    && frontier.is_none_or(|sequence| entry.last_written < sequence))
                .then_some(key)
            })
            .collect();
        victims.sort_unstable_by_key(|k| (self.persistent[k].last_written, k.view, k.slot));
        let mut freed = 0;
        let last = victims
            .iter()
            .position(|key| {
                freed += self.persistent[key].textures.len();
                freed >= excess
            })
            .ok_or(WgpuRenderError::TargetsBusy)?;
        victims.truncate(last + 1);
        Ok((bytes, victims))
    }

    pub(in crate::gpu) fn prepare_history_group(
        &mut self,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        requests: &[(PersistentTextureKey, PooledTextureDescriptor, bool)],
    ) -> Result<(), WgpuRenderError> {
        self.settle_in_flight_history();
        let mut combined = std::mem::take(&mut self.history_scratch);
        combined.clone_from(&self.planned_history);
        combined.extend(
            self.pending_persistent
                .iter()
                .map(|(&key, entry)| (key, entry.textures[0].descriptor())),
        );
        for &(key, descriptor, reset) in requests {
            let descriptor = descriptor.normalized();
            if self.skipped_history.contains(&key) {
                return Err(WgpuRenderError::TargetsBusy);
            }
            descriptor.validate_on(gpu)?;
            if combined
                .insert(key, descriptor)
                .is_some_and(|previous| previous != descriptor)
                || self.pending_persistent.get(&key).is_some_and(|entry| {
                    entry.temporal_generation != self.temporal_generation(key)
                        || reset && entry.last_written != 0
                })
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "conflicting persistent texture requests in one frame",
                ));
            }
        }
        let (history, victims) = self.history_pressure(&combined, false)?;
        if let Some(budget) = &mut self.images.attachments {
            budget.history = history;
        }
        self.history_scratch = combined;
        for key in victims {
            self.persistent
                .remove(&key)
                .expect("eviction candidate")
                .discard();
        }
        let mut staged = std::mem::take(&mut self.staged_pairs);
        for &(key, descriptor, reset) in requests {
            if self.pending_persistent.contains_key(&key)
                || staged.iter().any(|(existing, _)| *existing == key)
            {
                continue;
            }
            let descriptor = descriptor.normalized();
            let temporal_generation = self.temporal_generation(key);
            let versions = self.journal.versions(key.view);
            let identity = self.journal.identity(key.view);
            let mut entry = if let Some(resident) = self.persistent.get(&key).filter(|entry| {
                entry.textures[0].descriptor() == descriptor
                    && entry.textures.len() == versions
                    && entry.identity == identity
            }) {
                resident.clone()
            } else {
                PersistentTextures {
                    writer: None,
                    textures: (0..versions)
                        .map(|_| self.persistent_textures.acquire(gpu, descriptor, work))
                        .collect::<Result<_, _>>()?,
                    committed: Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX)),
                    previous: versions - 1,
                    identity,
                    current: 0,
                    temporal_generation,
                    last_written: 0,
                    optional: false,
                    written: false,
                }
            };
            let committed = entry.committed.load(std::sync::atomic::Ordering::Relaxed);
            let count = entry.textures.len();
            entry.current = (0..count)
                .map(|offset| (entry.current + offset) % count)
                .find(|&index| {
                    index != committed
                        && index != entry.previous
                        && self.journal.writable(&entry.textures[index])
                })
                .ok_or(WgpuRenderError::TargetsBusy)?;
            if reset || entry.temporal_generation != temporal_generation {
                entry.last_written = 0;
                entry.temporal_generation = temporal_generation;
            }
            entry.optional = self.optional_history.contains(&key);
            entry.written = false;
            staged.push((key, entry));
        }
        self.pending_persistent.extend(staged.drain(..));
        self.staged_pairs = staged;
        Ok(())
    }

    fn temporal_generation(&self, key: PersistentTextureKey) -> u64 {
        self.pending_temporal
            .get(&key.view)
            .filter(|state| state.sample.target == key.target)
            .map_or(0, |state| state.reset_generation)
    }

    pub(in crate::gpu) fn mark_persistent_written(&mut self, key: PersistentTextureKey) {
        self.pending_persistent
            .get_mut(&key)
            .expect("prepared history slot")
            .written = true;
    }

    /// Acquires a writable slot for a producer that always encodes its history write.
    /// Multiple passes may reacquire the same slot with an identical descriptor.
    pub fn acquire_persistent_texture(
        &mut self,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        key: PersistentTextureKey,
        descriptor: PooledTextureDescriptor,
        reset_history: bool,
    ) -> Result<PersistentTexturePair<'_>, WgpuRenderError> {
        self.prepare_history_group(gpu, work, &[(key, descriptor, reset_history)])?;
        self.mark_persistent_written(key);
        Ok(self.persistent_pair(key))
    }

    pub(in crate::gpu) fn history_lease(
        &self,
        key: PersistentTextureKey,
        previous: bool,
    ) -> Option<Arc<TextureLease>> {
        let entry = self.pending_persistent.get(&key)?;
        if previous && !self.persistent_pair(key).history_valid {
            return None;
        }
        Some(
            entry.textures[if previous {
                entry.previous
            } else {
                entry.current
            }]
            .clone(),
        )
    }
    pub(super) fn persistent_pair(&self, key: PersistentTextureKey) -> PersistentTexturePair<'_> {
        let entry = &self.pending_persistent[&key];
        let prev = (entry.last_written != 0
            && self
                .target_commits
                .get(&key.target)
                .is_some_and(|clock| clock.sequence == entry.last_written))
        .then(|| &entry.textures[entry.previous]);
        let current = &entry.textures[entry.current];
        PersistentTexturePair {
            prev: prev.map(|lease| lease.target().view),
            current: current.target().view,
            prev_residency: prev.map(|lease| lease.allocation_id()),
            current_residency: current.allocation_id(),
            history_valid: prev.is_some(),
        }
    }

    pub(super) fn prepare_temporal(
        &mut self,
        view: RenderViewId,
        mut sample: TemporalSample,
    ) -> ViewTemporalContext {
        self.settle_in_flight_history();
        self.pending_temporal
            .entry(view)
            .or_insert_with(|| {
                let previous = self.temporal.get(&view).filter(|state| {
                    !self.journal.reset(view).geometry
                        && state.sample.source == sample.source
                        && state.sample.window_generation == sample.window_generation
                        && state.sample.target == sample.target
                        && state.sample.camera_entity == sample.camera_entity
                        && state.sample.layers == sample.layers
                });
                // A missing clock sample inherits the last committed time for manual render packets.
                if !sample.has_clock {
                    sample.time_seconds = previous.map_or(0.0, |state| state.sample.time_seconds);
                }
                let (last, count) = self
                    .target_commits
                    .get(&sample.target)
                    .map(|commit| (commit.sequence, commit.count))
                    .unwrap_or_default();
                let valid = previous.filter(|state| state.sample.submission_sequence == last);
                let frame_index =
                    valid.map_or(0, |state| state.context.frame_index.saturating_add(1));
                let mut context = sample.context(valid.map(|state| &state.sample), frame_index);
                context.reset_lighting |= self.journal.reset(view).lighting;
                context.target_sequence = count.saturating_add(1);
                let reset_generation = valid
                    .filter(|_| !context.reset_geometry)
                    .map_or(sample.submission_sequence, |state| state.reset_generation);
                TemporalState {
                    writer: None,
                    sample,
                    context,
                    reset_generation,
                    dejittered: false,
                }
            })
            .context
    }

    pub(super) fn mark_dejittered(&mut self, view: RenderViewId) {
        if let Some(state) = self.pending_temporal.get_mut(&view) {
            state.dejittered = true;
        }
    }

    pub(super) fn is_dejittered(&self, view: RenderViewId) -> bool {
        self.pending_temporal
            .get(&view)
            .is_some_and(|state| state.dejittered)
    }

    pub(super) fn was_dejittered(&self, view: RenderViewId, target: RenderTarget) -> bool {
        self.temporal
            .get(&view)
            .is_some_and(|state| state.sample.target == target && state.dejittered)
    }

    pub(in crate::gpu) fn graph_textures(
        &mut self,
        gpu: &GpuContext,
        descriptors: &[PooledTextureDescriptor],
        work: &mut WgpuNativeWorkStats,
    ) -> Result<Vec<Arc<TextureLease>>, WgpuRenderError> {
        let mut slots = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let descriptor = descriptor.normalized();
            if descriptor.can_alias()
                && let Some(lease) = self
                    .transients
                    .iter()
                    .find(|lease| Arc::strong_count(lease) == 1 && lease.descriptor() == descriptor)
            {
                slots.push(Arc::clone(lease));
                continue;
            }
            let lease = self.textures.acquire(gpu, descriptor, work)?;
            self.transients.push(Arc::clone(&lease));
            slots.push(lease);
        }
        Ok(slots)
    }
}

pub(in crate::gpu) fn create_sampled_texture(
    device: &wgpu::Device,
    label: &str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

pub const fn texture_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

pub const fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/pass/resources.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/frame_texture_pool.rs"]
mod frame_texture_pool_tests;
