use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::mesh_asset::{MeshPool, PageCapacity, Vertex};
use nara_render_core::gpu::{ViewResourceMap, ViewTarget};
use std::{collections::HashMap, mem::size_of};

use nara_core::{Mat4, Vec4};
use nara_ecs::Entity;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewportRect,
    gpu::{GpuContext, GpuEpoch, RenderPassContext, RenderTargetView, WgpuRenderError},
};

use crate::MsaaSamples;

use super::{
    batch::{IndirectBatch, ViewBatches, ViewDraws},
    instances::Draw,
    scene::Scene,
};

pub(super) const INDIRECT_INSTANCE_STRIDE: u64 = size_of::<[u32; 2]>() as u64;

use wgpu::BufferBindingType;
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

mod cull {
    include!("gpu_driven/cull.rs");

    impl CullScratch {
        pub(super) fn fill_views(
            &mut self,
            context: &mut RenderPassContext<'_>,
            (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
            (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
            extra: &mut super::LodCommands,
        ) -> Result<(), WgpuRenderError> {
            extra.clear();
            let batches_iter = || {
                batches
                    .opaque()
                    .iter()
                    .filter_map(|batch| batch.indirect.map(|id| (batch, id)))
            };
            self.bounds.clear();
            self.templates.clear();
            let mut next_slot: u32 = batches_iter()
                .map(|(batch, _)| batch.instances.len() as u32)
                .sum();
            self.bounds
                .try_reserve(next_slot as usize)
                .map_err(|_| WgpuRenderError::Capacity("3D culling bounds"))?;
            self.templates
                .try_reserve(batches.indirect_arguments as usize)
                .map_err(|_| WgpuRenderError::Capacity("3D indexed indirect commands"))?;
            let mut next_arg = batches.indirect_arguments;
            for (batch, id) in batches_iter() {
                let draw = &scene.instances.draws[batch.draw];
                let pooled = if super::standalone_indirect(scene, draw) {
                    None
                } else {
                    Some(
                        pool.upload(context, &draw.mesh, vertices)?
                            .ok_or(missing_cull_data())?,
                    )
                };
                let instances =
                    &slots[batch.instances.start as usize..batch.instances.end as usize];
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
                let bounds_base = id.instance_base;
                let lod_group_plus_one = if lod_count > 1 { id.argument + 1 } else { 0 };
                debug_assert_eq!(self.bounds.len(), bounds_base as usize);
                let mut remaining = instances;
                while let Some((&slot, tail)) = remaining.split_first() {
                    if lod_count == 1
                        && let Some(run) = scene.instances.dense_run(slot, remaining)
                    {
                        self.bounds.extend_from_slice(run);
                        remaining = &remaining[run.len()..];
                    } else {
                        let draw = &scene.instances.draws[slot as usize];
                        self.bounds.push(
                            InstanceBounds::new(draw, slot, lod_group_plus_one)
                                .ok_or(missing_cull_data())?,
                        );
                        remaining = tail;
                    }
                }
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
                        let current = super::IndirectBatch {
                            argument: next_arg,
                            instance_base: next_slot,
                        };
                        next_arg += submeshes;
                        next_slot += instances.len() as u32;
                        extra.entry(batch.draw).or_insert([None, None])[lod as usize - 1] =
                            Some(current);
                        current
                    };
                    if pooled.is_none() {
                        context.mesh_buffers(&mesh.0)?;
                    }
                    let offsets = pooled
                        .as_ref()
                        .map_or((0, 0), |mesh| (mesh.first_index(), mesh.base_vertex()));
                    self.write_commands(
                        &mesh.0,
                        current,
                        bounds_base,
                        batch.instances.clone(),
                        offsets,
                        (lod, lod_count, transitions),
                    );
                }
            }
            self.slot_stride = next_slot;
            Ok(())
        }

        fn write_commands(
            &mut self,
            mesh: &nara_asset::model::MeshAsset,
            id: super::IndirectBatch,
            bounds_base: u32,
            instances: std::ops::Range<u32>,
            (base, vertex): (u32, i32),
            (lod_level, lod_count, transitions): (u32, u32, [[f32; 2]; 2]),
        ) {
            let submeshes = index_ranges(mesh).count();
            let start = id.argument as usize;
            self.templates.resize(
                self.templates.len().max(start + submeshes),
                DrawTemplate::zeroed(),
            );
            for (index, range) in index_ranges(mesh).enumerate() {
                self.templates[start + index] = DrawTemplate {
                    index_count: range.end - range.start,
                    first_index: base + range.start,
                    base_vertex: vertex,
                    bounds_base,
                    slot_base: id.instance_base,
                    instance_count: instances.len() as u32,
                    submesh_count: if index == 0 { submeshes as u32 } else { 0 },
                    view_instance_base: instances.start,
                    lod_level,
                    lod_count,
                    _pad0: 0,
                    _pad1: 0,
                    lod1_transition: transitions[0],
                    lod2_transition: transitions[1],
                };
            }
        }

        pub(super) fn argument_count(&self) -> u32 {
            self.templates.len() as u32
        }
    }
}
pub(super) mod shadow_cull;
use shadow_cull::{ShadowCullBuffers, ShadowCullPipeline};
pub(super) use shadow_cull::{
    ShadowCullParams, ShadowCullScratch, ShadowDrawTemplate, ShadowHostGroup, ShadowIndirectView,
    ShadowInstanceBounds, ShadowLayerCamera, ShadowTarget,
};
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/gpu_driven/render_tests.rs"]
mod render_tests;
#[cfg(test)]
#[path = "../../tests/unit/gpu/gpu_driven/tests.rs"]
mod tests;

pub(super) use cull::InstanceBounds;
use cull::{
    ARG_STRIDE, COMMAND_BYTES, CullBuffers, CullPipeline, CullScratch, INSTANCE_STRIDE, Params,
    UploadCache, WORKGROUP_SIZE,
};
use nara_render_core::gpu::{DepthPyramid, GpuDrivenMode, GpuDrivenStats, HizPipelines};

pub use nara_render_core::gpu::GpuDrivenConfig;
#[derive(Clone, Copy)]
pub(super) struct CullLimits {
    pub(super) pool: PageCapacity,
    pub(super) arguments: usize,
    pub(super) instances: usize,
    pub(super) max_storage_bytes: u64,
    pub(super) shadow_indirect: bool,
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
            && format.contains(DepthPyramid::USAGE)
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
                >= limits.max_texture_dimension_2d.div_ceil(
                    nara_render_core::shader::builtin::DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE[0],
                )
            && limits.max_compute_workgroup_storage_size >= 528
            && limits.max_compute_invocations_per_workgroup >= WORKGROUP_SIZE
            && limits.max_compute_workgroup_size_x >= WORKGROUP_SIZE
            && limits.max_compute_workgroup_size_y
                >= nara_render_core::shader::builtin::DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE[1])
            .then(|| Self {
                pool: PageCapacity::new(limits),
                arguments,
                instances,
                max_storage_bytes: storage,
                shadow_indirect: limits.max_storage_buffers_per_shader_stage >= 6,
                vertex_buffers: limits.max_vertex_buffers,
                attributes: limits.max_vertex_attributes,
                combined: limits.max_bind_groups_plus_vertex_buffers,
                groups: limits.max_bind_groups,
            })
    }
}

fn active_mode(mode: GpuDrivenMode, limits: Option<CullLimits>) -> GpuDrivenMode {
    match (mode, limits) {
        (GpuDrivenMode::CpuDirect, _) | (_, None) => GpuDrivenMode::CpuDirect,
        _ => GpuDrivenMode::Indirect,
    }
}

type LodCommands = HashMap<usize, [Option<IndirectBatch>; 2]>;

pub(super) fn standalone_indirect(scene: &Scene, draw: &Draw) -> bool {
    draw.mesh.0.aux().is_some()
        || scene
            .instances
            .materials
            .get(draw.material)
            .custom
            .is_some()
        || draw.multi.is_some_and(|m| m.lod_arguments != 0)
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
    pyramid: Option<DepthPyramid>,
    buffers: Option<CullBuffers>,
    csm_shadow: Option<ShadowCullBuffers>,
    atlas_shadow: Option<ShadowCullBuffers>,
    instance_count: u32,
    slot_stride: u32,
    argument_count: u32,
    lod_commands: LodCommands,
}

#[derive(Default)]
pub(super) struct GpuDriven {
    epoch: Option<GpuEpoch>,
    limits: Option<CullLimits>,
    multi_draw: bool,
    pub(super) config: GpuDrivenConfig,
    views: ViewResourceMap<ViewKey, CullView>,
    pipelines: Option<(CullPipeline, HizPipelines)>,
    shadow_pipeline: Option<ShadowCullPipeline>,
    scratch: CullScratch,
    pub(super) shadow_scratch: ShadowCullScratch,
    pub(super) pool: MeshPool,
}

impl GpuDriven {
    pub(super) fn prepare_device(&mut self, gpu: &GpuContext) {
        if self.epoch != Some(gpu.epoch()) {
            let config = self.config;
            *self = Self {
                epoch: Some(gpu.epoch()),
                limits: CullLimits::new(
                    &gpu.device().limits(),
                    gpu.adapter().get_downlevel_capabilities().flags,
                    gpu.adapter()
                        .get_texture_format_features(wgpu::TextureFormat::R32Float)
                        .allowed_usages,
                ),
                multi_draw: gpu
                    .device()
                    .features()
                    .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
                    && nara_render_core::gpu::supports_safe_multi_draw_indirect_count(
                        &gpu.adapter().get_info(),
                    ),
                config,
                ..Self::default()
            };
        }
    }

    pub(super) fn prewarm_culling(&mut self, device: &wgpu::Device) {
        if self.cull_limits().is_some() {
            self.pipelines
                .get_or_insert_with(|| (CullPipeline::new(device), HizPipelines::new(device)));
        }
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

    pub(super) fn shadow_limits(&self) -> Option<CullLimits> {
        self.cull_limits()
            .filter(|limits| self.config.shadow_indirect && limits.shadow_indirect)
    }

    pub(super) fn stage_retirements(&mut self, frames: &[&RenderFramePacket], complete: bool) {
        self.views
            .begin(ViewTarget::Output, frames, complete, |_| true);
    }
    pub(super) fn finish_retirements(&mut self, submitted: bool) {
        self.views.finish_retirements(submitted);
    }
    pub(super) fn discard(&mut self, frame: &RenderFramePacket) {
        self.views.finish_target(ViewTarget::Output, frame, false);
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
        self.views.abort();
        for view in self.views.values_mut() {
            view.recorded = None;
            view.history.pending = None;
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

    pub(super) fn record_counts(
        &mut self,
        frame: &RenderFramePacket,
        draws: &ViewDraws,
        scene: &Scene,
    ) {
        let mut stats = self.empty_stats();
        for view in frame.views() {
            if let Ok(batches) = draws.view(view.id) {
                stats.eligible_indirect_draws = batches.indirect_arguments as usize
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
                stats.cpu_fallback_draws = batches.direct_draws(scene);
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

    pub(super) fn publish(&mut self, frame: &RenderFramePacket, pool: (usize, u64)) {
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
            entry.history.publish(stamp);
        }
        if self.views.finish_target(ViewTarget::Output, frame, true) {
            // Single-target renders commit a new view set without a complete extraction.
            self.views.retain(|&(resident, id), _| {
                resident != target || frame.views().iter().any(|view| view.id == id)
            });
        }
    }

    pub(super) fn stats(&self, target: RenderTarget, view: RenderViewId) -> Option<GpuDrivenStats> {
        self.views.get(&(target, view))?.stats
    }

    pub(super) fn published_stats(
        &self,
    ) -> impl Iterator<Item = ((RenderTarget, RenderViewId), GpuDrivenStats)> + '_ {
        self.views
            .iter()
            .filter_map(|(&key, view)| Some((key, view.stats?)))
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
            entry.pyramid = Some(DepthPyramid::new(context, hiz, extent));
        }
        let previous_clip = metadata
            .filter(|metadata| metadata.temporal.reset_geometry)
            .map_or_else(|| entry.history.previous_clip(key, basis), |_| None);
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;
        let camera_origin = metadata.map_or_else(
            || batches.camera.relative_origin(None),
            |data| data.camera_position,
        );
        self.scratch.fill_views(
            context,
            (batches, scene, slots),
            (&mut self.pool, vertices),
            &mut entry.lod_commands,
        )?;
        let instance_count = self.scratch.bounds.len() as u32;
        let slot_stride = self.scratch.slot_stride;
        let argument_count = self.scratch.argument_count();
        let buffers = CullBuffers::fit(
            &mut entry.buffers,
            context,
            instance_count,
            slot_stride,
            argument_count,
        )?;
        buffers.upload(
            context,
            &self.scratch,
            Params::new(
                key.viewport,
                clip,
                previous_clip,
                camera_origin,
                self.config.resolved_min_screen_pixels(),
                (instance_count, argument_count, slot_stride),
            ),
        );
        buffers.bind(device, cull, &pyramid.view);
        cull.dispatch(context, buffers, (instance_count, argument_count), false)?;
        entry.instance_count = instance_count;
        entry.slot_stride = slot_stride;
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
        (depth, residency): (RenderTargetView<'_>, Option<GpuAllocationId>),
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
            samples == MsaaSamples::X4,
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
            .recording(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())
    }

    pub(super) fn cull_shadows(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        target: ShadowTarget,
        camera_origin: nara_core::Vec3,
        lod_distance_scale: f32,
    ) -> Result<ShadowIndirectView<'_>, WgpuRenderError> {
        let device = context.device;
        let pipeline = self
            .shadow_pipeline
            .get_or_insert_with(|| ShadowCullPipeline::new(device));
        let stamp = context.frame.presentation_stamp();
        let view_key = (context.frame.target().logical_id(), id);
        let entry = self
            .views
            .prepare(view_key, stamp, |_| true, CullView::default);
        let slot = match target {
            ShadowTarget::Csm => &mut entry.csm_shadow,
            ShadowTarget::Atlas => &mut entry.atlas_shadow,
        };
        let buffers = ShadowCullBuffers::fit(slot, context, &self.shadow_scratch)?;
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
        };
        buffers.upload(context, &self.shadow_scratch, params);
        buffers.bind(device, pipeline);
        pipeline.dispatch(context, buffers, params)?;
        Ok(ShadowIndirectView::new(
            buffers,
            params,
            &self.shadow_scratch.layers,
            context.device.limits().max_bind_groups > 3,
            self.multi_draw,
        ))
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
            slot_stride: entry.slot_stride,
            clear_custom_group: context.device.limits().max_bind_groups > 3,
            lod_commands: &entry.lod_commands,
            multi_draw: self.multi_draw,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct IndirectView<'a> {
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    arguments: u32,
    slot_stride: u32,
    pub(super) clear_custom_group: bool,
    pub(super) lod_commands: &'a LodCommands,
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
        let slot = region * self.slot_stride + batch.instance_base;
        let base = region * self.arguments + batch.argument;
        draw_indirect(
            pass,
            self.args,
            self.slots,
            slot..slot + instances,
            base..base + submeshes,
            self.multi_draw.then_some(2 * self.arguments),
        )
    }
}

// Main and shadow passes both place the native count array after all commands.
fn draw_indirect(
    pass: &mut wgpu::RenderPass<'_>,
    args: &wgpu::Buffer,
    slots: &wgpu::Buffer,
    instances: std::ops::Range<u32>,
    commands: std::ops::Range<u32>,
    count_base: Option<u32>,
) -> usize {
    let offset = |index: u32| u64::from(index) * INDIRECT_INSTANCE_STRIDE;
    pass.set_vertex_buffer(
        1,
        slots.slice(offset(instances.start)..offset(instances.end)),
    );
    let draws = if let Some(base) = count_base
        && commands.len() > 1
    {
        pass.multi_draw_indexed_indirect_count(
            args,
            u64::from(commands.start) * ARG_STRIDE,
            args,
            u64::from(base + commands.start) * ARG_STRIDE,
            commands.len() as u32,
        );
        1
    } else {
        for argument in commands.clone() {
            pass.draw_indexed_indirect(args, u64::from(argument) * ARG_STRIDE);
        }
        commands.len()
    };
    pass.set_vertex_buffer(1, None);
    draws
}

fn missing_cull_data() -> WgpuRenderError {
    WgpuRenderError::InvalidTarget("missing 3D culling data")
}
