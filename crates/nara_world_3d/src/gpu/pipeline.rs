use std::collections::HashMap;

use nara_render_3d::RenderFeature3dView;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PipelineKey {
    color: Option<wgpu::TextureFormat>,
    shadow: bool,
    depth_coverage: bool,
    has_scene_lighting: bool,
    depth: wgpu::TextureFormat,
    samples: u32,
}

impl From<&RenderFeature3dView<'_>> for PipelineKey {
    fn from(view: &RenderFeature3dView<'_>) -> Self {
        Self {
            color: Some(view.color_format),
            shadow: false,
            depth_coverage: false,
            has_scene_lighting: false,
            depth: view.depth_format,
            samples: view.sample_count,
        }
    }
}

impl PipelineKey {
    pub(crate) fn with_lighting(mut self, enabled: bool) -> Self {
        self.has_scene_lighting = self.color.is_some() && enabled;
        self
    }
    pub(crate) fn is_shadow(self) -> bool {
        self.shadow
    }

    pub(crate) fn with_depth_coverage(mut self, enabled: bool) -> Self {
        self.depth_coverage = self.color.is_none() && enabled;
        self
    }

    pub(crate) fn foliage_shadow(view: &RenderFeature3dView<'_>, coverage: bool) -> Self {
        Self {
            depth_coverage: coverage,
            ..Self::depth(view, true)
        }
    }
    pub(crate) fn target(&self, vertex_buffers: u32) -> nara_render_core::gpu::PipelineTarget<'_> {
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: self.color.as_slice(),
            depth: Some(self.depth),
            samples: self.samples,
            vertex_buffers,
        }
    }

    pub(crate) fn effect(view: nara_render_3d::EffectPsoView3d) -> Option<Self> {
        Some(Self {
            color: Some(view.color_format),
            shadow: false,
            depth_coverage: false,
            has_scene_lighting: false,
            depth: view.depth_format?,
            samples: view.sample_count,
        })
    }

    pub(crate) fn depth(view: &RenderFeature3dView<'_>, shadow: bool) -> Self {
        Self {
            color: None,
            shadow,
            ..view.into()
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create(
        self,
        device: &wgpu::Device,
        label: &str,
        shader: &wgpu::ShaderModule,
        fragment: &str,
        bindings: &wgpu::PipelineLayout,
        blend: Option<wgpu::BlendState>,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        let targets = self.color.map(|format| wgpu::ColorTargetState {
            format,
            blend,
            write_mask: wgpu::ColorWrites::ALL,
        });
        nara_render_core::gpu::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(bindings),
                vertex: wgpu::VertexState {
                    module: shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: self.depth,
                    depth_write_enabled: Some(blend.is_none()),
                    depth_compare: Some(if blend.is_some() {
                        wgpu::CompareFunction::Always
                    } else {
                        wgpu::CompareFunction::GreaterEqual
                    }),
                    stencil: Default::default(),
                    bias: if self.shadow {
                        wgpu::DepthBiasState {
                            constant: -2,
                            slope_scale: -1.5,
                            clamp: 0.0,
                        }
                    } else {
                        Default::default()
                    },
                }),
                multisample: wgpu::MultisampleState {
                    count: self.samples,
                    ..Default::default()
                },
                fragment: (self.color.is_some() || self.depth_coverage).then_some(
                    wgpu::FragmentState {
                        module: shader,
                        entry_point: Some(if self.depth_coverage {
                            "fs_depth_coverage"
                        } else {
                            fragment
                        }),
                        compilation_options: Default::default(),
                        targets: if self.color.is_some() {
                            std::slice::from_ref(&targets)
                        } else {
                            &[]
                        },
                    },
                ),
                multiview_mask: None,
                cache,
            },
        )
    }
}

pub(crate) struct SurfacePipeline {
    pub(crate) bindings: wgpu::BindGroupLayout,
    world_lighting: Option<wgpu::BindGroupLayout>,
    layout: wgpu::PipelineLayout,
    scene_lighting_layout: Option<wgpu::PipelineLayout>,
    depth_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    blend: Option<wgpu::BlendState>,
}

impl SurfacePipeline {
    pub(crate) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        label: &str,
        shader: &'static str,
        entries: &[wgpu::BindGroupLayoutEntry],
        lighting: &wgpu::BindGroupLayout,
    ) -> Self {
        Self::with_blend(
            device,
            cache,
            label,
            shader_module(device, label, shader),
            entries,
            None,
            Some(lighting),
        )
    }

    pub(super) fn with_blend(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        label: &str,
        shader: wgpu::ShaderModule,
        entries: &[wgpu::BindGroupLayoutEntry],
        blend: Option<wgpu::BlendState>,
        lighting: Option<&wgpu::BindGroupLayout>,
    ) -> Self {
        let bindings = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bindings), lighting][..1 + usize::from(lighting.is_some())],
            immediate_size: 0,
        });
        let depth_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bindings)],
            immediate_size: 0,
        });
        Self {
            bindings,
            world_lighting: lighting.cloned(),
            layout,
            scene_lighting_layout: None,
            depth_layout,
            shader,
            pipeline_cache: cache.cloned(),
            pipelines: HashMap::new(),
            blend,
        }
    }

    pub(super) fn reactive(
        &mut self,
        device: &wgpu::Device,
        key: PipelineKey,
    ) -> wgpu::RenderPipeline {
        let max = wgpu::BlendComponent {
            operation: wgpu::BlendOperation::Max,
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
        };
        self.pipelines
            .entry(key)
            .or_insert_with(|| {
                key.create(
                    device,
                    "cloud reactive",
                    &self.shader,
                    "fs_reactive",
                    &self.layout,
                    Some(wgpu::BlendState {
                        color: max,
                        alpha: max,
                    }),
                    self.pipeline_cache.as_ref(),
                )
            })
            .clone()
    }
    pub(crate) fn resident(&self, key: PipelineKey) -> bool {
        self.pipelines.contains_key(&key)
    }
    pub(crate) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        label: &str,
        key: PipelineKey,
    ) -> wgpu::RenderPipeline {
        self.pipeline_with_scene_lighting(device, label, key, None)
    }

    pub(crate) fn pipeline_with_scene_lighting(
        &mut self,
        device: &wgpu::Device,
        label: &str,
        key: PipelineKey,
        scene_lighting: Option<&wgpu::BindGroupLayout>,
    ) -> wgpu::RenderPipeline {
        let key = key.with_lighting(scene_lighting.is_some());
        if key.color.is_some()
            && let Some(scene_lighting) = scene_lighting
        {
            let bindings = &self.bindings;
            let world_lighting = self.world_lighting.as_ref();
            self.scene_lighting_layout.get_or_insert_with(|| {
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(label),
                    bind_group_layouts: &[
                        Some(bindings),
                        world_lighting,
                        None,
                        Some(scene_lighting),
                    ],
                    immediate_size: 0,
                })
            });
        }
        let layout = if key.color.is_some() {
            if scene_lighting.is_some() {
                self.scene_lighting_layout.as_ref().unwrap_or(&self.layout)
            } else {
                &self.layout
            }
        } else {
            &self.depth_layout
        };
        let shader = &self.shader;
        let blend = self.blend;
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.pipelines
            .entry(key)
            .or_insert_with(|| {
                key.create(
                    device,
                    label,
                    shader,
                    "fs_main",
                    layout,
                    blend,
                    pipeline_cache,
                )
            })
            .clone()
    }
}

pub(crate) fn shader_module(
    device: &wgpu::Device,
    label: &str,
    source: &str,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

pub(crate) fn single_group_compute(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    shader: &wgpu::ShaderModule,
    entry: &'static str,
    entries: &[wgpu::BindGroupLayoutEntry],
) -> wgpu::ComputePipeline {
    let group = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(entry),
        entries,
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(entry),
        bind_group_layouts: &[Some(&group)],
        immediate_size: 0,
    });
    compute_pipeline(device, cache, shader, Some(&layout), entry)
}

pub(crate) fn compute_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    shader: &wgpu::ShaderModule,
    layout: Option<&wgpu::PipelineLayout>,
    entry: &'static str,
) -> wgpu::ComputePipeline {
    nara_render_core::gpu::create_compute_pipeline(
        device,
        &wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout,
            module: shader,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache,
        },
    )
}

#[test]
fn layout_and_depth_variants_do_not_alias() {
    let base = PipelineKey::effect(nara_render_3d::EffectPsoView3d {
        color_format: wgpu::TextureFormat::Rgba16Float,
        depth_format: Some(wgpu::TextureFormat::Depth32Float),
        sample_count: 1,
    })
    .unwrap();
    let depth = PipelineKey {
        color: None,
        ..base
    };
    let keys = std::collections::HashSet::from([
        base,
        base.with_lighting(true),
        depth,
        PipelineKey {
            depth: wgpu::TextureFormat::Depth24Plus,
            ..depth
        },
        PipelineKey {
            depth_coverage: true,
            ..depth
        },
    ]);
    assert_eq!(keys.len(), 5);
}
