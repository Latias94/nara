use nara_render_core::gpu::mesh_asset::{index_ranges, primitive_topology};
use std::{collections::HashMap, mem::size_of, ops::Range, sync::Arc};

use nara_asset::{
    image::{ImageAsset, SamplerDescriptor},
    model::MeshAsset,
};
use nara_render_core::{
    ExtractedView,
    gpu::{
        GpuMesh, RenderPassContext, RenderTargetView, ResidencyBindGroupCache, WgpuRenderError,
        validate_viewport,
    },
};

use crate::vfx::{VfxBlendMode, VfxScene, VfxStyle};

use nara_render_3d::{EffectView3d, SortedTransparency3d};

mod geometry;
pub(super) mod gpu_particles;
#[cfg(test)]
#[path = "../../tests/unit/gpu/vfx/layouts.rs"]
mod layouts;
mod pipeline;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/vfx/tests.rs"]
mod tests;

use geometry::{Instance, ViewInstances, ViewUniform};
use pipeline::{PipelineKey, Pipelines};

const CACHE_FRAMES: u64 = 3;
const RETAIN_IMAGES: usize = 1_024;
const MAX_IMAGES: usize = 8_192;

#[derive(Default)]
pub(super) struct GpuVfx {
    gpu: Option<DeviceVfx>,
    view: ViewInstances,
    bytes: Vec<u8>,
    commands: Vec<DrawCommand>,
    cursor: Option<DrawCursor>,
}

impl GpuVfx {
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.abort_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.view_groups.begin_frame();
            gpu.images.begin_frame(frame);
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.cursor = None;
        self.commands.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.abort_frame();
        self.gpu = None;
    }

    /// Prepares depth-ordered effects for the scene's shared transparent pass.
    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &VfxScene,
        view: EffectView3d<'_>,
        color: RenderTargetView<'_>,
        depth: RenderTargetView<'_>,
        depth_residency: Option<nara_render_core::gpu::GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
        self.abort_frame();
        let EffectView3d {
            view,
            visibility,
            jitter,
            fog,
            frame,
        } = view;
        let samples = validate_target(view, color, depth)?;
        let uniform = self.view.prepare(scene, (view, visibility, jitter), fog)?;
        if self.view.items.is_empty() {
            return Ok(None);
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *context.device)
        {
            self.clear_caches();
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| DeviceVfx::new(context.device));

        self.bytes.clear();
        self.bytes
            .try_reserve(size_of::<ViewUniform>() + self.view.items.len() * size_of::<Instance>())
            .map_err(|_| WgpuRenderError::Capacity("3D VFX frame buffer"))?;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&uniform));
        for item in &self.view.items {
            self.bytes
                .extend_from_slice(bytemuck::bytes_of(&item.instance));
        }
        let (buffer, buffer_alloc) = context.upload_buffer_with_allocation(
            "nara_3d_vfx_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::VERTEX,
            &self.bytes,
        )?;
        let view_group = gpu.view_groups.optional(
            (buffer.clone(), depth.view.clone()),
            [Some(buffer_alloc), depth_residency],
            || {
                gpu.pipelines
                    .view_group(context.device, &buffer, depth.view)
            },
        );
        let commands = gpu.prepare_commands(
            context,
            scene,
            (color.format, samples),
            &self.view,
            &mut self.commands,
            frame,
        );
        if let Err(error) = commands {
            self.commands.clear();
            return Err(error);
        }

        self.cursor = Some(DrawCursor {
            group: view_group,
            buffer,
            next_item: 0,
            next_command: 0,
        });
        Ok(Some(self))
    }
}

struct DrawCursor {
    group: wgpu::BindGroup,
    buffer: wgpu::Buffer,
    next_item: usize,
    next_command: usize,
}

impl SortedTransparency3d for GpuVfx {
    fn instance_count(&self) -> usize {
        self.view.items.len()
    }

    fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, depth: f32) -> usize {
        let cursor = self.cursor.as_mut().expect("prepared transparency draws");
        let end = cursor.next_item
            + self.view.items[cursor.next_item..].partition_point(|item| item.depth > depth);
        if end == cursor.next_item {
            return 0;
        }
        pass.set_bind_group(0, &cursor.group, &[]);
        pass.set_vertex_buffer(
            0,
            cursor
                .buffer
                .slice(size_of::<ViewUniform>() as u64..self.bytes.len() as u64),
        );
        let mut draws = 0;
        while cursor.next_item < end {
            let command = &self.commands[cursor.next_command];
            let command_end = end.min(command.instances.end as usize);
            draws += command.draw(pass, cursor.next_item as u32..command_end as u32);
            cursor.next_item = command_end;
            if command_end == command.instances.end as usize {
                cursor.next_command += 1;
            }
        }
        draws
    }
}

fn validate_target(
    view: &ExtractedView,
    color: RenderTargetView<'_>,
    depth: RenderTargetView<'_>,
) -> Result<u32, WgpuRenderError> {
    validate_viewport(view.viewport, color.extent)?;
    let texture = depth.view.texture();
    let samples = color.view.texture().sample_count();
    if depth.format != wgpu::TextureFormat::Depth32Float
        || depth.extent != color.extent
        || texture.sample_count() != samples
        || !matches!(samples, 1 | 4)
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "3D VFX requires matching color and sampleable Depth32Float",
        ));
    }
    Ok(samples)
}

struct DeviceVfx {
    device: wgpu::Device,
    pipelines: Pipelines,
    view_groups: ResidencyBindGroupCache<(wgpu::Buffer, wgpu::TextureView)>,
    images: ImageGroups<wgpu::TextureView, wgpu::BindGroup>,
}

// The view identity includes the actual upload (including fallback and hot reload).
// Preserve a large working set across consecutive submissions without rebuilding it.
struct ImageGroups<K, V> {
    entries: HashMap<K, (V, u64)>,
    full_at: Option<u64>,
}

impl<K: Eq + std::hash::Hash, V: Clone> ImageGroups<K, V> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            full_at: None,
        }
    }

    fn begin_frame(&mut self, frame: u64) {
        let mut excess = self.entries.len().saturating_sub(RETAIN_IMAGES);
        self.entries.retain(|_, (_, used)| {
            let age = frame.saturating_sub(*used);
            if age > CACHE_FRAMES || (age > 1 && excess > 0) {
                excess = excess.saturating_sub(1);
                return false;
            }
            true
        });
    }

    fn get(&mut self, key: &K, frame: u64, create: impl FnOnce() -> V) -> V
    where
        K: Clone,
    {
        if let Some((group, used)) = self.entries.get_mut(key) {
            *used = frame;
            return group.clone();
        }
        let group = create();
        if self.entries.len() == MAX_IMAGES && self.full_at != Some(frame) {
            self.entries.retain(|_, (_, used)| *used == frame);
            self.full_at = Some(frame);
        }
        if self.entries.len() < MAX_IMAGES {
            self.entries.insert(key.clone(), (group.clone(), frame));
        }
        group
    }
}

impl DeviceVfx {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: Pipelines::new(device),
            view_groups: ResidencyBindGroupCache::default(),
            images: ImageGroups::new(),
        }
    }

    fn prepare_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &VfxScene,
        (format, samples): (wgpu::TextureFormat, u32),
        view: &ViewInstances,
        commands: &mut Vec<DrawCommand>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        commands.clear();
        let mut start = 0;
        while start < view.items.len() {
            let style_index = view.items[start].style;
            let style = &scene.styles[style_index];
            let compatible = view.items[start + 1..]
                .iter()
                .take_while(|item| same_style(style, &scene.styles[item.style]))
                .count();
            let end = start + 1 + compatible;
            let pipeline = self.pipelines.get(
                PipelineKey {
                    format,
                    samples,
                    blend: style.blend,
                    mesh: style
                        .mesh
                        .as_ref()
                        .map(|mesh| primitive_topology(mesh.topology())),
                },
                frame,
            )?;
            let image = self.image(context, style.image.as_ref(), frame)?;
            let mesh = style
                .mesh
                .as_ref()
                .map(|mesh| {
                    context
                        .mesh_buffers(mesh)
                        .map(|gpu| (gpu, Arc::clone(mesh)))
                })
                .transpose()?;
            commands.push(DrawCommand {
                instances: start as u32..end as u32,
                image,
                mesh,
                pipeline,
            });
            start = end;
        }
        Ok(())
    }

    fn image(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let view = match image {
            Some(image) => context.sampled_image(image)?,
            None => context.white_image()?,
        };
        Ok(self.images.get(&view, frame, || {
            let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
            self.pipelines.image_group(context.device, &view, &sampler)
        }))
    }
}

fn same_style(a: &VfxStyle, b: &VfxStyle) -> bool {
    a.blend == b.blend
        && a.image.as_ref().map(ImageAsset::content_hash)
            == b.image.as_ref().map(ImageAsset::content_hash)
        && match (&a.mesh, &b.mesh) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
}

struct DrawCommand {
    instances: Range<u32>,
    image: wgpu::BindGroup,
    mesh: Option<(GpuMesh, Arc<MeshAsset>)>,
    pipeline: wgpu::RenderPipeline,
}

impl DrawCommand {
    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, instances: Range<u32>) -> usize {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(1, &self.image, &[]);
        if let Some((mesh, source)) = &self.mesh {
            let Some(indices) = &mesh.indices else {
                return 0;
            };
            pass.set_vertex_buffer(1, mesh.vertex_buffer.slice(..));
            pass.set_index_buffer(indices.buffer.slice(..), indices.format);
            let mut draws = 0;
            for range in index_ranges(source) {
                pass.draw_indexed(range, 0, instances.clone());
                draws += 1;
            }
            draws
        } else {
            pass.draw(0..6, instances);
            1
        }
    }
}

fn blend_state(blend: VfxBlendMode) -> wgpu::BlendState {
    match blend {
        VfxBlendMode::Alpha => wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        VfxBlendMode::Additive => wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::OVER,
        },
    }
}
