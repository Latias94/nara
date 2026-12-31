//! GPU-driven 3D Hi-Z culling, LOD bucketing, and indirect shadow culling.

use crate::gpu::GpuResult;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    mem::size_of,
};

use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewportRect,
    gpu::{
        DepthPyramid, GpuAllocationId, GpuContext, GpuEpoch, HizPipelines, RenderPassContext,
        RenderTargetView, ViewResourceMap, ViewTarget, WgpuRenderError,
        mesh_asset::{MeshPool, PageCapacity, Vertex, index_ranges},
    },
};
pub use nara_render_settings::GpuDrivenConfig;
use nara_render_settings::{GpuDrivenMode, GpuDrivenStats};
use wgpu::BufferBindingType;

use crate::MsaaSamples;

use super::{
    batch::{ViewBatches, ViewDraws},
    instances::Draw,
    scene::Scene,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/gpu_driven/render_tests.rs"]
mod render_tests;

// A camera and a shadow culler each own one layout and compile their stages lazily.
struct CullProgram<const N: usize, const SHADOW: bool> {
    layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    runs: std::sync::OnceLock<RunPipeline>,
    variants: [std::sync::OnceLock<wgpu::ComputePipeline>; N],
}

impl<const N: usize, const SHADOW: bool> CullProgram<N, SHADOW> {
    fn create(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        label: &str,
        source: &str,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Self {
        use super::bindings;
        Self {
            layout: bindings::layout(device, label, entries),
            shader: bindings::shader(device, label, source),
            cache: cache.cloned(),
            runs: Default::default(),
            variants: std::array::from_fn(|_| Default::default()),
        }
    }

    fn run_pipeline(&self, device: &wgpu::Device) -> &RunPipeline {
        self.runs
            .get_or_init(|| RunPipeline::new(device, &self.shader, self.cache.as_ref(), SHADOW))
    }

    fn stage(
        &self,
        device: &wgpu::Device,
        index: usize,
        entry: &str,
    ) -> (&wgpu::ComputePipeline, bool) {
        let slot = &self.variants[index];
        let hit = slot.get().is_some();
        let pipeline = slot.get_or_init(|| {
            nara_render_core::gpu::compute_pipeline(
                device,
                &self.shader,
                &self.layout,
                entry,
                self.cache.as_ref(),
            )
        });
        (pipeline, hit)
    }

    fn dispatch_stages(
        &self,
        context: &mut RenderPassContext<'_>,
        label: &str,
        group: &wgpu::BindGroup,
        stages: &[(&wgpu::ComputePipeline, u32)],
        runs: Option<&RunBuffer>,
        (recover, layers): (bool, u32),
    ) {
        let limit = context.device.limits().max_compute_workgroups_per_dimension;
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(label),
                timestamp_writes: None,
            });
        pass.set_bind_group(0, group, &[]);
        for &(pipeline, workgroups) in stages {
            let x = workgroups.min(limit).max(1);
            pass.set_pipeline(pipeline);
            pass.dispatch_workgroups(x, workgroups.div_ceil(x), 1);
        }
        if let Some(runs) = runs {
            runs.dispatch(
                &mut pass,
                self.run_pipeline(context.device),
                recover,
                layers,
                limit,
            );
        }
    }
}

// Keep upload caches paired with their buffers. Command growth invalidates the run table.
macro_rules! resize_cull {
    ($slot:ident, $context:ident, $cap:ident, $commands:ident, $prefix:literal, $params:ty,
     inputs { $($input:ident: $row:ty => $count:expr),* $(,)? }
     outputs { $($output:ident: $usage:expr => $bytes:expr),* $(,)? }
     $($extra:ident: $value:expr),* $(,)?) => {{
        let mut alloc = super::cull::CullAllocator($context);
        let mut old = $slot.take();
        $slot.insert(Self {
            capacities: $cap,
            runs: old.as_mut().filter(|b| b.capacities.$commands == $cap.$commands).and_then(|b| b.runs.take()),
            params: old.as_mut().map(|b| b.params.reuse()).unwrap_or_else(|| {
                alloc.make(concat!($prefix, "params"), size_of::<$params>() as u64, bindings::UNIFORM_UPLOAD)
            }),
            $($input: alloc.input::<$row>(concat!($prefix, stringify!($input)), $count, old.as_mut().map(|b| b.$input.reuse())),)*
            $($output: alloc.output(concat!($prefix, stringify!($output)), $bytes, $usage, old.as_ref().map(|b| b.$output.clone())),)*
            bind_group: None,
            $($extra: $value,)*
        })
    }};
}

mod cull;
mod runs;
mod shadow_cull;
pub(super) use runs::{CommandLayout, MegaIndirectRun};
use runs::{RunBuffer, RunPipeline};

use cull::{
    ARG_STRIDE, CullBuffers, CullPipeline, INSTANCE_STRIDE, LodTemplateConfig, Params, UploadCache,
    WORKGROUP_SIZE,
};
pub(super) use cull::{CullScratch, InstanceBounds};
use shadow_cull::{ShadowCullBuffers, ShadowCullPipeline};
pub(super) use shadow_cull::{
    ShadowCullParams, ShadowCullScratch, ShadowCullStage, ShadowDrawTemplate, ShadowHostGroup,
    ShadowIndirectView, ShadowInstanceBounds, ShadowLayerCamera, ShadowTarget,
};

#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/tests.rs"]
mod tests;

/// Byte stride of one packed indirect instance entry (`[draw_slot, view_instance, lod_fade_bits, _pad]`).
pub(super) const INDIRECT_INSTANCE_STRIDE: u64 = size_of::<[u32; 4]>() as u64;

const READ: BufferBindingType = BufferBindingType::Storage { read_only: true };
const WRITE: BufferBindingType = BufferBindingType::Storage { read_only: false };

fn cull_buffer(binding: u32, ty: BufferBindingType, size: u64) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: std::num::NonZeroU64::new(size),
        },
        count: None,
    }
}

/// Slot offsets for one indirect-culled opaque draw batch.
#[derive(Clone, Copy, Default)]
pub(super) struct IndirectBatch {
    pub(super) argument: u32,
    pub(super) instance_base: u32,
}

use super::binding_budget::compute;
use nara_render_core::gpu::PipelineRequirements;

fn hiz_output() -> wgpu::BindGroupLayoutEntry {
    use nara_render_core::gpu::LayoutEntries as L;
    L(wgpu::ShaderStages::COMPUTE).at(
        3,
        L::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            wgpu::TextureFormat::R32Float,
            wgpu::TextureViewDimension::D2,
        ),
    )
}

pub(super) fn hiz_storage(gpu: &GpuContext) -> Result<(), super::pipeline::PipelineSkip3d> {
    use super::binding_budget::{formats, storage};
    storage(&[hiz_output()], |f| formats(gpu, f))
}

pub(super) fn driven(index: usize) -> PipelineRequirements {
    use crate::shader::builtin::culling::*;
    use nara_render_core::{gpu::LayoutEntries as L, shader::builtin::*};
    if index < 4 {
        let r = [
            PBR_CULL_CULL_MAIN_REFLECTION,
            PBR_CULL_CULL_RECOVER_REFLECTION,
            PBR_CULL_COMPACT_MAIN_REFLECTION,
            PBR_CULL_COMPACT_RECOVERED_REFLECTION,
        ][index];
        return compute(
            &CullPipeline::entries(),
            r.workgroup_size,
            r.workgroup_storage_bytes,
        );
    }
    // Mirror core HizPipelines' sparse seed and reduction layouts.
    use wgpu::TextureViewDimension::D2;
    let l = L(wgpu::ShaderStages::COMPUTE);
    let out = hiz_output();
    if index == 6 {
        let input = L::sampled(
            wgpu::TextureSampleType::Float { filterable: false },
            D2,
            false,
        );
        compute(
            &[l.at(2, input), out],
            DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE,
            0,
        )
    } else {
        let size = [
            DEPTH_PYRAMID_SEED_WORKGROUP_SIZE,
            DEPTH_PYRAMID_SEED_MSAA_WORKGROUP_SIZE,
        ][index - 4];
        compute(
            &[
                l.at((index - 4) as u32, L::depth(D2, index == 5)),
                out,
                l.at(4, L::uniform::<[u32; 2]>(false)),
            ],
            size,
            0,
        )
    }
}

impl ShadowCullStage {
    pub(super) fn requirements(self) -> PipelineRequirements {
        let r = self.reflection();
        compute(
            &ShadowCullPipeline::entries(),
            r.workgroup_size,
            r.workgroup_storage_bytes,
        )
    }
}

/// Hardware limits and capacities supporting GPU-driven indirect culling on a device.
#[derive(Clone, Copy)]
pub(super) struct CullLimits {
    pub(super) pool: PageCapacity,
    pub(super) arguments: usize,
    pub(super) instances: usize,
    pub(super) max_storage_bytes: u64,
    vertex_buffers: u32,
    attributes: u32,
    combined: u32,
    groups: u32,
}

impl CullLimits {
    pub(super) fn standalone(self, aux: bool, custom: bool) -> bool {
        let buffers = 2 + u32::from(aux);
        let groups = 3 + u32::from(custom);
        self.vertex_buffers >= buffers
            && self.attributes >= if aux { 12 } else { 9 }
            && self.groups >= groups
            && self.combined >= buffers + groups
    }

    pub(super) fn new(
        limits: &wgpu::Limits,
        flags: wgpu::DownlevelFlags,
        format: wgpu::TextureUsages,
        layout: CommandLayout,
    ) -> Option<Self> {
        let required = wgpu::DownlevelFlags::COMPUTE_SHADERS
            | wgpu::DownlevelFlags::INDIRECT_EXECUTION
            | wgpu::DownlevelFlags::BASE_VERTEX
            | wgpu::DownlevelFlags::VERTEX_STORAGE;
        let storage = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        let workgroups = u64::from(limits.max_compute_workgroups_per_dimension).pow(2);
        let arguments = (storage / cull::argument_stride(layout))
            .min(workgroups)
            .min(u64::from(u32::MAX / 6)) as usize;
        let instances = (storage / INSTANCE_STRIDE)
            .min(workgroups.saturating_mul(u64::from(WORKGROUP_SIZE)))
            .min(u64::from(u32::MAX / 2)) as usize;
        let caps =
            nara_render_core::gpu::device_capability_limits(limits, flags, wgpu::Features::empty());
        use crate::shader::builtin::culling::*;
        let runs = [
            (false, PBR_CULL_COMPACT_RUNS_MAIN_REFLECTION),
            (false, PBR_CULL_COMPACT_RUNS_RECOVERED_REFLECTION),
            (true, PBR_SHADOW_CULL_COMPACT_SHADOW_RUNS_REFLECTION),
        ];
        let stages = (0..7)
            .map(driven)
            .chain(ShadowCullStage::ALL.map(ShadowCullStage::requirements))
            .chain(
                runs.into_iter()
                    .filter(|_| layout == CommandLayout::RunCounts)
                    .map(|(shadow, r)| {
                        compute(
                            &RunPipeline::entries(shadow),
                            r.workgroup_size,
                            r.workgroup_storage_bytes,
                        )
                    }),
            );
        (flags.contains(required)
            && format.contains(DepthPyramid::USAGE)
            && arguments > 0
            && instances > 0
            && limits.max_uniform_buffer_binding_size >= size_of::<Params>() as u64
            && limits.max_buffer_size >= size_of::<Params>() as u64
            && stages.into_iter().all(|req| req.check(&caps).is_ok())
            && limits.max_bind_groups_plus_vertex_buffers >= 5
            && limits.max_bind_groups >= 3
            && limits.max_vertex_buffers >= 2
            && limits.max_vertex_attributes >= 9
            && limits.max_compute_workgroups_per_dimension
                >= limits.max_texture_dimension_2d.div_ceil(
                    nara_render_core::shader::builtin::DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE[0],
                ))
        .then(|| Self {
            pool: PageCapacity::for_tier(limits, nara_render_core::gpu::PlatformTier::for_target()),
            arguments,
            instances,
            max_storage_bytes: storage,
            vertex_buffers: limits.max_vertex_buffers,
            attributes: limits.max_vertex_attributes,
            combined: limits.max_bind_groups_plus_vertex_buffers,
            groups: limits.max_bind_groups,
        })
    }
}

/// Resolves the active culling mode from user configuration and device limits.
pub(super) fn active_mode(mode: GpuDrivenMode, limits: Option<CullLimits>) -> GpuDrivenMode {
    match (mode, limits) {
        (GpuDrivenMode::CpuDirect, _) | (_, None) => GpuDrivenMode::CpuDirect,
        _ => GpuDrivenMode::Indirect,
    }
}

type ViewKey = (RenderTarget, RenderViewId);

#[derive(Clone, Copy, PartialEq, Eq)]
struct HistoryKey {
    source: RenderFrameSourceGeneration,
    camera: Entity,
    viewport: ViewportRect,
    extent: Extent2d,
    multisampled: bool,
}

#[derive(Clone, Copy)]
struct History {
    key: HistoryKey,
    clip: Mat4,
    basis: [f64; 3],
}

#[derive(Default)]
struct TemporalHistory {
    previous: Option<History>,
    pending: Option<(RenderPresentationStamp, History)>,
}

impl TemporalHistory {
    fn previous_clip(&self, key: HistoryKey, basis: [f64; 3]) -> Option<Mat4> {
        self.previous
            .filter(|history| history.key == key)
            .map(|history| {
                let mut clip = history.clip;
                if basis != history.basis {
                    let [x, y, z] = std::array::from_fn(|axis| basis[axis] - history.basis[axis]);
                    let delta = Vec4::W.as_dvec4().with_x(x).with_y(y).with_z(z);
                    clip.w_axis = (clip.as_dmat4() * delta).as_vec4();
                }
                clip
            })
    }

    fn publish(&mut self, stamp: RenderPresentationStamp) {
        self.previous = self
            .pending
            .take()
            .filter(|(recorded, _)| *recorded == stamp)
            .map(|(_, history)| history);
    }
}

#[derive(Default)]
struct LodHistoryState {
    published: Option<(HistoryKey, u64, u64)>,
    pending: Option<(RenderPresentationStamp, HistoryKey, u64, u64)>,
}

impl LodHistoryState {
    fn is_valid(&self, key: HistoryKey, layout_signature: u64, buffer_generation: u64) -> bool {
        self.published == Some((key, layout_signature, buffer_generation))
    }

    fn publish(&mut self, stamp: RenderPresentationStamp) {
        self.published = self
            .pending
            .take()
            .filter(|(recorded, _, _, _)| *recorded == stamp)
            .map(|(_, key, layout, buffer_generation)| (key, layout, buffer_generation));
    }

    fn discard(&mut self, stamp: RenderPresentationStamp) {
        if self
            .pending
            .is_some_and(|(pending, _, _, _)| pending == stamp)
        {
            self.pending = None;
        }
        // A submitted-but-unpresented pass may have already mutated the GPU buffer.
        self.published = None;
    }

    fn invalidate_buffer(&mut self) {
        self.published = None;
    }

    fn abort(&mut self) {
        self.pending = None;
    }

    fn reset(&mut self) {
        self.published = None;
        self.pending = None;
    }
}

#[derive(Default)]
struct ShadowCullView {
    csm: Option<ShadowCullBuffers>,
    atlas: Option<ShadowCullBuffers>,
}

#[derive(Default)]
struct CullView {
    published: Option<RenderPresentationStamp>,
    stats: Option<GpuDrivenStats>,
    submission: super::MaterialSubmissionStats,
    recorded: Option<(RenderPresentationStamp, GpuDrivenStats)>,
    history: TemporalHistory,
    lod_history: LodHistoryState,
    pyramid: Option<DepthPyramid>,
    buffers: Option<CullBuffers>,
    instance_count: u32,
    slot_stride: u32,
    argument_count: u32,
    runs: Vec<MegaIndirectRun>,
}

/// Manages per-view Hi-Z occlusion culling, indirect draw pools, and shadow culling buffers.
#[derive(Default)]
pub(super) struct GpuDriven {
    epoch: Option<GpuEpoch>,
    limits: Option<CullLimits>,
    multi_draw: bool,
    pub(super) shared_first_instance: bool,
    pub(super) config: GpuDrivenConfig,
    views: ViewResourceMap<ViewKey, CullView>,
    // Shadow cull buffers do not depend on the main viewport extent, so keep them
    // separate from Hi-Z CullView replacements triggered by viewport resizes.
    shadow_views: ViewResourceMap<ViewKey, ShadowCullView>,
    pipelines: Option<(CullPipeline, HizPipelines)>,
    shadow_pipeline: Option<ShadowCullPipeline>,
    scratch: CullScratch,
    run_rows: Vec<[u32; 2]>,
    pub(super) shadow_scratch: ShadowCullScratch,
    pub(super) pool: MeshPool,
}

impl GpuDriven {
    pub(super) fn prepare_device(&mut self, gpu: &GpuContext) {
        if self.epoch != Some(gpu.epoch()) {
            let config = self.config;
            let caps = gpu.capabilities().material_submission;
            let multi_draw = caps.supports_native_mdi_count()
                && nara_render_core::gpu::supports_safe_multi_draw_indirect_count(
                    &gpu.adapter().get_info(),
                );
            *self = Self {
                epoch: Some(gpu.epoch()),
                limits: if gpu.capabilities().supports_compute_storage_textures()
                    && hiz_storage(gpu).is_ok()
                {
                    CullLimits::new(
                        &gpu.device().limits(),
                        gpu.adapter().get_downlevel_capabilities().flags,
                        gpu.adapter()
                            .get_texture_format_features(wgpu::TextureFormat::R32Float)
                            .allowed_usages,
                        CommandLayout::new(multi_draw, caps.supports_shared_indirect_stream()),
                    )
                } else {
                    None
                },
                multi_draw,
                shared_first_instance: caps.supports_shared_indirect_stream(),
                config,
                ..Self::default()
            };
        }
    }

    pub(super) fn prewarm_variant(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        index: usize,
    ) -> bool {
        if self.cull_limits().is_none() {
            return true;
        }
        let compact = self.command_layout() == CommandLayout::RunCounts;
        let (cull, hiz) = self.pipelines.get_or_insert_with(|| {
            (
                CullPipeline::new(device, cache),
                HizPipelines::new(device, cache),
            )
        });
        if index < 4 {
            if compact && index == 2 {
                cull.run_pipeline(device);
            }
            let hit = cull.resident(index);
            cull.pipeline(device, index);
            hit
        } else {
            hiz.prewarm(
                device,
                match index {
                    4 => Some(false),
                    5 => Some(true),
                    _ => None,
                },
            )
        }
    }

    pub(super) fn prewarm_shadow_cull(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        stage: ShadowCullStage,
    ) -> bool {
        if self.shadow_limits().is_none() {
            return true;
        }
        let compact = self.command_layout() == CommandLayout::RunCounts;
        let pipeline = self
            .shadow_pipeline
            .get_or_insert_with(|| ShadowCullPipeline::new(device, cache));
        if compact && stage == ShadowCullStage::Finalize {
            pipeline.run_pipeline(device);
        }
        pipeline.pipeline(device, stage).1
    }

    pub(super) fn supports_indirect(&self) -> bool {
        self.limits.is_some()
    }

    pub(super) fn set_pool_budget(&mut self, bytes: Option<u64>) {
        if let Some(limits) = self.limits {
            self.pool.set_budget(limits.pool, bytes);
        }
    }

    pub(super) fn cull_limits(&self) -> Option<CullLimits> {
        self.limits
            .filter(|_| self.config.mode != GpuDrivenMode::CpuDirect)
    }

    pub(super) fn shadow_command_bytes(&self) -> u64 {
        self.command_layout().stride()
    }

    pub(super) fn command_layout(&self) -> CommandLayout {
        CommandLayout::new(self.multi_draw, self.shared_first_instance)
    }

    pub(super) fn shadow_limits(&self) -> Option<CullLimits> {
        self.cull_limits().filter(|_| self.config.shadow_indirect)
    }

    pub(super) fn stage_retirements_retaining(
        &mut self,
        frames: &[&RenderFramePacket],
        complete: bool,
        mut retained_target: impl FnMut(RenderTarget) -> bool,
    ) {
        self.views.begin_retaining(
            ViewTarget::Output,
            frames,
            complete,
            |_| true,
            &mut retained_target,
        );
        self.shadow_views.begin_retaining(
            ViewTarget::Output,
            frames,
            complete,
            |_| true,
            retained_target,
        );
    }

    pub(super) fn finish_retirements(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
        self.shadow_views.finish_retirements(submitted);
    }

    pub(super) fn discard(&mut self, frame: &RenderFramePacket) {
        self.views.finish_target(ViewTarget::Output, frame, false);
        self.shadow_views
            .finish_target(ViewTarget::Output, frame, false);
        let stamp = frame.presentation_stamp();
        for view in frame.views() {
            if let Some(entry) = self.views.get_mut(&(frame.target().logical_id(), view.id)) {
                if entry
                    .recorded
                    .is_some_and(|(recorded, _)| recorded == stamp)
                {
                    entry.recorded = None;
                }
                if entry
                    .history
                    .pending
                    .is_some_and(|(pending, _)| pending == stamp)
                {
                    entry.history.pending = None;
                }
                entry.lod_history.discard(stamp);
            }
        }
    }

    pub(super) fn retire_target(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) -> bool {
        self.retire_targets(|candidate| candidate == target, stamp)
    }

    pub(super) fn retire_targets(
        &mut self,
        retired: impl Fn(RenderTarget) -> bool,
        stamp: Option<RenderPresentationStamp>,
    ) -> bool {
        let before = self.views.len();
        self.views.retain(|&(resident, _), view| {
            !retired(resident)
                || stamp.is_some_and(|stamp| {
                    view.published != Some(stamp)
                        || view.recorded.is_some_and(|(recorded, _)| recorded != stamp)
                })
        });
        self.shadow_views.retain(|&(resident, id), _| {
            !retired(resident) || self.views.contains_key(&(resident, id))
        });
        stamp.is_none() || self.views.len() != before
    }

    pub(super) fn clear_views(&mut self) {
        self.views.clear();
        self.shadow_views.clear();
    }

    pub(super) fn reset_history(&mut self, target: RenderTarget, id: RenderViewId) {
        if let Some(view) = self.views.get_mut(&(target, id)) {
            view.history = TemporalHistory::default();
            view.lod_history.reset();
        }
    }

    pub(super) fn begin_frame(&mut self) {
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
            view.lod_history.abort();
            if let Some(pyramid) = &mut view.pyramid {
                pyramid.prune_seeds();
            }
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.views.abort();
        self.shadow_views.abort();
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
            view.lod_history.abort();
        }
    }

    fn empty_stats(&self) -> GpuDrivenStats {
        GpuDrivenStats {
            requested_mode: self.config.mode,
            active_mode: active_mode(self.config.mode, self.limits),
            eligible_indirect_draws: 0,
            cpu_fallback_draws: 0,
            hiz_pass1_active: false,
            hiz_pass2_active: false,
            pool_pages: 0,
            pool_bytes: 0,
        }
    }

    /// Records per-view eligible indirect and CPU fallback draw counts for the pending frame.
    pub(super) fn record_view_counts(
        &mut self,
        frame: &RenderFramePacket,
        counts: impl Fn(RenderViewId) -> Option<(usize, usize)>,
    ) {
        let mut stats = self.empty_stats();
        for view in frame.views() {
            if let Some((eligible, direct)) = counts(view.id) {
                stats.eligible_indirect_draws = eligible;
                stats.cpu_fallback_draws = direct;
                let entry = self.views.prepare(
                    (frame.target().logical_id(), view.id),
                    frame.presentation_stamp(),
                    |_| true,
                    CullView::default,
                );
                entry.recorded = Some((frame.presentation_stamp(), stats));
            }
        }
    }

    pub(super) fn publish(
        &mut self,
        frame: &RenderFramePacket,
        pool: (usize, u64),
        submission: impl Fn(RenderViewId) -> super::MaterialSubmissionStats,
    ) {
        let target = frame.target().logical_id();
        let empty = self.empty_stats();
        let stamp = frame.presentation_stamp();
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            // Empty 3D views still publish zero draw counters for the submitted frame.
            let entry = self
                .views
                .prepare((target, view.id), stamp, |_| true, CullView::default);
            let mut stats = entry
                .recorded
                .take()
                .filter(|(recorded, _)| *recorded == stamp)
                .map_or(empty, |(_, stats)| stats);
            (stats.pool_pages, stats.pool_bytes) = pool;
            entry.published = Some(stamp);
            entry.stats = Some(stats);
            entry.submission = submission(view.id);
            entry.history.publish(stamp);
            entry.lod_history.publish(stamp);
        }
        if self.views.finish_target(ViewTarget::Output, frame, true) {
            // Single-target renders commit a new view set without a complete extraction.
            self.views.retain(|&(resident, id), _| {
                resident != target || frame.views().iter().any(|view| view.id == id)
            });
        }
        if self
            .shadow_views
            .finish_target(ViewTarget::Output, frame, true)
        {
            self.shadow_views.retain(|&(resident, id), _| {
                resident != target || frame.views().iter().any(|view| view.id == id)
            });
        }
    }

    pub(super) fn stats(&self, target: RenderTarget, view: RenderViewId) -> Option<GpuDrivenStats> {
        self.views.get(&(target, view))?.stats
    }

    pub(super) fn submission_stats(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<super::MaterialSubmissionStats> {
        let entry = self.views.get(&(target, view))?;
        entry.published.map(|_| entry.submission)
    }

    pub(super) fn published_stats(
        &self,
    ) -> impl Iterator<Item = ((RenderTarget, RenderViewId), GpuDrivenStats)> + '_ {
        self.views
            .iter()
            .filter_map(|(&key, view)| Some((key, view.stats?)))
    }

    /// Runs the first-pass main-view frustum and Hi-Z occlusion cull dispatch.
    pub(super) fn cull_main(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, multisampled): (&ExtractedView, bool),
        fallback_clip: impl FnOnce() -> Mat4,
        fallback_origin: impl FnOnce() -> Vec3,
        fill: impl FnOnce(
            &mut RenderPassContext<'_>,
            &mut CullScratch,
            &mut MeshPool,
            &mut Vec<MegaIndirectRun>,
        ) -> GpuResult,
    ) -> GpuResult {
        let layout = self.command_layout();
        let device = context.device;
        let (cull, hiz) = self.pipelines.get_or_insert_with(|| {
            let cache = context.pipeline_cache();
            (
                CullPipeline::new(device, cache),
                HizPipelines::new(device, cache),
            )
        });
        let key = HistoryKey {
            source: context.frame.source_generation(),
            camera: view.camera_entity,
            viewport: view.viewport,
            extent: context.target.extent,
            multisampled,
        };
        let stamp = context.frame.presentation_stamp();
        let extent = key.viewport.extent();
        let view_key = (context.frame.target().logical_id(), view.id);
        let recorded = self
            .views
            .recording(&view_key)
            .and_then(|entry| entry.recorded);
        let entry = self.views.prepare(
            view_key,
            stamp,
            |entry| entry.pyramid.as_ref().is_some_and(|p| p.extent == extent),
            || CullView {
                recorded,
                ..Default::default()
            },
        );
        let metadata = context.view_frame_context_3d(view.id).copied();
        let basis = context.frame.world_origin_offset();
        let clip = metadata.map_or_else(fallback_clip, |metadata| metadata.view_proj);
        if entry
            .pyramid
            .as_ref()
            .is_none_or(|pyramid| pyramid.extent != extent)
        {
            entry.history.previous = None;
            entry.lod_history.reset();
            entry.pyramid = Some(DepthPyramid::new(context, hiz, extent));
        }
        let reset_geometry = metadata.is_some_and(|metadata| metadata.temporal.reset_geometry);
        let previous_clip = if reset_geometry {
            None
        } else {
            entry.history.previous_clip(key, basis)
        };
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;
        let camera_origin = metadata.map_or_else(fallback_origin, |data| data.camera_position);
        fill(context, &mut self.scratch, &mut self.pool, &mut entry.runs)?;
        let instance_count = self.scratch.bounds.len() as u32;
        let slot_stride = self.scratch.slot_stride;
        let argument_count = self.scratch.argument_count();
        let layout_signature = self.scratch.layout_signature;
        let (buffers, history_reset) = CullBuffers::fit(
            &mut entry.buffers,
            context,
            instance_count,
            slot_stride,
            argument_count,
            layout,
        )?;
        let buffer_generation = buffers.lod_history_generation;
        if history_reset {
            // Reallocation replaces the GPU buffer with zero-initialized memory immediately,
            // so even if this frame aborts before submission the previous published history is gone.
            entry.lod_history.invalidate_buffer();
        }
        let lod_history_valid = !history_reset
            && !reset_geometry
            && previous_clip.is_some()
            && entry
                .lod_history
                .is_valid(key, layout_signature, buffer_generation);
        buffers.upload(
            context,
            &self.scratch,
            Params::new(
                key.viewport,
                clip,
                (previous_clip, lod_history_valid),
                (self.multi_draw, self.shared_first_instance),
                camera_origin,
                self.config.resolved_min_screen_pixels(),
                (instance_count, argument_count, slot_stride),
            ),
        );
        if layout == CommandLayout::RunCounts && !entry.runs.is_empty() {
            RunBuffer::upload(
                &mut buffers.runs,
                context,
                cull.run_pipeline(device),
                &buffers.params.buffer,
                &buffers.arguments,
                &entry.runs,
                &mut self.run_rows,
            );
        } else {
            buffers.runs = None;
        }
        buffers.bind(device, cull, &pyramid.view);
        context.record_scope("3d.cull.pass1", |context| {
            cull.dispatch(context, buffers, (instance_count, argument_count), false)
        })?;
        entry.instance_count = instance_count;
        entry.slot_stride = slot_stride;
        entry.argument_count = argument_count;
        entry.history.pending = Some((stamp, History { key, clip, basis }));
        entry.lod_history.pending = Some((stamp, key, layout_signature, buffer_generation));
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass1_active = previous_clip.is_some();
        }
        Ok(())
    }

    pub(super) fn record_hiz(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        (depth, residency): (RenderTargetView<'_>, Option<GpuAllocationId>),
        multisampled: bool,
    ) -> GpuResult {
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let (_, hiz) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        let pyramid = entry.pyramid.as_mut().ok_or(missing_cull_data())?;
        context.record_scope("3d.hiz.downsample", |context| {
            pyramid.record(
                context,
                hiz,
                (depth.view, residency),
                multisampled,
                &buffers.params.buffer,
            )
        });
        Ok(())
    }

    pub(super) fn recover(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult {
        let (cull, _) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        context.record_scope("3d.cull.recover", |context| {
            cull.dispatch(
                context,
                buffers,
                (entry.instance_count, entry.argument_count),
                true,
            )
        })?;
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass2_active = true;
        }
        Ok(())
    }

    pub(super) fn has_previous(&self, context: &RenderPassContext<'_>, id: RenderViewId) -> bool {
        self.recorded_view(context, id).is_ok_and(|entry| {
            entry
                .recorded
                .is_some_and(|(_, stats)| stats.hiz_pass1_active)
        })
    }

    fn recorded_view(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult<&CullView> {
        self.views
            .recording(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())
    }

    pub(super) fn cull_shadows(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        target: ShadowTarget,
        camera_origin: Vec3,
        lod_distance_scale: f32,
    ) -> GpuResult<ShadowIndirectView<'_>> {
        let layout = self.command_layout();
        let device = context.device;
        let pipeline = self
            .shadow_pipeline
            .get_or_insert_with(|| ShadowCullPipeline::new(device, context.pipeline_cache()));
        let stamp = context.frame.presentation_stamp();
        let view_key = (context.frame.target().logical_id(), id);
        let entry = self
            .shadow_views
            .prepare(view_key, stamp, |_| true, ShadowCullView::default);
        let slot = match target {
            ShadowTarget::Csm => &mut entry.csm,
            ShadowTarget::Atlas => &mut entry.atlas,
        };
        let buffers = ShadowCullBuffers::fit(slot, context, &self.shadow_scratch, layout)?;
        let command_count = self.shadow_scratch.templates.len() as u32;
        let layer_count = self.shadow_scratch.layers.len() as u32;
        let slots_per_layer = self.shadow_scratch.slots_per_layer;
        let params = ShadowCullParams {
            instance_count: self.shadow_scratch.bounds.len() as u32,
            command_count,
            layer_count,
            slots_per_layer,
            camera_origin: camera_origin.to_array(),
            lod_distance_scale,
            multi_draw: self.multi_draw.into(),
            shared_first_instance: self.shared_first_instance.into(),
            run_count: self.shadow_scratch.runs.len() as u32,
            padding: 0,
        };
        if layout == CommandLayout::RunCounts && params.run_count > 0 {
            RunBuffer::upload(
                &mut buffers.runs,
                context,
                pipeline.run_pipeline(device),
                &buffers.params.buffer,
                &buffers.arguments,
                &self.shadow_scratch.runs,
                &mut self.run_rows,
            );
        } else {
            buffers.runs = None;
        }
        buffers.upload(context, &self.shadow_scratch, params);
        buffers.bind(device, pipeline);
        pipeline.dispatch(context, buffers, params)?;
        Ok(ShadowIndirectView::new(
            buffers,
            params,
            &self.shadow_scratch,
            context.device.limits().max_bind_groups > 3,
        ))
    }

    pub(super) fn indirect(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult<IndirectView<'_>> {
        let entry = self.recorded_view(context, id)?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        Ok(IndirectView {
            args: &buffers.arguments,
            slots: &buffers.slots,
            arguments: entry.argument_count,
            slot_stride: entry.slot_stride,
            clear_custom_group: context.device.limits().max_bind_groups > 3,
            runs: &entry.runs,
            multi_draw: self.multi_draw,
            shared_first_instance: self.shared_first_instance,
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
pub(super) struct CullSlotBuffers<'a> {
    pub(super) args: &'a wgpu::Buffer,
    pub(super) flags: &'a wgpu::Buffer,
    pub(super) slots: &'a wgpu::Buffer,
    pub(super) lod_history: &'a wgpu::Buffer,
    pub(super) args_per_region: usize,
    pub(super) slot_stride: usize,
    pub(super) instance_count: usize,
}

#[cfg(test)]
impl GpuDriven {
    /// Returns the number of tracked `(target, view)` culling state entries.
    pub(super) fn view_count(&self) -> usize {
        self.views.len()
    }

    /// Returns true if culling state is currently tracked for `(target, id)`.
    pub(super) fn has_view(&self, target: RenderTarget, id: RenderViewId) -> bool {
        self.views.contains_key(&(target, id))
    }

    /// Returns `(args_buffer, flags_buffer, arguments_per_region, instance_count)` for a view.
    pub(super) fn cull_buffers(
        &self,
        target: RenderTarget,
        id: RenderViewId,
    ) -> Option<(&wgpu::Buffer, &wgpu::Buffer, usize, usize)> {
        let entry = self.views.get(&(target, id))?;
        let buffers = entry.buffers.as_ref()?;
        Some((
            &buffers.arguments,
            &buffers.flags,
            entry.argument_count as usize,
            entry.instance_count as usize,
        ))
    }

    /// Returns the main-view indirect culling buffers and region strides for GPU readback tests.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn cull_slot_buffers(
        &self,
        target: RenderTarget,
        id: RenderViewId,
    ) -> Option<CullSlotBuffers<'_>> {
        let entry = self.views.get(&(target, id))?;
        let buffers = entry.buffers.as_ref()?;
        Some(CullSlotBuffers {
            args: &buffers.arguments,
            flags: &buffers.flags,
            slots: &buffers.slots,
            lod_history: &buffers.lod_history,
            args_per_region: entry.argument_count as usize,
            slot_stride: entry.slot_stride as usize,
            instance_count: entry.instance_count as usize,
        })
    }

    /// Returns `(bounds_writes, templates_writes)` upload counts for a view's static cull buffers.
    pub(super) fn view_static_uploads(
        &self,
        target: RenderTarget,
        id: RenderViewId,
    ) -> Option<(usize, usize)> {
        let entry = self.views.get(&(target, id))?;
        Some(entry.buffers.as_ref()?.static_upload_counts())
    }

    /// Returns the number of Hi-Z seed bind groups created for a view's depth pyramid.
    pub(super) fn view_pyramid_seed_bind_groups(
        &self,
        target: RenderTarget,
        id: RenderViewId,
    ) -> Option<u64> {
        let entry = self.views.get(&(target, id))?;
        Some(entry.pyramid.as_ref()?.seed_bind_groups_created())
    }

    /// Returns `(has_csm_shadow_buffers, has_atlas_shadow_buffers)` for a view.
    pub(super) fn view_has_shadow_buffers(
        &self,
        target: RenderTarget,
        id: RenderViewId,
    ) -> (bool, bool) {
        self.shadow_views
            .get(&(target, id))
            .map_or((false, false), |entry| {
                (entry.csm.is_some(), entry.atlas.is_some())
            })
    }
}

/// Borrowed indirect draw buffers for one culled main view.
#[derive(Clone, Copy)]
pub(super) struct IndirectView<'a> {
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    arguments: u32,
    slot_stride: u32,
    pub(super) clear_custom_group: bool,
    pub(super) runs: &'a [MegaIndirectRun],
    multi_draw: bool,
    shared_first_instance: bool,
}

impl<'a> IndirectView<'a> {
    pub(super) fn draw_run(
        self,
        state: &mut super::draw::DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        index: usize,
        instances: u32,
        recovery: bool,
    ) -> usize {
        let region = u32::from(recovery);
        let run = &self.runs[index];
        let slot = region * self.slot_stride + run.slot_base;
        let base = region * self.arguments + run.command_range.start;
        draw_indirect(
            state,
            pass,
            self.args,
            (self.slots, self.shared_first_instance),
            slot..slot + instances,
            base..base + run.command_range.len() as u32,
            self.multi_draw.then_some((
                2 * self.arguments,
                region * self.runs.len() as u32 + index as u32,
            )),
        )
    }
}

// Main and shadow passes both place the native count array after all commands.
fn draw_indirect<'a>(
    state: &mut super::draw::DrawState<'a>,
    pass: &mut wgpu::RenderPass<'_>,
    args: &wgpu::Buffer,
    (slots, shared): (&'a wgpu::Buffer, bool),
    instances: std::ops::Range<u32>,
    commands: std::ops::Range<u32>,
    count_base: Option<(u32, u32)>,
) -> usize {
    let offset = |index: u32| u64::from(index) * INDIRECT_INSTANCE_STRIDE;
    debug_assert!(!instances.is_empty() && offset(instances.end) <= slots.size());
    if shared {
        state.bind_indirect_slots(pass, slots);
    } else {
        state.clear_indirect_slots(pass);
        state.stats.indirect_slot_binds += 1;
        pass.set_vertex_buffer(
            1,
            slots.slice(offset(instances.start)..offset(instances.end)),
        );
    }
    let stats = &mut state.stats;
    let draws = if let Some((total, run)) = count_base
        && (shared || commands.len() > 1)
    {
        let (start, count) = if shared {
            (total + commands.start, 2 * total + run)
        } else {
            (commands.start, total + commands.start)
        };
        stats.native_mdi_calls += 1;
        pass.multi_draw_indexed_indirect_count(
            args,
            u64::from(start) * ARG_STRIDE,
            args,
            u64::from(count) * ARG_STRIDE,
            commands.len() as u32,
        );
        1
    } else {
        // Metal currently takes this fallback loop because `wgpu-hal` Metal leaves
        // `draw_indexed_indirect_count` unimplemented (`//TODO` through `wgpu` v31.0.1 / trunk);
        // once upstream exposes `MULTI_DRAW_INDIRECT_COUNT` via Metal ICBs, `count_base` activates automatically.
        stats.indirect_draw_calls += commands.len();
        for argument in commands.clone() {
            pass.draw_indexed_indirect(args, u64::from(argument) * ARG_STRIDE);
        }
        commands.len()
    };
    if !shared {
        pass.set_vertex_buffer(1, None);
    }
    draws
}

/// Returns the typed error used when GPU-driven culling state is missing for a view.
pub(super) fn missing_cull_data() -> WgpuRenderError {
    WgpuRenderError::InvalidTarget("missing 3D culling data")
}

pub(super) fn instance_bounds(
    draw: &Draw,
    draw_slot: u32,
    lod_group_plus_one: u32,
) -> Option<InstanceBounds> {
    Some(InstanceBounds::from_aabb(
        draw.bounds?,
        draw_slot,
        lod_group_plus_one,
    ))
}

pub(super) fn standalone_indirect(scene: &Scene, draw: &Draw) -> bool {
    draw.mesh.0.aux().is_some()
        || scene
            .instances
            .materials
            .get(draw.material)
            .custom
            .is_some()
        || draw
            .multi
            .is_some_and(|m| m.lod_arguments != 0 || m.skinned)
}

pub(super) fn record_counts(
    driven: &mut GpuDriven,
    frame: &RenderFramePacket,
    draws: &ViewDraws,
    scene: &Scene,
) {
    driven.record_view_counts(frame, |view_id| {
        let batches = draws.view(view_id).ok()?;
        let eligible = batches.indirect_arguments as usize
            + batches
                .opaque()
                .iter()
                .filter(|batch| batch.indirect.is_some())
                .filter_map(|batch| {
                    scene.instances.draws[batch.draw]
                        .multi
                        .map(|m| m.lod_arguments)
                })
                .sum::<usize>();
        Some((eligible, batches.direct_draws(scene)))
    });
}

pub(super) fn cull_main(
    driven: &mut GpuDriven,
    context: &mut RenderPassContext<'_>,
    (view, samples): (&ExtractedView, MsaaSamples),
    (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
    vertices: &mut Vec<Vertex>,
) -> GpuResult {
    let shared = driven.shared_first_instance;
    driven.cull_main(
        context,
        (view, samples == MsaaSamples::X4),
        || batches.camera.mapping.world_to_clip_matrix(),
        || batches.camera.relative_origin(None),
        |context, scratch, pool, runs| {
            fill_views(
                scratch,
                context,
                (batches, scene, slots),
                (pool, vertices),
                runs,
                shared,
            )
        },
    )
}

pub(super) fn append_bounds(
    bounds: &mut Vec<InstanceBounds>,
    scene: &Scene,
    instances: &[u32],
    lod_group_plus_one: u32,
    screen_outline_view: Option<(Mat4, Vec3)>,
) -> GpuResult {
    let mut remaining = instances;
    while let Some((&slot, tail)) = remaining.split_first() {
        let screen_outline = screen_outline_view.filter(|_| {
            scene.instances.draws[slot as usize]
                .route
                .screen_outline_width
                > 0.0
        });
        if screen_outline.is_none()
            && let Some(run) = scene.instances.dense_run(slot, remaining)
        {
            if lod_group_plus_one == 0 {
                bounds.extend_from_slice(run);
            } else {
                bounds.extend(run.iter().map(|row| row.with_lod_group(lod_group_plus_one)));
            }
            remaining = &remaining[run.len()..];
        } else {
            let draw = &scene.instances.draws[slot as usize];
            let aabb = if let Some((clip, forward)) = screen_outline {
                draw.effective_bounds(clip, forward)
            } else {
                draw.bounds
            }
            .ok_or(missing_cull_data())?;
            bounds.push(InstanceBounds::from_aabb(aabb, slot, lod_group_plus_one));
            remaining = tail;
        }
    }
    Ok(())
}

fn fill_views(
    scratch: &mut CullScratch,
    context: &mut RenderPassContext<'_>,
    (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
    (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
    runs: &mut Vec<MegaIndirectRun>,
    shared: bool,
) -> GpuResult {
    runs.clear();
    let mut previous = None;
    let batches_iter = || {
        batches
            .opaque()
            .iter()
            .filter_map(|batch| batch.indirect.map(|id| (batch, id)))
    };
    scratch.bounds.clear();
    scratch.clear_templates();
    let mut next_slot: u32 = batches_iter()
        .map(|(batch, _)| batch.instances.len() as u32)
        .sum();
    scratch
        .bounds
        .try_reserve(next_slot as usize)
        .map_err(|_| WgpuRenderError::Capacity("3D culling bounds"))?;
    scratch.reserve_templates(batches.indirect_arguments as usize)?;
    let mut layout_hasher = DefaultHasher::new();
    let mut next_arg = batches.indirect_arguments;
    for (index, (batch, id)) in batches_iter().enumerate() {
        let draw = &scene.instances.draws[batch.draw];
        let pooled = if standalone_indirect(scene, draw) {
            None
        } else {
            Some(
                pool.upload(context, &draw.mesh, vertices)?
                    .ok_or(missing_cull_data())?,
            )
        };
        // Custom layouts, auxiliary streams and distance LODs are standalone.
        let key = pooled
            .as_ref()
            .filter(|_| {
                shared
                    && !draw.multi.is_some_and(|m| {
                        m.lod_count > 0 || scene.instances.shadow_proxy(draw.entity).is_some()
                    })
            })
            .map(|mesh| {
                let material = scene.instances.materials.get(draw.material);
                (
                    mesh.page_id(),
                    batch.layer,
                    super::pipeline::MeshPipeline::for_draw(draw, material.alpha),
                    material.uses_tier2,
                    material.binding_key(draw.material, scene.bindless.contains(draw.material)),
                    draw.route.scene_color,
                )
            });
        let merge = key.is_some() && key == previous;
        previous = key;
        let instances = batch.slots(slots);
        let mut lod_meshes = [None, None];
        let mut transitions = [[f32::INFINITY, 0.0]; 2];
        let mut lod_count = 1u32;
        for (i, level) in draw
            .multi
            .into_iter()
            .flat_map(|_| scene.instances.multi_lods(draw.entity))
            .take(2)
            .enumerate()
        {
            lod_meshes[i] = Some(&level.mesh);
            transitions[i] = level.transition;
            lod_count = (i + 2) as u32;
        }
        let (lod_hysteresis, lod_transition_width, lod_layout_generation) =
            draw.multi.map_or((0.0, 0.0, 0), |_| {
                scene.instances.multi_lod_params(draw.entity)
            });
        let bounds_base = id.instance_base;
        let lod_group_plus_one = if lod_count > 1 { id.argument + 1 } else { 0 };
        // Hash only batches that actually consume `lod_history` so unrelated non-LOD
        // hosts moving or updating skinned palettes never reset stationary LOD hysteresis.
        if lod_count > 1 && (lod_hysteresis > 0.0 || lod_transition_width > 0.0) {
            (
                draw.entity,
                bounds_base,
                instances.len(),
                lod_count,
                draw.multi.map(|m| m.history),
                lod_layout_generation,
                lod_hysteresis.to_bits(),
                lod_transition_width.to_bits(),
                transitions.map(|t| t.map(f32::to_bits)),
            )
                .hash(&mut layout_hasher);
            if let Some(&first_slot) = instances.first() {
                let sequential_ordinals = scene
                    .instances
                    .dense_run(first_slot, instances)
                    .is_some_and(|run| run.len() == instances.len())
                    || instances.iter().enumerate().all(|(ordinal, &slot)| {
                        scene.instances.draws[slot as usize].instance_ordinal() == Some(ordinal)
                    });
                if sequential_ordinals {
                    true.hash(&mut layout_hasher);
                } else {
                    false.hash(&mut layout_hasher);
                    for &slot in instances {
                        scene.instances.draws[slot as usize]
                            .instance_ordinal()
                            .hash(&mut layout_hasher);
                    }
                }
            }
        }
        debug_assert_eq!(scratch.bounds.len(), bounds_base as usize);
        let screen_outline_view = (draw.route.screen_outline_width > 0.0).then(|| {
            (
                batches.camera.mapping.world_to_clip_matrix(),
                batches.camera.forward,
            )
        });
        append_bounds(
            &mut scratch.bounds,
            scene,
            instances,
            lod_group_plus_one,
            screen_outline_view,
        )?;
        let lod_iter = std::iter::once((0u32, &draw.mesh)).chain(
            lod_meshes
                .into_iter()
                .enumerate()
                .filter_map(|(i, mesh)| Some(((i + 1) as u32, mesh?))),
        );
        for (lod, mesh) in lod_iter {
            let submeshes = index_ranges(&mesh.0).count() as u32;
            let current = if lod == 0 {
                id
            } else {
                let current = IndirectBatch {
                    argument: next_arg,
                    instance_base: next_slot,
                };
                next_arg += submeshes;
                next_slot += instances.len() as u32;
                current
            };
            MegaIndirectRun::append(
                runs,
                index,
                lod as usize,
                current.argument..current.argument + submeshes,
                current.instance_base,
                merge && lod == 0,
            );
            if pooled.is_none() {
                context.mesh_buffers(&mesh.0)?;
            }
            let offsets = pooled
                .as_ref()
                .map_or((0, 0), |mesh| (mesh.first_index(), mesh.base_vertex()));
            scratch.write_commands(
                &mesh.0,
                current,
                bounds_base,
                batch.instances.clone(),
                offsets,
                LodTemplateConfig {
                    level: lod,
                    count: lod_count,
                    transitions,
                    hysteresis: lod_hysteresis,
                    transition_width: lod_transition_width,
                },
            );
        }
    }
    scratch.slot_stride = next_slot;
    scratch.layout_signature = layout_hasher.finish();
    Ok(())
}
