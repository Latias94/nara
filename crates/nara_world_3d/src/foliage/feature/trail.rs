#[cfg(test)]
use nara_render_core::gpu::RenderMemoryBudget;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Mat3, Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    ViewVisibility,
};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        GpuAllocationId, GpuByteBudget, GpuContext, GpuEpoch, MeteredAllocation, PassUploads,
        SubmissionPassContext, SubmissionPassPlan, ViewResourceMap, WgpuRenderError,
        create_compute_pipeline,
    },
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::WorldBudgetCount3d;
use nara_scene::{WorldOriginOffset3d, spatial::is_origin_exempt};

use crate::{
    Heightfield3dAsset,
    foliage::foliage_envelope,
    gpu::{
        buffer_layout, camera_position, finite, sampler_layout, storage_image_layout,
        texture_entry, texture_layout,
    },
    interactors::{WorldInteractorSample, world_interactor_samples},
    shader::builtin::{FOLIAGE_TRAIL_3D, FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE, dispatch},
};

use super::ExtractedField;

pub(super) const TRAIL_RESOLUTION: u32 = 256;
pub(super) const MAX_TRAIL_INTERACTORS: usize = 256;
const RING_BYTES: u64 = TRAIL_RESOLUTION as u64 * TRAIL_RESOLUTION as u64 * 16;
// exp(-2.995732273553991) == 0.05: reaches 5% residual crush at `trail_recovery_seconds`.
pub(super) const TRAIL_RECOVERY_DECAY_K: f64 = 2.995_732_273_553_991;
// Exceeds IEEE-754 binary16 ULP across [0, 1] (~1/1024) by 4x so long recovery times never stall.
pub(super) const MIN_TRAIL_DECAY_DROP: f64 = 1.0 / 256.0;
const RING_IDLE_SUBMISSIONS: u64 = 60;
const MAX_TRAIL_DT_SECONDS: f64 = 60.0;
const REF_Y_REANCHOR_DISTANCE: f64 = 4096.0;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailUniform {
    grid: [i32; 4],
    params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailInteractor {
    pos_radius: [f32; 4],
    axis_half_height: [f32; 4],
    motion_strength: [f32; 4],
}

const _: () = {
    assert!(size_of::<TrailUniform>() == 32);
    assert!(size_of::<TrailInteractor>() == 48);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TrailRingKey {
    pub(super) view: RenderViewId,
    pub(super) field: Entity,
    pub(super) origin_exempt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TrailViewSource {
    pub(super) view: RenderViewId,
    pub(super) origin_exempt: bool,
}

#[derive(Clone)]
pub(super) struct TrailSampleBinding {
    pub(super) view: wgpu::TextureView,
    pub(super) residency: GpuAllocationId,
    pub(super) slot_parity: usize,
    pub(super) origin_world_xz: [f64; 2],
    pub(super) extent_m: f32,
    pub(super) trail_ref_y: f64,
    pub(super) active: bool,
}

#[derive(Clone, Copy, Debug)]
struct TrailRingSnapshot {
    initialized: bool,
    committed_cell: [i64; 2],
    committed_extent: f32,
    committed_elapsed: Option<Duration>,
    committed_ref_y: f64,
    committed_pending_decay_dt: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TrailStepDecision {
    effective_reset: bool,
    shift: [i32; 2],
    decay: f32,
    next_pending_decay_dt: f64,
    next_ref_y: f64,
    stamp_live: bool,
}

#[derive(Clone)]
struct TrailSubmissionPlan {
    camera: Entity,
    target: RenderTarget,
    stamp: Option<RenderPresentationStamp>,
    curr_cell: [i64; 2],
    origin_world_xz: [f64; 2],
    extent_m: f32,
    texel_size: f32,
    elapsed: Duration,
    effective_reset: bool,
    shift: [i32; 2],
    decay: f32,
    next_pending_decay_dt: f64,
    next_ref_y: f64,
    recovery_seconds: f64,
    interactors: std::ops::Range<usize>,
}

// A recorded attempt can be discarded independently of other targets in a submission.
struct RingUsage {
    camera: Entity,
    staged_camera: Entity,
    last_used_submission: u64,
}

impl RingUsage {
    fn new(camera: Entity) -> Self {
        Self {
            camera,
            staged_camera: camera,
            last_used_submission: 0,
        }
    }

    fn finish(&mut self, committed: Option<u64>) {
        if let Some(age) = committed {
            self.camera = self.staged_camera;
            self.last_used_submission = age;
        } else {
            self.staged_camera = self.camera;
        }
    }

    fn retained(&self, committed: u64) -> bool {
        committed.saturating_sub(self.last_used_submission) <= RING_IDLE_SUBMISSIONS
    }
}

// Unseen history can use spare slots, but must not delay a newly visible field
// until the idle timeout. In-flight charges alone never evict live history.
fn retire_idle_rings(
    limit: u64,
    ranked_bytes: u64,
    idle: impl Iterator<Item = (TrailRingKey, u64)>,
    pending: &mut HashSet<TrailRingKey>,
) {
    let spare =
        usize::try_from(limit.saturating_sub(ranked_bytes) / RING_BYTES).unwrap_or(usize::MAX);
    let mut idle: Vec<_> = idle.filter(|(key, _)| !pending.contains(key)).collect();
    if idle.len() > spare {
        idle.sort_unstable_by_key(|(key, age)| (*age, key.view, key.field, key.origin_exempt));
        pending.extend(
            idle.iter()
                .take(idle.len().saturating_sub(spare))
                .map(|&(key, _)| key),
        );
    }
}

struct TrailRing {
    textures: [MeteredAllocation<wgpu::Texture>; 2],
    views: [wgpu::TextureView; 2],
    compute_groups: [wgpu::BindGroup; 2],
    usage: RingUsage,
    target: RenderTarget,
    staged_target: RenderTarget,
    committed_stamp: Option<RenderPresentationStamp>,
    staged_stamp: Option<RenderPresentationStamp>,
    initialized: bool,
    committed_slot: usize,
    staged_slot: usize,
    committed_cell: [i64; 2],
    staged_cell: [i64; 2],
    committed_origin_world_xz: [f64; 2],
    staged_origin_world_xz: [f64; 2],
    committed_extent: f32,
    staged_extent: f32,
    committed_elapsed: Option<Duration>,
    staged_elapsed: Option<Duration>,
    committed_ref_y: f64,
    staged_ref_y: f64,
    committed_pending_decay_dt: f64,
    staged_pending_decay_dt: f64,
    remaining_active_seconds: f64,
    staged_remaining_active_seconds: f64,
    recovery_seconds: f64,
    staged_recovery_seconds: f64,
    recorded_submission: Option<u64>,
    recorded_by_view: Option<RenderViewId>,
}

impl TrailRing {
    fn new(
        target_gpu: &mut impl TrailEncodeTarget,
        budget: &GpuByteBudget,
        layout: &wgpu::BindGroupLayout,
        uniform_buffer: &wgpu::Buffer,
        interactor_buffer: &wgpu::Buffer,
        plan: &TrailSubmissionPlan,
    ) -> Result<Self, WgpuRenderError> {
        let camera = plan.camera;
        let target = plan.target;
        let epoch = target_gpu.gpu_context().epoch();
        let descriptor = wgpu::TextureDescriptor {
            label: Some("nara_foliage3d_trail"),
            size: wgpu::Extent3d {
                width: TRAIL_RESOLUTION,
                height: TRAIL_RESOLUTION,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        let textures = [
            target_gpu
                .uploads()
                .create_texture(&descriptor, Some(budget))?,
            target_gpu
                .uploads()
                .create_texture(&descriptor, Some(budget))?,
        ];
        let views = [
            textures[0].get(epoch)?.create_view(&Default::default()),
            textures[1].get(epoch)?.create_view(&Default::default()),
        ];
        // Pre-create both ping-pong compute bind groups indexed by destination write slot.
        let compute_groups = [0usize, 1usize].map(|write_slot| {
            let read_slot = 1 - write_slot;
            nara_render_core::gpu::GpuContext::create_bind_group(
                target_gpu.device(),
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_foliage3d_trail_compute"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: interactor_buffer.as_entire_binding(),
                        },
                        texture_entry(2, &views[read_slot]),
                        texture_entry(3, &views[write_slot]),
                    ],
                },
            )
        });
        Ok(Self {
            textures,
            views,
            compute_groups,
            usage: RingUsage::new(camera),
            target,
            staged_target: target,
            committed_stamp: None,
            staged_stamp: None,
            initialized: false,
            committed_slot: 0,
            staged_slot: 0,
            committed_cell: [0, 0],
            staged_cell: [0, 0],
            committed_origin_world_xz: [0.0, 0.0],
            staged_origin_world_xz: [0.0, 0.0],
            committed_extent: 48.0,
            staged_extent: 48.0,
            committed_elapsed: None,
            staged_elapsed: None,
            committed_ref_y: 0.0,
            staged_ref_y: 0.0,
            committed_pending_decay_dt: 0.0,
            staged_pending_decay_dt: 0.0,
            remaining_active_seconds: 0.,
            staged_remaining_active_seconds: 0.,
            recovery_seconds: 1.,
            staged_recovery_seconds: 1.,
            recorded_submission: None,
            recorded_by_view: None,
        })
    }

    fn snapshot(&self) -> TrailRingSnapshot {
        TrailRingSnapshot {
            initialized: self.initialized,
            committed_cell: self.committed_cell,
            committed_extent: self.committed_extent,
            committed_elapsed: self.committed_elapsed,
            committed_ref_y: self.committed_ref_y,
            committed_pending_decay_dt: self.committed_pending_decay_dt,
        }
    }

    fn active_slot(&self, submission: u64) -> usize {
        if self.recorded_submission == Some(submission) {
            self.staged_slot
        } else {
            self.committed_slot
        }
    }

    fn active_origin_world_xz(&self, submission: u64) -> [f64; 2] {
        if self.recorded_submission == Some(submission) {
            self.staged_origin_world_xz
        } else {
            self.committed_origin_world_xz
        }
    }

    fn active_extent(&self, submission: u64) -> f32 {
        if self.recorded_submission == Some(submission) {
            self.staged_extent
        } else {
            self.committed_extent
        }
    }

    fn active_ref_y(&self, submission: u64) -> f64 {
        if self.recorded_submission == Some(submission) {
            self.staged_ref_y
        } else {
            self.committed_ref_y
        }
    }
}

/// Storage-texture-free 1x1 zero fallback sample texture used when a field disables trails,
/// a reflection view has no matching consumer ring, or the device lacks compute storage textures.
struct TrailFallbackTexture {
    epoch: GpuEpoch,
    texture: MeteredAllocation<wgpu::Texture>,
    view: wgpu::TextureView,
}

impl TrailFallbackTexture {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Result<Self, WgpuRenderError> {
        let allocation = gpu.uploads().create_texture(
            &wgpu::TextureDescriptor {
                label: Some("nara_foliage3d_trail_fallback"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
            None,
        )?;
        let texture = allocation.get(gpu.epoch)?;
        gpu.uploads().write_texture(
            texture.as_image_copy(),
            &[0u8; 8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok(Self {
            epoch: gpu.epoch,
            texture: allocation,
            view,
        })
    }
}

struct TrailGpuState {
    epoch: GpuEpoch,
    pipeline: wgpu::ComputePipeline,
    compute_layout: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    interactor_buffer: wgpu::Buffer,
    rings: ViewResourceMap<TrailRingKey, TrailRing>,
    budget: GpuByteBudget,
}

impl TrailGpuState {
    fn new(gpu: &mut impl TrailEncodeTarget, limit: u64) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let epoch = gpu.gpu_context().epoch();
        let entries = trail_compute_layout_entries();
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            bind_group_layouts: &[Some(&compute_layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_foliage3d_trail"),
            source: wgpu::ShaderSource::Wgsl(FOLIAGE_TRAIL_3D().into()),
        });
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some("cs_trail"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("cs_trail"),
                compilation_options: Default::default(),
                cache: gpu.pipeline_cache(),
            },
        );
        let uniform_buffer = gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_foliage3d_trail_uniform"),
                    size: size_of::<TrailUniform>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        let interactor_buffer = gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_foliage3d_trail_interactors"),
                    size: (MAX_TRAIL_INTERACTORS * size_of::<TrailInteractor>()) as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        Ok(Self {
            epoch,
            pipeline,
            compute_layout,
            uniform_buffer,
            interactor_buffer,
            rings: Default::default(),
            budget: GpuByteBudget::new(limit),
        })
    }
}

pub(super) fn trail_compute_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    [
        buffer_layout(
            0,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Uniform,
        ),
        buffer_layout(
            1,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Storage { read_only: true },
        ),
        texture_layout(
            2,
            wgpu::ShaderStages::COMPUTE,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2,
        ),
        storage_image_layout(3),
    ]
}

pub(super) fn trail_clamp_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("nara_foliage3d_trail_clamp"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

pub(super) fn trail_motion_layout_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    let vertex = wgpu::ShaderStages::VERTEX;
    [
        texture_layout(
            3,
            vertex,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
        sampler_layout(4, vertex, wgpu::SamplerBindingType::Filtering),
    ]
}

pub(super) trait TrailEncodeTarget {
    fn uploads(&mut self) -> PassUploads<'_>;
    fn gpu_context(&self) -> &GpuContext;
    fn device(&self) -> &wgpu::Device;
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache>;
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder;
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError>;
}

impl TrailEncodeTarget for SubmissionPassContext<'_> {
    fn uploads(&mut self) -> PassUploads<'_> {
        SubmissionPassContext::uploads(self)
    }
    fn gpu_context(&self) -> &GpuContext {
        SubmissionPassContext::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        SubmissionPassContext::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        SubmissionPassContext::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        SubmissionPassContext::upload_buffer(self, label, usage, bytes)
    }
}

impl TrailEncodeTarget for RenderFeature3dPrepare<'_, '_> {
    fn uploads(&mut self) -> PassUploads<'_> {
        nara_render_core::gpu::RenderPassContext::uploads(self)
    }
    fn gpu_context(&self) -> &GpuContext {
        nara_render_core::gpu::RenderPassContext::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        RenderFeature3dPrepare::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        nara_render_core::gpu::RenderPassContext::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        RenderFeature3dPrepare::encoder(self)
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        nara_render_core::gpu::RenderPassContext::upload_buffer(self, label, usage, bytes)
    }
}

struct RankedInteractor {
    dist_sq: f64,
    entity: Entity,
    row: TrailInteractor,
}

#[derive(Default)]
pub(super) struct FoliageTrailShared {
    budget_limit: u64,
    storage_unavailable: bool,
    world: Option<WorldId>,
    submission: u64,
    committed_submissions: u64,
    last_stamp: Option<RenderPresentationStamp>,
    finished_submission: Option<u64>,
    plans: HashMap<TrailRingKey, TrailSubmissionPlan>,
    view_sources: HashMap<RenderViewId, TrailViewSource>,
    pending_retirements: HashSet<TrailRingKey>,
    active_target_views: HashSet<(RenderTarget, RenderViewId)>,
    active_samples: Vec<(WorldInteractorSample, bool)>,
    ordered_views: Vec<(RenderViewId, usize, usize)>,
    trail_fields: Vec<usize>,
    ranked_interactors: Vec<RankedInteractor>,
    interactors: Vec<TrailInteractor>,
    ring_keys: Vec<TrailRingKey>,
    decaying: Vec<TrailRingKey>,
    candidates: Vec<(f64, RenderViewId, usize, usize, usize)>,
    extractions_since_trim: u32,
    interactor_stats: WorldBudgetCount3d,
    fallback: Option<TrailFallbackTexture>,
    gpu: Option<TrailGpuState>,
}

impl FoliageTrailShared {
    pub(super) const fn interactor_stats(&self) -> WorldBudgetCount3d {
        self.interactor_stats
    }

    pub(super) fn supports_gpu_trail(&self) -> bool {
        !self.storage_unavailable
    }

    pub(super) fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
    ) {
        self.storage_unavailable = !capabilities.supports_compute_storage_textures();
        if self.storage_unavailable {
            self.gpu = None;
            self.reset_plans();
            self.pending_retirements.clear();
        }
    }

    fn reset_plans(&mut self) {
        self.plans.clear();
        self.view_sources.clear();
        self.active_samples.clear();
        self.ordered_views.clear();
        self.trail_fields.clear();
        self.ranked_interactors.clear();
        self.interactors.clear();
        self.ring_keys.clear();
        self.decaying.clear();
        self.candidates.clear();
    }

    // Keep capacity through ordinary fluctuations. After a spike, inspect the previous
    // extraction only once per 120 captures and leave room for twice its workload.
    fn trim_scratch(&mut self) {
        self.extractions_since_trim += 1;
        if self.extractions_since_trim < 120 {
            return;
        }
        self.extractions_since_trim = 0;
        fn trim<T>(used: usize, v: &mut Vec<T>) {
            let keep = used.saturating_mul(2).max(64);
            if v.capacity() > keep.saturating_mul(2) {
                v.shrink_to(keep);
            }
        }
        trim(self.active_samples.len(), &mut self.active_samples);
        trim(self.active_samples.len(), &mut self.ranked_interactors);
        trim(self.ordered_views.len(), &mut self.ordered_views);
        trim(self.trail_fields.len(), &mut self.trail_fields);
        trim(self.interactors.len(), &mut self.interactors);
        trim(self.ring_keys.len(), &mut self.ring_keys);
        self.plans.shrink_to((self.plans.len() * 2).max(64));
        self.view_sources
            .shrink_to((self.view_sources.len() * 2).max(64));
        self.active_target_views
            .shrink_to((self.active_target_views.len() * 2).max(64));
        self.pending_retirements
            .shrink_to((self.pending_retirements.len() * 2).max(64));
    }

    pub(super) fn clear_caches(&mut self) {
        self.fallback = None;
        self.gpu = None;
        self.reset_plans();
        self.active_target_views.clear();
        self.pending_retirements.clear();
        self.interactor_stats = WorldBudgetCount3d::default();
        self.last_stamp = None;
        self.finished_submission = None;
    }

    pub(super) fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.active_target_views.clear();
        if self.world != Some(world.id()) {
            self.world = Some(world.id());
            if let Some(gpu) = &mut self.gpu {
                gpu.rings.clear();
            }
            self.reset_plans();
            self.pending_retirements.clear();
            return;
        }
        self.pending_retirements.clear();
        let Some(gpu) = &self.gpu else {
            return;
        };
        if gpu.rings.is_empty() {
            return;
        }
        let retained_targets = world.get_resource::<nara_render_core::RenderImageTargets>();
        let active_target_views = &mut self.active_target_views;
        if complete {
            active_target_views.extend(frames.iter().flat_map(|frame| {
                let target = frame.temporal_target();
                frame.views().iter().map(move |view| (target, view.id))
            }));
        }
        for (&key, ring) in gpu.rings.iter() {
            let dead_camera = world.get_entity(ring.usage.camera).is_err();
            let dead_field = world.get_entity(key.field).is_err();
            let target_retained =
                retained_targets.is_some_and(|targets| targets.is_retained_target(ring.target));
            let retired_view = complete
                && !target_retained
                && !active_target_views.contains(&(ring.target, key.view));
            if dead_camera || dead_field || retired_view {
                self.pending_retirements.insert(key);
            }
        }
    }

    pub(super) fn retire_targets(
        &mut self,
        retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        gpu.rings.retain(|key, ring| {
            let keep = ring
                .committed_stamp
                .is_none_or(|stamp| !retired(ring.target, stamp));
            if !keep {
                self.pending_retirements.remove(key);
            }
            keep
        });
    }

    pub(super) fn begin_submission(&mut self, stamp: Option<RenderPresentationStamp>) {
        let same = match stamp.and_then(|s| s.submission_id) {
            Some(id) => self.last_stamp.and_then(|s| s.submission_id) == Some(id),
            None => self.last_stamp == stamp,
        };
        if !same {
            self.last_stamp = stamp;
            self.submission = self.submission.saturating_add(1);
            self.finished_submission = None;
        }
    }

    pub(super) fn extract_submission(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        fields: &[ExtractedField],
        views: &HashMap<RenderViewId, ViewVisibility>,
        reflections: &HashSet<RenderViewId>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        if self.world != Some(world.id()) {
            self.world = Some(world.id());
            if let Some(gpu) = &mut self.gpu {
                gpu.rings.clear();
            }
            self.pending_retirements.clear();
        }
        self.begin_submission(stamp);
        self.trim_scratch();
        self.reset_plans();
        self.interactor_stats = WorldBudgetCount3d::default();
        let limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .resolved_foliage_trail_budget_bytes();
        self.budget_limit = limit;
        if let Some(gpu) = &mut self.gpu {
            gpu.budget.set_limit(limit);
        }
        if self.storage_unavailable {
            return;
        }
        self.trail_fields.extend(
            fields.iter().enumerate().filter_map(|(i, field)| {
                field.surface.component.settings.trail_enabled.then_some(i)
            }),
        );
        if self.trail_fields.is_empty()
            && self
                .gpu
                .as_ref()
                .is_none_or(|gpu| gpu.budget.used() <= limit)
        {
            return;
        }
        self.trail_fields
            .sort_unstable_by_key(|&i| fields[i].surface.entity);
        let world_origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.active_samples.extend(
            world_interactor_samples(world)
                .filter(|sample| sample.row.velocity_strength[3] > 0.0)
                .map(|sample| (sample, is_origin_exempt(world, sample.entity))),
        );

        // Only keep indices into this extraction. Primary views own independent field rings.
        for (frame_index, frame) in frames.iter().enumerate() {
            self.ordered_views
                .extend(
                    frame
                        .views()
                        .iter()
                        .enumerate()
                        .filter_map(|(index, view)| {
                            (view.dimension() == ViewDimension::ThreeD).then_some((
                                view.id,
                                frame_index,
                                index,
                            ))
                        }),
                );
        }
        self.ordered_views.sort_unstable();
        for &(id, frame_index, index) in &self.ordered_views {
            if reflections.contains(&id) {
                continue;
            }
            let Some(mask) = views.get(&id) else {
                continue;
            };
            let frame = frames[frame_index];
            let view = &frame.views()[index];

            let origin_exempt = is_origin_exempt(world, view.camera_entity);
            self.view_sources.insert(
                view.id,
                TrailViewSource {
                    view: view.id,
                    origin_exempt,
                },
            );

            let eye_local = camera_position(world, view).unwrap_or(Vec3::ZERO);
            let frame_offset = if origin_exempt {
                [0.0; 3]
            } else {
                frame.world_origin_offset()
            };
            let world_eye = [
                f64::from(eye_local.x) + frame_offset[0],
                f64::from(eye_local.y) + frame_offset[1],
                f64::from(eye_local.z) + frame_offset[2],
            ];
            for &field_index in &self.trail_fields {
                let field = &fields[field_index];
                if !mask.sees(field.surface.entity, field.layers) {
                    continue;
                }
                let offset = if is_origin_exempt(world, field.surface.entity) {
                    [0.; 3]
                } else {
                    world_origin.accumulated_offset
                };
                let key = TrailRingKey {
                    view: id,
                    field: field.surface.entity,
                    origin_exempt,
                };
                let active = self
                    .gpu
                    .as_ref()
                    .and_then(|gpu| gpu.rings.get(&key))
                    .is_some_and(|ring| ring.remaining_active_seconds > 0.);
                if let Some(distance) = coverage_distance(field, mask.layers(), world_eye, offset)
                    .or_else(|| active.then_some(f64::INFINITY))
                {
                    self.candidates
                        .push((distance, id, frame_index, index, field_index));
                }
            }
        }
        // Keep the winning order for a retirement and its subsequent admission.
        let turn = self.committed_submissions as usize / 2;
        let pivot = self
            .ordered_views
            .iter()
            .map(|v| v.0)
            .filter(|id| self.view_sources.contains_key(id))
            .nth(turn % self.view_sources.len().max(1));
        self.candidates.sort_unstable_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| (Some(a.1) < pivot, a.1).cmp(&(Some(b.1) < pivot, b.1)))
                .then(fields[a.4].surface.entity.cmp(&fields[b.4].surface.entity))
        });
        let mut remaining =
            limit.saturating_sub(self.gpu.as_ref().map_or(0, |gpu| gpu.budget.used()));
        // Rank against the entire budget, including already resident patches. If a
        // better candidate cannot fit at peak, retire the displaced ring on commit
        // and admit its replacement once the submission releases the old charge.
        let mut ranked_bytes = 0;
        for &(distance, id, frame_index, index, field_index) in &self.candidates {
            let frame = frames[frame_index];
            let view = &frame.views()[index];
            let mask = &views[&id];
            let field = &fields[field_index];
            let origin_exempt = self.view_sources[&id].origin_exempt;
            let eye = camera_position(world, view).unwrap_or(Vec3::ZERO);
            let offset = if origin_exempt {
                [0.; 3]
            } else {
                frame.world_origin_offset()
            };
            let world_eye = std::array::from_fn(|i| f64::from(eye[i]) + offset[i]);
            let time = frame
                .captured_time()
                .map(|t| t.virtual_time())
                .or_else(|| world.get_resource::<VirtualTime>().copied())
                .unwrap_or_default();

            let key = TrailRingKey {
                view: view.id,
                field: field.surface.entity,
                origin_exempt,
            };
            if self.plans.contains_key(&key) {
                continue;
            }
            let settings = &field.surface.component.settings;
            let extent_m = finite(settings.trail_extent_m, 48.0).clamp(4.0, 512.0);
            let recovery_seconds = finite(settings.trail_recovery_seconds, 4.5).clamp(0.05, 3600.0);
            let texel_size = extent_m / TRAIL_RESOLUTION as f32;
            let curr_cell = [
                (world_eye[0] / f64::from(texel_size)).floor() as i64,
                (world_eye[2] / f64::from(texel_size)).floor() as i64,
            ];
            let half = i64::from(TRAIL_RESOLUTION / 2);
            let origin_world_xz = [
                (curr_cell[0] - half) as f64 * f64::from(texel_size),
                (curr_cell[1] - half) as f64 * f64::from(texel_size),
            ];

            let existing_snapshot = self
                .gpu
                .as_ref()
                .and_then(|gpu| gpu.rings.get(&key))
                .filter(|_| !self.pending_retirements.contains(&key))
                .map(TrailRing::snapshot);
            // Outside stamping coverage, keep the old world grid anchored while
            // decaying the visible patch. Never scroll its history off the map.
            let (curr_cell, origin_world_xz) = if distance.is_finite() {
                (curr_cell, origin_world_xz)
            } else if let Some(prev) = existing_snapshot {
                let cell = prev.committed_cell;
                (
                    cell,
                    cell.map(|v| (v - half) as f64 * f64::from(texel_size)),
                )
            } else {
                continue;
            };
            let step = plan_ring_step(
                existing_snapshot,
                curr_cell,
                extent_m,
                recovery_seconds,
                time,
                world_eye[1],
            );

            let start = self.interactors.len();
            if step.stamp_live && distance.is_finite() {
                let stats = collect_trail_interactors(
                    &self.active_samples,
                    field,
                    mask.layers(),
                    world_origin.accumulated_offset,
                    is_origin_exempt(world, field.surface.entity),
                    origin_world_xz,
                    extent_m,
                    world_eye,
                    step.next_ref_y,
                    &mut self.ranked_interactors,
                    &mut self.interactors,
                );
                self.interactor_stats.record(stats.submitted, 0);
            }
            let interactors = start..self.interactors.len();
            if !interactors.is_empty() {
                if limit.saturating_sub(ranked_bytes) < RING_BYTES {
                    if existing_snapshot.is_some() {
                        self.pending_retirements.insert(key);
                    }
                    self.interactors.truncate(start);
                    continue;
                }
                ranked_bytes += RING_BYTES;
                if existing_snapshot.is_none() {
                    if remaining < RING_BYTES {
                        self.interactors.truncate(start);
                        continue;
                    }
                    remaining = remaining.saturating_sub(RING_BYTES);
                }
                self.interactor_stats.record(0, interactors.len());
                self.ring_keys.push(key);
            } else if existing_snapshot.is_some() {
                self.decaying.push(key);
            }

            self.plans.insert(
                key,
                TrailSubmissionPlan {
                    camera: view.camera_entity,
                    target: frame.temporal_target(),
                    stamp: Some(frame.presentation_stamp()),
                    curr_cell,
                    origin_world_xz,
                    extent_m,
                    texel_size,
                    elapsed: time.elapsed,
                    effective_reset: step.effective_reset,
                    shift: step.shift,
                    decay: step.decay,
                    next_pending_decay_dt: step.next_pending_decay_dt,
                    next_ref_y: step.next_ref_y,
                    recovery_seconds: f64::from(recovery_seconds),
                    interactors,
                },
            );
        }
        for key in self.decaying.drain(..) {
            if limit.saturating_sub(ranked_bytes) >= RING_BYTES {
                ranked_bytes += RING_BYTES;
                self.ring_keys.push(key);
            } else {
                self.plans.remove(&key);
                self.pending_retirements.insert(key);
            }
        }
        if let Some(gpu) = &self.gpu
            && (gpu.rings.len() as u64 > limit / RING_BYTES
                || ranked_bytes > self.ring_keys.len() as u64 * RING_BYTES)
        {
            let idle = gpu
                .rings
                .iter()
                .filter(|(key, _)| !self.plans.contains_key(*key))
                .map(|(&key, ring)| (key, ring.usage.last_used_submission));
            retire_idle_rings(limit, ranked_bytes, idle, &mut self.pending_retirements);
        }

        self.ring_keys
            .sort_unstable_by_key(|key| (key.view, key.field, key.origin_exempt));

        // Reflection views MUST look up their exact `PbrViewInheritance.consumer` view's trail rings.
        // If absent or retired, leave unmapped so sampling binds the dummy empty trail texture.
        for &(_, frame, index) in &self.ordered_views {
            let view = &frames[frame].views()[index];
            if !reflections.contains(&view.id) {
                continue;
            }
            let Some(inheritance) =
                world.get::<nara_render_3d::PbrViewInheritance>(view.camera_entity)
            else {
                continue;
            };
            let consumer_view = inheritance.consumer;
            if let Some(&source) = self.view_sources.get(&consumer_view)
                && source.view == consumer_view
            {
                self.view_sources.insert(view.id, source);
            }
        }
    }

    pub(super) fn record_pending(
        &mut self,
        target: &mut impl TrailEncodeTarget,
        recorded_by_view: Option<RenderViewId>,
    ) -> Result<(), WgpuRenderError> {
        if self.storage_unavailable
            || !target
                .gpu_context()
                .capabilities()
                .supports_compute_storage_textures()
            || self.ring_keys.is_empty()
        {
            return Ok(());
        }
        let epoch = target.gpu_context().epoch();
        if self.gpu.as_ref().is_none_or(|gpu| gpu.epoch != epoch) {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                target.gpu_context(),
                "foliage trail",
                &[&trail_compute_layout_entries()],
                crate::shader::builtin::FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                0,
            )?;
            self.gpu = Some(TrailGpuState::new(target, self.budget_limit)?);
        }
        let submission = self.submission;
        for index in 0..self.ring_keys.len() {
            let key = self.ring_keys[index];
            let plan = &self.plans[&key];
            let gpu = self
                .gpu
                .as_mut()
                .ok_or(WgpuRenderError::InvalidTarget("missing trail state"))?;
            let stamp = plan
                .stamp
                .ok_or(WgpuRenderError::InvalidTarget("missing trail stamp"))?;
            let ring = gpu.rings.try_prepare(
                key,
                stamp,
                |_| true,
                || {
                    TrailRing::new(
                        target,
                        &gpu.budget,
                        &gpu.compute_layout,
                        &gpu.uniform_buffer,
                        &gpu.interactor_buffer,
                        plan,
                    )
                },
            )?;
            for texture in &ring.textures {
                target.uploads().retain_charge(texture);
            }

            if ring.recorded_submission == Some(submission) {
                continue;
            }

            // Use the single extraction-plan decision so contact Y encoding and GPU sampling
            // share one vertical reference frame. Only force reset if an epoch loss recreated
            // the ring mid-frame, while keeping `plan.next_ref_y` aligned with `plan.interactors`.
            let epoch_recreated = !ring.initialized && !plan.effective_reset;
            let effective_reset = plan.effective_reset || epoch_recreated;
            let shift = if effective_reset { [0, 0] } else { plan.shift };
            let decay = if epoch_recreated { 1.0 } else { plan.decay };
            let next_pending_decay_dt = if epoch_recreated {
                0.0
            } else {
                plan.next_pending_decay_dt
            };
            let next_ref_y = plan.next_ref_y;
            ring.staged_recovery_seconds = plan.recovery_seconds;
            ring.staged_remaining_active_seconds = remaining_history(
                ring.remaining_active_seconds / ring.recovery_seconds,
                plan.recovery_seconds,
                decay,
                effective_reset,
                !plan.interactors.is_empty(),
            );

            // Paused or sub-threshold decay with zero camera shift and no history reset: preserve
            // committed texels verbatim without running a compute pass or flipping parity.
            if !effective_reset && decay == 1.0 && shift == [0, 0] && plan.interactors.is_empty() {
                ring.usage.staged_camera = plan.camera;
                ring.staged_target = plan.target;
                ring.staged_stamp = plan.stamp;
                ring.staged_slot = ring.committed_slot;
                ring.staged_cell = ring.committed_cell;
                ring.staged_origin_world_xz = ring.committed_origin_world_xz;
                ring.staged_extent = ring.committed_extent;
                ring.staged_elapsed = Some(plan.elapsed);
                ring.staged_ref_y = ring.committed_ref_y;
                ring.staged_pending_decay_dt = next_pending_decay_dt;
                ring.recorded_submission = Some(submission);
                ring.recorded_by_view = recorded_by_view;
                continue;
            }

            let write_slot = 1 - ring.committed_slot;
            let uniform = TrailUniform {
                grid: [
                    shift[0],
                    shift[1],
                    plan.interactors.len() as i32,
                    i32::from(effective_reset),
                ],
                params: [plan.texel_size, decay, plan.extent_m, next_ref_y as f32],
            };
            let uniform_upload = target.upload_buffer(
                "nara_foliage3d_trail_uniform_upload",
                wgpu::BufferUsages::COPY_SRC,
                bytemuck::bytes_of(&uniform),
            )?;
            target.encoder().copy_buffer_to_buffer(
                &uniform_upload,
                0,
                &gpu.uniform_buffer,
                0,
                size_of::<TrailUniform>() as u64,
            );
            if !plan.interactors.is_empty() {
                let bytes = bytemuck::cast_slice(&self.interactors[plan.interactors.clone()]);
                let interactor_upload = target.upload_buffer(
                    "nara_foliage3d_trail_interactors_upload",
                    wgpu::BufferUsages::COPY_SRC,
                    bytes,
                )?;
                target.encoder().copy_buffer_to_buffer(
                    &interactor_upload,
                    0,
                    &gpu.interactor_buffer,
                    0,
                    bytes.len() as u64,
                );
            }
            {
                let mut pass = target
                    .encoder()
                    .begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("nara_foliage3d_trail"),
                        timestamp_writes: None,
                    });
                pass.insert_debug_marker("world.foliage.trail");
                pass.set_pipeline(&gpu.pipeline);
                pass.set_bind_group(0, &ring.compute_groups[write_slot], &[]);
                let [x, y, z] = dispatch::dispatch_workgroups_2d(
                    [TRAIL_RESOLUTION, TRAIL_RESOLUTION],
                    FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                );
                pass.dispatch_workgroups(x, y, z);
            }

            ring.usage.staged_camera = plan.camera;
            ring.staged_target = plan.target;
            ring.staged_stamp = plan.stamp;
            ring.staged_slot = write_slot;
            ring.staged_cell = plan.curr_cell;
            ring.staged_origin_world_xz = plan.origin_world_xz;
            ring.staged_extent = plan.extent_m;
            ring.staged_elapsed = Some(plan.elapsed);
            ring.staged_ref_y = next_ref_y;
            ring.staged_pending_decay_dt = next_pending_decay_dt;
            ring.recorded_submission = Some(submission);
            ring.recorded_by_view = recorded_by_view;
        }
        Ok(())
    }

    pub(super) fn sample_binding_for_field(
        &mut self,
        gpu_context: &mut RenderFeature3dPrepare<'_, '_>,
        view_id: RenderViewId,
        field: Entity,
    ) -> Result<TrailSampleBinding, WgpuRenderError> {
        let epoch = gpu_context.epoch;
        let submission = self.submission;
        if !self.storage_unavailable
            && let Some(source) = self.view_sources.get(&view_id)
            && let Some(gpu) = self.gpu.as_ref().filter(|gpu| gpu.epoch == epoch)
        {
            let key = TrailRingKey {
                view: source.view,
                field,
                origin_exempt: source.origin_exempt,
            };
            // Reflections inherit only their exact consumer's current recorded plan.
            if self.plans.contains_key(&key)
                && !self.pending_retirements.contains(&key)
                && let Some(ring) = gpu.rings.recording(&key)
                && ring.recorded_submission == Some(submission)
            {
                let slot = ring.active_slot(submission);
                return Ok(TrailSampleBinding {
                    view: ring.views[slot].clone(),
                    // Both slots retire together. Parity selects the actual view.
                    residency: ring.textures[0].id(),
                    slot_parity: slot,
                    origin_world_xz: ring.active_origin_world_xz(submission),
                    extent_m: ring.active_extent(submission),
                    trail_ref_y: ring.active_ref_y(submission),
                    active: true,
                });
            }
        }
        if self.fallback.as_ref().is_none_or(|fb| fb.epoch != epoch) {
            self.fallback = Some(TrailFallbackTexture::new(gpu_context)?);
        }
        let fallback = self
            .fallback
            .as_ref()
            .expect("fallback trail texture initialized");
        Ok(TrailSampleBinding {
            view: fallback.view.clone(),
            residency: fallback.texture.id(),
            slot_parity: 0,
            origin_world_xz: [0.0, 0.0],
            extent_m: 0.0,
            trail_ref_y: 0.0,
            active: false,
        })
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if !submitted {
            self.discard_target(frame);
            return;
        }
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let target = frame.temporal_target();
        let dropped_image = frame
            .image_registration()
            .is_some_and(|image| !image.is_live());
        let submission = self.submission;
        gpu.rings.retain(|key, ring| {
            let same_target = ring.target == target
                || (ring.recorded_submission == Some(submission) && ring.staged_target == target);
            if !same_target {
                return true;
            }
            if dropped_image {
                self.pending_retirements.remove(key);
                return false;
            }
            let keep = ring.recorded_submission == Some(submission)
                || frame.views().iter().any(|view| view.id == key.view);
            if !keep {
                self.pending_retirements.remove(key);
            }
            keep
        });
    }

    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let submission = self.submission;
        for key in &self.ring_keys {
            if let Some(ring) = gpu.rings.get_mut(key)
                && ring.recorded_submission == Some(submission)
                && ring
                    .recorded_by_view
                    .is_some_and(|recorded| frame.views().iter().any(|view| view.id == recorded))
            {
                ring.usage.finish(None);
                ring.recorded_submission = None;
                ring.recorded_by_view = None;
                ring.staged_slot = ring.committed_slot;
                ring.staged_target = ring.target;
                ring.staged_stamp = ring.committed_stamp;
                ring.staged_pending_decay_dt = ring.committed_pending_decay_dt;
            }
        }
    }
    pub(super) fn finish_submission(&mut self, submitted: bool) {
        let submission = self.submission;
        if self.finished_submission == Some(submission) {
            return;
        }
        self.finished_submission = Some(submission);
        if submitted {
            self.committed_submissions = self.committed_submissions.saturating_add(1);
        }
        let Some(gpu) = &mut self.gpu else {
            self.pending_retirements.clear();
            return;
        };
        for &key in &self.ring_keys {
            if let Some(stamp) = self.plans[&key].stamp {
                let publish = submitted
                    && gpu
                        .rings
                        .recording(&key)
                        .is_some_and(|ring| ring.recorded_submission == Some(submission));
                gpu.rings.finish(key, stamp, publish);
            }
        }
        for ring in gpu.rings.values_mut() {
            if ring.recorded_submission == Some(submission) {
                ring.usage
                    .finish(submitted.then_some(self.committed_submissions));
                if submitted {
                    ring.remaining_active_seconds = ring.staged_remaining_active_seconds;
                    ring.recovery_seconds = ring.staged_recovery_seconds;
                    ring.initialized = true;
                    ring.target = ring.staged_target;
                    ring.committed_stamp = ring.staged_stamp;
                    ring.committed_slot = ring.staged_slot;
                    ring.committed_cell = ring.staged_cell;
                    ring.committed_origin_world_xz = ring.staged_origin_world_xz;
                    ring.committed_extent = ring.staged_extent;
                    ring.committed_elapsed = ring.staged_elapsed;
                    ring.committed_ref_y = ring.staged_ref_y;
                    ring.committed_pending_decay_dt = ring.staged_pending_decay_dt;
                } else {
                    ring.staged_slot = ring.committed_slot;
                    ring.staged_target = ring.target;
                    ring.staged_stamp = ring.committed_stamp;
                    ring.staged_pending_decay_dt = ring.committed_pending_decay_dt;
                }
                ring.recorded_submission = None;
                ring.recorded_by_view = None;
            }
        }
        if submitted {
            gpu.rings
                .retain(|key, _| !self.pending_retirements.contains(key));
            self.pending_retirements.clear();
        } else {
            self.pending_retirements.clear();
        }
        gpu.rings.retain(|_, ring| {
            ring.initialized
                && ring.remaining_active_seconds > 0.
                && ring.usage.retained(self.committed_submissions)
        });
    }

    #[cfg(test)]
    pub(super) fn debug_plan_interactor_count(&self, key: &TrailRingKey) -> Option<usize> {
        self.plans.get(key).map(|plan| plan.interactors.len())
    }

    #[cfg(test)]
    pub(super) fn debug_plan_extent(&self, key: &TrailRingKey) -> Option<f32> {
        self.plans.get(key).map(|plan| plan.extent_m)
    }

    #[cfg(test)]
    pub(super) fn debug_plan_decay(&self, key: &TrailRingKey) -> Option<f32> {
        self.plans.get(key).map(|plan| plan.decay)
    }

    #[cfg(test)]
    pub(super) fn debug_plan_ref_y(&self, key: &TrailRingKey) -> Option<f64> {
        self.plans.get(key).map(|plan| plan.next_ref_y)
    }

    #[cfg(test)]
    pub(super) fn debug_view_source(&self, view_id: RenderViewId) -> Option<TrailViewSource> {
        self.view_sources.get(&view_id).copied()
    }

    #[cfg(test)]
    pub(super) fn debug_has_compute_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    #[cfg(test)]
    pub(super) fn debug_has_fallback_texture(&self) -> bool {
        self.fallback.is_some()
    }
}

/// Private submission-level `PreVisibility` producer for the persistent foliage trail ring buffer.
/// Ensures CSM Shadow, Depth Prepass, and Color all sample the exact same trail generation.
pub(super) struct FoliageTrailPreVisibility {
    shared: Arc<Mutex<FoliageTrailShared>>,
}

impl FoliageTrailPreVisibility {
    pub(super) fn new(shared: Arc<Mutex<FoliageTrailShared>>) -> Self {
        Self { shared }
    }
}

impl RenderFeature3d for FoliageTrailPreVisibility {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_device(capabilities);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin_frame_extraction(world, frames, complete);
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish_target(frame, submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retire_targets(retired);
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn plan_pre_visibility(
        &self,
        _pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_pending(gpu, None)
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish_submission(submitted);
    }

    fn clear_caches(&mut self) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_caches();
    }
}

/// Exponential trail decay reaching 5% residual crush at `recovery_seconds`.
#[cfg(test)]
pub(super) fn trail_decay_factor(dt_seconds: f64, recovery_seconds: f64) -> f32 {
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return 1.0;
    }
    let recovery = if recovery_seconds.is_finite() {
        recovery_seconds.max(0.05)
    } else {
        4.5
    };
    (-TRAIL_RECOVERY_DECAY_K * dt_seconds / recovery).exp() as f32
}

/// Resolves the per-submission trail decay factor and remaining unapplied decay time.
///
/// Accumulates unapplied time until `1.0 - exp(-k * acc_dt / recovery)` reaches at least
/// `1 / 256` (safely above `Rgba16Float` ULP across `[0, 1]`), preventing rounding stagnation at
/// long `trail_recovery_seconds` (e.g. `3600s` at 60fps).
pub(super) fn resolve_trail_decay(
    prev_pending_dt: f64,
    dt_seconds: f64,
    recovery_seconds: f64,
) -> (f32, f64) {
    let pending = if prev_pending_dt.is_finite() && prev_pending_dt > 0.0 {
        prev_pending_dt
    } else {
        0.0
    };
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return (1.0, pending);
    }
    let recovery = if recovery_seconds.is_finite() {
        recovery_seconds.max(0.05)
    } else {
        4.5
    };
    let acc_dt = pending + dt_seconds;
    let factor = (-TRAIL_RECOVERY_DECAY_K * acc_dt / recovery).exp();
    if 1.0 - factor >= MIN_TRAIL_DECAY_DROP {
        (factor as f32, 0.0)
    } else {
        (1.0, acc_dt)
    }
}

// Rank the closest point of the transformed patch, including rotated height ranges.
fn coverage_distance(
    field: &ExtractedField,
    layers: RenderLayers,
    eye: [f64; 3],
    offset: [f64; 3],
) -> Option<f64> {
    let bounds = field.bounds(layers)?;
    let extent =
        f64::from(finite(field.surface.component.settings.trail_extent_m, 48.).clamp(4., 512.));
    let radius = extent * (0.5 + 1. / f64::from(TRAIL_RESOLUTION));
    let distance = [0, 2].map(|i| {
        let p = eye[i] - offset[i];
        (p - p.clamp(f64::from(bounds.min()[i]), f64::from(bounds.max()[i]))).abs()
    });
    (distance[0] <= radius && distance[1] <= radius)
        .then_some(distance[0] * distance[0] + distance[1] * distance[1])
}
// Crush is clamped to one. The shader clears it below 1e-4. Above that
// threshold binary16 rounds up by at most 1/2048 relative per write. Account
// for that rounding only on applied decay steps, including recovery edits.
fn remaining_history(
    previous_recoveries: f64,
    recovery: f64,
    decay: f32,
    reset: bool,
    stamped: bool,
) -> f64 {
    let cutoff = 1.0e-4_f64.ln().abs() / TRAIL_RECOVERY_DECAY_K;
    if stamped {
        return cutoff * recovery;
    }
    if reset || decay == 0. {
        return 0.;
    }
    let applied = -(f64::from(decay) * (1. + 1. / 2048.)).min(1.).ln() / TRAIL_RECOVERY_DECAY_K;
    (previous_recoveries - applied).max(0.) * recovery
}

fn should_stamp_live(
    initialized: bool,
    effective_reset: bool,
    prev_elapsed: Option<Duration>,
    time: VirtualTime,
) -> bool {
    // Check zero delta FIRST so cold-init or extent changes while paused never stamp into history.
    if time.delta.is_zero() {
        return false;
    }
    if !initialized || effective_reset {
        return true;
    }
    prev_elapsed.is_none_or(|prev| time.elapsed > prev)
}

fn plan_ring_step(
    prev: Option<TrailRingSnapshot>,
    curr_cell: [i64; 2],
    extent_m: f32,
    recovery_seconds: f32,
    time: VirtualTime,
    world_eye_y: f64,
) -> TrailStepDecision {
    let prev = prev.unwrap_or(TrailRingSnapshot {
        initialized: false,
        committed_cell: [0, 0],
        committed_extent: extent_m,
        committed_elapsed: None,
        committed_ref_y: world_eye_y,
        committed_pending_decay_dt: 0.0,
    });
    let extent_changed = prev.initialized && (prev.committed_extent - extent_m).abs() > 1.0e-4;
    let time_rewound = prev
        .committed_elapsed
        .is_some_and(|prev_elapsed| time.elapsed < prev_elapsed);
    let ref_y_jumped =
        prev.initialized && (world_eye_y - prev.committed_ref_y).abs() > REF_Y_REANCHOR_DISTANCE;
    let base_reset = !prev.initialized || extent_changed || time_rewound || ref_y_jumped;

    let raw_shift = if base_reset {
        [0i64, 0i64]
    } else {
        [
            curr_cell[0].saturating_sub(prev.committed_cell[0]),
            curr_cell[1].saturating_sub(prev.committed_cell[1]),
        ]
    };
    let shift_out_of_range = raw_shift[0].abs() >= i64::from(TRAIL_RESOLUTION)
        || raw_shift[1].abs() >= i64::from(TRAIL_RESOLUTION);
    let effective_reset = base_reset || shift_out_of_range;
    let shift = if effective_reset {
        [0, 0]
    } else {
        [raw_shift[0] as i32, raw_shift[1] as i32]
    };
    let next_ref_y = if effective_reset {
        world_eye_y
    } else {
        prev.committed_ref_y
    };
    let (decay, next_pending_decay_dt) = if effective_reset {
        (1.0, 0.0)
    } else if time.delta.is_zero() {
        (1.0, prev.committed_pending_decay_dt)
    } else {
        let dt = prev
            .committed_elapsed
            .map_or(0.0, |prev_elapsed| {
                time.elapsed.saturating_sub(prev_elapsed).as_secs_f64()
            })
            .clamp(0.0, MAX_TRAIL_DT_SECONDS);
        resolve_trail_decay(
            prev.committed_pending_decay_dt,
            dt,
            f64::from(recovery_seconds),
        )
    };
    let stamp_live = should_stamp_live(
        prev.initialized,
        effective_reset,
        prev.committed_elapsed,
        time,
    );
    TrailStepDecision {
        effective_reset,
        shift,
        decay,
        next_pending_decay_dt,
        next_ref_y,
        stamp_live,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_trail_interactors(
    samples: &[(WorldInteractorSample, bool)],
    field: &ExtractedField,
    view_layers: RenderLayers,
    world_origin_offset: [f64; 3],
    field_exempt: bool,
    origin_world_xz: [f64; 2],
    extent_m: f32,
    world_eye: [f64; 3],
    trail_ref_y: f64,
    ranked: &mut Vec<RankedInteractor>,
    output: &mut Vec<TrailInteractor>,
) -> WorldBudgetCount3d {
    ranked.clear();
    let extent_f64 = f64::from(extent_m);
    let field_offset = if field_exempt {
        [0.0; 3]
    } else {
        world_origin_offset
    };

    for &(sample, exempt) in samples {
        if !sample.eligible(super::interaction_layers(view_layers, field.layers)) {
            continue;
        }
        let row = sample.row;
        let center_local = Vec3::from_slice(&row.position_radius);
        let radius = row.position_radius[3].max(0.0);
        let axis = Vec3::from_slice(&row.axis_half_height);
        let half_height = row.axis_half_height[3].max(0.0);
        let falloff = row.params[0].max(0.0);
        let strength = row.velocity_strength[3].clamp(0.0, 1.0);
        if !center_local.is_finite()
            || !axis.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || !falloff.is_finite()
            || strength <= 0.0
        {
            continue;
        }

        let offset = if exempt {
            [0.0; 3]
        } else {
            world_origin_offset
        };
        let abs_x = f64::from(center_local.x) + offset[0];
        let abs_z = f64::from(center_local.z) + offset[2];
        let horiz_reach =
            f64::from(radius + falloff + Vec2::new(axis.x, axis.z).length() * half_height);
        let rel_x = abs_x - origin_world_xz[0];
        let rel_z = abs_z - origin_world_xz[1];
        if rel_x + horiz_reach < 0.0
            || rel_x - horiz_reach > extent_f64
            || rel_z + horiz_reach < 0.0
            || rel_z - horiz_reach > extent_f64
        {
            continue;
        }

        // Filter against this field's XZ footprint and exact surface height + max blade height
        // so elevated bridges/flyers never crush grass.
        // Keep same-domain contacts local to avoid precision loss at large world offsets.
        let center_in_field = if exempt == field_exempt {
            center_local
        } else {
            Vec3::new(
                (abs_x - field_offset[0]) as f32,
                (f64::from(center_local.y) + offset[1] - field_offset[1]) as f32,
                (abs_z - field_offset[2]) as f32,
            )
        };
        let Some((vertical_weight, ground_scene_y)) = field_vertical_contact(
            field,
            view_layers,
            center_in_field,
            axis,
            half_height,
            radius,
            falloff,
        ) else {
            continue;
        };
        if vertical_weight <= 0.0 {
            continue;
        }

        let ground_abs_y = f64::from(ground_scene_y) + field_offset[1];
        let dx = abs_x - world_eye[0];
        let dz = abs_z - world_eye[2];
        ranked.push(RankedInteractor {
            dist_sq: dx * dx + dz * dz,
            entity: sample.entity,
            row: TrailInteractor {
                pos_radius: [
                    rel_x as f32,
                    (ground_abs_y - trail_ref_y) as f32,
                    rel_z as f32,
                    radius,
                ],
                axis_half_height: [axis.x, axis.y, axis.z, half_height],
                motion_strength: [
                    row.velocity_strength[0],
                    row.velocity_strength[2],
                    strength * vertical_weight,
                    falloff.max(1.0e-4),
                ],
            },
        });
    }

    let submitted = ranked.len();
    let cmp = |a: &RankedInteractor, b: &RankedInteractor| {
        a.dist_sq
            .total_cmp(&b.dist_sq)
            .then_with(|| a.entity.cmp(&b.entity))
    };
    if submitted > MAX_TRAIL_INTERACTORS {
        ranked.select_nth_unstable_by(MAX_TRAIL_INTERACTORS, cmp);
        ranked.truncate(MAX_TRAIL_INTERACTORS);
    }
    ranked.sort_unstable_by(cmp);
    let applied = ranked.len();
    output.extend(ranked.drain(..).map(|entry| entry.row));
    WorldBudgetCount3d::new(submitted, applied)
}

fn field_vertical_contact(
    field: &ExtractedField,
    view_layers: RenderLayers,
    center: Vec3,
    axis: Vec3,
    half_height: f32,
    radius: f32,
    falloff: f32,
) -> Option<(f32, f32)> {
    let heightfield: &Heightfield3dAsset = field
        .clipmap(view_layers)
        .map_or(&field.surface.component.heightfield, |clipmap| {
            &clipmap.heightfield
        });
    let half_size = heightfield.size() * 0.5;
    let settings = &field.surface.component.settings;
    let env = foliage_envelope(settings);
    let min_h = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
    let max_blade_height =
        finite(settings.blade_height_max, 0.85).clamp(min_h, 64.0) * env.max_height_mul;

    let reach = radius + falloff + half_height;
    let local_mat = Mat3::from(field.surface.local_from_world.matrix3);
    let local_reach_x = local_mat.row(0).length() * reach;
    let local_reach_z = local_mat.row(2).length() * reach;
    let local_center = field.surface.local_from_world.transform_point3(center);
    if local_center.x.abs() > half_size.x + local_reach_x
        || local_center.z.abs() > half_size.y + local_reach_z
    {
        return None;
    }

    // Sample center and capsule endpoints clamped into the heightfield footprint so tilted
    // capsules overlapping the field edge still find their closest surface height.
    let probe_points = if half_height > 1.0e-4 {
        [
            center,
            center - axis * half_height,
            center + axis * half_height,
        ]
    } else {
        [center, center, center]
    };

    let capsule_bottom = center.y - axis.y.abs() * half_height - radius;
    let capsule_top = center.y + axis.y.abs() * half_height + radius;
    let mut best: Option<(f32, f32)> = None;
    let probe_count = if half_height > 1.0e-4 { 3 } else { 1 };
    for &probe in &probe_points[..probe_count] {
        let lp = field.surface.local_from_world.transform_point3(probe);
        let cx = lp.x.clamp(-half_size.x, half_size.x);
        let cz = lp.z.clamp(-half_size.y, half_size.y);
        let Some(local_y) = heightfield.sample_height(cx, cz) else {
            continue;
        };
        let world_ground = field
            .surface
            .world_from_local
            .transform_point3(Vec3::new(cx, local_y, cz));
        let ground_y = world_ground.y;
        let blade_top_y = ground_y + max_blade_height;
        let weight =
            vertical_contact_weight(capsule_bottom, capsule_top, ground_y, blade_top_y, falloff);
        if weight > best.map_or(0.0, |(w, _)| w) {
            best = Some((weight, ground_y));
        }
    }
    best
}

pub(super) fn vertical_contact_weight(
    capsule_bottom: f32,
    capsule_top: f32,
    ground_y: f32,
    blade_top_y: f32,
    falloff: f32,
) -> f32 {
    let gap = if capsule_bottom > blade_top_y {
        capsule_bottom - blade_top_y
    } else if capsule_top < ground_y {
        ground_y - capsule_top
    } else {
        0.0
    };
    if gap <= 0.0 {
        return 1.0;
    }
    let f = falloff.max(1.0e-4);
    if gap >= f {
        return 0.0;
    }
    let t = (gap / f).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact IEEE-754 binary16 round-to-nearest-even quantization for positive normal/subnormal values.
    fn round_f16(value: f32) -> f32 {
        if value <= 0.0 || !value.is_finite() {
            return 0.0;
        }
        let bits = value.to_bits();
        let exp = ((bits >> 23) & 0xff) as i32 - 127;
        let mant = bits & 0x7fffff;
        if exp < -24 {
            return 0.0;
        }
        if exp < -14 {
            let shift = (-14 - exp) + 13;
            let sig = 0x800000u32 | mant;
            let half = 1u32 << (shift - 1);
            let rem = sig & ((1u32 << shift) - 1);
            let mut q = sig >> shift;
            if rem > half || (rem == half && (q & 1) != 0) {
                q += 1;
            }
            return (q as f32) * 2.0_f32.powi(-24);
        }
        let half = 1u32 << 12;
        let rem = mant & ((1u32 << 13) - 1);
        let mut q_mant = mant >> 13;
        if rem > half || (rem == half && (q_mant & 1) != 0) {
            q_mant += 1;
        }
        let mut q_exp = exp;
        if q_mant >= 1024 {
            q_mant = 0;
            q_exp += 1;
        }
        (1.0 + q_mant as f32 / 1024.0) * 2.0_f32.powi(q_exp)
    }

    #[test]
    fn committed_lifetime_tracks_applied_half_float_decay_until_the_shader_cutoff() {
        let mut seconds = remaining_history(0., 1., 1., true, true);
        assert_eq!(remaining_history(seconds, 1., 1., false, false), seconds);
        assert_eq!(remaining_history(seconds, 1., 1., true, false), 0.);
        let mut crush = 1.;
        let decay = 1. - MIN_TRAIL_DECAY_DROP as f32;
        for _ in 0..3000 {
            crush *= decay;
            if crush < 1.0e-4 {
                crush = 0.;
            }
            crush = round_f16(crush);
            seconds = remaining_history(seconds, 1., decay, false, false);
            assert!(seconds > 0. || crush == 0.);
        }
        assert_eq!(seconds, 0.);
    }

    #[test]
    fn trail_decay_reaches_five_percent_at_recovery_seconds() {
        for recovery in [0.5, 2.0, 4.5, 12.0] {
            let residual = trail_decay_factor(recovery, recovery);
            assert!(
                (residual - 0.05).abs() < 1.0e-5,
                "recovery={recovery}: expected 0.05, got {residual}"
            );
            assert_eq!(trail_decay_factor(0.0, recovery), 1.0);
        }
    }

    #[test]
    fn long_recovery_3600s_at_60fps_converges_without_f16_stagnation() {
        let recovery = 3600.0_f64;
        let dt = 1.0 / 60.0;
        let steps = (recovery / dt).round() as usize;

        // Confirm naive per-frame f16 decay stagnates at 1.0.
        let naive_factor = trail_decay_factor(dt, recovery);
        let mut naive_val = 1.0_f32;
        for _ in 0..1000 {
            naive_val = round_f16(naive_val * naive_factor);
        }
        assert_eq!(
            naive_val, 1.0,
            "naive f16 decay should demonstrate stagnation at 3600s/60fps"
        );

        // Accumulated decay must converge cleanly near 5% residual over 3600s at 60fps.
        let mut val = 1.0_f32;
        let mut pending_dt = 0.0_f64;
        let mut applied_steps = 0usize;
        for _ in 0..steps {
            let (factor, next_pending) = resolve_trail_decay(pending_dt, dt, recovery);
            pending_dt = next_pending;
            if factor < 1.0 {
                val = round_f16(val * factor);
                applied_steps += 1;
            }
        }
        assert!(
            applied_steps > 500 && applied_steps < 1000,
            "expected ~760 batched steps, got {applied_steps}"
        );
        assert!(
            (val - 0.05).abs() < 0.005,
            "3600s at 60fps must converge to ~0.05 in Rgba16Float, got {val}"
        );

        // Pause (dt=0) preserves pending time; reset clears it.
        let (_, paused_pending) = resolve_trail_decay(1.25, 0.0, recovery);
        assert_eq!(paused_pending, 1.25);
    }

    #[test]
    fn vertical_filter_rejects_bridges_and_underground_tunnels() {
        // Grass spans [0.0, 0.85]; bridge vehicle bottom is at y = 3.0 with 0.4 m falloff.
        assert_eq!(vertical_contact_weight(3.0, 4.5, 0.0, 0.85, 0.4), 0.0);
        // Underground capsule top is at y = -1.0 with 0.4 m falloff.
        assert_eq!(vertical_contact_weight(-2.5, -1.0, 0.0, 0.85, 0.4), 0.0);
        // Standing character feet at y = 0.0 -> full contact.
        assert_eq!(vertical_contact_weight(0.0, 1.8, 0.0, 0.85, 0.4), 1.0);
        // Hovering slightly within falloff -> smooth attenuation in (0, 1).
        let mid = vertical_contact_weight(1.05, 2.0, 0.0, 0.85, 0.4);
        assert!(mid > 0.4 && mid < 0.6, "expected ~0.5, got {mid}");
    }

    #[test]
    fn scaled_and_non_uniformly_scaled_field_accepts_world_edge_contacts() {
        use crate::{FoliageField3d, FoliageSettings3d};
        use nara_core::{Affine3A, Quat};

        // Heightfield local extent is 10x10 (half_size = 5x5).
        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(10.0), 0.0).unwrap());
        let settings = FoliageSettings3d {
            blade_height_min: 0.5,
            blade_height_max: 0.8,
            ..Default::default()
        };

        // Non-uniform scale (0.25, 1.0, 2.0): world footprint is X in [-1.25, 1.25], Z in [-10, 10].
        // A sphere of radius=0.8, falloff=0.2 (world reach=1.0) at world x=2.0 overlaps the edge
        // (distance 0.75m < 1.0m), even though local_center.x = 8.0 > half_size.x + 1.0 = 6.0!
        let scaled_xf = Affine3A::from_scale(Vec3::new(0.25, 1.0, 2.0));
        let field = ExtractedField {
            surface: crate::gpu::Surface::new(
                Entity::PLACEHOLDER,
                FoliageField3d::new(Arc::clone(&hf)).with_settings(settings),
                scaled_xf,
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            terrain: None,
        };
        let edge_contact = field_vertical_contact(
            &field,
            RenderLayers::DEFAULT,
            Vec3::new(2.0, 0.2, 0.0),
            Vec3::Y,
            0.0,
            0.8,
            0.2,
        );
        assert!(
            edge_contact.is_some_and(|(w, y)| w > 0.99 && y.abs() < 1.0e-5),
            "non-uniformly scaled field (scale_x=0.25) must accept edge contact at x=2.0: {edge_contact:?}"
        );
        // Far outside along X (world x=3.0 -> 1.75m past world edge 1.25m > reach 1.0m) -> rejected.
        assert!(
            field_vertical_contact(
                &field,
                RenderLayers::DEFAULT,
                Vec3::new(3.0, 0.2, 0.0),
                Vec3::Y,
                0.0,
                0.8,
                0.2,
            )
            .is_none()
        );
        // Rotated + non-uniformly scaled (45 deg yaw, scale 0.2 x 1.0 x 1.5).
        let rot_scaled_xf = Affine3A::from_scale_rotation_translation(
            Vec3::new(0.2, 1.0, 1.5),
            Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
            Vec3::ZERO,
        );
        let rot_field = ExtractedField {
            surface: crate::gpu::Surface::new(
                Entity::PLACEHOLDER,
                FoliageField3d::new(hf).with_settings(settings),
                rot_scaled_xf,
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            terrain: None,
        };
        // Along rotated local X axis (world extent = 5 * 0.2 = 1.0m): probe at 1.6m with reach 1.0m.
        let dir_x = rot_scaled_xf.transform_vector3(Vec3::X).normalize();
        let rot_contact = field_vertical_contact(
            &rot_field,
            RenderLayers::DEFAULT,
            dir_x * 1.6 + Vec3::Y * 0.2,
            Vec3::Y,
            0.0,
            0.8,
            0.2,
        );
        assert!(
            rot_contact.is_some_and(|(w, _)| w > 0.99),
            "rotated non-uniformly scaled field must accept edge contact: {rot_contact:?}"
        );
    }

    #[test]
    fn plan_ring_step_unifies_ref_y_on_teleport_and_rewind_and_blocks_paused_stamps() {
        let prev = TrailRingSnapshot {
            initialized: true,
            committed_cell: [0, 0],
            committed_extent: 32.0,
            committed_elapsed: Some(Duration::from_millis(500)),
            committed_ref_y: 10.0,
            committed_pending_decay_dt: 1.5,
        };

        // P2-15 (a): Large horizontal teleport (>= TRAIL_RESOLUTION cells) + modest 5m vertical shift
        // (< 4096m reanchor threshold) MUST reset and re-anchor next_ref_y to the new eye height ONCE.
        let teleport = plan_ring_step(
            Some(prev),
            [i64::from(TRAIL_RESOLUTION) + 4, 0],
            32.0,
            4.5,
            VirtualTime {
                elapsed: Duration::from_millis(600),
                delta: Duration::from_millis(100),
                ..Default::default()
            },
            15.0,
        );
        assert!(teleport.effective_reset);
        assert_eq!(teleport.shift, [0, 0]);
        assert_eq!(teleport.next_ref_y, 15.0);
        assert_eq!(teleport.next_pending_decay_dt, 0.0);
        assert!(teleport.stamp_live);

        // P2-15 (b): Time rewind + 5m vertical shift MUST also reset and re-anchor next_ref_y.
        let rewind = plan_ring_step(
            Some(prev),
            [1, 0],
            32.0,
            4.5,
            VirtualTime {
                elapsed: Duration::from_millis(200),
                delta: Duration::from_millis(16),
                ..Default::default()
            },
            15.0,
        );
        assert!(rewind.effective_reset);
        assert_eq!(rewind.next_ref_y, 15.0);
        assert_eq!(rewind.next_pending_decay_dt, 0.0);
        assert!(rewind.stamp_live);

        // P2-16 (a): Cold init while paused (delta == 0) MUST reset ring cleanly without stamping live contacts!
        let paused_cold = plan_ring_step(
            None,
            [0, 0],
            32.0,
            4.5,
            VirtualTime {
                elapsed: Duration::from_millis(100),
                delta: Duration::ZERO,
                ..Default::default()
            },
            10.0,
        );
        assert!(paused_cold.effective_reset);
        assert!(!paused_cold.stamp_live);

        // P2-16 (b): Extent change while paused (delta == 0) MUST reset ring without stamping live contacts!
        let paused_resize = plan_ring_step(
            Some(prev),
            [0, 0],
            64.0,
            4.5,
            VirtualTime {
                elapsed: Duration::from_millis(500),
                delta: Duration::ZERO,
                ..Default::default()
            },
            10.0,
        );
        assert!(paused_resize.effective_reset);
        assert!(!paused_resize.stamp_live);
        assert_eq!(paused_resize.next_pending_decay_dt, 0.0);
    }

    struct SplitViewFixture {
        world: World,
        frame: RenderFramePacket,
        fields: Vec<ExtractedField>,
        views: HashMap<RenderViewId, ViewVisibility>,
        reflections: HashSet<RenderViewId>,
    }

    fn split_view_fixture() -> SplitViewFixture {
        use nara_core::Mat4;
        use nara_ecs::Mut;
        use nara_render_core::ViewMapping3d;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

        use crate::{
            FoliageField3d, FoliageSettings3d, InteractorShape3d, PlanarReflectionGuard,
            WorldInteractor3d, WorldInteractorState3d,
        };

        let mut world = World::new();
        world.insert_resource(VirtualTime {
            elapsed: Duration::from_millis(100),
            delta: Duration::from_millis(100),
            ..Default::default()
        });
        world.init_resource::<WorldInteractorState3d>();
        let primary_cam = world.spawn(RenderLayers::DEFAULT).id();
        let split_cam = world.spawn(RenderLayers::DEFAULT).id();
        let refl_cam = world
            .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
            .id();

        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(30.0), 0.0).unwrap());
        let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 32.0,
            ..Default::default()
        });
        let field_entity = world
            .spawn((
                field.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();

        // Spawn 128 ground-level interactors (exceeding MAX_WORLD_INTERACTORS=64) plus 1 bridge interactor at y=5.0.
        for i in 0..128 {
            let x = (i % 16) as f32 * 0.6 - 4.5;
            let z = (i / 16) as f32 * 0.6 - 2.4;
            world.spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Sphere { radius: 0.35 },
                    radius_falloff: 0.2,
                    bend_strength: 1.0,
                    ..Default::default()
                },
                GlobalTransform::from_transform(Transform::from_xyz(x, 0.2, z)),
                RenderLayers::DEFAULT,
            ));
        }
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.5 },
                radius_falloff: 0.3,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 5.0, 0.0)),
            RenderLayers::DEFAULT,
        ));
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(
                Entity,
                &WorldInteractor3d,
                &GlobalTransform,
                Option<&RenderLayers>,
            )>();
            state.extract_layered(0.1, Default::default(), query.iter(world));
        });

        let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
        let frame = crate::gpu::test_frame(
            &world,
            [
                (primary_cam, mapping),
                (split_cam, mapping),
                (refl_cam, mapping),
            ],
        );
        let views_vec = frame.views();
        world
            .entity_mut(refl_cam)
            .insert(nara_render_3d::PbrViewInheritance {
                consumer: views_vec[0].id,
                camera: primary_cam,
                override_fog: false,
            });

        let mut views = HashMap::new();
        let mut reflections = HashSet::new();
        for view in views_vec {
            if world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                reflections.insert(view.id);
            }
            views.insert(view.id, ViewVisibility::capture(&world, view));
        }
        let surface =
            crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY).unwrap();
        let fields = vec![ExtractedField {
            surface,
            layers: RenderLayers::DEFAULT,
            terrain: None,
        }];

        SplitViewFixture {
            world,
            frame,
            fields,
            views,
            reflections,
        }
    }

    #[test]
    fn unconfigured_trails_use_the_target_budget() {
        let SplitViewFixture {
            mut world,
            frame,
            fields,
            views,
            reflections,
        } = split_view_fixture();
        assert_eq!(
            RenderMemoryBudget::effective(&world),
            RenderMemoryBudget::for_target()
        );
        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        assert_eq!(
            shared.budget_limit,
            RenderMemoryBudget::for_target().resolved_foliage_trail_budget_bytes()
        );
        use nara_core::MemoryPressureLevel::*;
        let mut budget = RenderMemoryBudget::desktop();
        for (pressure, cap, expected) in [
            (Elevated, 100, 50),
            (Critical, 80, 20),
            (Nominal, 80, 80),
            (Critical, 0, 0),
        ] {
            budget.foliage_trail_budget_bytes = Some(cap);
            world.insert_resource(budget);
            world.insert_resource(nara_render_core::gpu::RenderMemoryPressure(pressure));
            shared.extract_submission(
                &world,
                &[&frame],
                &fields,
                &views,
                &reflections,
                Some(frame.presentation_stamp()),
            );
            assert_eq!(shared.budget_limit, expected);
        }
    }

    #[test]
    fn split_views_share_one_budget_and_skip_distant_patches() {
        let SplitViewFixture {
            mut world,
            frame,
            mut fields,
            views,
            reflections,
        } = split_view_fixture();
        world.insert_resource(RenderMemoryBudget::for_preset(Desktop));
        for i in 0..70 {
            let entity = world.spawn_empty().id();
            let component = fields[0].surface.component.clone();
            let x = if i == 0 { 1000. } else { 0. };
            fields.push(ExtractedField {
                surface: crate::gpu::Surface::new(
                    entity,
                    component,
                    nara_core::Affine3A::from_translation(Vec3::X * x),
                )
                .unwrap(),
                layers: RenderLayers::DEFAULT,
                terrain: None,
            });
        }
        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        let limit = RenderMemoryBudget::DEFAULT_DESKTOP_FOLIAGE_TRAIL_BUDGET_BYTES;
        assert_eq!(shared.ring_keys.len() as u64 * RING_BYTES, limit);
        assert!(
            !shared
                .plans
                .keys()
                .any(|k| k.field == fields[1].surface.entity)
        );
        assert_eq!(shared.interactor_stats.submitted, 70 * 2 * 128);
        assert_eq!(shared.interactor_stats.applied, 64 * 128);
        assert_eq!(shared.interactor_stats.dropped(), 76 * 128);
        let first_view = shared.ring_keys[0].view;
        shared.committed_submissions = 2;
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );
        assert!(shared.ring_keys.iter().all(|key| key.view != first_view));
        let [old, recent, retired] = std::array::from_fn(|i| shared.ring_keys[i]);
        let idle = [(recent, 12), (retired, 5), (old, 7)];
        let mut pending = HashSet::from([retired]);
        retire_idle_rings(
            limit,
            limit - 2 * RING_BYTES,
            idle.into_iter(),
            &mut pending,
        );
        assert_eq!(pending, HashSet::from([retired]));
        retire_idle_rings(limit, limit - RING_BYTES, idle.into_iter(), &mut pending);
        assert_eq!(pending, HashSet::from([retired, old]));
        retire_idle_rings(0, RING_BYTES, idle.into_iter(), &mut pending);
        assert_eq!(pending, HashSet::from([retired, old, recent]));

        use nara_render_core::gpu::RenderBudgetPreset::*;
        for (preset, bytes, rings) in [
            (Desktop, None, 64),
            (BalancedUma, None, 32),
            (CompactTbdr, None, 8),
            (Desktop, Some(2 * RING_BYTES - 1), 1),
            (Desktop, Some(RING_BYTES - 1), 0),
            (Desktop, Some(0), 0),
            (CompactTbdr, Some(9 * RING_BYTES), 9),
        ] {
            let mut budget = RenderMemoryBudget::for_preset(preset);
            if bytes.is_some() {
                budget.foliage_trail_budget_bytes = bytes;
            }
            world.insert_resource(budget);
            shared.extract_submission(
                &world,
                &[&frame],
                &fields,
                &views,
                &reflections,
                Some(frame.presentation_stamp()),
            );
            assert_eq!(shared.ring_keys.len(), rings);
            assert_eq!(shared.interactor_stats.applied, rings * 128);
        }
    }
    #[test]
    fn steady_extraction_reuses_scratch_and_disjoint_plan_ranges() {
        let SplitViewFixture {
            world,
            frame,
            fields,
            views,
            reflections,
        } = split_view_fixture();
        let mut shared = FoliageTrailShared::default();
        let mut storage = None;
        for _ in 0..125 {
            shared.extract_submission(
                &world,
                &[&frame],
                &fields,
                &views,
                &reflections,
                Some(frame.presentation_stamp()),
            );
            assert_eq!(shared.ring_keys.len(), 2);
            assert_eq!(shared.interactors.len(), 256);
            for (i, key) in shared.ring_keys.iter().enumerate() {
                assert_eq!(shared.plans[key].interactors, i * 128..(i + 1) * 128);
            }
            let current = (
                shared.active_samples.capacity(),
                shared.ordered_views.capacity(),
                shared.trail_fields.capacity(),
                shared.ranked_interactors.capacity(),
                shared.interactors.capacity(),
                shared.interactors.as_ptr(),
                shared.ring_keys.capacity(),
                shared.ring_keys.as_ptr(),
                shared.plans.capacity(),
                shared.view_sources.capacity(),
            );
            if let Some(previous) = storage {
                assert_eq!(current, previous);
            }
            storage = Some(current);
        }
        shared.extract_submission(&world, &[&frame], &[], &views, &reflections, None);
        assert!(
            shared.ring_keys.is_empty() && shared.interactors.is_empty() && shared.plans.is_empty()
        );
    }

    #[test]
    fn trail_extraction_accepts_over_64_interactors_rejects_bridges_and_isolates_views() {
        let SplitViewFixture {
            world,
            frame,
            fields,
            views,
            reflections,
        } = split_view_fixture();
        let views_vec = frame.views();
        let field_entity = fields[0].surface.entity;
        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );

        let primary_key = TrailRingKey {
            view: views_vec[0].id,
            field: field_entity,
            origin_exempt: false,
        };
        let split_key = TrailRingKey {
            view: views_vec[1].id,
            field: field_entity,
            origin_exempt: false,
        };
        assert_eq!(shared.debug_plan_interactor_count(&primary_key), Some(128));
        assert_eq!(shared.debug_plan_interactor_count(&split_key), Some(128));
        assert_eq!(
            shared.debug_view_source(views_vec[0].id),
            Some(TrailViewSource {
                view: views_vec[0].id,
                origin_exempt: false,
            })
        );
        assert_eq!(
            shared.debug_view_source(views_vec[1].id),
            Some(TrailViewSource {
                view: views_vec[1].id,
                origin_exempt: false,
            })
        );
        // Reflection view inherits its exact `consumer` primary view without creating its own plan.
        assert_eq!(
            shared.debug_view_source(views_vec[2].id),
            Some(TrailViewSource {
                view: views_vec[0].id,
                origin_exempt: false,
            })
        );
        assert!(
            shared
                .debug_plan_interactor_count(&TrailRingKey {
                    view: views_vec[2].id,
                    field: field_entity,
                    origin_exempt: false,
                })
                .is_none()
        );
    }

    #[test]
    fn subviews_sharing_camera_and_same_layer_reflection_stay_isolated() {
        use nara_core::Color;
        use nara_ecs::Mut;
        use nara_render_core::{
            Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
            RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect,
            build_image_render_frame_packet,
        };
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

        use crate::{
            FoliageField3d, FoliageSettings3d, InteractorShape3d, PlanarReflectionGuard,
            WorldInteractor3d, WorldInteractorState3d,
        };

        let mut world = World::new();
        world.insert_resource(VirtualTime {
            elapsed: Duration::from_millis(100),
            delta: Duration::from_millis(100),
            ..Default::default()
        });
        world.init_resource::<WorldInteractorState3d>();
        let shared_cam = world.spawn(RenderLayers::DEFAULT).id();
        let other_cam = world.spawn(RenderLayers::DEFAULT).id();
        let orphan_refl_cam = world
            .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
            .id();
        let valid_refl_cam = world
            .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
            .id();

        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(64.0), 0.0).unwrap());
        let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 16.0,
            ..Default::default()
        });
        let field_entity = world
            .spawn((
                field.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();

        // Interactor near x = 0 (visible to subview 0 at x=0, outside subview 1 at x=30).
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.5 },
                radius_falloff: 0.2,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.2, 0.0)),
            RenderLayers::DEFAULT,
        ));
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(
                Entity,
                &WorldInteractor3d,
                &GlobalTransform,
                Option<&RenderLayers>,
            )>();
            state.extract_layered(0.1, Default::default(), query.iter(world));
        });

        let root_id = RenderViewId::try_acquire().unwrap();
        let subview_a = root_id.subview(0);
        let subview_b = root_id.subview(1);
        let other_view_id = RenderViewId::try_acquire().unwrap();
        let missing_consumer_id = RenderViewId::try_acquire().unwrap();
        let orphan_refl_id = RenderViewId::try_acquire().unwrap();
        let valid_refl_id = RenderViewId::try_acquire().unwrap();

        world
            .entity_mut(orphan_refl_cam)
            .insert(nara_render_3d::PbrViewInheritance {
                consumer: missing_consumer_id,
                camera: other_cam,
                override_fog: false,
            });
        world
            .entity_mut(valid_refl_cam)
            .insert(nara_render_3d::PbrViewInheritance {
                consumer: subview_b,
                camera: shared_cam,
                override_fog: false,
            });

        let extent = Extent2d::new(32, 32).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let make_mapping = |eye: Vec3| {
            let proj = nara_render_3d::CameraProjection::Perspective {
                fov_y: 60.0_f32.to_radians(),
                near: 0.1,
                far: Some(100.0),
            };
            let pose = Transform::from_translation(eye)
                .try_looking_at(eye + Vec3::NEG_Z, Vec3::Y)
                .unwrap();
            proj.view_mapping(pose.affine().into(), viewport).unwrap()
        };
        let mut extracted_views = ExtractedViews::default();
        for (order, (id, camera_entity, eye)) in [
            (subview_a, shared_cam, Vec3::new(0.0, 3.0, 0.0)),
            (subview_b, shared_cam, Vec3::new(30.0, 8.0, 0.0)),
            (other_view_id, other_cam, Vec3::new(0.0, 3.0, 0.0)),
            (orphan_refl_id, orphan_refl_cam, Vec3::new(0.0, 3.0, 0.0)),
            (valid_refl_id, valid_refl_cam, Vec3::new(30.0, 8.0, 0.0)),
        ]
        .into_iter()
        .enumerate()
        {
            extracted_views.push(ExtractedView {
                view_layers: RenderLayers::DEFAULT.mask(),
                id,
                camera_entity,
                viewport,
                mapping: make_mapping(eye).into(),
                target: RenderTarget::Image(image.image()),
                order: order as i32,
                load: ViewLoadOp::Clear(Color::BLACK),
            });
        }
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            0,
            &extracted_views,
            image,
        )
        .unwrap()
        .unwrap();

        let mut views = HashMap::new();
        let mut reflections = HashSet::new();
        for view in frame.views() {
            if world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                reflections.insert(view.id);
            }
            views.insert(view.id, ViewVisibility::capture(&world, view));
        }
        let surface =
            crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY).unwrap();
        let fields = vec![ExtractedField {
            surface,
            layers: RenderLayers::DEFAULT,
            terrain: None,
        }];

        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );

        let key_a = TrailRingKey {
            view: subview_a,
            field: field_entity,
            origin_exempt: false,
        };
        let key_b = TrailRingKey {
            view: subview_b,
            field: field_entity,
            origin_exempt: false,
        };
        // Both sub-views share `shared_cam` yet get independent plans with distinct eye positions.
        assert_eq!(shared.debug_plan_interactor_count(&key_a), Some(1));
        assert_eq!(shared.debug_plan_interactor_count(&key_b), Some(0));
        assert!(!shared.ring_keys.contains(&key_b));
        assert_eq!(shared.debug_plan_ref_y(&key_a), Some(3.0));
        assert_eq!(shared.debug_plan_ref_y(&key_b), Some(8.0));

        // Reflection targeting `subview_b` inherits `subview_b` specifically (not `subview_a` or `other_view_id`).
        assert_eq!(
            shared.debug_view_source(valid_refl_id),
            Some(TrailViewSource {
                view: subview_b,
                origin_exempt: false,
            })
        );
        // Reflection whose `consumer` is absent MUST NOT fall back to any layer-overlapping primary view!
        assert_eq!(shared.debug_view_source(orphan_refl_id), None);
    }

    #[test]
    fn multiple_fields_in_one_view_keep_distinct_recovery_extent_and_layers() {
        use nara_core::Mat4;
        use nara_ecs::Mut;
        use nara_render_core::ViewMapping3d;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

        use crate::{
            FoliageField3d, FoliageSettings3d, InteractorShape3d, WorldInteractor3d,
            WorldInteractorState3d,
        };

        let mut world = World::new();
        world.insert_resource(VirtualTime {
            elapsed: Duration::from_millis(100),
            delta: Duration::from_millis(100),
            ..Default::default()
        });
        world.init_resource::<WorldInteractorState3d>();
        let all_layers = RenderLayers::layer(0).with(1);
        let cam = world.spawn(all_layers).id();

        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(30.0), 0.0).unwrap());
        let field_a = FoliageField3d::new(Arc::clone(&hf)).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 16.0,
            trail_recovery_seconds: 0.5,
            ..Default::default()
        });
        let field_b = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 64.0,
            trail_recovery_seconds: 12.0,
            ..Default::default()
        });
        let entity_a = world
            .spawn((
                field_a.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                RenderLayers::layer(0),
            ))
            .id();
        let entity_b = world
            .spawn((
                field_b.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                RenderLayers::layer(1),
            ))
            .id();

        // Spawn 1 interactor on layer 0 and 2 interactors on layer 1 at the exact same elevation.
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.4 },
                radius_falloff: 0.2,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.2, 0.0)),
            RenderLayers::layer(0),
        ));
        for x in [-1.5, 1.5] {
            world.spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Sphere { radius: 0.4 },
                    radius_falloff: 0.2,
                    bend_strength: 1.0,
                    ..Default::default()
                },
                GlobalTransform::from_transform(Transform::from_xyz(x, 0.2, 0.0)),
                RenderLayers::layer(1),
            ));
        }
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(
                Entity,
                &WorldInteractor3d,
                &GlobalTransform,
                Option<&RenderLayers>,
            )>();
            state.extract_layered(0.1, Default::default(), query.iter(world));
        });

        let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
        let frame = crate::gpu::test_frame(&world, [(cam, mapping)]);
        let view_id = frame.views()[0].id;
        let mut views = HashMap::new();
        views.insert(view_id, ViewVisibility::capture(&world, &frame.views()[0]));
        let fields = vec![
            ExtractedField {
                surface: crate::gpu::Surface::new(entity_a, field_a, nara_core::Affine3A::IDENTITY)
                    .unwrap(),
                layers: RenderLayers::layer(0),
                terrain: None,
            },
            ExtractedField {
                surface: crate::gpu::Surface::new(entity_b, field_b, nara_core::Affine3A::IDENTITY)
                    .unwrap(),
                layers: RenderLayers::layer(1),
                terrain: None,
            },
        ];

        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &HashSet::new(),
            Some(frame.presentation_stamp()),
        );

        let key_a = TrailRingKey {
            view: view_id,
            field: entity_a,
            origin_exempt: false,
        };
        let key_b = TrailRingKey {
            view: view_id,
            field: entity_b,
            origin_exempt: false,
        };
        assert_eq!(shared.debug_plan_extent(&key_a), Some(16.0));
        assert_eq!(shared.debug_plan_extent(&key_b), Some(64.0));
        assert_eq!(shared.debug_plan_interactor_count(&key_a), Some(1));
        assert_eq!(shared.debug_plan_interactor_count(&key_b), Some(2));
        // Distinct decay steps when advancing a committed ring: 0.5s vs 12.0s.
        let step_a = plan_ring_step(
            Some(TrailRingSnapshot {
                initialized: true,
                committed_cell: [0, 0],
                committed_extent: 16.0,
                committed_elapsed: Some(Duration::from_millis(100)),
                committed_ref_y: 0.0,
                committed_pending_decay_dt: 0.0,
            }),
            [0, 0],
            16.0,
            0.5,
            VirtualTime {
                elapsed: Duration::from_millis(600),
                delta: Duration::from_millis(500),
                ..Default::default()
            },
            0.0,
        );
        let step_b = plan_ring_step(
            Some(TrailRingSnapshot {
                initialized: true,
                committed_cell: [0, 0],
                committed_extent: 64.0,
                committed_elapsed: Some(Duration::from_millis(100)),
                committed_ref_y: 0.0,
                committed_pending_decay_dt: 0.0,
            }),
            [0, 0],
            64.0,
            12.0,
            VirtualTime {
                elapsed: Duration::from_millis(600),
                delta: Duration::from_millis(500),
                ..Default::default()
            },
            0.0,
        );
        assert!((step_a.decay - 0.05).abs() < 1.0e-5);
        assert!(step_b.decay > 0.85);
        assert!(shared.debug_plan_decay(&key_a) == Some(1.0));
    }

    #[test]
    fn restricted_storage_texture_capabilities_skip_compute_pipeline_and_use_fallback() {
        use nara_core::Mat4;
        use nara_render_core::{
            ViewMapping3d,
            gpu::{GpuCapabilitiesSummary, GpuFeatureTier},
        };
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

        use crate::{FoliageField3d, FoliageSettings3d};

        let mut shared = FoliageTrailShared::default();
        let restricted = GpuCapabilitiesSummary {
            tier: GpuFeatureTier::FullCompute,
            compute_shaders: true,
            storage_buffers: true,
            storage_textures: false,
            max_storage_textures_per_shader_stage: 0,
            msaa_4x: false,
            timestamp_queries: false,
            material_submission: Default::default(),
        };
        shared.prepare_device(restricted);
        assert!(!shared.supports_gpu_trail());

        let mut world = World::new();
        world.insert_resource(VirtualTime {
            elapsed: Duration::from_millis(100),
            delta: Duration::from_millis(100),
            ..Default::default()
        });
        let cam = world.spawn(RenderLayers::DEFAULT).id();
        let hf = Arc::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(16.0), 0.0).unwrap());
        let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            ..Default::default()
        });
        let field_entity = world
            .spawn((
                field.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let frame =
            crate::gpu::test_frame(&world, [(cam, ViewMapping3d::new(Mat4::IDENTITY).unwrap())]);
        let view_id = frame.views()[0].id;
        let mut views = HashMap::new();
        views.insert(view_id, ViewVisibility::capture(&world, &frame.views()[0]));
        let fields = vec![ExtractedField {
            surface: crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY)
                .unwrap(),
            layers: RenderLayers::DEFAULT,
            terrain: None,
        }];

        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &HashSet::new(),
            Some(frame.presentation_stamp()),
        );
        let key = TrailRingKey {
            view: view_id,
            field: field_entity,
            origin_exempt: false,
        };
        assert!(shared.debug_plan_interactor_count(&key).is_none());
        assert!(shared.debug_view_source(view_id).is_none());
        assert!(!shared.debug_has_compute_gpu());
        assert!(!shared.debug_has_fallback_texture());
    }

    #[test]
    fn failed_trail_submissions_do_not_age_or_reassign_committed_rings() {
        let mut shared = FoliageTrailShared::default();
        let initial = Entity::from_bits(1);
        let other = Entity::from_bits(2);
        let mut usage = RingUsage::new(initial);
        shared.finish_submission(true);
        usage.finish(Some(shared.committed_submissions));
        for _ in 0..=RING_IDLE_SUBMISSIONS {
            shared.submission += 1;
            usage.staged_camera = other;
            shared.finish_submission(false);
            usage.finish(None);
        }
        assert_eq!(usage.camera, initial);
        assert_eq!(usage.last_used_submission, 1);
        assert_eq!(shared.committed_submissions, 1);
        assert!(usage.retained(shared.committed_submissions + RING_IDLE_SUBMISSIONS));
        assert!(!usage.retained(shared.committed_submissions + RING_IDLE_SUBMISSIONS + 1));
        usage.staged_camera = other;
        usage.finish(Some(2));
        assert_eq!(usage.camera, other);
        assert_eq!(usage.last_used_submission, 2);
    }

    #[test]
    fn mixed_origin_contacts_use_the_field_frame_and_absolute_ground_height() {
        use crate::{FoliageField3d, GpuWorldInteractor3d};
        let offset = Vec3::new(100.0, 40.0, -200.0);
        for field_exempt in [false, true] {
            let translation = if field_exempt { offset } else { Vec3::ZERO };
            let field = ExtractedField {
                surface: crate::gpu::Surface::new(
                    Entity::from_bits(1),
                    FoliageField3d::new(Arc::new(
                        Heightfield3dAsset::flat(5, 5, Vec2::splat(8.0), 0.0).unwrap(),
                    )),
                    nara_core::Affine3A::from_translation(translation),
                )
                .unwrap(),
                layers: RenderLayers::DEFAULT,
                terrain: None,
            };
            let position = offset - translation + Vec3::Y * 0.25;
            let sample = WorldInteractorSample {
                entity: Entity::from_bits(2),
                render_layers: None,
                row: GpuWorldInteractor3d {
                    position_radius: [position.x, position.y, position.z, 0.5],
                    axis_half_height: [0.0, 1.0, 0.0, 0.0],
                    velocity_strength: [0.0, 0.0, 0.0, 1.0],
                    params: [0.25, 0.0, 0.0, 0.0],
                },
            };
            let mut rows = Vec::new();
            let stats = collect_trail_interactors(
                &[(sample, !field_exempt)],
                &field,
                RenderLayers::DEFAULT,
                [100.0, 40.0, -200.0],
                field_exempt,
                [92.0, -208.0],
                16.0,
                [100.0, 40.0, -200.0],
                38.0,
                &mut Vec::new(),
                &mut rows,
            );
            assert_eq!(stats.applied, 1);
            assert_eq!(rows[0].pos_radius, [8.0, 2.0, 8.0, 0.5]);
        }
    }

    #[test]
    fn trail_interactor_overflow_keeps_nearest_in_order_and_tracks_dropped() {
        use crate::{FoliageField3d, FoliageSettings3d, GpuWorldInteractor3d};

        let hf = Arc::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(64.0), 0.0).unwrap());
        let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 64.0,
            ..Default::default()
        });
        let extracted = ExtractedField {
            surface: crate::gpu::Surface::new(
                Entity::from_bits(1),
                field,
                nara_core::Affine3A::IDENTITY,
            )
            .unwrap(),
            layers: RenderLayers::DEFAULT,
            terrain: None,
        };
        let total = MAX_TRAIL_INTERACTORS + 9;
        let samples: Vec<(WorldInteractorSample, bool)> = (0..total)
            .map(|i| {
                // Reverse distance order so closest interactors sit at the end of the slice.
                let x = (total - 1 - i) as f32 * 0.08;
                (
                    WorldInteractorSample {
                        entity: Entity::from_bits((i + 10) as u64),
                        render_layers: Some(RenderLayers::DEFAULT),
                        row: GpuWorldInteractor3d {
                            position_radius: [x, 0.25, 0.0, 0.5],
                            axis_half_height: [0.0, 1.0, 0.0, 0.0],
                            velocity_strength: [0.0, 0.0, 0.0, 1.0],
                            params: [0.25, 0.0, 0.0, 0.0],
                        },
                    },
                    false,
                )
            })
            .collect();

        let mut scratch = Vec::new();
        let mut rows = Vec::new();
        let stats = collect_trail_interactors(
            &samples,
            &extracted,
            RenderLayers::DEFAULT,
            [0.0; 3],
            false,
            [-32.0, -32.0],
            64.0,
            [0.0, 0.0, 0.0],
            0.0,
            &mut scratch,
            &mut rows,
        );
        assert_eq!(rows.len(), MAX_TRAIL_INTERACTORS);
        assert_eq!(stats, WorldBudgetCount3d::new(total, MAX_TRAIL_INTERACTORS));
        assert_eq!(stats.dropped(), 9);
        // Nearest interactors (world x = 0.0, 0.08, ...) map to rel_x = 32.0, 32.08, ...
        assert!((rows[0].pos_radius[0] - 32.0).abs() < 1.0e-4);
        assert!((rows[1].pos_radius[0] - 32.08).abs() < 1.0e-4);
        for pair in rows.windows(2) {
            assert!(pair[0].pos_radius[0] <= pair[1].pos_radius[0]);
        }
    }
}
