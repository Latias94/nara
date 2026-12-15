use crate::gpu::GpuAllocationId;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use glam::{DVec2, DVec3};
use nara_core::{Mat4, RenderLayerMask, Vec3, Vec4};
use nara_ecs::Entity;

use nara_asset::RuntimeAssetSource;

use crate::{Extent2d, RenderFrameSourceGeneration, RenderTarget, RenderViewId, ViewportRect};

use crate::gpu::{
    FrameRingBuffer, GpuContext, GpuEpoch, GpuImageCache, GpuMeshCache, GpuSubmission,
    GpuWorkStatus, PooledTextureDescriptor, ResidencyBindGroupCache, SamplerCache, TextureCache,
    TextureLease, ViewFrameContext3d, WgpuNativeWorkStats, WgpuRenderError,
    mesh_asset::{MeshKey, Vertex},
    work::GpuBoundary,
};

use super::fields::SubmissionFields;

const HISTORY_IDLE_FRAMES: u64 = 4;
const MAX_HISTORY_PAIRS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::gpu) struct HistoryGroup {
    pub requests: Vec<(PersistentTextureKey, PooledTextureDescriptor)>,
    pub optional: bool,
}

fn frame_texture_cache(backend: wgpu::Backend) -> TextureCache {
    // WebGPU completion is asynchronous. Leave room for a second full frame while the
    // first still owns its leases, and cache both sets when the GPU becomes idle.
    // Renderer preflight bounds each submission separately.
    if backend == wgpu::Backend::BrowserWebGpu {
        TextureCache::with_max_active(2 * TextureCache::MAX_ACTIVE)
    } else {
        TextureCache::default()
    }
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
    textures: [Arc<TextureLease>; 2],
    current: usize,
    temporal_generation: u64,
    last_written: u64,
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

/// Current camera geometry used to detect discontinuities in accumulated history.
#[derive(Clone, Copy)]
pub struct ViewTemporalCamera {
    pub world_to_clip: Mat4,
    pub relative_world_to_clip: Mat4,
    pub projection: Option<Mat4>,
    pub position: Vec3,
    pub forward: Vec3,
    pub right: Vec3,
    pub extent: Extent2d,
    pub viewport: ViewportRect,
}

/// Revisions for explicit camera and lighting discontinuities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewTemporalCuts {
    pub geometry: Option<u64>,
    pub lighting: Option<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct TemporalSample {
    pub(super) source: RenderFrameSourceGeneration,
    pub(super) target: RenderTarget,
    pub(super) submission_sequence: u64,
    pub(super) camera_entity: Entity,
    pub(super) layers: RenderLayerMask,
    pub(super) camera: ViewTemporalCamera,
    pub(super) world_origin_offset: [f64; 3],
    pub(super) cuts: ViewTemporalCuts,
    pub(super) time_seconds: f64,
    pub(super) delta_seconds: f32,
    pub(super) has_clock: bool,
}

struct TemporalState {
    sample: TemporalSample,
    context: ViewTemporalContext,
    reset_generation: u64,
    dejittered: bool,
}

fn manual_clip_translation_error(camera: &ViewTemporalCamera) -> Vec4 {
    let clip = camera.world_to_clip;
    let position = camera.position.abs();
    // Bound rounding in the supplied absolute matrix and its translation to camera space.
    (clip.x_axis.abs() * position.x
        + clip.y_axis.abs() * position.y
        + clip.z_axis.abs() * position.z
        + clip.w_axis.abs())
        * (4.0 * f32::EPSILON)
}

fn projection_changed(
    prev: &ViewTemporalCamera,
    current: &ViewTemporalCamera,
    origin_delta: DVec3,
) -> bool {
    match (prev.projection, current.projection) {
        (Some(a), Some(b)) => !a.abs_diff_eq(b, 1e-5),
        (None, None) => {
            // For manual ViewMapping3d::new callers without an explicit projection matrix,
            // a changed clip matrix at an unchanged camera pose proves a projection jump (e.g. FOV).
            let previous_position = (prev.position.as_dvec3() - origin_delta).as_vec3();
            let same_pose = previous_position.abs_diff_eq(current.position, 1e-5)
                && prev.forward.abs_diff_eq(current.forward, 1e-5)
                && prev.right.abs_diff_eq(current.right, 1e-5);
            if !same_pose {
                return false;
            }
            let a = prev.relative_world_to_clip;
            let b = current.relative_world_to_clip;
            if origin_delta == DVec3::ZERO {
                return !a.abs_diff_eq(b, 1e-4);
            }
            // Rebasing changes only the translation column. A manual mapping reconstructed
            // from an absolute f32 matrix can also have rounding in that column.
            let tolerance = Vec4::splat(1e-4)
                + manual_clip_translation_error(prev)
                + manual_clip_translation_error(current);
            !a.x_axis.abs_diff_eq(b.x_axis, 1e-4)
                || !a.y_axis.abs_diff_eq(b.y_axis, 1e-4)
                || !a.z_axis.abs_diff_eq(b.z_axis, 1e-4)
                || (a.w_axis - b.w_axis).abs().cmpgt(tolerance).any()
        }
        _ => true,
    }
}

impl TemporalSample {
    fn context(&self, previous: Option<&Self>, frame_index: u32) -> ViewTemporalContext {
        let projection_jump = previous.is_some_and(|prev| {
            let delta = DVec3::from_array(self.world_origin_offset)
                - DVec3::from_array(prev.world_origin_offset);
            projection_changed(&prev.camera, &self.camera, delta)
        });
        let previous = previous.copied().map(|mut prev| {
            if prev.world_origin_offset != self.world_origin_offset {
                let delta = DVec3::from_array(self.world_origin_offset)
                    - DVec3::from_array(prev.world_origin_offset);
                prev.camera.position = (prev.camera.position.as_dvec3() - delta).as_vec3();
                prev.camera.world_to_clip =
                    absolute_clip(prev.camera.relative_world_to_clip, prev.camera.position);
            }
            prev
        });
        let previous = previous.as_ref();
        let reset_geometry = previous.is_none_or(|prev| {
            prev.camera.extent != self.camera.extent
                || prev.camera.viewport != self.camera.viewport
                || projection_jump
                || (self.cuts.geometry.is_some() && prev.cuts.geometry != self.cuts.geometry)
                || prev.camera.position.distance_squared(self.camera.position) > 32.0_f32.powi(2)
                || prev.camera.forward.dot(self.camera.forward) < 0.5
                || prev.camera.right.dot(self.camera.right) < 0.5
        });
        let previous_camera = &previous.filter(|_| !reset_geometry).unwrap_or(self).camera;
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
                || previous.is_some_and(|prev| {
                    self.cuts.lighting.is_some() && self.cuts.lighting != prev.cuts.lighting
                }),
            target: self.target,
            target_sequence: self.submission_sequence,
        }
    }
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    pub(in crate::gpu) uploads: FrameRingBuffer,
    pub(super) images: GpuImageCache,
    pub(super) samplers: SamplerCache,
    pub(super) meshes: Option<GpuMeshCache<MeshKey>>,
    pub(super) mesh_vertices: Vec<Vertex>,
    pub(in crate::gpu) residency_bind_groups: ResidencyBindGroupCache,
    pub(super) frame: u64,
    pub(super) view_frame_context_3d: HashMap<RenderViewId, ViewFrameContext3d>,
    pub(in crate::gpu) textures: TextureCache,
    persistent_textures: TextureCache,
    pub(in crate::gpu) submission_fields: SubmissionFields,
    transients: Vec<Arc<TextureLease>>,
    retained: Vec<Box<dyn Send + Sync>>,
    committed_frames: u64,
    // (last global commit, number of commits on this destination).
    target_commits: HashMap<RenderTarget, (u64, u64)>,
    staged_targets: HashSet<RenderTarget>,
    persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    pending_persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    planned_history: HashMap<PersistentTextureKey, PooledTextureDescriptor>,
    skipped_history: HashSet<PersistentTextureKey>,
    temporal: HashMap<RenderViewId, TemporalState>,
    pending_temporal: HashMap<RenderViewId, TemporalState>,
    in_flight_history: VecDeque<(u64, GpuSubmission)>,
    pub(super) view_exposure: HashMap<RenderViewId, wgpu::TextureView>,
}

impl GpuFrameResources {
    pub fn new(context: &GpuContext) -> Self {
        let resources = Self {
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(context, "nara_sampled_image", 1024),
            samplers: SamplerCache::new(context.device()),
            meshes: None,
            mesh_vertices: Vec::new(),
            residency_bind_groups: ResidencyBindGroupCache::default(),
            frame: 0,
            view_frame_context_3d: HashMap::new(),
            textures: frame_texture_cache(context.adapter().get_info().backend),
            persistent_textures: TextureCache::with_max_active(2 * MAX_HISTORY_PAIRS),
            submission_fields: SubmissionFields::default(),
            transients: Vec::new(),
            retained: Vec::new(),
            committed_frames: 0,
            target_commits: HashMap::new(),
            staged_targets: HashSet::new(),
            persistent: HashMap::new(),
            pending_persistent: HashMap::new(),
            planned_history: HashMap::new(),
            skipped_history: HashSet::new(),
            temporal: HashMap::new(),
            pending_temporal: HashMap::new(),
            in_flight_history: VecDeque::new(),
            view_exposure: HashMap::new(),
        };
        resources.set_idle_texture_budget_bytes(TextureCache::DEFAULT_IDLE_BUDGET_BYTES);
        resources
    }

    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        self.settle_in_flight_history();
        self.staged_targets.clear();
        self.view_frame_context_3d.clear();
        self.view_exposure.clear();
        self.pending_temporal.clear();
        self.pending_persistent.clear();
        self.retained.clear();
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        if let Some(meshes) = &mut self.meshes {
            // A probe-only mesh can be visible in just one face of an amortized cube capture.
            meshes.prune(self.frame, 6);
        }
        self.residency_bind_groups.begin_frame();
        self.uploads.begin_frame(epoch);
    }

    pub(in crate::gpu) fn stage_target(&mut self, target: RenderTarget) {
        self.staged_targets.insert(target);
    }

    pub(super) fn next_submission_sequence(&self) -> u64 {
        self.committed_frames.saturating_add(1)
    }

    pub(in crate::gpu) fn texture_residency(&self) -> (u64, usize) {
        let (frame_idle, frame_active) = self.textures.residency();
        let (history_idle, history_active) = self.persistent_textures.residency();
        (
            frame_idle + history_idle,
            frame_active + history_active + self.submission_fields.active_textures(),
        )
    }

    pub(in crate::gpu) fn set_idle_texture_budget_bytes(&self, budget_bytes: u64) {
        let history_bytes = budget_bytes / 4;
        self.textures
            .set_idle_budget_bytes(budget_bytes - history_bytes);
        self.persistent_textures
            .set_idle_budget_bytes(history_bytes);
    }

    pub(in crate::gpu) fn retire_history(&mut self, target: impl Fn(RenderTarget) -> bool) {
        self.target_commits.retain(|key, _| !target(*key));
        self.persistent.retain(|key, _| !target(key.target));
        self.temporal
            .retain(|_, state| !target(state.sample.target));
    }

    pub(in crate::gpu) fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.images.set_asset_source(source);
    }

    pub(in crate::gpu) fn discard_caches(&mut self) {
        self.images.clear();
        self.samplers.clear();
        self.meshes = None;
        self.mesh_vertices = Vec::new();
        self.residency_bind_groups.clear();
        self.uploads = FrameRingBuffer::default();
        self.textures.reset();
        self.persistent_textures.reset();
        self.persistent.clear();
        self.pending_persistent.clear();
        self.temporal.clear();
        self.pending_temporal.clear();
        self.in_flight_history.clear();
        self.view_exposure.clear();
        self.staged_targets.clear();
        self.view_frame_context_3d.clear();
        self.target_commits.clear();
        self.committed_frames = 0;
    }

    pub(in crate::gpu) fn retain_transients(&self, retained: &mut Vec<Box<dyn Send + Sync>>) {
        // A submitted ping-pong pair outlives any slot eviction until the GPU finishes.
        retained.extend(
            self.transients
                .iter()
                .chain(
                    self.pending_persistent
                        .values()
                        .flat_map(|entry| &entry.textures),
                )
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>),
        );
    }

    pub(in crate::gpu) fn retained(&mut self) -> &mut Vec<Box<dyn Send + Sync>> {
        &mut self.retained
    }

    pub(in crate::gpu) fn discard_target_history(&mut self, frame: &crate::RenderFramePacket) {
        let target = frame.temporal_target();
        self.pending_persistent
            .retain(|key, _| key.target != target);
        for view in frame.views() {
            self.pending_temporal.remove(&view.id);
            self.view_exposure.remove(&view.id);
            self.view_frame_context_3d.remove(&view.id);
        }
    }

    pub(in crate::gpu) fn recording_upload_staging(
        &self,
    ) -> impl Iterator<Item = &crate::gpu::GpuMapBuffer> {
        self.uploads.recording_staging()
    }

    pub(in crate::gpu) fn finish_upload_maps(
        &mut self,
        maps: crate::gpu::device::StagingMapResults,
    ) {
        self.uploads.finish_mapped(maps);
    }

    pub(in crate::gpu) fn end_frame(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: Option<&GpuSubmission>,
        upload_retirement: Option<&GpuSubmission>,
    ) {
        self.uploads
            .end_frame(context, owner, submission.or(upload_retirement));
        if submission.is_none() {
            for lease in &self.transients {
                lease.discard();
            }
        }
        self.transients.clear();
        self.retained.clear();
        self.submission_fields.finish(submission);
        self.finish_history(submission);
        self.planned_history.clear();
        self.skipped_history.clear();
    }

    pub(in crate::gpu) fn settle_in_flight_history(&mut self) -> bool {
        let mut dropped = false;
        while let Some((_, ready)) = self
            .in_flight_history
            .pop_front_if(|(_, ticket)| ticket.status() != GpuWorkStatus::Pending)
        {
            if ready.status() != GpuWorkStatus::Complete {
                dropped |= !self.persistent.is_empty();
                // Later frames may already have sampled the failed submission's history.
                for (_, entry) in self.persistent.drain() {
                    entry.discard();
                }
                self.temporal.clear();
                self.pending_persistent.clear();
                self.pending_temporal.clear();
            }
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
        self.staged_targets.extend(
            self.pending_temporal
                .values()
                .map(|state| state.sample.target),
        );
        self.staged_targets
            .extend(self.pending_persistent.keys().map(|key| key.target));
        for target in self.staged_targets.drain() {
            let clock = self.target_commits.entry(target).or_default();
            *clock = (sequence, clock.1.saturating_add(1));
        }
        for (key, mut entry) in self.pending_persistent.drain() {
            if !entry.written {
                continue;
            }
            entry.current = 1 - entry.current;
            entry.last_written = sequence;
            self.persistent.insert(key, entry);
        }
        self.temporal.extend(self.pending_temporal.drain());
        self.persistent.retain(|key, entry| {
            self.target_commits[&key.target].0 - entry.last_written <= HISTORY_IDLE_FRAMES
        });
        self.temporal.retain(|_, entry| {
            self.target_commits[&entry.sample.target].0 - entry.sample.submission_sequence
                <= HISTORY_IDLE_FRAMES
        });
    }

    /// Plans the union of declared histories before any target records commands.
    pub(in crate::gpu) fn plan_history<'a>(
        &mut self,
        gpu: &GpuContext,
        groups: impl Iterator<Item = &'a HistoryGroup> + Clone,
    ) -> Result<(), WgpuRenderError> {
        self.settle_in_flight_history();
        self.planned_history.clear();
        self.skipped_history.clear();
        for group in groups.clone().filter(|group| !group.optional) {
            for &(key, descriptor) in &group.requests {
                let descriptor = descriptor.normalized();
                descriptor.validate_on(gpu)?;
                if self
                    .planned_history
                    .insert(key, descriptor)
                    .is_some_and(|previous| previous != descriptor)
                {
                    return Err(WgpuRenderError::InvalidTarget(
                        "conflicting graph history descriptors",
                    ));
                }
            }
        }
        Self::check_history_capacity(self.planned_history.len())?;
        self.check_history_pressure(&self.planned_history)?;
        for group in groups.filter(|group| group.optional) {
            let mut candidate = self.planned_history.clone();
            for &(key, descriptor) in &group.requests {
                let descriptor = descriptor.normalized();
                if candidate
                    .insert(key, descriptor)
                    .is_some_and(|previous| previous != descriptor)
                {
                    return Err(WgpuRenderError::InvalidTarget(
                        "conflicting graph history descriptors",
                    ));
                }
            }
            if Self::check_history_capacity(candidate.len()).is_ok()
                && group
                    .requests
                    .iter()
                    .all(|(_, desc)| desc.normalized().validate_on(gpu).is_ok())
                && self.check_history_pressure(&candidate).is_ok()
            {
                self.planned_history = candidate;
            } else {
                self.skipped_history
                    .extend(group.requests.iter().map(|(key, _)| *key));
            }
        }
        self.skipped_history
            .retain(|key| !self.planned_history.contains_key(key));
        Ok(())
    }

    fn check_history_capacity(pairs: usize) -> Result<(), WgpuRenderError> {
        if pairs > MAX_HISTORY_PAIRS {
            return Err(WgpuRenderError::Capacity(
                "render submission history texture pairs",
            ));
        }
        Ok(())
    }

    fn history_slots_needed(
        &self,
        requests: &HashMap<PersistentTextureKey, PooledTextureDescriptor>,
    ) -> usize {
        2 * requests
            .iter()
            .filter(|(key, descriptor)| {
                !self.pending_persistent.contains_key(key)
                    && self
                        .persistent
                        .get(key)
                        .is_none_or(|entry| entry.textures[0].descriptor() != **descriptor)
            })
            .count()
    }

    fn history_victims(
        &self,
        requests: &HashMap<PersistentTextureKey, PooledTextureDescriptor>,
    ) -> Vec<PersistentTextureKey> {
        let frontier = self
            .in_flight_history
            .front()
            .map(|(sequence, _)| *sequence);
        let mut victims: Vec<_> = self
            .persistent
            .iter()
            .filter(|(key, entry)| {
                !self.pending_persistent.contains_key(key)
                    && entry
                        .textures
                        .iter()
                        .all(|lease| Arc::strong_count(lease) == 1)
                    && frontier.is_none_or(|sequence| entry.last_written < sequence)
                    && requests
                        .get(key)
                        .is_none_or(|descriptor| entry.textures[0].descriptor() != *descriptor)
            })
            .map(|(&key, entry)| (key, entry.last_written))
            .collect();
        victims.sort_by_key(|(key, written)| {
            (!requests.contains_key(key), *written, key.view, key.slot)
        });
        victims.into_iter().map(|(key, _)| key).collect()
    }

    fn check_history_pressure(
        &self,
        requests: &HashMap<PersistentTextureKey, PooledTextureDescriptor>,
    ) -> Result<(), WgpuRenderError> {
        let needed = self.history_slots_needed(requests);
        self.persistent_textures
            .check_available(needed.saturating_sub(2 * self.history_victims(requests).len()))
    }

    pub(super) fn prepare_history_group(
        &mut self,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        requests: &[(PersistentTextureKey, PooledTextureDescriptor, bool)],
    ) -> Result<(), WgpuRenderError> {
        self.settle_in_flight_history();
        let mut combined = self.planned_history.clone();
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
        Self::check_history_capacity(combined.len())?;
        // Check the whole group and protect history for the remaining planned views.
        self.check_history_pressure(&combined)?;
        let needed = self.history_slots_needed(&combined);
        for key in self.history_victims(&combined) {
            if self.persistent_textures.check_available(needed).is_ok() {
                break;
            }
            self.persistent
                .remove(&key)
                .expect("eviction candidate")
                .discard();
        }
        self.persistent_textures.check_available(needed)?;
        let mut staged = Vec::with_capacity(requests.len());
        for &(key, descriptor, reset) in requests {
            if self.pending_persistent.contains_key(&key)
                || staged.iter().any(|(existing, _)| *existing == key)
            {
                continue;
            }
            let descriptor = descriptor.normalized();
            let temporal_generation = self.temporal_generation(key);
            let mut entry = if let Some(resident) = self
                .persistent
                .get(&key)
                .filter(|entry| entry.textures[0].descriptor() == descriptor)
            {
                resident.clone()
            } else {
                PersistentTextures {
                    textures: [
                        self.persistent_textures.acquire(gpu, descriptor, work)?,
                        self.persistent_textures.acquire(gpu, descriptor, work)?,
                    ],
                    current: 0,
                    temporal_generation,
                    last_written: 0,
                    written: false,
                }
            };
            if reset || entry.temporal_generation != temporal_generation {
                entry.last_written = 0;
                entry.temporal_generation = temporal_generation;
            }
            entry.written = false;
            staged.push((key, entry));
        }
        self.pending_persistent.extend(staged);
        Ok(())
    }

    fn temporal_generation(&self, key: PersistentTextureKey) -> u64 {
        self.pending_temporal
            .get(&key.view)
            .filter(|state| state.sample.target == key.target)
            .map_or(0, |state| state.reset_generation)
    }

    pub(super) fn mark_persistent_written(&mut self, key: PersistentTextureKey) {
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

    pub(super) fn persistent_pair(&self, key: PersistentTextureKey) -> PersistentTexturePair<'_> {
        let entry = &self.pending_persistent[&key];
        let prev = (entry.last_written != 0
            && self
                .target_commits
                .get(&key.target)
                .is_some_and(|clock| clock.0 == entry.last_written))
        .then(|| &entry.textures[1 - entry.current]);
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
                    state.sample.source == sample.source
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
                    .copied()
                    .unwrap_or_default();
                let valid = previous.filter(|state| state.sample.submission_sequence == last);
                let frame_index =
                    valid.map_or(0, |state| state.context.frame_index.saturating_add(1));
                let mut context = sample.context(valid.map(|state| &state.sample), frame_index);
                context.target_sequence = count.saturating_add(1);
                let reset_generation = valid
                    .filter(|_| !context.reset_geometry)
                    .map_or(sample.submission_sequence, |state| state.reset_generation);
                TemporalState {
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
            let reusable = descriptor
                .can_alias()
                .then(|| {
                    self.transients.iter().find(|lease| {
                        Arc::strong_count(lease) == 1 && lease.descriptor() == descriptor
                    })
                })
                .flatten();
            let lease = if let Some(lease) = reusable {
                Arc::clone(lease)
            } else {
                let lease = self.textures.acquire(gpu, descriptor, work)?;
                self.transients.push(Arc::clone(&lease));
                lease
            };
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
