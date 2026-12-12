use nara_render_core::gpu::mesh_asset::{
    MeshKey, Vertex, index_ranges, mesh_upload, pack_vertices,
};
use std::{collections::HashMap, mem::size_of, ops::Range, sync::Arc};

use super::schedule::texture;
use nara_asset::image::{ImageAsset, ImageContentHash, SamplerDescriptor};
use nara_render_core::{
    ExtractedView,
    gpu::{
        GpuMesh, GpuMeshCache, RenderPassContext, RenderTargetView, ViewPassResources,
        WgpuRenderError,
    },
};
use nara_render_data::RenderLayers;

use crate::vfx::{VfxBlendMode, VfxScene, VfxStyle};

use super::{
    fog::ViewFog,
    pipeline::{DEPTH_FORMAT, MeshPipeline},
    validate_viewport,
};

mod geometry;
pub(super) mod gpu_particles;
mod pipeline;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/vfx/tests.rs"]
mod tests;

use geometry::{Instance, PreparedItem, ViewInstances, ViewUniform};
use pipeline::{PipelineKey, Pipelines};

const CACHE_FRAMES: u64 = 3;
const CACHE_CAPACITY: usize = 256;

#[derive(Default)]
pub(super) struct GpuVfx {
    gpu: Option<DeviceVfx>,
    view: ViewInstances,
    bytes: Vec<u8>,
    commands: Vec<DrawCommand>,
}

impl GpuVfx {
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.abort_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.meshes.prune(frame, CACHE_FRAMES);
            gpu.images
                .retain(|_, group| frame.saturating_sub(group.used) <= CACHE_FRAMES);
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.commands.clear();
    }

    pub(super) fn clear_caches(&mut self) {
        self.abort_frame();
        self.gpu = None;
    }

    /// Prepares depth-ordered effects for the scene's shared transparent pass.
    pub(super) fn prepare<'a>(
        &'a mut self,
        context: &mut RenderPassContext<'_>,
        scene: &'a VfxScene,
        (view, layers, jitter): (&ExtractedView, RenderLayers, crate::ViewJitter3d),
        pass: ViewPassResources<'_>,
        fog: ViewFog,
        frame: u64,
    ) -> Result<Option<VfxDraws<'a>>, WgpuRenderError> {
        if !scene.has_layers(layers) {
            return Ok(None);
        }
        let color = pass.write(texture::COLOR)?.target;
        let depth = pass.read(texture::DEPTH)?.target;
        let samples = validate_target(view, color, depth)?;
        let uniform = self.view.prepare(scene, (view, layers, jitter), fog)?;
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
        let buffer = context.upload_buffer(
            "nara_3d_vfx_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::VERTEX,
            &self.bytes,
        )?;
        let view_group = gpu
            .pipelines
            .view_group(context.device, &buffer, depth.view);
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

        Ok(Some(VfxDraws {
            group: view_group,
            buffer,
            byte_end: self.bytes.len() as u64,
            items: &self.view.items,
            styles: &scene.styles,
            commands: &self.commands,
            next_item: 0,
            next_command: 0,
        }))
    }
}

pub(super) struct VfxDraws<'a> {
    group: wgpu::BindGroup,
    buffer: wgpu::Buffer,
    byte_end: u64,
    items: &'a [PreparedItem],
    styles: &'a [VfxStyle],
    commands: &'a [DrawCommand],
    next_item: usize,
    next_command: usize,
}

impl VfxDraws<'_> {
    pub(super) fn instance_count(&self) -> usize {
        self.items.len()
    }

    pub(super) fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, depth: f32) -> usize {
        let end = self.next_item
            + self.items[self.next_item..].partition_point(|item| item.depth > depth);
        if end == self.next_item {
            return 0;
        }
        pass.set_bind_group(0, &self.group, &[]);
        pass.set_vertex_buffer(
            0,
            self.buffer
                .slice(size_of::<ViewUniform>() as u64..self.byte_end),
        );
        let mut draws = 0;
        while self.next_item < end {
            let command = &self.commands[self.next_command];
            let command_end = end.min(command.instances.end as usize);
            draws += command.draw(
                pass,
                &self.styles[command.style],
                self.next_item as u32..command_end as u32,
            );
            self.next_item = command_end;
            if command_end == command.instances.end as usize {
                self.next_command += 1;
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
    if depth.format != DEPTH_FORMAT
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
    meshes: GpuMeshCache<MeshKey>,
    vertex_scratch: Vec<Vertex>,
    images: HashMap<Option<ImageContentHash>, ImageBinding>,
}

struct ImageBinding {
    view: wgpu::TextureView,
    group: wgpu::BindGroup,
    used: u64,
}

impl DeviceVfx {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            pipelines: Pipelines::new(device),
            meshes: GpuMeshCache::new(device, CACHE_CAPACITY),
            vertex_scratch: Vec::new(),
            images: HashMap::new(),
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
                        .map(|mesh| MeshPipeline::topology(mesh.topology())),
                },
                frame,
            )?;
            let image = self.image(context, style.image.as_ref(), frame)?;
            let mesh = style
                .mesh
                .as_ref()
                .map(|mesh| {
                    let key = MeshKey(Arc::clone(mesh));
                    if let Some(gpu_mesh) = self.meshes.resident(&key, frame) {
                        return Ok(gpu_mesh);
                    }
                    pack_vertices(mesh, &mut self.vertex_scratch);
                    let upload = mesh_upload(mesh, &self.vertex_scratch);
                    self.meshes.get_or_upload(context, key, upload, frame)
                })
                .transpose()?;
            commands.push(DrawCommand {
                style: style_index,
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
        let key = image.map(ImageAsset::content_hash);
        let view = match image {
            Some(image) => context.sampled_image(image)?,
            None => context.white_image()?,
        };
        if let Some(resident) = self.images.get_mut(&key)
            && resident.view == view
        {
            resident.used = frame;
            return Ok(resident.group.clone());
        }
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let group = self.pipelines.image_group(context.device, &view, &sampler);
        if self.images.len() < CACHE_CAPACITY || self.images.contains_key(&key) {
            self.images.insert(
                key,
                ImageBinding {
                    view,
                    group: group.clone(),
                    used: frame,
                },
            );
        }
        Ok(group)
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
    style: usize,
    instances: Range<u32>,
    image: wgpu::BindGroup,
    mesh: Option<GpuMesh>,
    pipeline: wgpu::RenderPipeline,
}

impl DrawCommand {
    fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        style: &VfxStyle,
        instances: Range<u32>,
    ) -> usize {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(1, &self.image, &[]);
        if let Some(mesh) = &self.mesh {
            let Some((indices, source)) = mesh.indices.as_ref().zip(style.mesh.as_ref()) else {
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
