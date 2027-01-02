//! Camera culling, depth pyramid construction and occlusion recovery.
use super::*;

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

pub(in crate::gpu) fn hiz_storage(
    gpu: &GpuContext,
) -> Result<(), crate::gpu::pipeline::PipelineSkip3d> {
    use crate::gpu::binding_budget::{formats, storage};
    storage(&[hiz_output()], |f| formats(gpu, f))
}

use crate::shader::builtin::culling::{
    REGION_HIZ, REGION_HIZ_REDUCE_WORKGROUP_SIZE, REGION_HIZ_SEED_MSAA_WORKGROUP_SIZE,
    REGION_HIZ_SEED_WORKGROUP_SIZE,
};
use nara_render_core::gpu::{
    LayoutEntries, RegionUniform, bind_group, buffer_binding, compute_pipeline, dispatch_compute,
    texture_binding,
};

const GROUPS: [[u32; 3]; 3] = [
    REGION_HIZ_SEED_WORKGROUP_SIZE,
    REGION_HIZ_SEED_MSAA_WORKGROUP_SIZE,
    REGION_HIZ_REDUCE_WORKGROUP_SIZE,
];
fn entries(index: usize) -> [wgpu::BindGroupLayoutEntry; 3] {
    let l = LayoutEntries(wgpu::ShaderStages::COMPUTE);
    let d = wgpu::TextureViewDimension::D2;
    let input = if index == 2 {
        LayoutEntries::sampled(
            wgpu::TextureSampleType::Float { filterable: false },
            d,
            false,
        )
    } else {
        LayoutEntries::depth(d, index == 1)
    };
    [
        l.at(index as u32, input),
        hiz_output(),
        l.at(4, LayoutEntries::uniform::<RegionUniform>(false)),
    ]
}
pub(super) fn requirements(index: usize) -> PipelineRequirements {
    compute(&entries(index - 4), GROUPS[index - 4], 0)
}

pub(super) struct RegionPipelines {
    layouts: [wgpu::BindGroupLayout; 3],
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    variants: [std::sync::OnceLock<wgpu::ComputePipeline>; 3],
}
impl RegionPipelines {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        Self {
            layouts: std::array::from_fn(|i| {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("3d.hiz"),
                    entries: &entries(i),
                })
            }),
            shader: crate::gpu::bindings::shader(device, "3d.hiz", REGION_HIZ()),
            cache: cache.cloned(),
            variants: Default::default(),
        }
    }
    fn get(&self, device: &wgpu::Device, index: usize) -> &wgpu::ComputePipeline {
        self.variants[index].get_or_init(|| {
            compute_pipeline(
                device,
                &self.shader,
                &self.layouts[index],
                ["seed", "seed_msaa", "reduce"][index],
                self.cache.as_ref(),
            )
        })
    }
    pub(super) fn prewarm(&self, device: &wgpu::Device, msaa: Option<bool>) -> bool {
        let index = msaa.map_or(2, usize::from);
        let hit = self.variants[index].get().is_some();
        self.get(device, index);
        hit
    }
}

struct Seed {
    depth: wgpu::TextureView,
    residency: Option<GpuAllocationId>,
    group: wgpu::BindGroup,
}

// A single allocation for the maximum grid. One aligned region per active mip
// keeps the dispatch and every filter tap independent of the physical capacity.
pub(super) struct RegionPyramid {
    extent: Extent2d,
    view: wgpu::TextureView,
    base: wgpu::TextureView,
    params: wgpu::Buffer,
    bytes: Vec<u8>,
    stride: usize,
    seeds: Vec<Seed>,
    reductions: Vec<wgpu::BindGroup>,
    seed_count: u64,
    region: Option<RegionUniform>,
}
fn params_binding(buffer: &wgpu::Buffer, offset: usize) -> wgpu::BindGroupEntry<'_> {
    buffer_binding(
        4,
        buffer,
        offset as u64,
        wgpu::BufferSize::new(size_of::<RegionUniform>() as u64),
    )
}
impl RegionPyramid {
    fn new(context: &mut RenderPassContext<'_>, pipes: &RegionPipelines, extent: Extent2d) -> Self {
        let levels = extent.width.max(extent.height).ilog2() + 1;
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("3d.hiz"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Float,
            usage: DepthPyramid::USAGE,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let mip = |level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let stride = (context.device.limits().min_uniform_buffer_offset_alignment as usize)
            .max(size_of::<RegionUniform>());
        let bytes = vec![0; stride * levels as usize];
        let params = crate::gpu::bindings::buffer(
            context,
            "3d.hiz.regions",
            bytes.len() as u64,
            crate::gpu::bindings::UNIFORM_UPLOAD,
        );
        let base = mip(0);
        let mut source = base.clone();
        let reductions = (1..levels)
            .map(|level| {
                let output = mip(level);
                let group = bind_group(
                    context.device,
                    "3d.hiz.reduce",
                    &pipes.layouts[2],
                    &[
                        texture_binding(2, &source),
                        texture_binding(3, &output),
                        params_binding(&params, level as usize * stride),
                    ],
                );
                source = output;
                group
            })
            .collect();
        Self {
            extent,
            view: texture.create_view(&Default::default()),
            base,
            params,
            bytes,
            stride,
            seeds: Vec::new(),
            reductions,
            seed_count: 0,
            region: None,
        }
    }
    pub(super) fn prune_seeds(&mut self) {
        self.seeds
            .retain(|s| s.residency.as_ref().is_none_or(|r| r.is_live()));
    }
    #[cfg(test)]
    pub(super) fn seed_bind_groups_created(&self) -> u64 {
        self.seed_count
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipes: &RegionPipelines,
        (depth, residency): (&wgpu::TextureView, Option<GpuAllocationId>),
        msaa: bool,
        region: RegionUniform,
    ) {
        self.prune_seeds();
        let variant = usize::from(msaa);
        if !self.seeds.iter().any(|s| s.depth == *depth) {
            if self.seeds.len() == 4 {
                self.seeds.remove(0);
            }
            let group = bind_group(
                context.device,
                "3d.hiz.seed",
                &pipes.layouts[variant],
                &[
                    texture_binding(variant as u32, depth),
                    texture_binding(3, &self.base),
                    params_binding(&self.params, 0),
                ],
            );
            self.seeds.push(Seed {
                depth: depth.clone(),
                residency,
                group,
            });
            self.seed_count += 1;
        }
        let seed = &self.seeds.iter().find(|s| s.depth == *depth).unwrap().group;
        let [_, _, w, h] = region.active_rect;
        let levels = w.max(h).ilog2() as usize;
        if self.region != Some(region) {
            for (i, slot) in self
                .bytes
                .chunks_mut(self.stride)
                .take(levels + 1)
                .enumerate()
            {
                let mut input = region;
                if i > 0 {
                    input.active_rect = [0, 0, (w >> (i - 1)).max(1), (h >> (i - 1)).max(1)];
                    input.allocation = [
                        (self.extent.width >> (i - 1)).max(1),
                        (self.extent.height >> (i - 1)).max(1),
                        0,
                        0,
                    ];
                }
                slot[..size_of::<RegionUniform>()].copy_from_slice(bytemuck::bytes_of(&input));
            }
            context.write_buffer(&self.params, 0, &self.bytes);
            self.region = Some(region);
        }
        for (level, group) in std::iter::once(seed)
            .chain(self.reductions.iter().take(levels))
            .enumerate()
        {
            let index = if level == 0 { variant } else { 2 };
            let size = [(w >> level).max(1), (h >> level).max(1)];
            let groups = crate::shader::builtin::culling::dispatch::dispatch_workgroups_2d(
                size,
                GROUPS[index],
            );
            dispatch_compute(
                context,
                Some("3d.hiz"),
                pipes.get(context.device, index),
                group,
                groups,
            );
        }
    }
}

impl GpuDriven {
    /// Runs the first-pass main-view frustum and Hi-Z occlusion cull dispatch.
    pub(in crate::gpu) fn cull_main(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, multisampled, camera_origin_exempt): (&ExtractedView, bool, bool),
        clip: Mat4,
        camera_origin: Vec3,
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
                RegionPipelines::new(device, cache),
            )
        });
        let plan = context
            .view_plan(view.id)
            .ok_or(missing_cull_data())?
            .resolution;
        let key = HistoryKey {
            camera_origin_exempt,
            source: context.frame.source_generation(),
            camera: view.camera_entity,
            viewport: plan.render_rect,
            extent: context.target.extent,
            multisampled,
        };
        let stamp = context.frame.presentation_stamp();
        let extent = plan.render_allocation;
        let view_key = (context.frame.target().logical_id(), view.id);
        let recorded = self
            .views
            .recording(&view_key)
            .and_then(|entry| entry.recorded);
        let entry = self.views.prepare(
            view_key,
            stamp,
            // The depth pyramid can resize independently of the instance and LOD buffers.
            |_| true,
            || CullView {
                recorded,
                ..Default::default()
            },
        );
        let metadata = context.view_frame_context_3d(view.id).copied();
        let basis = if camera_origin_exempt {
            [0.0; 3]
        } else {
            context.frame.world_origin_offset()
        };

        if entry
            .pyramid
            .as_ref()
            .is_none_or(|pyramid| pyramid.extent != extent)
        {
            entry.history.previous = None;
            entry.pyramid = Some(RegionPyramid::new(context, hiz, extent));
        }
        let reset_geometry = metadata.is_some_and(|metadata| metadata.temporal.reset_geometry);
        let previous_clip = if reset_geometry {
            None
        } else {
            entry.history.previous_clip(camera_origin, key, basis)
        };
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;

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
        // LOD selection is display-relative even when the occlusion pyramid must restart.
        let lod_key = HistoryKey {
            viewport: plan.display_rect,
            extent: plan.display_allocation,
            ..key
        };
        let lod_history_valid = !history_reset
            && !reset_geometry
            && entry
                .lod_history
                .is_valid(lod_key, layout_signature, buffer_generation);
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
        entry.history.pending = Some((
            stamp,
            History {
                key,
                clip,
                origin: camera_origin,
                basis,
            },
        ));
        entry.lod_history.pending = Some((stamp, lod_key, layout_signature, buffer_generation));
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass1_active = previous_clip.is_some();
        }
        Ok(())
    }

    pub(in crate::gpu) fn record_hiz(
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
        let r = context.view_plan(id).ok_or(missing_cull_data())?.resolution;
        let region = RegionUniform::try_from(nara_render_core::ImageRegion {
            active: r.render_rect,
            allocation: r.render_allocation,
        })
        .map_err(|_| missing_cull_data())?;
        let pyramid = entry.pyramid.as_mut().ok_or(missing_cull_data())?;
        context.record_scope("3d.hiz.downsample", |context| {
            pyramid.record(context, hiz, (depth.view, residency), multisampled, region)
        });
        Ok(())
    }

    pub(in crate::gpu) fn recover(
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

    pub(in crate::gpu) fn has_previous(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> bool {
        self.recorded_view(context, id).is_ok_and(|entry| {
            entry
                .recorded
                .is_some_and(|(_, stats)| stats.hiz_pass1_active)
        })
    }

    pub(super) fn recorded_view(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult<&CullView> {
        self.views
            .recording(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())
    }
}
