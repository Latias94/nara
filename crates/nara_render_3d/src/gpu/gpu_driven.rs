use std::{collections::HashMap, mem::size_of};

use nara_core::Mat4;
use nara_ecs::{Entity, Resource};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewportRect,
    gpu::{GpuContext, GpuEpoch, RenderPassContext, RenderTargetView, WgpuRenderError},
};

use crate::MsaaSamples;

use super::{
    batch::{ViewBatches, ViewDraws},
    mesh::Vertex,
    mesh_pool::{MeshPool, PageCapacity},
    scene::Scene,
};

mod cull;
mod hiz;
#[cfg(all(test, not(target_family = "wasm")))]
mod render_tests;
#[cfg(test)]
mod tests;

use cull::{ARG_STRIDE, CullBuffers, CullPipeline, CullScratch, Params};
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
        let workgroups = u64::from(limits.max_compute_workgroups_per_dimension);
        let arguments = (storage / (2 * ARG_STRIDE))
            .min(workgroups.saturating_mul(workgroups).saturating_mul(64))
            .min(u64::from(u32::MAX / 2)) as usize;
        (flags.contains(required)
            && format.contains(HIZ_USAGE)
            && arguments > 0
            && limits.max_uniform_buffer_binding_size >= size_of::<Params>() as u64
            && limits.max_buffer_size >= size_of::<Params>() as u64
            && limits.max_bindings_per_bind_group >= 6
            && limits.max_sampled_textures_per_shader_stage >= 1
            && limits.max_storage_buffers_per_shader_stage >= 4
            && limits.max_storage_textures_per_shader_stage >= 1
            && limits.max_vertex_buffers >= 2
            && limits.max_vertex_attributes >= 9
            && limits.max_compute_workgroups_per_dimension
                >= limits.max_texture_dimension_2d.div_ceil(8)
            && limits.max_compute_invocations_per_workgroup >= 64
            && limits.max_compute_workgroup_size_x >= 64
            && limits.max_compute_workgroup_size_y >= 8)
            .then(|| Self {
                pool: PageCapacity::new(limits),
                arguments,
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
}

#[derive(Default)]
struct TemporalHistory {
    previous: Option<History>,
    pending: Option<(RenderPresentationStamp, History)>,
}

impl TemporalHistory {
    fn previous_clip(&self, key: HistoryKey) -> Option<Mat4> {
        self.previous
            .filter(|history| history.key == key)
            .map(|history| history.clip)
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
    pipelines: Option<(CullPipeline, HizPipelines)>,
    scratch: CullScratch,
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

    pub(super) fn retain_views(&mut self, frames: &[&RenderFramePacket]) {
        self.views.retain(|&(target, id), _| {
            frames.iter().any(|frame| {
                frame.target().logical_id() == target
                    && frame.views().iter().any(|view| view.id == id)
            })
        });
    }

    pub(super) fn retire_target(&mut self, target: RenderTarget) {
        self.views.retain(|&(resident, _), _| resident != target);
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
        (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
        frame: u64,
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
        let clip = batches.camera.mapping.world_to_clip_matrix();
        if entry
            .pyramid
            .as_ref()
            .is_none_or(|pyramid| pyramid.extent != extent)
        {
            entry.history.previous = None;
            entry.pyramid = Some(Pyramid::new(context, hiz, extent));
        }
        let previous_clip = entry.history.previous_clip(key);
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;
        self.scratch
            .fill(context, (batches, scene, slots), (pool, vertices), frame)?;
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
        cull.dispatch(context, buffers, instance_count, false)?;
        entry.instance_count = instance_count;
        entry.argument_count = argument_count;
        entry.history.pending = Some((stamp, History { key, clip }));
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass1_active = previous_clip.is_some();
        }
        Ok(())
    }

    pub(super) fn record_hiz(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        depth: RenderTargetView<'_>,
        samples: MsaaSamples,
    ) -> Result<(), WgpuRenderError> {
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let (_, hiz) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        let pyramid = entry.pyramid.as_mut().ok_or(missing_cull_data())?;
        pyramid.record(context, hiz, depth.view, samples, &buffers.params);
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
        cull.dispatch(context, buffers, entry.instance_count, true)?;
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
        Ok(IndirectView {
            args: &entry.buffers.as_ref().ok_or(missing_cull_data())?.arguments,
            count: entry.argument_count,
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
    count: u32,
}

impl IndirectView<'_> {
    pub(super) fn draw(self, pass: &mut wgpu::RenderPass<'_>, argument: u32, recovery: bool) {
        let base = if recovery { self.count } else { 0 };
        pass.draw_indexed_indirect(self.args, u64::from(base + argument) * ARG_STRIDE);
    }
}

fn missing_cull_data() -> WgpuRenderError {
    WgpuRenderError::InvalidTarget("missing 3D culling data")
}
