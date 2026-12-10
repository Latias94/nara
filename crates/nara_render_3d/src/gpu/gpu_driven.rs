use std::{collections::HashMap, mem::size_of, sync::Weak};

use nara_core::{Mat4, Vec4};
use nara_ecs::{Entity, Resource};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewportRect,
    gpu::{GpuContext, GpuEpoch, RenderPassContext, RenderTargetView, WgpuRenderError},
};

use crate::MsaaSamples;

use super::{
    batch::{IndirectBatch, ViewBatches, ViewDraws},
    mesh::Vertex,
    mesh_pool::{MeshPool, PageCapacity},
    scene::Scene,
};

mod cull;
mod hiz;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/gpu_driven/render_tests.rs"]
mod render_tests;
#[cfg(test)]
#[path = "../../tests/unit/gpu/gpu_driven/tests.rs"]
mod tests;

use cull::{
    ARG_STRIDE, COMMAND_BYTES, CullBuffers, CullPipeline, CullScratch, INSTANCE_STRIDE, Params,
    WORKGROUP_SIZE,
};
use hiz::{HizPipelines, Pyramid};

/// Selects how the main 3D raster submits static opaque and masked geometry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GpuDrivenMode {
    /// Use indirect draws on devices with the required WebGPU capabilities.
    #[default]
    Auto,
    /// Request indirect draws, falling back to direct draws on an incapable device.
    Indirect,
    /// Use CPU frustum culling and direct draws for all instances.
    CpuDirect,
}

/// World resource read at the start of each render submission.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GpuDrivenConfig {
    pub mode: GpuDrivenMode,
}

impl GpuDrivenConfig {
    #[must_use]
    pub const fn new(mode: GpuDrivenMode) -> Self {
        Self { mode }
    }
}

/// Counters from the most recent submission of one 3D view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuDrivenStats {
    pub requested_mode: GpuDrivenMode,
    /// The resolved device mode, which can still submit individual draws directly.
    pub active_mode: GpuDrivenMode,
    /// Main color draw commands eligible for GPU culling, including zero-count commands.
    pub eligible_indirect_draws: usize,
    /// Main color draw commands submitted directly, after CPU frustum culling and batching.
    pub cpu_fallback_draws: usize,
    /// Previous Hi-Z was available for temporal occlusion testing.
    pub hiz_pass1_active: bool,
    /// Current Hi-Z was used for disocclusion recovery.
    pub hiz_pass2_active: bool,
    /// Device-wide geometry pool residency at the time of submission.
    pub pool_pages: usize,
    pub pool_bytes: u64,
}

#[derive(Clone, Copy)]
pub(super) struct CullLimits {
    pub(super) pool: PageCapacity,
    pub(super) arguments: usize,
    pub(super) instances: usize,
}

const HIZ_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::STORAGE_BINDING
    .union(wgpu::TextureUsages::TEXTURE_BINDING)
    .union(wgpu::TextureUsages::COPY_SRC)
    .union(wgpu::TextureUsages::COPY_DST);

impl CullLimits {
    fn new(
        limits: &wgpu::Limits,
        flags: wgpu::DownlevelFlags,
        format: wgpu::TextureUsages,
    ) -> Option<Self> {
        let required = wgpu::DownlevelFlags::COMPUTE_SHADERS
            | wgpu::DownlevelFlags::INDIRECT_EXECUTION
            | wgpu::DownlevelFlags::BASE_VERTEX
            | wgpu::DownlevelFlags::VERTEX_STORAGE;
        let storage = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        let workgroups = u64::from(limits.max_compute_workgroups_per_dimension).pow(2);
        let arguments = (storage / COMMAND_BYTES)
            .min(workgroups)
            .min(u64::from(u32::MAX / 4)) as usize;
        let instances = (storage / INSTANCE_STRIDE)
            .min(workgroups.saturating_mul(u64::from(WORKGROUP_SIZE)))
            .min(u64::from(u32::MAX / 2)) as usize;
        (flags.contains(required)
            && format.contains(HIZ_USAGE)
            && arguments > 0
            && instances > 0
            && limits.max_uniform_buffer_binding_size >= size_of::<Params>() as u64
            && limits.max_buffer_size >= size_of::<Params>() as u64
            && limits.max_bindings_per_bind_group >= 7
            && limits.max_sampled_textures_per_shader_stage >= 1
            && limits.max_storage_buffers_per_shader_stage >= 5
            && limits.max_storage_textures_per_shader_stage >= 1
            && limits.max_bind_groups_plus_vertex_buffers >= 5
            && limits.max_bind_groups >= 3
            && limits.max_vertex_buffers >= 2
            && limits.max_vertex_attributes >= 9
            && limits.max_compute_workgroups_per_dimension
                >= limits.max_texture_dimension_2d.div_ceil(8)
            && limits.max_compute_workgroup_storage_size >= 528
            && limits.max_compute_invocations_per_workgroup >= 64
            && limits.max_compute_workgroup_size_x >= 64
            && limits.max_compute_workgroup_size_y >= 8)
            .then(|| Self {
                pool: PageCapacity::new(limits),
                arguments,
                instances,
            })
    }
}

fn active_mode(mode: GpuDrivenMode, limits: Option<CullLimits>) -> GpuDrivenMode {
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
    samples: MsaaSamples,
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
struct CullView {
    published: Option<RenderPresentationStamp>,
    stats: Option<GpuDrivenStats>,
    recorded: Option<(RenderPresentationStamp, GpuDrivenStats)>,
    history: TemporalHistory,
    pyramid: Option<Pyramid>,
    buffers: Option<CullBuffers>,
    instance_count: u32,
    argument_count: u32,
}

#[derive(Default)]
pub(super) struct GpuDriven {
    epoch: Option<GpuEpoch>,
    limits: Option<CullLimits>,
    pub(super) requested: GpuDrivenMode,
    views: HashMap<ViewKey, CullView>,
    retired: Vec<ViewKey>,
    pipelines: Option<(CullPipeline, HizPipelines)>,
    scratch: CullScratch,
    pub(super) pool: MeshPool,
}

impl GpuDriven {
    pub(super) fn prepare_device(&mut self, gpu: &GpuContext) {
        if self.epoch != Some(gpu.epoch()) {
            *self = Self {
                epoch: Some(gpu.epoch()),
                limits: CullLimits::new(
                    &gpu.device().limits(),
                    gpu.adapter().get_downlevel_capabilities().flags,
                    gpu.adapter()
                        .get_texture_format_features(wgpu::TextureFormat::R32Float)
                        .allowed_usages,
                ),
                ..Self::default()
            };
        }
    }

    pub(super) fn supports_indirect(&self) -> bool {
        self.limits.is_some()
    }

    pub(super) fn cull_limits(&self) -> Option<CullLimits> {
        self.limits
            .filter(|_| self.requested != GpuDrivenMode::CpuDirect)
    }

    pub(super) fn stage_retirements(&mut self, frames: &[&RenderFramePacket], complete: bool) {
        self.retired.clear();
        if complete {
            self.retired
                .extend(self.views.keys().copied().filter(|&(target, id)| {
                    !frames.iter().any(|frame| {
                        frame.target().logical_id() == target
                            && frame.views().iter().any(|view| view.id == id)
                    })
                }));
        }
    }

    pub(super) fn finish_retirements(&mut self, submitted: bool) {
        if submitted {
            for key in &self.retired {
                self.views.remove(key);
            }
        }
        self.retired.clear();
    }

    pub(super) fn retire_target(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) -> bool {
        let before = self.views.len();
        self.views.retain(|&(resident, _), view| {
            resident != target
                || stamp.is_some_and(|stamp| {
                    view.published != Some(stamp)
                        || view.recorded.is_some_and(|(recorded, _)| recorded != stamp)
                })
        });
        stamp.is_none() || self.views.len() != before
    }

    pub(super) fn clear_views(&mut self) {
        self.views.clear();
    }

    pub(super) fn reset_history(&mut self, target: RenderTarget, id: RenderViewId) {
        if let Some(view) = self.views.get_mut(&(target, id)) {
            view.history = TemporalHistory::default();
        }
    }

    pub(super) fn begin_frame(&mut self) {
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
            if let Some(pyramid) = &mut view.pyramid {
                pyramid.prune_seeds();
            }
        }
    }

    pub(super) fn abort_frame(&mut self) {
        for view in self.views.values_mut() {
            view.recorded = None;
            if view.history.pending.take().is_some() {
                view.history.previous = None;
            }
        }
    }

    fn empty_stats(&self) -> GpuDrivenStats {
        GpuDrivenStats {
            requested_mode: self.requested,
            active_mode: active_mode(self.requested, self.limits),
            eligible_indirect_draws: 0,
            cpu_fallback_draws: 0,
            hiz_pass1_active: false,
            hiz_pass2_active: false,
            pool_pages: 0,
            pool_bytes: 0,
        }
    }

    pub(super) fn record_counts(
        &mut self,
        frame: &RenderFramePacket,
        draws: &ViewDraws,
        scene: &Scene,
    ) {
        let mut stats = self.empty_stats();
        for view in frame.views() {
            if let Ok(batches) = draws.view(view.id) {
                stats.eligible_indirect_draws = batches.indirect_arguments as usize;
                stats.cpu_fallback_draws = batches.direct_draws(scene);
                let entry = self
                    .views
                    .entry((frame.target().logical_id(), view.id))
                    .or_default();
                entry.recorded = Some((frame.presentation_stamp(), stats));
            }
        }
    }

    pub(super) fn publish(&mut self, frame: &RenderFramePacket, pool: (usize, u64)) {
        let target = frame.target().logical_id();
        self.views.retain(|&(resident, id), _| {
            resident != target || frame.views().iter().any(|view| view.id == id)
        });
        let empty = self.empty_stats();
        let stamp = frame.presentation_stamp();
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let entry = self.views.entry((target, view.id)).or_default();
            let mut stats = entry
                .recorded
                .take()
                .filter(|(recorded, _)| *recorded == stamp)
                .map_or(empty, |(_, stats)| stats);
            (stats.pool_pages, stats.pool_bytes) = pool;
            entry.published = Some(stamp);
            entry.stats = Some(stats);
            entry.history.publish(stamp);
        }
    }

    pub(super) fn stats(&self, target: RenderTarget, view: RenderViewId) -> Option<GpuDrivenStats> {
        self.views.get(&(target, view))?.stats
    }

    pub(super) fn cull_main(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, samples): (&ExtractedView, MsaaSamples),
        (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
        vertices: &mut Vec<Vertex>,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        let (cull, hiz) = self
            .pipelines
            .get_or_insert_with(|| (CullPipeline::new(device), HizPipelines::new(device)));
        let key = HistoryKey {
            source: context.frame.source_generation(),
            camera: view.camera_entity,
            viewport: view.viewport,
            extent: context.target.extent,
            samples,
        };
        let stamp = context.frame.presentation_stamp();
        let entry = self
            .views
            .entry((context.frame.target().logical_id(), view.id))
            .or_default();
        let extent = key.viewport.extent();
        let metadata = context.view_3d_metadata(view.id).copied();
        let basis = context.frame.world_origin_offset();
        let clip = metadata.map_or_else(
            || batches.camera.mapping.world_to_clip_matrix(),
            |metadata| metadata.view_proj,
        );
        if entry
            .pyramid
            .as_ref()
            .is_none_or(|pyramid| pyramid.extent != extent)
        {
            entry.history.previous = None;
            entry.pyramid = Some(Pyramid::new(context, hiz, extent));
        }
        let previous_clip = metadata
            .filter(|metadata| metadata.temporal.history_reset)
            .map_or_else(|| entry.history.previous_clip(key, basis), |_| None);
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;
        self.scratch
            .fill(context, (batches, scene, slots), (&mut self.pool, vertices))?;
        let instance_count = self.scratch.bounds.len() as u32;
        let argument_count = batches.indirect_arguments;
        let buffers =
            CullBuffers::fit(&mut entry.buffers, context, instance_count, argument_count)?;
        buffers.upload(
            context,
            &self.scratch,
            Params::new(
                key.viewport,
                clip,
                previous_clip,
                instance_count,
                argument_count,
            ),
        );
        buffers.bind(device, cull, &pyramid.view);
        cull.dispatch(context, buffers, (instance_count, argument_count), false)?;
        entry.instance_count = instance_count;
        entry.argument_count = argument_count;
        entry.history.pending = Some((stamp, History { key, clip, basis }));
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass1_active = previous_clip.is_some();
        }
        Ok(())
    }

    pub(super) fn record_hiz(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        (depth, residency): (RenderTargetView<'_>, Option<Weak<()>>),
        samples: MsaaSamples,
    ) -> Result<(), WgpuRenderError> {
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let (_, hiz) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        let pyramid = entry.pyramid.as_mut().ok_or(missing_cull_data())?;
        pyramid.record(
            context,
            hiz,
            (depth.view, residency),
            samples,
            &buffers.params,
        );
        Ok(())
    }

    pub(super) fn recover(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
    ) -> Result<(), WgpuRenderError> {
        let (cull, _) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        cull.dispatch(
            context,
            buffers,
            (entry.instance_count, entry.argument_count),
            true,
        )?;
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
    ) -> Result<&CullView, WgpuRenderError> {
        self.views
            .get(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())
    }

    pub(super) fn indirect(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> Result<IndirectView<'_>, WgpuRenderError> {
        let entry = self.recorded_view(context, id)?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        Ok(IndirectView {
            args: &buffers.arguments,
            slots: &buffers.slots,
            arguments: entry.argument_count,
            instances: entry.instance_count,
            clear_custom_group: context.device.limits().max_bind_groups > 3,
            clear_instance_stream: context.device.limits().max_bind_groups_plus_vertex_buffers == 5,
            multi_draw: context
                .device
                .features()
                .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT),
        })
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn test_buffers(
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
}

#[derive(Clone, Copy)]
pub(super) struct IndirectView<'a> {
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    arguments: u32,
    instances: u32,
    pub(super) clear_custom_group: bool,
    clear_instance_stream: bool,
    multi_draw: bool,
}

impl IndirectView<'_> {
    pub(super) fn draw(
        self,
        pass: &mut wgpu::RenderPass<'_>,
        batch: IndirectBatch,
        submeshes: u32,
        instances: u32,
        recovery: bool,
    ) -> usize {
        let region = u32::from(recovery);
        let slot = region * self.instances + batch.instance_base;
        pass.set_vertex_buffer(
            1,
            self.slots
                .slice(u64::from(slot) * 4..u64::from(slot + instances) * 4),
        );
        let base = region * self.arguments + batch.argument;
        let draws = if self.multi_draw && submeshes > 1 {
            let count = (2 + region) * self.arguments + batch.argument;
            pass.multi_draw_indexed_indirect_count(
                self.args,
                u64::from(base) * ARG_STRIDE,
                self.args,
                u64::from(count) * ARG_STRIDE,
                submeshes,
            );
            1
        } else {
            for argument in base..base + submeshes {
                pass.draw_indexed_indirect(self.args, u64::from(argument) * ARG_STRIDE);
            }
            submeshes as usize
        };
        if self.clear_instance_stream {
            pass.set_vertex_buffer(1, None);
        }
        draws
    }
}

fn missing_cull_data() -> WgpuRenderError {
    WgpuRenderError::InvalidTarget("missing 3D culling data")
}
