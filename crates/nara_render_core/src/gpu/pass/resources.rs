use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
};

use nara_core::{Mat4, Vec3};

use nara_asset::RuntimeAssetSource;

use crate::{Extent2d, RenderFrameSourceGeneration, RenderViewId, ViewportRect};

use crate::gpu::{
    FrameRingBuffer, GpuContext, GpuEpoch, GpuImageCache, GpuSubmission, GpuWorkStatus,
    PooledTextureDescriptor, SamplerCache, TextureCache, TextureLease, View3dMetadata,
    WgpuNativeWorkStats, WgpuRenderError, work::GpuBoundary,
};

const HISTORY_IDLE_FRAMES: u64 = 4;

fn frame_texture_cache(backend: wgpu::Backend) -> TextureCache {
    // WebGPU completion is asynchronous. Leave room for a second full frame while the
    // first still owns its leases. Renderer preflight bounds each submission separately.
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
}

/// The last submitted history and this frame's writable destination.
pub struct PersistentTexturePair<'a> {
    pub prev: Option<&'a wgpu::TextureView>,
    pub current: &'a wgpu::TextureView,
    pub prev_residency: Option<Weak<()>>,
    pub current_residency: Weak<()>,
    pub history_valid: bool,
}

#[derive(Clone)]
struct PersistentTextures {
    textures: [Arc<TextureLease>; 2],
    previous: Option<usize>,
    last_used: u64,
    temporal_generation: u64,
}

impl PersistentTextures {
    fn current(&self) -> usize {
        self.previous.map_or(0, |index| 1 - index)
    }
}

/// Temporal inputs for the current view, based on its last submitted frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTemporalContext {
    pub prev_world_to_clip: Mat4,
    pub prev_relative_world_to_clip: Mat4,
    pub prev_origin: Vec3,
    pub time_seconds: f32,
    pub delta_seconds: f32,
    pub frame_index: u32,
    pub history_reset: bool,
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

pub(super) struct TemporalSample {
    pub(super) source: RenderFrameSourceGeneration,
    pub(super) camera: ViewTemporalCamera,
    pub(super) cut: Option<u64>,
    pub(super) time_seconds: f32,
    pub(super) delta_seconds: f32,
    pub(super) has_clock: bool,
}

#[derive(Clone)]
struct TemporalState {
    sample: TemporalSample,
    context: ViewTemporalContext,
    last_used: u64,
    reset_generation: u64,
}

impl Clone for TemporalSample {
    fn clone(&self) -> Self {
        *self
    }
}
impl Copy for TemporalSample {}

fn projection_changed(prev: &ViewTemporalCamera, current: &ViewTemporalCamera) -> bool {
    match (prev.projection, current.projection) {
        (Some(a), Some(b)) => !a.abs_diff_eq(b, 1e-5),
        (None, None) => {
            // For manual ViewMapping3d::new callers without an explicit projection matrix,
            // a changed clip matrix at an unchanged camera pose proves a projection jump (e.g. FOV).
            let same_pose = prev.position.abs_diff_eq(current.position, 1e-5)
                && prev.forward.abs_diff_eq(current.forward, 1e-5)
                && prev.right.abs_diff_eq(current.right, 1e-5);
            same_pose && !prev.world_to_clip.abs_diff_eq(current.world_to_clip, 1e-4)
        }
        _ => true,
    }
}

impl TemporalSample {
    fn context(&self, previous: Option<&Self>, frame_index: u32) -> ViewTemporalContext {
        let history_reset = previous.is_none_or(|prev| {
            prev.camera.extent != self.camera.extent
                || prev.camera.viewport != self.camera.viewport
                || projection_changed(&prev.camera, &self.camera)
                || (self.cut.is_some() && prev.cut != self.cut)
                || prev.camera.position.distance_squared(self.camera.position) > 32.0_f32.powi(2)
                || prev.camera.forward.dot(self.camera.forward) < 0.5
                || prev.camera.right.dot(self.camera.right) < 0.5
        });
        let valid_prev = previous.filter(|_| !history_reset);
        let time_seconds = previous.map_or(self.time_seconds, |prev| {
            prev.time_seconds.max(self.time_seconds)
        });
        let delta_seconds = match previous {
            Some(prev) if self.has_clock && prev.has_clock => {
                (time_seconds - prev.time_seconds).max(0.0)
            }
            _ => self.delta_seconds.max(0.0),
        };
        ViewTemporalContext {
            prev_world_to_clip: valid_prev
                .map_or(self.camera.world_to_clip, |prev| prev.camera.world_to_clip),
            prev_relative_world_to_clip: valid_prev
                .map_or(self.camera.relative_world_to_clip, |prev| {
                    prev.camera.relative_world_to_clip
                }),
            prev_origin: valid_prev.map_or(self.camera.position, |prev| prev.camera.position),
            time_seconds,
            delta_seconds,
            frame_index,
            history_reset,
        }
    }
}

struct InFlightHistory {
    submission: GpuSubmission,
    persistent_keys: Vec<PersistentTextureKey>,
    temporal_views: Vec<RenderViewId>,
    // Keep texture leases alive until the GPU submission finishes so pool eviction cannot
    // reclaim textures still referenced by in-flight queue commands.
    _retained: Vec<Arc<TextureLease>>,
}

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    pub(super) uploads: FrameRingBuffer,
    pub(super) images: GpuImageCache,
    pub(super) samplers: SamplerCache,
    pub(super) frame: u64,
    pub(in crate::gpu) view_3d_metadata: HashMap<RenderViewId, View3dMetadata>,
    pub(in crate::gpu) textures: TextureCache,
    persistent_textures: TextureCache,
    transients: Vec<Arc<TextureLease>>,
    committed_frames: u64,
    persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    pending_persistent: HashMap<PersistentTextureKey, PersistentTextures>,
    temporal: HashMap<RenderViewId, TemporalState>,
    pending_temporal: HashMap<RenderViewId, TemporalState>,
    in_flight_history: VecDeque<InFlightHistory>,
    pub(super) view_exposure: HashMap<RenderViewId, wgpu::TextureView>,
}

impl GpuFrameResources {
    pub fn new(context: &GpuContext) -> Self {
        Self {
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(context, "nara_sampled_image", 1024),
            samplers: SamplerCache::new(context.device()),
            frame: 0,
            view_3d_metadata: HashMap::new(),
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
        }
    }

    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        self.settle_in_flight_history();
        self.view_3d_metadata.clear();
        self.view_exposure.clear();
        self.pending_temporal.clear();
        self.pending_persistent.clear();
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        self.uploads.begin_frame(epoch);
    }

    pub(in crate::gpu) fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.images.set_asset_source(source);
    }

    pub(in crate::gpu) fn discard_caches(&mut self) {
        self.images.clear();
        self.samplers.clear();
        self.uploads = FrameRingBuffer::default();
        self.textures.reset();
        self.persistent_textures.reset();
        self.persistent.clear();
        self.pending_persistent.clear();
        self.temporal.clear();
        self.pending_temporal.clear();
        self.in_flight_history.clear();
        self.view_exposure.clear();
        self.view_3d_metadata.clear();
        self.committed_frames = 0;
    }

    pub(in crate::gpu) fn retain_transients(&self, retained: &mut Vec<Box<dyn Send + Sync>>) {
        retained.extend(
            self.transients
                .iter()
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>),
        );
        retained.extend(self.pending_persistent.values().flat_map(|entry| {
            entry
                .textures
                .iter()
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>)
        }));
    }

    pub(in crate::gpu) fn discard_view_history(&mut self, views: &[crate::ExtractedView]) {
        self.pending_persistent
            .retain(|key, _| !views.iter().any(|view| view.id == key.view));
        for view in views {
            self.pending_temporal.remove(&view.id);
            self.view_exposure.remove(&view.id);
        }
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

    fn settle_in_flight_history(&mut self) {
        let mut invalidated_persistent = Vec::new();
        let mut invalidated_temporal = Vec::new();
        while let Some(front) = self.in_flight_history.front() {
            match front.submission.status() {
                GpuWorkStatus::Pending => break,
                GpuWorkStatus::Complete => {
                    let _ = self.in_flight_history.pop_front();
                }
                GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {
                    let failed = self
                        .in_flight_history
                        .pop_front()
                        .expect("front entry exists");
                    invalidated_persistent.extend(failed.persistent_keys);
                    invalidated_temporal.extend(failed.temporal_views);
                }
            }
        }
        for key in invalidated_persistent {
            if let Some(entry) = self.persistent.remove(&key) {
                for lease in entry.textures {
                    lease.discard();
                }
            }
        }
        for view in invalidated_temporal {
            self.temporal.remove(&view);
        }
    }

    fn commit_history_maps(
        &mut self,
        persistent: HashMap<PersistentTextureKey, PersistentTextures>,
        temporal: HashMap<RenderViewId, TemporalState>,
    ) {
        self.committed_frames = self.committed_frames.saturating_add(1);
        let frame = self.committed_frames;
        for (key, mut entry) in persistent {
            entry.previous = Some(entry.current());
            entry.last_used = frame;
            self.persistent.insert(key, entry);
        }
        self.persistent
            .retain(|_, entry| frame - entry.last_used <= HISTORY_IDLE_FRAMES);
        for (view, mut entry) in temporal {
            entry.last_used = frame;
            self.temporal.insert(view, entry);
        }
        self.temporal
            .retain(|_, entry| frame - entry.last_used <= HISTORY_IDLE_FRAMES);
    }

    fn finish_history(&mut self, submission: Option<&GpuSubmission>) {
        self.settle_in_flight_history();
        let Some(submission) = submission else {
            self.pending_persistent.clear();
            self.pending_temporal.clear();
            return;
        };
        let persistent = std::mem::take(&mut self.pending_persistent);
        let temporal = std::mem::take(&mut self.pending_temporal);
        match submission.status() {
            GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {}
            GpuWorkStatus::Pending | GpuWorkStatus::Complete => {
                // Queue submissions execute in strict FIFO order on both native and WebGPU, so
                // advancing history immediately lets overlapping async frames read the prior
                // submission's written ping-pong texture and temporal state while tracking
                // in-flight leases and rolling back if the submission later fails or cancels.
                if submission.status() == GpuWorkStatus::Pending
                    && (!persistent.is_empty() || !temporal.is_empty())
                {
                    let persistent_keys = persistent.keys().copied().collect();
                    let temporal_views = temporal.keys().copied().collect();
                    let retained = persistent
                        .values()
                        .flat_map(|entry| entry.textures.iter().cloned())
                        .collect();
                    self.in_flight_history.push_back(InFlightHistory {
                        submission: submission.clone(),
                        persistent_keys,
                        temporal_views,
                        _retained: retained,
                    });
                }
                self.commit_history_maps(persistent, temporal);
            }
        }
    }

    fn reclaim_inactive_persistent(&mut self, keep_key: PersistentTextureKey) -> bool {
        let candidate = self
            .persistent
            .iter()
            .filter(|&(&key, _)| {
                key != keep_key
                    && !self.pending_persistent.contains_key(&key)
                    && !self
                        .in_flight_history
                        .iter()
                        .any(|pending| pending.persistent_keys.contains(&key))
            })
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(&key, _)| key);
        let Some(victim) = candidate else {
            return false;
        };
        if let Some(entry) = self.persistent.remove(&victim) {
            for lease in entry.textures {
                lease.discard();
            }
        }
        true
    }

    fn acquire_persistent_pair(
        &mut self,
        gpu: &GpuContext,
        key: PersistentTextureKey,
        descriptor: PooledTextureDescriptor,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<[Arc<TextureLease>; 2], WgpuRenderError> {
        loop {
            match self.persistent_textures.acquire(gpu, descriptor, work) {
                Ok(first) => match self.persistent_textures.acquire(gpu, descriptor, work) {
                    Ok(second) => return Ok([first, second]),
                    Err(WgpuRenderError::TargetsBusy) => {
                        first.discard();
                        if !self.reclaim_inactive_persistent(key) {
                            return Err(WgpuRenderError::TargetsBusy);
                        }
                    }
                    Err(error) => {
                        first.discard();
                        return Err(error);
                    }
                },
                Err(WgpuRenderError::TargetsBusy) => {
                    if !self.reclaim_inactive_persistent(key) {
                        return Err(WgpuRenderError::TargetsBusy);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Acquires an exclusive writable history slot for the calling frame's encoder.
    /// Encode writes into `current` before submitting. Queue writes bypass frame rollback.
    /// Multiple passes may reacquire the same slot with an identical descriptor.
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
            .or_else(|| self.temporal.get(&key.view))
            .map_or(0, |state| state.reset_generation);
        if self.pending_persistent.contains_key(&key) {
            let slot = self
                .pending_persistent
                .get(&key)
                .expect("pending slot exists");
            if slot.textures[0].descriptor() != descriptor
                || (reset_history && slot.previous.is_some())
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "conflicting persistent texture requests in one frame",
                ));
            }
        } else {
            let committed = self.persistent.get(&key).filter(|slot| {
                !reset_history
                    && slot.textures[0].descriptor() == descriptor
                    && slot.temporal_generation == current_temporal_gen
            });
            let slot = if let Some(committed) = committed {
                committed.clone()
            } else {
                let textures = self.acquire_persistent_pair(gpu, key, descriptor, work)?;
                PersistentTextures {
                    textures,
                    previous: None,
                    last_used: 0,
                    temporal_generation: current_temporal_gen,
                }
            };
            self.pending_persistent.insert(key, slot);
        }
        let entry = self
            .pending_persistent
            .get(&key)
            .expect("inserted pending slot exists");
        let prev = entry.previous.map(|index| &entry.textures[index]);
        let current = &entry.textures[entry.current()];
        Ok(PersistentTexturePair {
            prev: prev.map(|lease| lease.target().view),
            current: current.target().view,
            prev_residency: prev.map(|lease| lease.weak_residency()),
            current_residency: current.weak_residency(),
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
                let previous = self
                    .temporal
                    .get(&view)
                    .filter(|state| state.sample.source == sample.source);
                // A missing clock sample inherits the last committed time for manual render packets.
                sample.time_seconds = sample
                    .time_seconds
                    .max(previous.map_or(0.0, |state| state.sample.time_seconds));
                let frame_index =
                    previous.map_or(0, |state| state.context.frame_index.saturating_add(1));
                let context = sample.context(previous.map(|state| &state.sample), frame_index);
                let prev_gen = previous.map_or(0, |state| state.reset_generation);
                let reset_generation = if context.history_reset {
                    prev_gen.saturating_add(1)
                } else {
                    prev_gen
                };
                TemporalState {
                    sample,
                    context,
                    last_used: 0,
                    reset_generation,
                }
            })
            .context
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
mod tests {
    use super::*;

    #[test]
    fn temporal_context_reprojects_and_resets_on_discontinuities() {
        let extent = Extent2d::new(64, 64).unwrap();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let proj_a = Mat4::from_scale(Vec3::new(1.0, 1.0, 1.0));
        let proj_b = Mat4::from_scale(Vec3::new(1.5, 1.5, 1.0));
        let previous = TemporalSample {
            source,
            camera: ViewTemporalCamera {
                world_to_clip: Mat4::IDENTITY,
                relative_world_to_clip: proj_a,
                projection: Some(proj_a),
                position: Vec3::ZERO,
                forward: Vec3::NEG_Z,
                right: Vec3::X,
                viewport: ViewportRect::from_extent(extent).unwrap(),
                extent,
            },
            cut: None,
            time_seconds: 1.0,
            delta_seconds: 0.016,
            has_clock: true,
        };
        let mut current = TemporalSample {
            time_seconds: 2.0,
            camera: ViewTemporalCamera {
                world_to_clip: Mat4::from_translation(Vec3::X),
                position: Vec3::X,
                ..previous.camera
            },
            ..previous
        };
        let first = previous.context(None, 0);
        assert!(first.history_reset);
        assert_eq!(first.prev_world_to_clip, previous.camera.world_to_clip);
        let next = current.context(Some(&previous), 1);
        assert!(!next.history_reset);
        assert_eq!(next.prev_world_to_clip, previous.camera.world_to_clip);
        assert_eq!(next.frame_index, 1);
        assert_eq!(next.time_seconds, 2.0);
        assert!((next.delta_seconds - 1.0).abs() < 1e-6);
        // Duplicate submission of the exact same clock sample produces zero delta_seconds.
        assert_eq!(previous.context(Some(&previous), 1).delta_seconds, 0.0);
        // Changing camera projection (FOV/aspect/ortho) must trigger history_reset.
        current.camera.projection = Some(proj_b);
        assert!(current.context(Some(&previous), 1).history_reset);
        current.camera.projection = Some(proj_a);
        current.camera.extent.width += 1;
        assert!(current.context(Some(&previous), 1).history_reset);
        current.camera.extent = extent;
        current.camera.viewport.physical_width -= 1;
        assert!(current.context(Some(&previous), 1).history_reset);
        current.camera.viewport = previous.camera.viewport;
        current.cut = Some(1);
        let cut = current.context(Some(&previous), 1);
        assert!(cut.history_reset);
        assert_eq!(cut.prev_world_to_clip, current.camera.world_to_clip);
        assert!(!current.context(Some(&current), 2).history_reset);
        current.cut = None;
        current.camera.position = Vec3::X * 100.0;
        assert!(current.context(Some(&previous), 1).history_reset);
        current.camera.position = Vec3::X;
        current.camera.right = Vec3::NEG_X;
        assert!(current.context(Some(&previous), 1).history_reset);

        // Manual ViewMapping3d::new (projection = None) must reset history if the clip matrix
        // changes while the camera pose stays fixed (e.g., an FOV jump).
        let manual_prev = TemporalSample {
            camera: ViewTemporalCamera {
                projection: None,
                ..previous.camera
            },
            ..previous
        };
        let manual_fov_jump = TemporalSample {
            time_seconds: 2.0,
            camera: ViewTemporalCamera {
                projection: None,
                world_to_clip: proj_b,
                ..previous.camera
            },
            ..previous
        };
        assert!(manual_fov_jump.context(Some(&manual_prev), 1).history_reset);
    }

    #[test]
    fn orthographic_camera_at_100m_has_exact_zero_relative_translation_error() {
        let origin = Vec3::new(100_000_000.0, 0.0, 0.0);
        let world_from_camera = Mat4::from_translation(origin);
        let projection = Mat4::from_cols(
            nara_core::Vec4::new(1.0 / 3.0, 0.0, 0.0, 0.0),
            nara_core::Vec4::new(0.0, 1.0 / 3.0, 0.0, 0.0),
            nara_core::Vec4::new(0.0, 0.0, 1.0 / 99.9, 0.0),
            nara_core::Vec4::new(0.0, 0.0, 100.0 / 99.9, 1.0),
        );
        let mapping = crate::ViewMapping3d::from_camera(world_from_camera, projection).unwrap();
        assert_eq!(mapping.camera_world_position(), Some(origin));
        assert_eq!(mapping.view_to_clip_matrix(), Some(projection));
        let relative = mapping.relative_world_to_clip_matrix().unwrap();
        // Relative origin (0, 0, -10) maps to exact X=0 NDC with zero f32 cancellation!
        let clip = relative * nara_core::Vec4::new(0.0, 0.0, -10.0, 1.0);
        assert!(clip.x.abs() < 1e-7, "expected zero X offset, got {clip:?}");
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn persistent_textures_flip_only_on_submission_and_reclaim_inactive_views() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let mut resources = GpuFrameResources::new(&gpu);
        let key = PersistentTextureKey {
            view: RenderViewId::try_acquire().unwrap(),
            slot: "test.history",
        };
        let descriptor = PooledTextureDescriptor::target(
            Extent2d::new(4, 4).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let resized = PooledTextureDescriptor::target(
            Extent2d::new(8, 8).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let owner = gpu.owner().unwrap();
        let finish = |resources: &mut GpuFrameResources, commit| {
            let ticket = if commit {
                let mut retained = Vec::new();
                resources.retain_transients(&mut retained);
                Some(gpu.submit_owned(&owner, [], retained).unwrap().0)
            } else {
                None
            };
            resources.end_frame(&gpu, &owner, ticket.as_ref(), None);
            resources.begin_frame(gpu.epoch());
        };
        let mut work = WgpuNativeWorkStats::default();
        resources.begin_frame(gpu.epoch());
        let first = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        assert!(!first.history_valid);
        assert!(first.prev.is_none());
        let first_view = first.current.clone();
        let first_residency = first.current_residency;
        finish(&mut resources, true);
        let allocations = work.created_texture_calls;
        let second = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        assert_eq!(second.prev, Some(&first_view));
        assert!(second.prev_residency.unwrap().ptr_eq(&first_residency));
        let second_view = second.current.clone();
        finish(&mut resources, false);
        let retry = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        assert_eq!(retry.prev, Some(&first_view));
        assert_eq!(retry.current, &second_view);
        assert_eq!(work.created_texture_calls, allocations);
        finish(&mut resources, true);
        for (new_descriptor, reset) in [(descriptor, true), (resized, false)] {
            let invalidated = resources
                .acquire_persistent_texture(&gpu, &mut work, key, new_descriptor, reset)
                .unwrap();
            assert!(!invalidated.history_valid);
            assert!(invalidated.prev.is_none());
            assert_ne!(invalidated.current, &first_view);
            assert_ne!(invalidated.current, &second_view);
            finish(&mut resources, false);
        }
        let restored = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        assert_eq!(restored.prev, Some(&second_view));
        assert_eq!(restored.current, &first_view);
        finish(&mut resources, true);
        for _ in 0..HISTORY_IDLE_FRAMES {
            finish(&mut resources, true);
            assert!(resources.persistent.contains_key(&key));
        }
        finish(&mut resources, false);
        assert!(resources.persistent.contains_key(&key));
        finish(&mut resources, true);
        assert!(!resources.persistent.contains_key(&key));
        let recreated = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        assert!(!recreated.history_valid);
        finish(&mut resources, true);
        // Saturating the dedicated persistent pool (without starving the transient pool)
        // and then replacing a view after GPU completion must reclaim inactive history cleanly.
        resources.persistent_textures = TextureCache::with_max_active(8);
        resources.persistent.clear();
        for _ in 0..4 {
            let vkey = PersistentTextureKey {
                view: RenderViewId::try_acquire().unwrap(),
                slot: "test.pool_pressure",
            };
            let _ = resources
                .acquire_persistent_texture(&gpu, &mut work, vkey, descriptor, false)
                .unwrap();
        }
        finish(&mut resources, true);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        gpu.collect(&owner).unwrap();
        let replacement = PersistentTextureKey {
            view: RenderViewId::try_acquire().unwrap(),
            slot: "test.pool_pressure",
        };
        let _ = resources
            .acquire_persistent_texture(&gpu, &mut work, replacement, descriptor, false)
            .unwrap();
        finish(&mut resources, true);
        resources.discard_caches();
        assert!(resources.persistent.is_empty());
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn webgpu_frame_texture_pool_holds_two_frames_until_leases_return() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let cache = frame_texture_cache(wgpu::Backend::BrowserWebGpu);
        let descriptor = PooledTextureDescriptor::target(
            Extent2d::new(4, 4).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        let mut work = WgpuNativeWorkStats::default();
        let mut acquire_frame = || {
            cache.check_available(TextureCache::MAX_ACTIVE).unwrap();
            (0..TextureCache::MAX_ACTIVE)
                .map(|_| cache.acquire(&gpu, descriptor, &mut work).unwrap())
                .collect::<Vec<_>>()
        };

        let first = acquire_frame();
        let second = acquire_frame();
        assert!(matches!(
            cache.check_available(1),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_ne!(first[0].target().view, second[0].target().view);
        drop(first);
        let third = acquire_frame();
        assert_eq!(cache.stats().created, (2 * TextureCache::MAX_ACTIVE) as u64);
        drop((second, third));
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn overlapping_pending_submissions_preserve_ping_pong_history_and_advance_temporal_state() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let mut resources = GpuFrameResources::new(&gpu);
        let view = RenderViewId::try_acquire().unwrap();
        let key = PersistentTextureKey {
            view,
            slot: "test.overlapping",
        };
        let extent = Extent2d::new(8, 8).unwrap();
        let descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let camera = ViewTemporalCamera {
            world_to_clip: Mat4::IDENTITY,
            relative_world_to_clip: Mat4::IDENTITY,
            projection: Some(Mat4::IDENTITY),
            position: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            right: Vec3::X,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            extent,
        };
        let owner = gpu.owner().unwrap();
        let mut work = WgpuNativeWorkStats::default();
        let mut written_views = Vec::new();
        let mut initial_allocs = 0;

        // Submit three consecutive frames WITHOUT polling/waiting on the GPU between frames
        // (matching browser WebGPU overlapping async submissions).
        for step in 0..3u32 {
            resources.begin_frame(gpu.epoch());
            let temporal = resources.prepare_temporal(
                view,
                TemporalSample {
                    source,
                    camera,
                    cut: None,
                    time_seconds: step as f32 * 0.016,
                    delta_seconds: 0.016,
                    has_clock: true,
                },
            );
            assert_eq!(temporal.frame_index, step);
            assert_eq!(temporal.history_reset, step == 0);
            let pair = resources
                .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
                .unwrap();
            if step == 0 {
                assert!(!pair.history_valid);
                assert!(pair.prev.is_none());
                initial_allocs = work.created_texture_calls;
            } else {
                assert!(pair.history_valid, "step {step} lost overlapping history");
                assert_eq!(pair.prev, Some(&written_views[(step - 1) as usize]));
                assert_eq!(
                    work.created_texture_calls, initial_allocs,
                    "overlapping submission at step {step} allocated extra persistent textures"
                );
            }
            written_views.push(pair.current.clone());
            let mut retained = Vec::new();
            resources.retain_transients(&mut retained);
            let (ticket, _) = gpu.submit_owned(&owner, [], retained).unwrap();
            resources.end_frame(&gpu, &owner, Some(&ticket), None);
        }
        assert_eq!(written_views[0], written_views[2]);
        assert_ne!(written_views[0], written_views[1]);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        gpu.collect(&owner).unwrap();
        resources.begin_frame(gpu.epoch());
        assert!(resources.in_flight_history.is_empty());
    }
}
