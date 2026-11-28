use std::{borrow::Cow, mem::size_of};

use nara_asset::model::MeshTopology;
use nara_render_core::gpu::{
    RenderPipelineCache, WgpuRenderError, sampler_layout_entry, texture_layout_entry,
    validate_custom_pipeline,
};

use crate::{Material3d, material::STOCK_SHADER};

use super::{
    material::{Alpha, TEXTURE_SLOTS},
    mesh::Vertex,
    scene::{DrawData, LightData, ViewData},
};

pub(super) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MeshPipeline {
    pub(super) topology: wgpu::PrimitiveTopology,
    pub(super) alpha: Alpha,
    pub(super) double_sided: bool,
    pub(super) reflected: bool,
}

impl MeshPipeline {
    pub(super) fn topology(topology: MeshTopology) -> wgpu::PrimitiveTopology {
        match topology {
            MeshTopology::TriangleList => wgpu::PrimitiveTopology::TriangleList,
            MeshTopology::LineList => wgpu::PrimitiveTopology::LineList,
            MeshTopology::PointList => wgpu::PrimitiveTopology::PointList,
        }
    }

    fn primitive(self) -> wgpu::PrimitiveState {
        wgpu::PrimitiveState {
            topology: self.topology,
            front_face: if self.reflected {
                wgpu::FrontFace::Cw
            } else {
                wgpu::FrontFace::Ccw
            },
            cull_mode: (!self.double_sided
                && self.topology == wgpu::PrimitiveTopology::TriangleList)
                .then_some(wgpu::Face::Back),
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PipelineKind {
    Mesh(MeshPipeline, wgpu::TextureFormat, Option<[u8; 32]>),
    Sky(wgpu::TextureFormat),
    Shadow(MeshPipeline),
}

pub(super) struct Pipelines {
    shader: wgpu::ShaderModule,
    mesh_pipeline_layout: wgpu::PipelineLayout,
    sky_pipeline_layout: wgpu::PipelineLayout,
    shadow_pipeline_layout: wgpu::PipelineLayout,
    pub(super) view_layout: wgpu::BindGroupLayout,
    pub(super) geometry_layout: wgpu::BindGroupLayout,
    pub(super) material_layout: wgpu::BindGroupLayout,
    pub(super) shadow_camera_layout: wgpu::BindGroupLayout,
    pub(super) shadow_sampler: wgpu::Sampler,
    entries: RenderPipelineCache<PipelineKind>,
}

impl Pipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        const BOTH: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX_FRAGMENT;
        const VERTEX: wgpu::ShaderStages = wgpu::ShaderStages::VERTEX;
        const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let view_layout = layout(
            "nara_3d_view",
            &[
                buffer_entry::<ViewData>(0, BOTH, wgpu::BufferBindingType::Uniform),
                storage_entry::<LightData>(1, FRAGMENT),
                texture_layout_entry(2),
                sampler_layout_entry(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        );
        let geometry_layout = layout(
            "nara_3d_geometry",
            &[
                storage_entry::<DrawData>(0, BOTH),
                storage_entry::<[[f32; 4]; 4]>(1, VERTEX),
            ],
        );
        let material_entries: [wgpu::BindGroupLayoutEntry; TEXTURE_SLOTS * 2] =
            std::array::from_fn(|index| {
                if index.is_multiple_of(2) {
                    texture_layout_entry(index as u32)
                } else {
                    sampler_layout_entry(index as u32)
                }
            });
        let material_layout = layout("nara_3d_material", &material_entries);
        let shadow_camera_layout = layout(
            "nara_3d_shadow_camera",
            &[buffer_entry::<[[f32; 4]; 4]>(
                6,
                VERTEX,
                wgpu::BufferBindingType::Uniform,
            )],
        );
        let mesh_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_mesh"),
            bind_group_layouts: &[
                Some(&view_layout),
                Some(&geometry_layout),
                Some(&material_layout),
            ],
            immediate_size: 0,
        });
        let sky_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_3d_sky"),
            bind_group_layouts: &[Some(&view_layout)],
            immediate_size: 0,
        });
        let shadow_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_3d_shadow"),
                bind_group_layouts: &[
                    Some(&shadow_camera_layout),
                    Some(&geometry_layout),
                    Some(&material_layout),
                ],
                immediate_size: 0,
            });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_3d_shadow_compare"),
            compare: Some(wgpu::CompareFunction::GreaterEqual),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_pbr"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(STOCK_SHADER)),
        });
        Self {
            shader,
            mesh_pipeline_layout,
            sky_pipeline_layout,
            shadow_pipeline_layout,
            view_layout,
            geometry_layout,
            material_layout,
            shadow_camera_layout,
            shadow_sampler,
            entries: RenderPipelineCache::new(device, 128),
        }
    }

    pub(super) fn mesh(
        &mut self,
        key: MeshPipeline,
        format: wgpu::TextureFormat,
        frame: u64,
        custom: Option<&Material3d>,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(
            PipelineKind::Mesh(key, format, custom.map(Material3d::digest)),
            frame,
            custom,
        )
    }

    pub(super) fn sky(
        &mut self,
        format: wgpu::TextureFormat,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Sky(format), frame, None)
    }

    pub(super) fn shadow(
        &mut self,
        key: MeshPipeline,
        frame: u64,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        self.get(PipelineKind::Shadow(key), frame, None)
    }

    fn get(
        &mut self,
        kind: PipelineKind,
        frame: u64,
        custom: Option<&Material3d>,
    ) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
        let (pipeline, ()) = self.entries.get_or_try_create(kind, frame, |device| {
            let (layout, vertex, fragment, primitive, write, compare, target) = match kind {
                PipelineKind::Mesh(key, format, _) => (
                    &self.mesh_pipeline_layout,
                    "vs_mesh",
                    Some(match key.alpha {
                        Alpha::Opaque => "fs_opaque",
                        Alpha::Mask => "fs_mask",
                        Alpha::Blend => "fs_blend",
                    }),
                    key.primitive(),
                    key.alpha != Alpha::Blend,
                    wgpu::CompareFunction::GreaterEqual,
                    Some(color_target(format, key.alpha == Alpha::Blend)),
                ),
                PipelineKind::Sky(format) => (
                    &self.sky_pipeline_layout,
                    "vs_sky",
                    Some("fs_sky"),
                    wgpu::PrimitiveState::default(),
                    false,
                    wgpu::CompareFunction::Always,
                    Some(color_target(format, true)),
                ),
                PipelineKind::Shadow(key) => (
                    &self.shadow_pipeline_layout,
                    "vs_shadow",
                    (key.alpha == Alpha::Mask).then_some("fs_shadow_mask"),
                    key.primitive(),
                    true,
                    wgpu::CompareFunction::GreaterEqual,
                    None,
                ),
            };
            let mesh_buffers = [Some(Vertex::LAYOUT)];
            let has_color = target.is_some();
            let targets = [target];
            let create = |shader: &wgpu::ShaderModule| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("nara_3d_pbr"),
                    layout: Some(layout),
                    vertex: wgpu::VertexState {
                        module: shader,
                        entry_point: Some(vertex),
                        compilation_options: Default::default(),
                        buffers: if matches!(kind, PipelineKind::Sky(_)) {
                            &[]
                        } else {
                            &mesh_buffers
                        },
                    },
                    primitive,
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: DEPTH_FORMAT,
                        depth_write_enabled: Some(write),
                        depth_compare: Some(compare),
                        stencil: Default::default(),
                        bias: if matches!(kind, PipelineKind::Shadow(_)) {
                            wgpu::DepthBiasState {
                                constant: -1,
                                slope_scale: -1.5,
                                clamp: 0.0,
                            }
                        } else {
                            Default::default()
                        },
                    }),
                    multisample: Default::default(),
                    fragment: fragment.map(|entry_point| wgpu::FragmentState {
                        module: shader,
                        entry_point: Some(entry_point),
                        compilation_options: Default::default(),
                        targets: if has_color { &targets } else { &[] },
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
            let pipeline = if let Some(custom) = custom {
                validate_custom_pipeline(device, || {
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("nara_custom_material_3d"),
                        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(custom.source())),
                    });
                    create(&shader)
                })?
            } else {
                create(&self.shader)
            };
            Ok((pipeline, ()))
        })?;
        Ok(pipeline)
    }
}

fn color_target(format: wgpu::TextureFormat, blend: bool) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format,
        blend: blend.then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn storage_entry<T>(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    buffer_entry::<T>(
        binding,
        visibility,
        wgpu::BufferBindingType::Storage { read_only: true },
    )
}

fn buffer_entry<T>(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(size_of::<T>() as u64),
        },
        count: None,
    }
}
