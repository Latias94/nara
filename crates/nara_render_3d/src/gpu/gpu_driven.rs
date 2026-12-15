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

mod cull {
    include!("gpu_driven/cull.rs");

    impl CullScratch {
        pub(super) fn fill_views(
            &mut self,
            context: &mut RenderPassContext<'_>,
            (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
            (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
            extra: &mut super::LodCommands,
            camera: nara_core::Vec3,
        ) -> Result<(), WgpuRenderError> {
            extra.clear();
            let batches_iter = || {
                batches
                    .opaque()
                    .iter()
                    .filter_map(|batch| batch.indirect.map(|id| (batch, id)))
            };
            if !batches_iter().any(|(batch, _)| {
                super::standalone_indirect(scene, &scene.instances.draws[batch.draw])
            }) {
                return self.fill(context, (batches, scene, slots), (pool, vertices));
            }
            self.bounds.clear();
            self.templates.clear();
            let mut next_slot = batches_iter()
                .map(|(batch, _)| batch.instances.len() as u32)
                .sum();
            // Preserve the reserved base passes; append LOD commands and their transition data.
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
                let levels = scene.instances.multi_lods(draw.entity);
                let has_lods = scene.instances.multi_lods(draw.entity).next().is_some();
                let mut levels = std::iter::once((&draw.mesh, [0.0, f32::INFINITY]))
                    .chain(levels.map(|level| (&level.mesh, level.transition)))
                    .peekable();
                let mut lod = 0;
                while let Some((mesh, minimum)) = levels.next() {
                    let submeshes = index_ranges(&mesh.0).count() as u32;
                    let current = if lod == 0 {
                        id
                    } else {
                        let id = super::IndirectBatch {
                            argument: next_arg,
                            instance_base: next_slot,
                        };
                        next_arg += submeshes;
                        next_slot += instances.len() as u32;
                        extra.entry(batch.draw).or_insert([None, None])[lod - 1] = Some(id);
                        id
                    };
                    if pooled.is_none() {
                        context.mesh_buffers(&mesh.0)?;
                    }
                    let padding = if has_lods {
                        let maximum = levels
                            .peek()
                            .map_or([f32::INFINITY, 0.0], |(_, maximum)| *maximum);
                        next_arg += 1;
                        self.templates
                            .resize(next_arg as usize, DrawTemplate::zeroed());
                        self.templates[next_arg as usize - 1] = DrawTemplate {
                            index_count: minimum[0].to_bits(),
                            first_index: minimum[1].to_bits(),
                            base_vertex: maximum[0].to_bits() as i32,
                            instance_base: maximum[1].to_bits(),
                            ..DrawTemplate::zeroed()
                        };
                        next_arg
                    } else {
                        0
                    };
                    let start = current.instance_base as usize;
                    let end = start + instances.len();
                    self.bounds
                        .resize(self.bounds.len().max(end), InstanceBounds::zeroed());
                    for (row, &slot) in self.bounds[start..end].iter_mut().zip(instances) {
                        let bounds = scene.instances.draws[slot as usize]
                            .bounds
                            .ok_or(missing_cull_data())?;
                        *row = InstanceBounds {
                            minimum: bounds.min().to_array(),
                            maximum: bounds.max().to_array(),
                            draw_slot: slot,
                            padding,
                        };
                    }
                    let offsets = pooled
                        .as_ref()
                        .map_or((0, 0), |mesh| (mesh.first_index(), mesh.base_vertex()));
                    self.write_commands(&mesh.0, current, batch.instances.clone(), offsets);
                    lod += 1;
                }
            }
            if !extra.is_empty() {
                let [x, y, z] = camera.to_array().map(f32::to_bits);
                self.templates.push(DrawTemplate {
                    index_count: x,
                    first_index: y,
                    base_vertex: z as i32,
                    ..DrawTemplate::zeroed()
                });
            }
            Ok(())
        }

        fn write_commands(
            &mut self,
            mesh: &nara_asset::model::MeshAsset,
            id: super::IndirectBatch,
            instances: std::ops::Range<u32>,
            (base, vertex): (u32, i32),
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
                    instance_base: id.instance_base,
                    instance_count: instances.len() as u32,
                    submesh_count: if index == 0 { submeshes as u32 } else { 0 },
                    view_instance_base: instances.start,
                };
            }
        }

        pub(super) fn argument_count(&self) -> u32 {
            self.templates.len() as u32
        }
    }

    pub(super) fn lod_source() -> String {
        format!("{PBR_CULL}{}", super::LOD_CULL)
    }
}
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
use nara_render_core::gpu::{DepthPyramid, GpuDrivenMode, GpuDrivenStats, HizPipelines};

pub use nara_render_core::gpu::GpuDrivenConfig;
#[derive(Clone, Copy)]
pub(super) struct CullLimits {
    pub(super) pool: PageCapacity,
    pub(super) arguments: usize,
    pub(super) instances: usize,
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
        || scene.instances.multi_lods(draw.entity).next().is_some()
}

const LOD_CULL: &str = r"
fn meets_transition(distance_to_camera: f32, footprint: f32, distance_limit: f32, screen_limit: f32) -> bool {
    return distance_to_camera >= distance_limit && footprint <= screen_limit;
}

@compute @workgroup_size(64)
fn cull_lod(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let slot = id.x + id.y * groups.x * 64u;
    if slot >= params.instance_count { return; }
    let aabb = bounds[slot];
    // A candidate belongs to one distance/screen interval. Compaction preserves its draw slot.
    if aabb.padding != 0u {
        let level = templates[aabb.padding - 1u];
        let center = aabb.minimum * 0.5 + aabb.maximum * 0.5;
        let diameter = length(aabb.maximum - aabb.minimum);
        let eye = templates[params.argument_count - 1u];
        let origin = vec3f(bitcast<f32>(eye.index_count), bitcast<f32>(eye.first_index), bitcast<f32>(eye.base_vertex));
        let distance_to_camera = distance(center, origin);
        let clip_w = (params.current_clip * vec4f(center, 1.0)).w;
        let footprint = diameter * length(row(params.current_clip, 1u).xyz) * 0.5 / max(clip_w, 1e-6);
        let start = meets_transition(distance_to_camera, footprint, bitcast<f32>(level.index_count), bitcast<f32>(level.first_index));
        let end = meets_transition(distance_to_camera, footprint, bitcast<f32>(level.base_vertex), bitcast<f32>(level.instance_base));
        if !start || end { flags[slot] = 0u; return; }
    }
    let visible = !outside_frustum(aabb, params.current_clip);
    let occluded = visible && params.previous_valid != 0u && hidden(aabb, params.previous_clip);
    flags[slot] = select(0u, MAIN, visible && !occluded) | select(0u, OCCLUDED, occluded);
}
";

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
    instance_count: u32,
    argument_count: u32,
    lod_commands: LodCommands,
}

#[derive(Default)]
pub(super) struct GpuDriven {
    epoch: Option<GpuEpoch>,
    limits: Option<CullLimits>,
    multi_draw: bool,
    pub(super) requested: GpuDrivenMode,
    views: ViewResourceMap<ViewKey, CullView>,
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
                multi_draw: gpu
                    .device()
                    .features()
                    .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
                    && nara_render_core::gpu::supports_safe_multi_draw_indirect_count(
                        &gpu.adapter().get_info(),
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
                stats.eligible_indirect_draws = batches.indirect_arguments as usize
                    + batches
                        .opaque()
                        .iter()
                        .filter(|batch| batch.indirect.is_some())
                        .flat_map(|batch| {
                            scene
                                .instances
                                .multi_lods(scene.instances.draws[batch.draw].entity)
                        })
                        .map(|lod| {
                            nara_render_core::gpu::mesh_asset::index_ranges(&lod.mesh.0).count()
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
        self.scratch.fill_views(
            context,
            (batches, scene, slots),
            (&mut self.pool, vertices),
            &mut entry.lod_commands,
            metadata.map_or_else(
                || batches.camera.relative_origin(None),
                |data| data.camera_position,
            ),
        )?;
        let instance_count = self.scratch.bounds.len() as u32;
        let argument_count = self.scratch.argument_count();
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
    instances: u32,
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
        let slot = region * self.instances + batch.instance_base;
        pass.set_vertex_buffer(
            1,
            self.slots.slice(
                u64::from(slot) * INDIRECT_INSTANCE_STRIDE
                    ..u64::from(slot + instances) * INDIRECT_INSTANCE_STRIDE,
            ),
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
        pass.set_vertex_buffer(1, None);
        draws
    }
}

fn missing_cull_data() -> WgpuRenderError {
    WgpuRenderError::InvalidTarget("missing 3D culling data")
}
