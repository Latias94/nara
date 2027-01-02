use super::*;

#[derive(PartialEq, Eq, Hash)]
struct WaterPipelineKey {
    target: PipelineKey,
    river: bool,
    reactive: bool,
    msaa_depth_bias: bool,
}

const CUSTOM_PIPELINE_LIMIT: usize = 16;

// Stock variants live for the device lifetime. Only custom hooks participate in LRU
// eviction. Submitted draws hold their own cloned pipeline handles.
struct WaterPipelines<K, V> {
    stock: HashMap<K, V>,
    custom: VecDeque<(K, [u8; 32], V)>,
}

impl<K: Eq + std::hash::Hash, V> WaterPipelines<K, V> {
    fn new() -> Self {
        Self {
            stock: HashMap::new(),
            custom: VecDeque::new(),
        }
    }

    fn get_or_create(&mut self, key: K, hook: Option<[u8; 32]>, create: impl FnOnce() -> V) -> &V {
        let Some(digest) = hook else {
            return self.stock.entry(key).or_insert_with(create);
        };
        let pipeline = if let Some(index) = self
            .custom
            .iter()
            .position(|(k, d, _)| *k == key && *d == digest)
        {
            self.custom.remove(index).unwrap().2
        } else {
            if self.custom.len() == CUSTOM_PIPELINE_LIMIT {
                self.custom.pop_front();
            }
            create()
        };
        self.custom.push_back((key, digest, pipeline));
        &self.custom.back().unwrap().2
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/water_pipelines.rs"]
mod water_pipelines;

pub(in crate::water) struct WaterPipelineCache {
    pub(in crate::water) device: wgpu::Device,
    pub(super) surface_layout: wgpu::BindGroupLayout,
    pub(super) reactive_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    reactive_pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    reactive_shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: WaterPipelines<WaterPipelineKey, wgpu::RenderPipeline>,
    pub(in crate::water) lighting: WorldLighting,
    pub(in crate::water) foam: Option<FoamCompute>,
    pub(in crate::water) wake: Option<crate::water::wake::WakeCompute>,
    pub(in crate::water) ocean_compute: Option<OceanCompute>,
}
impl WaterPipelineCache {
    pub(in crate::water) fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        scene_lighting: &wgpu::BindGroupLayout,
    ) -> Self {
        let lighting = WorldLighting::new(device);
        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(WATER_LABEL),
            entries: &surface_entries(),
        });
        let reactive_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water3d_reactive"),
            entries: &reactive_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(WATER_LABEL),
            bind_group_layouts: &[
                Some(&surface_layout),
                Some(&lighting.layout),
                None,
                Some(scene_lighting),
            ],
            immediate_size: 0,
        });
        let reactive_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_water3d_reactive"),
                bind_group_layouts: &[Some(&reactive_layout)],
                immediate_size: 0,
            });
        Self {
            device: device.clone(),
            surface_layout,
            reactive_layout,
            pipeline_layout,
            reactive_pipeline_layout,
            shader: shader_module(device, WATER_LABEL, WATER_3D()),
            reactive_shader: shader_module(device, "nara_water3d_reactive", WATER_REACTIVE()),
            pipeline_cache: pipeline_cache.cloned(),
            pipelines: WaterPipelines::new(),
            lighting,
            foam: None,
            wake: None,
            ocean_compute: None,
        }
    }
    pub(in crate::water) fn resident(
        &self,
        target: PipelineKey,
        river: bool,
        reactive: bool,
        msaa_depth_bias: bool,
        hook: Option<&crate::water::surface::Shader>,
    ) -> bool {
        let key = WaterPipelineKey {
            target,
            river,
            reactive,
            msaa_depth_bias: reactive && msaa_depth_bias,
        };
        match hook {
            None => self.pipelines.stock.contains_key(&key),
            Some(shader) => self
                .pipelines
                .custom
                .iter()
                .any(|(k, d, _)| *k == key && *d == shader.digest),
        }
    }
    pub(in crate::water) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: EffectPsoView3d,
        river: bool,
        reactive: bool,
        msaa_depth_bias: bool,
        hook: Option<&crate::water::surface::Shader>,
    ) -> wgpu::RenderPipeline {
        let msaa_depth_bias = reactive && msaa_depth_bias;
        let key = WaterPipelineKey {
            target: PipelineKey::effect(view).unwrap(),
            river,
            reactive,
            msaa_depth_bias,
        };
        self.pipelines
            .get_or_create(key, hook.map(|shader| shader.digest), || {
                let custom = (!reactive)
                    .then_some(hook)
                    .flatten()
                    .map(|hook| shader_module(device, WATER_LABEL, hook.source()));
                let shader = if reactive {
                    &self.reactive_shader
                } else {
                    custom.as_ref().unwrap_or(&self.shader)
                };
                let layout = if reactive {
                    &self.reactive_pipeline_layout
                } else {
                    &self.pipeline_layout
                };
                // Reverse-Z positive slope-scaled bias clears `z_max_4x - z_center` when
                // replaying 1x reactive mask against a 4x MSAA max-resolved depth buffer.
                let bias = if msaa_depth_bias {
                    wgpu::DepthBiasState {
                        constant: 2,
                        slope_scale: 1.0,
                        clamp: 0.0,
                    }
                } else {
                    Default::default()
                };
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(if reactive {
                            "nara_water3d_reactive"
                        } else {
                            WATER_LABEL
                        }),
                        layout: Some(layout),
                        vertex: wgpu::VertexState {
                            module: shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: if river {
                                &[Some(crate::water::river::VERTEX_LAYOUT)]
                            } else {
                                &[Some(crate::water::river::GRID_VERTEX_LAYOUT)]
                            },
                        },
                        primitive: Default::default(),
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format.unwrap(),
                            depth_write_enabled: Some(!reactive),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias,
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: shader,
                            entry_point: Some(if !reactive {
                                "fs_main"
                            } else if view.color_format
                                == nara_render_core::gpu::TEMPORAL_VELOCITY_FORMAT
                            {
                                "fs_invalid_motion"
                            } else {
                                "fs_reactive"
                            }),
                            compilation_options: Default::default(),
                            targets: &[Some(water_target(view.color_format, reactive))],
                        }),
                        multiview_mask: None,
                        cache: self.pipeline_cache.as_ref(),
                    },
                )
            })
            .clone()
    }
}

fn water_target(format: wgpu::TextureFormat, reactive: bool) -> wgpu::ColorTargetState {
    if !reactive || format == nara_render_core::gpu::TEMPORAL_VELOCITY_FORMAT {
        return format.into();
    }
    let max = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Max,
    };
    wgpu::ColorTargetState {
        format,
        blend: Some(wgpu::BlendState {
            color: max,
            alpha: max,
        }),
        write_mask: wgpu::ColorWrites::RED,
    }
}

pub(in crate::water) fn admit_surface(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    key: Option<PipelineKey>,
    river: bool,
) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
    let target = key.as_ref().map_or(
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        },
        |key| key.target(1),
    );
    let layout = key.map(|_| {
        if river {
            crate::water::river::VERTEX_LAYOUT
        } else {
            crate::water::river::GRID_VERTEX_LAYOUT
        }
    });
    target.admit_with_vertices(
        device,
        WATER_LABEL,
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        layout.as_slice(),
    )
}

pub(in crate::water) fn admit_reactive(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    key: PipelineKey,
    river: bool,
) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
    let layout = if river {
        crate::water::river::VERTEX_LAYOUT
    } else {
        crate::water::river::GRID_VERTEX_LAYOUT
    };
    key.target(1).admit_with_vertices(
        device,
        "nara_water3d_reactive",
        &[&reactive_entries()],
        &[layout],
    )
}

fn reactive_entries() -> [wgpu::BindGroupLayoutEntry; 11] {
    let vertex = wgpu::ShaderStages::VERTEX;
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
    [
        dynamic_buffer_layout(
            0,
            both,
            wgpu::BufferBindingType::Uniform,
            size_of::<WaterUniform>(),
        ),
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: both,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(
                    size_of::<WaterReactiveViewUniform>() as u64
                ),
            },
            count: None,
        },
        sampler_layout(4, both, wgpu::SamplerBindingType::Filtering),
        texture_layout(5, vertex, FILTERED, ARRAY_VIEW),
        texture_layout(6, fragment, FILTERED, ARRAY_VIEW),
        sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
        texture_layout(8, both, FILTERED, ARRAY_VIEW),
        wake_layout(9, both),
        texture_layout(10, vertex, FILTERED, wgpu::TextureViewDimension::D2),
        texture_layout(11, fragment, FILTERED, wgpu::TextureViewDimension::D2),
        texture_layout(12, vertex, FILTERED, wgpu::TextureViewDimension::D2),
    ]
}

pub(in crate::water) fn surface_entries() -> [wgpu::BindGroupLayoutEntry; 13] {
    let vertex = wgpu::ShaderStages::VERTEX;
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
    let texture =
        |binding, stage, ty| texture_layout(binding, stage, ty, wgpu::TextureViewDimension::D2);
    [
        dynamic_buffer_layout(
            0,
            both,
            wgpu::BufferBindingType::Uniform,
            size_of::<WaterUniform>(),
        ),
        texture(
            1,
            fragment,
            wgpu::TextureSampleType::Float { filterable: false },
        ),
        texture(2, fragment, wgpu::TextureSampleType::Depth),
        texture(3, fragment, FILTERED),
        sampler_layout(4, both, wgpu::SamplerBindingType::Filtering),
        texture_layout(5, vertex, FILTERED, ARRAY_VIEW),
        texture_layout(6, fragment, FILTERED, ARRAY_VIEW),
        sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
        texture_layout(8, both, FILTERED, ARRAY_VIEW),
        wake_layout(9, both),
        texture(10, both, FILTERED),
        texture(11, fragment, FILTERED),
        texture(12, vertex, FILTERED),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_water_layout() {
    crate::gpu::assert_visibility(WATER_3D(), 0, &surface_entries());
    nara_render_core::gpu::adapter_matrix::check(
        crate::gpu::raster_target(1),
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        (6, 3),
        "Portable-Core",
    );
    crate::shader::audit_surface_layout(
        WATER_LABEL,
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        [[4, 2, 1, 0, 2], [15, 6, 6, 3, 4]],
    );
    crate::gpu::assert_visibility(WATER_REACTIVE(), 0, &reactive_entries());
    crate::shader::audit_surface_layout(
        "nara_water3d_reactive",
        &[&reactive_entries()],
        [[4, 2, 1, 0, 2], [3, 2, 1, 0, 2]],
    );
}
