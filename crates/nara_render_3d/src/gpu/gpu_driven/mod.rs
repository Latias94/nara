//! GPU-driven 3D Hi-Z culling, LOD bucketing, and indirect shadow culling.

use crate::gpu::GpuResult;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    mem::size_of,
};

use nara_core::{Mat4, Vec3};
use nara_ecs::Entity;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewportRect,
    gpu::{
        DepthPyramid, GpuAllocationId, GpuContext, GpuEpoch, RenderPassContext, RenderTargetView,
        ViewResourceMap, ViewTarget, WgpuRenderError,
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
mod gpu_native;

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
        let device = context.device;
        let mut pass = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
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
            runs.dispatch(&mut pass, self.run_pipeline(device), recover, layers, limit);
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
#[cfg(all(test, not(target_family = "wasm")))]
pub(super) use tests::noop_gpu;

/// Byte stride of one packed indirect instance entry (`[draw_slot, view_instance, lod_fade_bits, surface_index_override]`).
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct IndirectBatch {
    pub(super) argument: u32,
    pub(super) instance_base: u32,
}

use super::binding_budget::compute;
use nara_render_core::gpu::PipelineRequirements;

pub(super) fn driven(index: usize) -> PipelineRequirements {
    use crate::shader::builtin::culling::*;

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
    hiz::requirements(index)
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

mod history;
mod hiz;
use history::*;
pub(super) use hiz::hiz_storage;

#[derive(Default)]
struct ShadowCullView {
    csm_stamp: Option<RenderPresentationStamp>,
    csm_roster: super::shadow_pass::ShadowRosterCache,
    atlas_roster: super::shadow_pass::ShadowRosterCache,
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
    pyramid: Option<hiz::RegionPyramid>,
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
    pipelines: Option<(CullPipeline, hiz::RegionPipelines)>,
    shadow_pipeline: Option<ShadowCullPipeline>,
    scratch: CullScratch,
    run_rows: Vec<[u32; 2]>,
    pub(super) pool: MeshPool,
}

impl GpuDriven {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn enable_noop_culling(&mut self, gpu: &GpuContext) {
        assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Noop);
        self.prepare_device(gpu);
        self.limits = CullLimits::new(
            &gpu.device().limits(),
            gpu.adapter().get_downlevel_capabilities().flags,
            nara_render_core::gpu::DepthPyramid::USAGE,
            self.command_layout(),
        );
    }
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
                hiz::RegionPipelines::new(device, cache),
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

    pub(super) fn shadow_roster(
        &mut self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
        target: ShadowTarget,
    ) -> &mut super::shadow_pass::ShadowRosterCache {
        let entry = self.shadow_views.prepare(
            (context.frame.target().logical_id(), id),
            context.frame.presentation_stamp(),
            |_| true,
            ShadowCullView::default,
        );
        match target {
            ShadowTarget::Csm => &mut entry.csm_roster,
            ShadowTarget::Atlas => &mut entry.atlas_roster,
        }
    }

    pub(super) fn cull_shadows<'a>(
        &'a mut self,
        scratch: &'a ShadowCullScratch,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        target: ShadowTarget,
        camera_origin: Vec3,
        lod_distance_scale: f32,
    ) -> GpuResult<ShadowIndirectView<'a>> {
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
        let buffers = ShadowCullBuffers::fit(slot, context, scratch, layout)?;
        let command_count = scratch.templates.len() as u32;
        let layer_count = scratch.layers.len() as u32;
        let slots_per_layer = scratch.slots_per_layer;
        let params = ShadowCullParams {
            instance_count: scratch.bounds.len() as u32,
            command_count,
            layer_count,
            slots_per_layer,
            camera_origin: camera_origin.to_array(),
            lod_distance_scale,
            multi_draw: self.multi_draw.into(),
            shared_first_instance: self.shared_first_instance.into(),
            run_count: scratch.runs.len() as u32,
            padding: 0,
        };
        if layout == CommandLayout::RunCounts && params.run_count > 0 {
            RunBuffer::upload(
                &mut buffers.runs,
                context,
                pipeline.run_pipeline(device),
                &buffers.params.buffer,
                &buffers.arguments,
                &scratch.runs,
                &mut self.run_rows,
            );
        } else {
            buffers.runs = None;
        }
        buffers.upload(context, scratch, params);
        buffers.bind(device, pipeline);
        pipeline.dispatch(context, buffers, params)?;
        if matches!(target, ShadowTarget::Csm) {
            entry.csm_stamp = Some(stamp);
        }
        Ok(ShadowIndirectView::new(
            buffers,
            params,
            scratch,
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

    #[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
    pub(super) fn csm_roster(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> (&ShadowCullScratch, Option<u64>) {
        let entry = &self.shadow_views[&(target, view)];
        (
            &entry.csm_roster.scratch,
            entry
                .csm
                .as_ref()
                .and_then(ShadowCullBuffers::first_tail_write),
        )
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

#[cfg(not(target_family = "wasm"))]
impl super::Gpu3dPass {
    /// Blocking diagnostic for GPU tests and opt-in render statistics. Returns the
    /// number of surviving instances per source cascade, counting each submesh set once.
    /// Call only after submission and before recording another frame for this view.
    pub fn readback_shadow_cull_survival(
        &self,
        gpu: &GpuContext,
        target: RenderTarget,
        view: RenderViewId,
    ) -> GpuResult<[u32; 3]> {
        if self.driven.epoch != Some(gpu.epoch()) {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let mut counts = [0u32; 3];
        let Some(entry) = self.driven.shadow_views.get(&(target, view)) else {
            return Ok(counts);
        };
        let published = self
            .driven
            .views
            .get(&(target, view))
            .and_then(|v| v.published);
        if published.is_none() || published != entry.csm_stamp {
            return Ok(counts);
        }
        let scratch = &entry.csm_roster.scratch;
        if scratch.is_empty() {
            return Ok(counts);
        }
        let buffers = entry.csm.as_ref().ok_or(missing_cull_data())?;
        // Compaction leaves the original indexed arguments at the front of the buffer.
        let size = (scratch.layers.len() * scratch.templates.len()) as u64 * ARG_STRIDE;
        let staging = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_csm_survival"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.create_command_encoder("nara_3d_csm_survival");
        encoder.copy_buffer_to_buffer(&buffers.arguments, 0, &staging, 0, size);
        gpu.submit([encoder.finish()], &[])?;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        staging
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = send.send(result);
            });
        nara_render_core::gpu::poll_gpu(gpu, None, std::time::Duration::from_secs(30))?;
        receive
            .try_recv()
            .map_err(|e| WgpuRenderError::Device(e.to_string()))?
            .map_err(|e| WgpuRenderError::Device(e.to_string()))?;
        {
            let mapped = staging
                .slice(..)
                .get_mapped_range()
                .map_err(|e| WgpuRenderError::Device(e.to_string()))?;
            let mut args = mapped.as_chunks::<{ ARG_STRIDE as usize }>().0.iter();
            for layer in &scratch.layers {
                for (template, arg) in scratch.templates.iter().zip(&mut args) {
                    if template.submesh_count != 0 {
                        counts[layer.source_layer as usize] +=
                            u32::from_le_bytes(arg[4..8].try_into().unwrap());
                    }
                }
            }
        }
        staging.unmap();
        Ok(counts)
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
    (view, samples, jitter): (&ExtractedView, MsaaSamples, crate::ViewJitter3d),
    (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
    vertices: &mut Vec<Vertex>,
) -> GpuResult {
    let shared = driven.shared_first_instance;
    driven.cull_main(
        context,
        (
            view,
            samples == MsaaSamples::X4,
            scene
                .views
                .get(&view.id)
                .is_some_and(|s| s.camera_origin_exempt),
        ),
        jitter.raster_clip(batches.cull.clip),
        batches.cull.origin,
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
    screen_outline_view: Option<(&super::batch::RelativeViewCull, Vec3)>,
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
            let aabb = if let Some((cull, forward)) = screen_outline {
                draw.world_bounds(cull, forward)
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
                        m.lod_count > 0
                            || m.max_distance > 0.
                            || scene.instances.shadow_proxy(draw.entity).is_some()
                    })
            })
            .map(|mesh| {
                let material = scene.instances.materials.get(draw.material);
                let bloom_exempt = scene.instances.materials.has_bloom_exempt()
                    && batch.has_visible_bloom_exempt(
                        scene,
                        &batches.cull,
                        batches.camera.forward,
                        slots,
                    );
                (
                    mesh.page_id(),
                    batch.layer,
                    super::pipeline::MeshPipeline::for_draw(draw, material.alpha),
                    material.uses_tier2,
                    material.binding_key(draw.material, scene.bindless.contains(draw.material)),
                    draw.route.scene_color,
                    bloom_exempt,
                )
            });
        let merge = key.is_some() && key == previous;
        previous = key;
        let instances = batch.slots(slots);
        let mut lod_meshes = [None, None, None];
        let mut surfaces = [0u32; 4];
        let mut transitions = [[f32::INFINITY, 0.0]; 3];
        let mut lod_count = 1u32;
        for (i, level) in draw
            .multi
            .into_iter()
            .flat_map(|_| scene.instances.multi_lods(draw.entity))
            .enumerate()
        {
            lod_meshes[i] = Some(&level.mesh);
            transitions[i] = level.transition;
            surfaces[i + 1] = level.surface_override();
            lod_count = (i + 2) as u32;
        }
        let (lod_hysteresis, lod_transition_width, lod_layout_generation) =
            draw.multi.map_or((0.0, 0.0, 0), |_| {
                scene.instances.multi_lod_params(draw.entity)
            });
        let bounds_base = id.instance_base;
        let max_distance = batches.max_distance(draw);
        lod_count = lod_count.min(1 + batches.lod_limit(draw) as u32);
        let uses_distance = lod_count > 1 || max_distance > 0.;
        let lod_group_plus_one = if uses_distance { id.argument + 1 } else { 0 };
        // Hash only batches that actually consume `lod_history` so unrelated non-LOD
        // hosts moving or updating skinned palettes never reset stationary LOD hysteresis.
        if uses_distance && (lod_hysteresis > 0.0 || lod_transition_width > 0.0) {
            (
                draw.entity,
                bounds_base,
                instances.len(),
                lod_count,
                draw.multi.map(|m| m.history),
                lod_layout_generation,
                max_distance.to_bits(),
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
        let screen_outline_view = (draw.route.screen_outline_width > 0.0)
            .then_some((&batches.cull, batches.camera.forward));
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
                    max_distance,
                    surface_index_override: surfaces[lod as usize],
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
