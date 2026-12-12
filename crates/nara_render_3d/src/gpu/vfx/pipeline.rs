use nara_render_core::gpu::mesh_asset::Vertex;
use std::mem::size_of;

use crate::shader::builtin::{PBR_VFX, PBR_VFX_MSAA};
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, bind_group, buffer_binding, sampler_binding,
    sampler_layout_entry, texture_binding, texture_layout_entry,
};

use super::blend_state;
use crate::vfx::VfxBlendMode;

use super::{
    super::pipeline::{DEPTH_FORMAT, RasterPipeline, depth_state},
    geometry::{Instance, ViewUniform},
};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct PipelineKey {
    pub(super) format: wgpu::TextureFormat,
    pub(super) mesh: Option<wgpu::PrimitiveTopology>,
    pub(super) samples: u32,
    pub(super) blend: VfxBlendMode,
}

pub(super) struct Pipelines {
    variants: [Variant; 2],
    image: wgpu::BindGroupLayout,
    cache: RenderPipelineCache<PipelineKey>,
}

struct Variant {
    shader: wgpu::ShaderModule,
    layout: wgpu::PipelineLayout,
    view: wgpu::BindGroupLayout,
}

impl Variant {
    fn new(device: &wgpu::Device, image: &wgpu::BindGroupLayout, multisampled: bool) -> Self {
        let wgsl = if multisampled { PBR_VFX_MSAA } else { PBR_VFX };
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_vfx"),
            source: wgpu::ShaderSource::Wgsl(wgsl.into()),
        });
        let view = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_vfx_view"),
            entries: &[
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
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_vfx"),
            bind_group_layouts: &[Some(&view), Some(image)],
            immediate_size: 0,
        });
        Self {
            shader,
            layout,
            view,
        }
    }
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let image = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_vfx_image"),
            entries: &[texture_layout_entry(0), sampler_layout_entry(1)],
        });
        Self {
            variants: [false, true].map(|msaa| Variant::new(device, &image, msaa)),
            image,
            cache: RenderPipelineCache::new(device, 16),
        }
    }

    pub(super) fn get(
        &mut self,
        key: PipelineKey,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let variant = &self.variants[usize::from(key.samples > 1)];
        self.cache
            .get_or_try_create(key, frame, |device| {
                let buffers = [Some(Instance::LAYOUT), Some(Vertex::LAYOUT)];
                let (entry, buffer_count) = if key.mesh.is_some() {
                    ("vs_vfx_mesh", 2)
                } else {
                    ("vs_vfx_quad", 1)
                };
                let pipeline = RasterPipeline {
                    vertex: (&variant.shader, entry),
                    layout: Some(&variant.layout),
                    buffers: &buffers[..buffer_count],
                    primitive: wgpu::PrimitiveState {
                        topology: key.mesh.unwrap_or(wgpu::PrimitiveTopology::TriangleList),
                        ..Default::default()
                    },
                    depth: Some(depth_state(
                        DEPTH_FORMAT,
                        false,
                        wgpu::CompareFunction::GreaterEqual,
                    )),
                    samples: key.samples,
                    ..RasterPipeline::fullscreen(
                        "nara_3d_vfx",
                        &variant.shader,
                        "fs_vfx",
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

fn uniform_size() -> Option<wgpu::BufferSize> {
    wgpu::BufferSize::new(size_of::<ViewUniform>() as u64)
}
