use crate::gpu::GpuAllocationId;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use glam::{DVec2, DVec3};
use nara_core::{Mat4, Vec3, Vec4};

use nara_asset::RuntimeAssetSource;

use crate::{Extent2d, RenderFrameSourceGeneration, RenderTarget, RenderViewId, ViewportRect};

use crate::gpu::{
    FrameRingBuffer, GpuContext, GpuEpoch, GpuImageCache, GpuMeshCache, GpuSubmission,
    GpuWorkStatus, PooledTextureDescriptor, ResidencyBindGroupCache, SamplerCache, TextureCache,
    TextureLease, ViewFrameContext3d, WgpuNativeWorkStats, WgpuRenderError,
    mesh_asset::{MeshKey, Vertex},
    work::GpuBoundary,
};

const HISTORY_IDLE_FRAMES: u64 = 4;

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
    pub time_seconds: f32,
    pub delta_seconds: f32,
    /// Advances with consecutive view samples, including camera cuts.
    pub frame_index: u32,
    /// Previous geometry and camera samples are discontinuous.
    pub reset_geometry: bool,
    /// Previous lighting samples are discontinuous. Also set on geometry resets.
    pub reset_lighting: bool,
    /// Logical destination whose camera and texture history this view uses.
    pub target: RenderTarget,
    /// Renderer-local sequence that advances only when a submission commits.
    pub submission_sequence: u64,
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
    pub(super) camera: ViewTemporalCamera,
    pub(super) world_origin_offset: [f64; 3],
    pub(super) cuts: ViewTemporalCuts,
    pub(super) time_seconds: f32,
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
                (time_seconds - prev.time_seconds).max(0.0)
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
            submission_sequence: self.submission_sequence,
        }
    }
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    pub(super) uploads: FrameRingBuffer,
    pub(super) images: GpuImageCache,
    pub(super) samplers: SamplerCache,
    pub(super) meshes: Option<GpuMeshCache<MeshKey>>,
    pub(super) mesh_vertices: Vec<Vertex>,
    pub(super) residency_bind_groups: ResidencyBindGroupCache,
    pub(super) frame: u64,
    pub(in crate::gpu) view_frame_context_3d: HashMap<RenderViewId, ViewFrameContext3d>,
    pub(in crate::gpu) textures: TextureCache,
    persistent_textures: TextureCache,
    transients: Vec<Arc<TextureLease>>,
    committed_frames: u64,
    persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    pending_persistent: HashMap<PersistentTextureKey, PersistentTextures>,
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
            persistent_textures: TextureCache::with_max_active(128),
            transients: Vec::new(),
            committed_frames: 0,
            persistent: HashMap::new(),
            pending_persistent: HashMap::new(),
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
        self.view_frame_context_3d.clear();
        self.view_exposure.clear();
        self.pending_temporal.clear();
        self.pending_persistent.clear();
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        if let Some(meshes) = &mut self.meshes {
            // A probe-only mesh can be visible in just one face of an amortized cube capture.
            meshes.prune(self.frame, 6);
        }
        self.residency_bind_groups.prune();
        self.uploads.begin_frame(epoch);
    }

    pub(super) fn next_submission_sequence(&self) -> u64 {
        self.committed_frames.saturating_add(1)
    }

    pub(in crate::gpu) fn texture_residency(&self) -> (u64, usize) {
        let (frame_idle, frame_active) = self.textures.residency();
        let (history_idle, history_active) = self.persistent_textures.residency();
        (frame_idle + history_idle, frame_active + history_active)
    }

    pub(in crate::gpu) fn set_idle_texture_budget_bytes(&self, budget_bytes: u64) {
        let history_bytes = budget_bytes / 4;
        self.textures
            .set_idle_budget_bytes(budget_bytes - history_bytes);
        self.persistent_textures
            .set_idle_budget_bytes(history_bytes);
    }

    pub(in crate::gpu) fn retire_history(&mut self, target: impl Fn(RenderTarget) -> bool) {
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
        self.view_frame_context_3d.clear();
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

    pub(in crate::gpu) fn discard_view_history(&mut self, views: &[crate::ExtractedView]) {
        self.pending_persistent
            .retain(|key, _| !views.iter().any(|view| view.id == key.view));
        for view in views {
            self.pending_temporal.remove(&view.id);
            self.view_exposure.remove(&view.id);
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
        self.finish_history(submission);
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
        for (key, mut entry) in self.pending_persistent.drain() {
            entry.current = 1 - entry.current;
            entry.last_written = sequence;
            self.persistent.insert(key, entry);
        }
        self.temporal.extend(self.pending_temporal.drain());
        self.persistent
            .retain(|_, entry| sequence - entry.last_written <= HISTORY_IDLE_FRAMES);
        self.temporal
            .retain(|_, entry| sequence - entry.sample.submission_sequence <= HISTORY_IDLE_FRAMES);
    }

    fn reclaim_inactive_persistent(&mut self, replacing: PersistentTextureKey) -> bool {
        let in_flight = self.in_flight_history.front();
        let victim = self
            .persistent
            .iter()
            .filter(|&(&key, entry)| {
                !self.pending_persistent.contains_key(&key)
                    && in_flight.is_none_or(|(sequence, _)| entry.last_written < *sequence)
            })
            .min_by_key(|&(&key, entry)| (key != replacing, entry.last_written))
            .map(|(&key, _)| key);
        let Some(entry) = victim.and_then(|key| self.persistent.remove(&key)) else {
            return false;
        };
        entry.discard();
        true
    }

    fn acquire_persistent_pair(
        &mut self,
        gpu: &GpuContext,
        key: PersistentTextureKey,
        descriptor: PooledTextureDescriptor,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<[Arc<TextureLease>; 2], WgpuRenderError> {
        descriptor.validate_on(gpu)?;
        loop {
            match self.persistent_textures.check_available(2) {
                Err(WgpuRenderError::TargetsBusy) if self.reclaim_inactive_persistent(key) => {}
                result => {
                    result?;
                    break;
                }
            }
        }
        let first = self.persistent_textures.acquire(gpu, descriptor, work)?;
        match self.persistent_textures.acquire(gpu, descriptor, work) {
            Ok(second) => Ok([first, second]),
            Err(error) => {
                first.discard();
                Err(error)
            }
        }
    }

    /// Acquires an exclusive writable history slot for the calling frame's encoder.
    /// Encode writes into `current` before submitting. Queue writes bypass frame rollback.
    /// Prepare the view's temporal camera first. Multiple passes may reacquire the same slot
    /// with an identical descriptor.
    pub fn acquire_persistent_texture(
        &mut self,
        gpu: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        key: PersistentTextureKey,
        descriptor: PooledTextureDescriptor,
        reset_history: bool,
    ) -> Result<PersistentTexturePair<'_>, WgpuRenderError> {
        self.settle_in_flight_history();
        let descriptor = descriptor.normalized();
        let current_temporal_gen = self
            .pending_temporal
            .get(&key.view)
            .filter(|state| state.sample.target == key.target)
            .map_or(0, |state| state.reset_generation);
        let last_committed = self.committed_frames;
        if let Some(slot) = self.pending_persistent.get(&key) {
            if slot.textures[0].descriptor() != descriptor
                || slot.temporal_generation != current_temporal_gen
                || (reset_history && slot.last_written != 0)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "conflicting persistent texture requests in one frame",
                ));
            }
        } else {
            let committed = self
                .persistent
                .get(&key)
                .filter(|slot| slot.textures[0].descriptor() == descriptor);
            let slot = if let Some(committed) = committed {
                let mut slot = committed.clone();
                // Queue order preserves the ping-pong pair. A cut invalidates its contents only.
                if reset_history || slot.temporal_generation != current_temporal_gen {
                    slot.last_written = 0;
                    slot.temporal_generation = current_temporal_gen;
                }
                slot
            } else {
                let textures = self.acquire_persistent_pair(gpu, key, descriptor, work)?;
                PersistentTextures {
                    textures,
                    current: 0,
                    temporal_generation: current_temporal_gen,
                    last_written: 0,
                }
            };
            self.pending_persistent.insert(key, slot);
        }
        let entry = self
            .pending_persistent
            .get(&key)
            .expect("inserted pending slot exists");
        let prev = (entry.last_written != 0 && entry.last_written == last_committed)
            .then(|| &entry.textures[1 - entry.current]);
        let current = &entry.textures[entry.current];
        Ok(PersistentTexturePair {
            prev: prev.map(|lease| lease.target().view),
            current: current.target().view,
            prev_residency: prev.map(|lease| lease.allocation_id()),
            current_residency: current.allocation_id(),
            history_valid: prev.is_some(),
        })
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
                    state.sample.source == sample.source && state.sample.target == sample.target
                });
                // A missing clock sample inherits the last committed time for manual render packets.
                if !sample.has_clock {
                    sample.time_seconds = previous.map_or(0.0, |state| state.sample.time_seconds);
                }
                let valid = previous
                    .filter(|state| state.sample.submission_sequence == self.committed_frames);
                let frame_index =
                    valid.map_or(0, |state| state.context.frame_index.saturating_add(1));
                let context = sample.context(valid.map(|state| &state.sample), frame_index);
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
