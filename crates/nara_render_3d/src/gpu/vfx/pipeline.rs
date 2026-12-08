use std::mem::size_of;

use crate::shader::builtin::{PBR_VFX, PBR_VFX_MSAA};
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
};

use crate::vfx::VfxBlendMode;

use super::{
    super::{mesh::Vertex, pipeline::DEPTH_FORMAT},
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
                let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("nara_3d_vfx"),
                    layout: Some(&variant.layout),
                    vertex: wgpu::VertexState {
                        module: &variant.shader,
                        entry_point: Some(entry),
                        compilation_options: Default::default(),
                        buffers: &buffers[..buffer_count],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &variant.shader,
                        entry_point: Some("fs_vfx"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: key.format,
                            blend: Some(blend_state(key.blend)),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: key.mesh.unwrap_or(wgpu::PrimitiveTopology::TriangleList),
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: DEPTH_FORMAT,
                        depth_write_enabled: Some(false),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: wgpu::MultisampleState {
                        count: key.samples,
                        ..Default::default()
                    },
                    multiview_mask: None,
                    cache: None,
                });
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
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_vfx_view"),
            layout: &self.variants[usize::from(depth.texture().sample_count() > 1)].view,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: uniform_size(),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(depth),
                },
            ],
        })
    }

    pub(super) fn image_group(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_vfx_image"),
            layout: &self.image,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(texture),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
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

fn uniform_size() -> Option<wgpu::BufferSize> {
    wgpu::BufferSize::new(size_of::<ViewUniform>() as u64)
}
