//! Device-scoped layouts, shadow resources and format-specific render pipelines.

use super::mesh::vertex_layout;
use nara::render_wgpu::{RasterPipeline, RenderPassContext, depth_state, wgpu};
use std::collections::HashMap;

pub(super) struct PipelineCache {
    pub(super) scene_bgl: wgpu::BindGroupLayout,
    pub(super) shadow_bgl: wgpu::BindGroupLayout,
    pub(super) shadow_sampler: wgpu::Sampler,
    pub(super) dummy_shadow_view: wgpu::TextureView,
    pub(super) shadow_pipeline: wgpu::RenderPipeline,
    sky_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    cel_pipelines: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    viewport_resets: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    outline_pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    shader: wgpu::ShaderModule,
}

impl PipelineCache {
    pub(super) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let dummy_shadow = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("toon_shrine.dummy_shadow"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let dummy_shadow_view = dummy_shadow.create_view(&wgpu::TextureViewDescriptor::default());
        let device = context.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("toon_shrine.shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("toon.wgsl").into()),
        });
        let scene_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("toon_shrine.scene_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let shadow_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("toon_shrine.shadow_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
                    count: None,
                },
            ],
        });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("toon_shrine.shadow_cmp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });

        let shadow_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("toon_shrine.shadow_pl"),
            bind_group_layouts: &[Some(&scene_bgl)],
            immediate_size: 0,
        });
        let shadow_pipeline = nara::render_wgpu::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some("toon_shrine.shadow_pipeline"),
                layout: Some(&shadow_pl),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_shadow"),
                    compilation_options: Default::default(),
                    buffers: &[Some(vertex_layout())],
                },
                fragment: None,
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: Some(wgpu::Face::Back),
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: Default::default(),
                    bias: wgpu::DepthBiasState {
                        constant: 2,
                        slope_scale: 1.5,
                        clamp: 0.0,
                    },
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            },
        );

        Self {
            scene_bgl,
            shadow_bgl,
            shadow_sampler,
            dummy_shadow_view,
            shadow_pipeline,
            sky_pipelines: HashMap::new(),
            cel_pipelines: HashMap::new(),
            viewport_resets: HashMap::new(),
            outline_pipelines: HashMap::new(),
            shader,
        }
    }

    pub(super) fn sky_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        self.sky_pipelines.entry(format).or_insert_with(|| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("toon_shrine.sky_pl"),
                bind_group_layouts: &[Some(&self.scene_bgl)],
                immediate_size: 0,
            });
            nara::render_wgpu::GpuContext::create_render_pipeline(
                device,
                &wgpu::RenderPipelineDescriptor {
                    label: Some("toon_shrine.sky_pipeline"),
                    layout: Some(&pl),
                    vertex: wgpu::VertexState {
                        module: &self.shader,
                        entry_point: Some("vs_sky"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.shader,
                        entry_point: Some("fs_sky"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                },
            )
        })
    }

    pub(super) fn viewport_reset(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        with_normals: bool,
    ) -> &wgpu::RenderPipeline {
        self.viewport_resets
            .entry((format, with_normals))
            .or_insert_with(|| {
                let colors = [
                    Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::empty(),
                    }),
                    Some(wgpu::TextureFormat::Rgba16Float.into()),
                ];
                let (fragment, targets) = if with_normals {
                    ("fs_reset_depth_normal", &colors[..])
                } else {
                    ("fs_reset_depth", &colors[..1])
                };
                RasterPipeline {
                    vertex: (&self.shader, "vs_sky"),
                    depth: Some(depth_state(
                        wgpu::TextureFormat::Depth32Float,
                        true,
                        wgpu::CompareFunction::Always,
                    )),
                    ..RasterPipeline::fullscreen(
                        "toon.viewport_reset",
                        &self.shader,
                        fragment,
                        targets,
                    )
                }
                .create(device)
            })
    }

    pub(super) fn cel_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        with_normals: bool,
    ) -> &wgpu::RenderPipeline {
        self.cel_pipelines
            .entry((format, with_normals))
            .or_insert_with(|| {
                let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("toon_shrine.cel_pl"),
                    bind_group_layouts: &[Some(&self.scene_bgl), Some(&self.shadow_bgl)],
                    immediate_size: 0,
                });
                let mut targets = vec![Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })];
                if with_normals {
                    targets.push(Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    }));
                }
                nara::render_wgpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some("toon_shrine.cel_pipeline"),
                        layout: Some(&pl),
                        vertex: wgpu::VertexState {
                            module: &self.shader,
                            entry_point: Some("vs_cel"),
                            compilation_options: Default::default(),
                            buffers: &[Some(vertex_layout())],
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &self.shader,
                            entry_point: Some(if with_normals {
                                "fs_cel_mrt"
                            } else {
                                "fs_cel_only"
                            }),
                            compilation_options: Default::default(),
                            targets: &targets,
                        }),
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleList,
                            cull_mode: Some(wgpu::Face::Back),
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: wgpu::TextureFormat::Depth32Float,
                            depth_write_enabled: Some(true),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: Default::default(),
                        multiview_mask: None,
                        cache: None,
                    },
                )
            })
    }

    pub(super) fn outline_pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        self.outline_pipelines.entry(format).or_insert_with(|| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("toon_shrine.outline_pl"),
                bind_group_layouts: &[Some(&self.scene_bgl)],
                immediate_size: 0,
            });
            nara::render_wgpu::GpuContext::create_render_pipeline(
                device,
                &wgpu::RenderPipelineDescriptor {
                    label: Some("toon_shrine.outline_pipeline"),
                    layout: Some(&pl),
                    vertex: wgpu::VertexState {
                        module: &self.shader,
                        entry_point: Some("vs_outline"),
                        compilation_options: Default::default(),
                        buffers: &[Some(vertex_layout())],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.shader,
                        entry_point: Some("fs_outline"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        // Inverted-hull technique: draw extruded backfaces behind the front silhouette!
                        cull_mode: Some(wgpu::Face::Front),
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                },
            )
        })
    }
}
