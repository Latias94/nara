use nara_render_core::gpu::mesh_asset::Vertex;
use std::mem::size_of;

use crate::shader::builtin::{VFX, VFX_1X};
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
    pub(super) lit: bool,
    pub(super) mask: bool,
}

impl PipelineKey {
    pub(super) fn admit(
        self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        let target = nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[self.format],
            depth: Some(wgpu::TextureFormat::Depth32Float),
            samples: if self.mask { 1 } else { self.samples },
            vertex_buffers: 1 + u32::from(self.mesh.is_some()),
        };
        let layouts = [Instance::LAYOUT, Vertex::LAYOUT];
        let layouts = &layouts[..1 + usize::from(self.mesh.is_some())];
        let msaa = self.samples > 1;
        if self.lit {
            target.admit_with_vertices(
                gpu,
                "lit CPU effects",
                &[
                    &nara_render_3d::scene_lighting_layout_entries(),
                    &lit_layout(msaa),
                ],
                layouts,
            )
        } else {
            target.admit_with_vertices(
                gpu,
                "nara_3d_vfx",
                &[&view_layout(msaa), &image_layout()],
                layouts,
            )
        }
    }
    pub(super) fn mask(self) -> Self {
        Self {
            format: wgpu::TextureFormat::R8Unorm,
            // ReactiveMask renders against resolved 1x depth even when the scene pass uses MSAA.
            samples: 1,
            lit: false,
            mask: true,
            blend: VfxBlendMode::Alpha,
            ..self
        }
    }
}

pub(super) struct Pipelines {
    shader: wgpu::ShaderModule,
    single: Variant,
    multisampled: Option<Variant>,
    image: wgpu::BindGroupLayout,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pub(super) cache: RenderPipelineCache<PipelineKey>,
}

struct Variant {
    lit: std::sync::OnceLock<wgpu::BindGroupLayout>,
    layout: wgpu::PipelineLayout,
    view: wgpu::BindGroupLayout,
}

impl Variant {
    fn lit_group_layout(&self, device: &wgpu::Device, msaa: bool) -> &wgpu::BindGroupLayout {
        self.lit.get_or_init(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("lit CPU effects"),
                entries: &lit_layout(msaa),
            })
        })
    }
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
        Self {
            layout,
            view,
            lit: Default::default(),
        }
    }
}

impl Pipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        per_sample: bool,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let image = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_vfx_image"),
            entries: &image_layout(),
        });
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_3d_vfx"),
                source: wgpu::ShaderSource::Wgsl(
                    (if per_sample { VFX() } else { VFX_1X() }).into(),
                ),
            }),
            single: Variant::new(device, &image, false),
            multisampled: per_sample.then(|| Variant::new(device, &image, true)),
            image,
            pipeline_cache: cache.cloned(),
            cache: RenderPipelineCache::new(device, 64),
        }
    }

    pub(super) fn get(
        &mut self,
        key: PipelineKey,
        lighting: Option<&wgpu::BindGroupLayout>,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let msaa = key.samples > 1;
        crate::gpu::common::admit_samples(key.samples, self.multisampled.is_some())?;
        let variant = if msaa {
            self.multisampled.as_ref().unwrap_or(&self.single)
        } else {
            &self.single
        };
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
                let (entry, fragment) = if key.mask {
                    (
                        if key.mesh.is_some() {
                            "vs_vfx_mesh"
                        } else {
                            "vs_vfx_quad"
                        },
                        "fs_vfx_mask",
                    )
                } else if key.lit {
                    (
                        match (key.mesh.is_some(), msaa) {
                            (true, true) => "vs_lit_vfx_mesh_msaa",
                            (true, false) => "vs_lit_vfx_mesh",
                            (false, true) => "vs_lit_vfx_quad_msaa",
                            (false, false) => "vs_lit_vfx_quad",
                        },
                        match (key.blend, msaa) {
                            (VfxBlendMode::Additive, true) => "fs_lit_additive_msaa",
                            (VfxBlendMode::Additive, false) => "fs_lit_additive",
                            (_, true) => "fs_lit_vfx_msaa",
                            (_, false) => "fs_lit_vfx",
                        },
                    )
                } else {
                    (
                        entry,
                        match (key.blend, msaa) {
                            (VfxBlendMode::Additive, true) => "fs_vfx_additive_msaa",
                            (VfxBlendMode::Additive, false) => "fs_vfx_additive",
                            (_, true) => "fs_vfx_msaa",
                            (_, false) => "fs_vfx",
                        },
                    )
                };
                let lit_layout = if key.lit {
                    Some(
                        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                            label: Some("lit CPU effects"),
                            bind_group_layouts: &[
                                Some(lighting.ok_or(WgpuRenderError::InvalidTarget(
                                    "missing lighting layout",
                                ))?),
                                Some(variant.lit_group_layout(device, msaa)),
                            ],
                            immediate_size: 0,
                        }),
                    )
                } else {
                    None
                };
                let pipeline = RasterPipeline {
                    vertex: (&self.shader, entry),
                    layout: Some(lit_layout.as_ref().unwrap_or(&variant.layout)),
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
                    samples: if key.mask { 1 } else { key.samples },
                    cache: pipeline_cache,
                    ..RasterPipeline::fullscreen(
                        "nara_3d_vfx",
                        &self.shader,
                        fragment,
                        &[Some(wgpu::ColorTargetState {
                            blend: Some(if key.mask {
                                let max = wgpu::BlendComponent {
                                    src_factor: wgpu::BlendFactor::One,
                                    dst_factor: wgpu::BlendFactor::One,
                                    operation: wgpu::BlendOperation::Max,
                                };
                                wgpu::BlendState {
                                    color: max,
                                    alpha: max,
                                }
                            } else {
                                blend_state(key.blend)
                            }),
                            ..key.format.into()
                        })],
                    )
                }
                .create(device);
                Ok((pipeline, ()))
            })
            .map(|(pipeline, ())| pipeline)
    }

    fn variant(&self, depth: &wgpu::TextureView) -> &Variant {
        if depth.texture().sample_count() > 1 {
            self.multisampled.as_ref().unwrap_or(&self.single)
        } else {
            &self.single
        }
    }
    pub(super) fn single_view_layout(&self) -> &wgpu::BindGroupLayout {
        &self.single.view
    }

    pub(super) fn view_group(
        &self,
        device: &wgpu::Device,
        buffer: &wgpu::Buffer,
        depth: &wgpu::TextureView,
        atmosphere: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        view_group_with_layout(device, &self.variant(depth).view, buffer, depth, atmosphere)
    }

    pub(super) fn lit_group(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        buffer: &wgpu::Buffer,
        depth: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        bind_group(
            device,
            "lit CPU effects",
            self.variant(depth)
                .lit_group_layout(device, depth.texture().sample_count() > 1),
            &[
                texture_binding(0, texture),
                sampler_binding(1, sampler),
                buffer_binding(2, buffer, 0, uniform_size()),
                texture_binding(3, depth),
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

pub(super) fn view_group_with_layout(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffer: &wgpu::Buffer,
    depth: &wgpu::TextureView,
    atmosphere: &wgpu::TextureView,
) -> wgpu::BindGroup {
    bind_group(
        device,
        "nara_3d_vfx_view",
        layout,
        &[
            buffer_binding(0, buffer, 0, uniform_size()),
            texture_binding(1, depth),
            nara_render_3d::view_fog::froxel_lut_entry(21, atmosphere),
        ],
    )
}

pub(super) fn view_layout(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 3] {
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
        nara_render_3d::view_fog::froxel_lut_layout(21),
    ]
}

pub(super) fn image_layout() -> [wgpu::BindGroupLayoutEntry; 2] {
    [texture_layout_entry(0), sampler_layout_entry(1)]
}

fn uniform_size() -> Option<wgpu::BufferSize> {
    wgpu::BufferSize::new(size_of::<ViewUniform>() as u64)
}

pub(super) fn lit_layout(msaa: bool) -> [wgpu::BindGroupLayoutEntry; 4] {
    let [image, sampler] = image_layout();
    let [uniform, depth, _] = view_layout(msaa);
    [
        image,
        sampler,
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            ..uniform
        },
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            ..depth
        },
    ]
}
