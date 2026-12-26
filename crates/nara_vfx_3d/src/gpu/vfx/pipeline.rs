use nara_render_core::gpu::mesh_asset::Vertex;
use std::mem::size_of;

use crate::shader::builtin::VFX;
use nara_render_core::gpu::{
    RasterPipeline, RenderPipelineCache, WgpuRenderError, bind_group, buffer_binding, depth_state,
    sampler_binding, sampler_layout_entry, texture_binding, texture_layout_entry,
};

use super::blend_state;
use crate::vfx::VfxBlendMode;

use super::geometry::{Instance, ViewUniform};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct PipelineKey {
    pub(super) format: wgpu::TextureFormat,
    pub(super) mesh: Option<wgpu::PrimitiveTopology>,
    pub(super) samples: u32,
    pub(super) blend: VfxBlendMode,
}

pub(super) struct Pipelines {
    shader: wgpu::ShaderModule,
    variants: [Variant; 2],
    image: wgpu::BindGroupLayout,
    pipeline_cache: Option<wgpu::PipelineCache>,
    cache: RenderPipelineCache<PipelineKey>,
}

struct Variant {
    layout: wgpu::PipelineLayout,
    view: wgpu::BindGroupLayout,
}

impl Variant {
    fn new(device: &wgpu::Device, image: &wgpu::BindGroupLayout, multisampled: bool) -> Self {
        let view = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_vfx_view"),
            entries: &view_layout(multisampled),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_vfx"),
            bind_group_layouts: &[Some(&view), Some(image)],
            immediate_size: 0,
        });
        Self { layout, view }
    }
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let image = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_vfx_image"),
            entries: &image_layout(),
        });
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_3d_vfx"),
                source: wgpu::ShaderSource::Wgsl(VFX().into()),
            }),
            variants: [false, true].map(|msaa| Variant::new(device, &image, msaa)),
            image,
            pipeline_cache: cache.cloned(),
            cache: RenderPipelineCache::new(device, 16),
        }
    }

    pub(super) fn get(
        &mut self,
        key: PipelineKey,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let msaa = key.samples > 1;
        let variant = &self.variants[usize::from(msaa)];
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.cache
            .get_or_try_create(key, frame, |device| {
                let buffers = [Some(Instance::LAYOUT), Some(Vertex::LAYOUT)];
                let (entry, buffer_count) = match (key.mesh.is_some(), msaa) {
                    (true, true) => ("vs_vfx_mesh_msaa", 2),
                    (true, false) => ("vs_vfx_mesh", 2),
                    (false, true) => ("vs_vfx_quad_msaa", 1),
                    (false, false) => ("vs_vfx_quad", 1),
                };
                let pipeline = RasterPipeline {
                    vertex: (&self.shader, entry),
                    layout: Some(&variant.layout),
                    buffers: &buffers[..buffer_count],
                    primitive: wgpu::PrimitiveState {
                        topology: key.mesh.unwrap_or(wgpu::PrimitiveTopology::TriangleList),
                        ..Default::default()
                    },
                    depth: Some(depth_state(
                        wgpu::TextureFormat::Depth32Float,
                        false,
                        wgpu::CompareFunction::GreaterEqual,
                    )),
                    samples: key.samples,
                    cache: pipeline_cache,
                    ..RasterPipeline::fullscreen(
                        "nara_3d_vfx",
                        &self.shader,
                        if msaa { "fs_vfx_msaa" } else { "fs_vfx" },
                        &[Some(wgpu::ColorTargetState {
                            blend: Some(blend_state(key.blend)),
                            ..key.format.into()
                        })],
                    )
                }
                .create(device);
                Ok((pipeline, ()))
            })
            .map(|(pipeline, ())| pipeline)
    }

    pub(super) fn view_group(
        &self,
        device: &wgpu::Device,
        buffer: &wgpu::Buffer,
        depth: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        bind_group(
            device,
            "nara_3d_vfx_view",
            &self.variants[usize::from(depth.texture().sample_count() > 1)].view,
            &[
                buffer_binding(0, buffer, 0, uniform_size()),
                texture_binding(1, depth),
            ],
        )
    }

    pub(super) fn image_group(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        bind_group(
            device,
            "nara_3d_vfx_image",
            &self.image,
            &[texture_binding(0, texture), sampler_binding(1, sampler)],
        )
    }
}

pub(super) fn view_layout(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 2] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: uniform_size(),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Depth,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled,
            },
            count: None,
        },
    ]
}

pub(super) fn image_layout() -> [wgpu::BindGroupLayoutEntry; 2] {
    [texture_layout_entry(0), sampler_layout_entry(1)]
}

fn uniform_size() -> Option<wgpu::BufferSize> {
    wgpu::BufferSize::new(size_of::<ViewUniform>() as u64)
}
