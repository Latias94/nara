use super::*;
use nara_core::Mat4;
use nara_render_core::gpu::{bind_group, sampler_binding, texture_binding};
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
    lighting: Option<wgpu::BindGroup>,
    batches: Vec<(Range<u32>, wgpu::BindGroup)>,
    ready: bool,
}
#[derive(Default)]
pub(super) struct Resources {
    pipes: Option<Pipelines>,
    slots: HashMap<(RenderViewId, Slot), Draws>,
    images: HashMap<[wgpu::TextureView; 2], wgpu::BindGroup>,
    instances: Vec<SpriteInstanceGpu>,
}
impl Resources {
    pub fn begin(&mut self, views: &HashMap<RenderViewId, Vec<Item>>, complete: bool) {
        self.slots.retain(|(view, _), draws| {
            draws.ready = false;
            draws.lighting = None;
            draws.batches.clear();
            !complete || views.contains_key(view)
        });
        if self.images.len()
            > views
                .values()
                .map(Vec::len)
                .sum::<usize>()
                .saturating_mul(2)
                .max(32)
        {
            self.images.clear();
        }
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
        if let Some(group) = &draws.lighting {
            pass.set_bind_group(2, group, &[]);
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
        draws.pipeline = Some(pipes.pipeline(gpu.device(), kind, samples));
        draws.lighting = board.map(|b| pipes.lighting(gpu, view, b)).transpose()?;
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
            let mut sampled = |image: &Option<Arc<ImageAsset>>| match image {
                Some(i) => gpu.sampled_image(i),
                None => gpu.white_image(),
            };
            let pair = [sampled(&batch[0].quad.image)?, sampled(&batch[0].normal)?];
            let group = self.images.entry(pair).or_insert_with_key(|pair| {
                bind_group(
                    gpu.device(),
                    "sprite images",
                    &pipes.layouts[1],
                    &[
                        texture_binding(0, &pair[0]),
                        texture_binding(1, &pair[1]),
                        sampler_binding(2, &pipes.linear),
                    ],
                )
            });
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
