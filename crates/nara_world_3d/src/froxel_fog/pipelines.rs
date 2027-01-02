use super::*;

pub(super) struct FogPipelines {
    pub(super) inject_layout: wgpu::BindGroupLayout,
    pub(super) light_layout: wgpu::BindGroupLayout,
    pub(super) integrate_layout: wgpu::BindGroupLayout,
    pub(super) apply: [(wgpu::BindGroupLayout, wgpu::PipelineLayout); 2],
    pub(super) composite_shader: wgpu::ShaderModule,
    pub(super) inject_shader: wgpu::ShaderModule,
    pub(super) light_shader: wgpu::ShaderModule,
    pub(super) integrate_shader: wgpu::ShaderModule,
    pub(super) inject: Option<wgpu::ComputePipeline>,
    pub(super) light: Option<wgpu::RenderPipeline>,
    pub(super) integrate: Option<wgpu::ComputePipeline>,
    pub(super) composites: HashMap<PipelineKey, [wgpu::RenderPipeline; 3]>,
    pub(super) linear: wgpu::Sampler,
    pub(super) periodic: wgpu::Sampler,
}

struct FogLayoutEntries {
    inject: [wgpu::BindGroupLayoutEntry; 7],
    light: [wgpu::BindGroupLayoutEntry; 7],
    integrate: [wgpu::BindGroupLayoutEntry; 6],
}

fn fog_layout_entries() -> FogLayoutEntries {
    use wgpu::{
        BufferBindingType, SamplerBindingType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| buffer_layout(0, visibility, BufferBindingType::Uniform);
    let storage = |binding| wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: FORMAT,
            view_dimension: D3,
        },
        ..storage_image_layout(binding)
    };
    let sample = |binding, stage, dimension| texture_layout(binding, stage, FILTERABLE, dimension);
    let linear = |stage| sampler_layout(3, stage, SamplerBindingType::Filtering);
    FogLayoutEntries {
        inject: [
            uniform(COMPUTE),
            buffer_layout(1, COMPUTE, BufferBindingType::Storage { read_only: true }),
            storage(2),
            buffer_layout(3, COMPUTE, BufferBindingType::Storage { read_only: true }),
            buffer_layout(4, COMPUTE, BufferBindingType::Storage { read_only: true }),
            sample(5, COMPUTE, D3),
            sampler_layout(6, COMPUTE, SamplerBindingType::Filtering),
        ],
        light: [
            uniform(FRAGMENT),
            sample(1, FRAGMENT, D3),
            sample(2, FRAGMENT, D2),
            linear(FRAGMENT),
            // Water-2A (P1-2): Optional WorldFieldShared::WATER_CAUSTICS (8/16 sampled tex, Native-6 clean).
            sample(4, FRAGMENT, D2),
            // Repeat linear sampler for periodic water_caustics (zero edge clamping seam).
            sampler_layout(5, FRAGMENT, SamplerBindingType::Filtering),
            // Water-local caustic basis + orthonormal Snell refraction uniform (80 B).
            buffer_layout(6, FRAGMENT, BufferBindingType::Uniform),
        ],
        integrate: [
            uniform(COMPUTE),
            sample(1, COMPUTE, D2),
            sample(2, COMPUTE, D3),
            linear(COMPUTE),
            storage(4),
            storage(5),
        ],
    }
}

fn composite_entries(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 4] {
    use wgpu::{
        BufferBindingType, TextureSampleType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| buffer_layout(0, visibility, BufferBindingType::Uniform);
    [
        uniform(FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            ty: wgpu::BindingType::Texture {
                sample_type: TextureSampleType::Depth,
                view_dimension: D2,
                multisampled,
            },
            ..texture_layout(1, FRAGMENT, TextureSampleType::Depth, D2)
        },
        texture_layout(2, FRAGMENT, FILTERABLE, D3),
        sampler_layout(3, FRAGMENT, wgpu::SamplerBindingType::Filtering),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_froxel_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    use nara_render_core::gpu::adapter_matrix::check as matrix;
    let e = fog_layout_entries();
    matrix(Compute, &[&e.inject], (3, 1), "Mali-like-3");
    matrix(Compute, &[&e.integrate], (0, 2), "Mali-like-3");
    matrix(
        crate::gpu::raster_target(0),
        &[&nara_render_3d::scene_lighting_layout_entries(), &e.light],
        (5, 2),
        "Native-6",
    );
    for msaa in [true, false] {
        matrix(
            crate::gpu::raster_target(0),
            &[&composite_entries(msaa)],
            (0, 0),
            "Restricted-1",
        );
    }
    use nara_render_3d::assert_webgpu_core_layout as check;
    let entries = fog_layout_entries();
    check("Froxel inject", &[&entries.inject]);
    use nara_pbr_shader::binding_budget::assert_webgpu_core;
    let inject = assert_webgpu_core("Froxel inject", FROXEL_INJECT(), false);
    assert_eq!(inject[0].1, [1, 1, 3, 1, 1]);
    for shader in [FROXEL_LIGHT(), FROXEL_TEMPORAL_INTEGRATE(), FROXEL_APPLY()] {
        assert!(!assert_webgpu_core("Froxel", shader, false).is_empty());
    }
    for (entry, counts) in assert_webgpu_core("apply", FROXEL_APPLY(), false) {
        if entry.starts_with("apply/fs_") {
            assert_eq!(counts, [2, 1, 0, 0, 1], "{entry}");
        }
    }
    let module = naga::front::wgsl::parse_str(FROXEL_INJECT()).unwrap();
    for (binding, bytes) in [
        (1, size_of::<GpuFogVolume>()),
        (3, 8),
        (4, size_of::<GpuNoise>()),
    ] {
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, v)| v.binding == Some(naga::ResourceBinding { group: 0, binding }))
            .unwrap();
        let naga::TypeInner::Array { stride, .. } = module.types[var.ty].inner else {
            panic!("expected storage array")
        };
        assert_eq!(stride as usize, bytes);
    }
    check(
        "Froxel light",
        &[
            &nara_render_3d::scene_lighting_layout_entries(),
            &entries.light,
        ],
    );
    check("Froxel integrate", &[&entries.integrate]);
    for multisampled in [false, true] {
        check("Froxel composite", &[&composite_entries(multisampled)]);
    }
}

pub(super) fn admit_fog(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    variant: u64,
    key: Option<PipelineKey>,
    samples: u32,
) -> Result<(), WgpuRenderError> {
    use nara_render_core::gpu::PipelineTarget::Raster;
    let entries = fog_layout_entries();
    match variant {
        INJECT => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "froxel injection",
            &[&entries.inject],
            crate::shader::builtin::FROXEL_INJECT_CS_MAIN_WORKGROUP_SIZE,
            0,
        ),
        INTEGRATE => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "froxel integration",
            &[&entries.integrate],
            crate::shader::builtin::FROXEL_TEMPORAL_INTEGRATE_CS_MAIN_WORKGROUP_SIZE,
            0,
        ),
        LIGHT => Raster {
            colors: &[FORMAT],
            samples: 1,
            depth: None,
            vertex_buffers: 0,
        }
        .admit(
            device,
            "froxel lighting",
            &[
                &nara_render_3d::scene_lighting_layout_entries(),
                &entries.light,
            ],
        ),
        COMPOSITE => key
            .ok_or(WgpuRenderError::InvalidTarget("missing fog target"))?
            .target(0)
            .admit(
                device,
                "froxel composite",
                &[&composite_entries(samples > 1)],
            ),
        _ => Err(WgpuRenderError::InvalidTarget("unknown fog variant")),
    }
}

impl FogPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let entries = fog_layout_entries();
        let inject_layout = layout("froxel injection", &entries.inject);
        let light_layout = layout("froxel lighting", &entries.light);
        let integrate_layout = layout("froxel integration", &entries.integrate);
        let pipeline_layout = |label, bind_group_layouts: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let apply = [false, true].map(|multisampled| {
            let group = layout("froxel composite", &composite_entries(multisampled));
            let pipeline = pipeline_layout("froxel composite", &[Some(&group)]);
            (group, pipeline)
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_froxel_trilinear_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            inject_layout,
            light_layout,
            integrate_layout,
            apply,
            composite_shader: shader_module(device, "froxel composite", FROXEL_APPLY()),
            inject_shader: shader_module(device, "froxel injection", FROXEL_INJECT()),
            light_shader: shader_module(device, "froxel lighting", FROXEL_LIGHT()),
            integrate_shader: shader_module(
                device,
                "froxel integration",
                FROXEL_TEMPORAL_INTEGRATE(),
            ),
            inject: None,
            light: None,
            integrate: None,
            composites: HashMap::new(),
            linear,
            periodic: repeat_linear_sampler(device, "froxel periodic noise"),
        }
    }

    pub(super) fn resident(&self, variant: u64, key: Option<PipelineKey>) -> bool {
        match variant {
            INJECT => self.inject.is_some(),
            LIGHT => self.light.is_some(),
            INTEGRATE => self.integrate.is_some(),
            COMPOSITE => key.is_some_and(|key| self.composites.contains_key(&key)),
            _ => false,
        }
    }

    pub(super) fn ensure(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        variant: u64,
        key: Option<PipelineKey>,
        samples: u32,
    ) {
        let device = ctx.device;
        let cache = ctx.pipeline_cache;
        let pipeline_layout = |label, bind_group_layouts: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let compute = |label, shader: &wgpu::ShaderModule, layout: &wgpu::BindGroupLayout| {
            let layout = pipeline_layout(label, &[Some(layout)]);
            compute_pipeline(device, cache, shader, Some(&layout), "cs_main")
        };
        match variant {
            INJECT => {
                self.inject.get_or_insert_with(|| {
                    compute("froxel injection", &self.inject_shader, &self.inject_layout)
                });
            }
            INTEGRATE => {
                self.integrate.get_or_insert_with(|| {
                    compute(
                        "froxel integration",
                        &self.integrate_shader,
                        &self.integrate_layout,
                    )
                });
            }
            LIGHT => {
                self.light.get_or_insert_with(|| {
                    nara_render_core::gpu::GpuContext::create_render_pipeline(
                        device,
                        &wgpu::RenderPipelineDescriptor {
                            label: Some("froxel lighting"),
                            layout: Some(&pipeline_layout(
                                "froxel lighting",
                                &[ctx.scene_lighting_layout, Some(&self.light_layout)],
                            )),
                            vertex: wgpu::VertexState {
                                module: &self.light_shader,
                                entry_point: Some("vs_main"),
                                compilation_options: Default::default(),
                                buffers: &[],
                            },
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: Default::default(),
                            fragment: Some(wgpu::FragmentState {
                                module: &self.light_shader,
                                entry_point: Some("fs_main"),
                                compilation_options: Default::default(),
                                targets: &[Some(wgpu::ColorTargetState {
                                    format: FORMAT,
                                    blend: None,
                                    write_mask: wgpu::ColorWrites::ALL,
                                })],
                            }),
                            multiview_mask: None,
                            cache,
                        },
                    )
                });
            }
            COMPOSITE => {
                let key = key.expect("composite attachment key");
                self.composites.entry(key).or_insert_with(|| {
                    use wgpu::{BlendComponent, BlendFactor, BlendOperation, BlendState};
                    let scalar = BlendState::PREMULTIPLIED_ALPHA_BLENDING;
                    let multiply = BlendState {
                        color: BlendComponent {
                            src_factor: BlendFactor::Zero,
                            dst_factor: BlendFactor::Src,
                            operation: BlendOperation::Add,
                        },
                        alpha: BlendComponent {
                            src_factor: BlendFactor::Zero,
                            dst_factor: BlendFactor::One,
                            operation: BlendOperation::Add,
                        },
                    };
                    let scatter = BlendState {
                        color: BlendComponent {
                            src_factor: BlendFactor::One,
                            dst_factor: BlendFactor::One,
                            operation: BlendOperation::Add,
                        },
                        alpha: scalar.alpha,
                    };
                    let fs = if samples == 1 { "fs_main" } else { "fs_msaa" };
                    [scalar, multiply, scatter].map(|blend| {
                        key.create(
                            device,
                            "froxel composite",
                            &self.composite_shader,
                            fs,
                            &self.apply[usize::from(samples > 1)].1,
                            Some(blend),
                            cache,
                        )
                    })
                });
            }
            _ => unreachable!(),
        }
    }
}
