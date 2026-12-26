use super::*;
use nara_core::Mat4;
use nara_render_core::gpu::{
    GpuAllocationId, ImageMipDemand, PhysicalImageRevision, bind_group, sampler_binding,
    texture_binding,
};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum Slot {
    Camera,
    Cascade(usize),
    Local(usize),
}
struct Buffers {
    uniform: wgpu::Buffer,
    storage: wgpu::Buffer,
    group: wgpu::BindGroup,
}
impl Buffers {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>, pipes: &Pipelines, size: u64) -> Self {
        let mut create = |size, usage| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let uniform = create(size_of::<Uniform>() as u64, wgpu::BufferUsages::UNIFORM);
        let storage = create(size, wgpu::BufferUsages::STORAGE);
        let group = bind_group(
            gpu.device(),
            "sprite instances",
            &pipes.layouts[0],
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: storage.as_entire_binding(),
                },
            ],
        );
        Self {
            uniform,
            storage,
            group,
        }
    }
}
#[derive(Default)]
pub(super) struct Draws {
    buffers: Option<Buffers>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<pipeline::Lighting>,
    use_lighting: bool,
    batches: Vec<(Range<u32>, wgpu::BindGroup)>,
    ready: bool,
}
type SpriteImageKey = ([wgpu::TextureView; 2], [PhysicalImageRevision; 2]);
type SpriteImageEntry = (wgpu::BindGroup, [Option<GpuAllocationId>; 2], u64);

#[derive(Default)]
pub(super) struct Resources {
    pipes: Option<Pipelines>,
    pub(super) slots: HashMap<(RenderViewId, Slot), Draws>,
    images: HashMap<SpriteImageKey, SpriteImageEntry>,
    frame: u64,
    instances: Vec<SpriteInstanceGpu>,
}
// Match the renderer's reflected-view convention. Shadow winding is independent.
fn reflected(view: &RenderFeature3dView<'_>) -> bool {
    view.view
        .mapping_3d()
        .and_then(|m| m.world_to_view_normal_matrix())
        .map_or_else(
            || view.raster_relative_world_to_clip.determinant(),
            |normal| normal.determinant(),
        )
        .is_sign_negative()
}

pub(super) struct SilhouetteDraw {
    pipeline: wgpu::RenderPipeline,
    instances: wgpu::BindGroup,
    batches: Vec<(Range<u32>, wgpu::BindGroup)>,
}
impl SilhouetteDraw {
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.instances, &[]);
        for (range, group) in &self.batches {
            pass.set_bind_group(1, group, &[]);
            pass.draw(0..6, range.clone());
        }
    }
}
impl Resources {
    // Reuse the camera upload and image groups. Only opted-in instance runs are replayed.
    pub fn silhouette(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        items: &[Item],
    ) -> Option<SilhouetteDraw> {
        let draws = self.slots.get(&(view.view.id, Slot::Camera))?;
        let mut batches = Vec::new();
        for (range, group) in &draws.batches {
            let mut start = range.start;
            for run in items[range.start as usize..range.end as usize]
                .chunk_by(|a, b| a.silhouette_enabled() == b.silhouette_enabled())
            {
                let end = start + run.len() as u32;
                if run[0].silhouette_enabled() {
                    batches.push((start..end, group.clone()));
                }
                start = end;
            }
        }
        if batches.is_empty() {
            return None;
        }
        let pipeline = self.pipes.as_mut()?.pipeline(
            gpu.device(),
            gpu.pipeline_cache(),
            Pass::OccludedSilhouette,
            view.color_format,
            view.sample_count,
            reflected(view),
        );
        gpu.record_draw_calls(batches.len());
        Some(SilhouetteDraw {
            pipeline,
            instances: draws.buffers.as_ref()?.group.clone(),
            batches,
        })
    }
    pub fn retire(&mut self, id: RenderViewId) {
        self.slots.retain(|(view, _), _| *view != id);
    }
    pub fn begin(&mut self, views: &HashMap<RenderViewId, Vec<Item>>) {
        for ((id, _), draws) in &mut self.slots {
            if !views.contains_key(id) {
                continue;
            }
            draws.ready = false;
            draws.use_lighting = false;
            draws.batches.clear();
        }
        self.frame = self.frame.saturating_add(1);
        let frame = self.frame;
        self.images.retain(|_, (_, ids, used)| {
            frame.saturating_sub(*used) <= 2 && ids.iter().flatten().all(|id| id.is_live())
        });
    }
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, id: RenderViewId, slot: Slot) {
        let Some(draws) = self.slots.get(&(id, slot)) else {
            return;
        };
        let (Some(pipeline), Some(buffers)) = (&draws.pipeline, &draws.buffers) else {
            return;
        };
        if draws.batches.is_empty() {
            return;
        }
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &buffers.group, &[]);
        if draws.use_lighting
            && let Some(lighting) = &draws.lighting
        {
            pass.set_bind_group(2, &lighting.group, &[]);
        }
        for (range, group) in &draws.batches {
            pass.set_bind_group(1, group, &[]);
            pass.draw(0..6, range.clone());
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        items: &[Item],
        history: &History,
        kind: Pass,
        slot: Slot,
        shadow: Option<Mat4>,
        board: Option<&ViewBlackboard<'_, '_>>,
    ) -> Result<(), WgpuRenderError> {
        let pipes = self.pipes.get_or_insert_with(|| Pipelines::new(gpu));
        let draws = self.slots.entry((view.view.id, slot)).or_default();
        let samples = if shadow.is_some() {
            1
        } else {
            view.sample_count
        };
        draws.pipeline = Some(pipes.pipeline(
            gpu.device(),
            gpu.pipeline_cache(),
            kind,
            view.color_format,
            samples,
            shadow.is_none() && reflected(view),
        ));
        draws.use_lighting = board.is_some();
        if let Some(board) = board {
            pipes.lighting(gpu, view, board, &mut draws.lighting)?;
        }
        let uniform = Uniform::new(
            view,
            shadow,
            board.and_then(|b| b.get::<ProjectedLightMask>().copied()),
        );
        // All camera passes use the same geometry. Color adds the final lighting data.
        if draws.ready {
            if kind == Pass::Color
                && let Some(buffers) = &draws.buffers
            {
                gpu.write_buffer(&buffers.uniform, 0, bytemuck::bytes_of(&uniform));
            }
            gpu.record_draw_calls(draws.batches.len());
            return Ok(());
        }
        // Inverse projection column Z gives the homogeneous light origin (w=0 for a sun).
        let light = shadow.map(|m| {
            let p = m.inverse().z_axis;
            if p.w == 0. { p } else { p / p.w }
        });
        let origin = view.raster_origin();
        self.instances.clear();
        for batch in items.chunk_by(|a, b| a.key() == b.key()) {
            let start = self.instances.len() as u32;
            for item in batch {
                if matches!(slot, Slot::Local(_)) && !item.sprite.cast_local_shadows {
                    continue;
                }
                let previous = history.previous(
                    item.quad.entity,
                    view.temporal.prev_origin,
                    view.temporal.reset_geometry,
                );
                if let Some(instance) = item.instance(origin, previous, light) {
                    self.instances.push(instance);
                }
            }
            let end = self.instances.len() as u32;
            if start == end {
                continue;
            }
            let mut sampled = |image: &Option<Arc<ImageAsset>>| -> Result<
                (
                    wgpu::TextureView,
                    Option<GpuAllocationId>,
                    PhysicalImageRevision,
                ),
                WgpuRenderError,
            > {
                match image {
                    Some(i) => {
                        // Sprite3d quads sample linear/pixel-art sprites; pin single-mip and small
                        // sprites, and emit screen-space mip demand for multi-mip streamable sheets.
                        if i.mip_level_count() <= 1
                            || i.extent().width.max(i.extent().height) <= 128
                        {
                            gpu.submit_mip_demand(ImageMipDemand::pinned(i.content_hash()));
                        } else {
                            gpu.submit_mip_demand(ImageMipDemand {
                                hash: i.content_hash(),
                                desired_mip: 0,
                                pinned: false,
                                priority: 64,
                            });
                        }
                        let (view, alloc, rev) = gpu.sampled_image_with_residency(i)?;
                        Ok((view, Some(alloc), rev))
                    }
                    None => Ok((gpu.white_image()?, None, PhysicalImageRevision::ZERO)),
                }
            };
            let (albedo_view, albedo_id, albedo_rev) = sampled(&batch[0].quad.image)?;
            let (normal_view, normal_id, normal_rev) = sampled(&batch[0].normal)?;
            let key = ([albedo_view, normal_view], [albedo_rev, normal_rev]);
            let ids = [albedo_id, normal_id];
            let frame = self.frame;
            let (group, _, used) = self.images.entry(key).or_insert_with_key(|(pair, _)| {
                (
                    bind_group(
                        gpu.device(),
                        "sprite images",
                        &pipes.layouts[1],
                        &[
                            texture_binding(0, &pair[0]),
                            texture_binding(1, &pair[1]),
                            sampler_binding(2, &pipes.linear),
                        ],
                    ),
                    ids,
                    frame,
                )
            });
            *used = frame;
            draws.batches.push((start..end, group.clone()));
        }
        if !self.instances.is_empty() {
            let bytes = bytemuck::cast_slice(&self.instances);
            let size = bytes.len() as u64;
            let max = gpu.device().limits().max_storage_buffer_binding_size;
            if size > max {
                return Err(WgpuRenderError::Capacity("3D sprite instances"));
            }
            if draws
                .buffers
                .as_ref()
                .is_some_and(|b| b.storage.size() < size)
            {
                draws.buffers = None;
            }
            let buffers = draws
                .buffers
                .get_or_insert_with(|| Buffers::new(gpu, pipes, size.next_power_of_two().min(max)));
            gpu.write_buffer(&buffers.storage, 0, bytes);
            gpu.write_buffer(&buffers.uniform, 0, bytemuck::bytes_of(&uniform));
        }
        draws.ready = true;
        gpu.record_draw_calls(draws.batches.len());
        Ok(())
    }
}
