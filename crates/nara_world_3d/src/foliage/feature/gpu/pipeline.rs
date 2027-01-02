use super::*;

#[derive(Clone, Copy)]
pub(in crate::foliage::feature) enum BladePass<'a> {
    Color(&'a wgpu::BindGroupLayout),
    Depth,
    Shadow { coverage: bool },
    Velocity,
}

impl BladePass<'_> {
    fn key(self, view: &RenderFeature3dView<'_>) -> PipelineKey {
        match self {
            Self::Color(_) => PipelineKey::from(view).with_lighting(true),
            Self::Depth => PipelineKey::depth(view, false),
            Self::Shadow { coverage } => PipelineKey::foliage_shadow(view, coverage),
            Self::Velocity => PipelineKey::from(view),
        }
    }
}

struct FoliageLayoutEntries {
    compute: [wgpu::BindGroupLayoutEntry; 7],
    scratch: [wgpu::BindGroupLayoutEntry; 1],
    render: [wgpu::BindGroupLayoutEntry; 2],
    motion: [wgpu::BindGroupLayoutEntry; 5],
}

fn layout_entries() -> FoliageLayoutEntries {
    use wgpu::BufferBindingType::{Storage, Uniform};
    let read = Storage { read_only: true };
    let write = Storage { read_only: false };
    let vertex = wgpu::ShaderStages::VERTEX;
    let compute = wgpu::ShaderStages::COMPUTE;
    let [trail_tex, trail_samp] = trail_motion_layout_entries();
    FoliageLayoutEntries {
        compute: [
            buffer_layout(0, compute, Uniform),
            buffer_layout(1, compute, read),
            buffer_layout(2, compute, read),
            buffer_layout(3, compute, write),
            buffer_layout(4, compute, write),
            buffer_layout(5, compute, read),
            texture_layout(
                6,
                compute,
                wgpu::TextureSampleType::Float { filterable: false },
                wgpu::TextureViewDimension::D2Array,
            ),
        ],
        scratch: [buffer_layout(0, compute, write)],
        render: [
            buffer_layout(0, wgpu::ShaderStages::VERTEX_FRAGMENT, Uniform),
            buffer_layout(1, wgpu::ShaderStages::VERTEX, read),
        ],
        motion: [
            texture_layout(
                0,
                vertex,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2,
            ),
            sampler_layout(1, vertex, wgpu::SamplerBindingType::Filtering),
            buffer_layout(2, vertex, read),
            trail_tex,
            trail_samp,
        ],
    }
}

#[cfg(test)]
#[test]
fn webgpu_core_foliage_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    use nara_render_core::gpu::adapter_matrix::check;
    let e = layout_entries();
    crate::gpu::assert_visibility(FOLIAGE_3D(), 0, &e.render);
    crate::gpu::assert_visibility(FOLIAGE_3D(), 2, &e.motion);
    check(Compute, &[&e.compute, &e.scratch], (6, 0), "Native-6");
    crate::gpu::assert_visibility(FOLIAGE_CULL_3D(), 0, &e.compute);
    crate::gpu::assert_visibility(FOLIAGE_CULL_3D(), 1, &e.scratch);
    let module = naga::front::wgsl::parse_str(FOLIAGE_CULL_3D()).unwrap();
    let array = |group, binding| {
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, var)| var.binding == Some(naga::ResourceBinding { group, binding }))
            .unwrap();
        let naga::TypeInner::Array { base, size, stride } = module.types[var.ty].inner else {
            panic!("expected a storage array");
        };
        (base, size, u64::from(stride))
    };
    assert_eq!(array(1, 0).2, GROUP_SCAN_SIZE);
    let (args, count, stride) = array(0, 4);
    assert_eq!(count, naga::ArraySize::Constant(2.try_into().unwrap()));
    assert_eq!(stride, INDIRECT_STRIDE);
    assert_eq!(std::mem::size_of_val(&INDIRECT_INITIAL), 32);
    let naga::TypeInner::Struct { members, span } = &module.types[args].inner else {
        panic!("expected DrawIndirectArgs");
    };
    assert_eq!(*span, 16);
    assert!(
        members
            .iter()
            .map(|m| (m.name.as_deref().unwrap(), m.offset))
            .eq([
                ("vertex_count", 0),
                ("instance_count", 4),
                ("first_vertex", 8),
                ("first_instance", 12),
            ])
    );
    check(
        Compute,
        &[&trail_compute_layout_entries()],
        (1, 1),
        "Restricted-1",
    );
    check(
        crate::gpu::raster_target(0),
        &[
            &e.render,
            &crate::gpu::WorldLighting::layout_entries(true),
            &e.motion,
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        (6, 3),
        "Portable-Core",
    );
    let entries = layout_entries();
    nara_render_3d::assert_webgpu_core_layout(
        "Foliage cull",
        &[&entries.compute, &entries.scratch],
    );
    let trail_entries = trail_compute_layout_entries();
    nara_render_3d::assert_webgpu_core_layout("Foliage trail", &[&trail_entries]);
    crate::shader::audit_surface_layout(
        "Foliage color",
        &[
            &entries.render,
            &crate::gpu::WorldLighting::layout_entries(true),
            &entries.motion,
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        [[2, 2, 2, 0, 2], [9, 4, 6, 3, 5]],
    );
    crate::shader::audit_surface_layout(
        "Foliage depth, shadow coverage and velocity",
        &[&entries.render, &[], &entries.motion],
        [[2, 2, 2, 0, 1], [0, 0, 0, 0, 1]],
    );
}

#[cfg(test)]
#[test]
fn repacked_blade_matches_48_byte_stride_and_exact_field_offsets() {
    use crate::shader::builtin::FOLIAGE_TRAIL_3D;

    for (name, source, binding) in [
        ("FOLIAGE_3D", FOLIAGE_3D(), 1u32),
        ("FOLIAGE_CULL_3D", FOLIAGE_CULL_3D(), 3u32),
    ] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let (_, var) = module
            .global_variables
            .iter()
            .find(|(_, var)| var.binding == Some(naga::ResourceBinding { group: 0, binding }))
            .unwrap();
        let naga::TypeInner::Array { base, stride, .. } = module.types[var.ty].inner else {
            panic!("{name}: expected Blade storage array");
        };
        assert_eq!(
            u64::from(stride),
            BLADE_SIZE,
            "{name}: Blade stride must stay 48 bytes"
        );
        let naga::TypeInner::Struct { members, span } = &module.types[base].inner else {
            panic!("{name}: expected Blade struct");
        };
        assert_eq!(
            u64::from(*span),
            BLADE_SIZE,
            "{name}: Blade span must stay 48 bytes"
        );
        let offsets: Vec<(&str, u32)> = members
            .iter()
            .map(|m| (m.name.as_deref().unwrap_or(""), m.offset))
            .collect();
        assert_eq!(
            offsets,
            vec![
                ("position_from_eye", 0),
                ("height", 12),
                ("facing_sin_cos", 16),
                ("width", 24),
                ("lean", 28),
                ("packed_normal", 32),
                ("packed_ground_species", 36),
                ("packed_variation", 40),
                ("clump_bend_xy", 44),
            ],
            "{name}: Blade field layout drifted"
        );
    }

    // Verify FOLIAGE_TRAIL_3D uniform and interactor buffer layouts match Rust POD structs.
    let trail_module = naga::front::wgsl::parse_str(FOLIAGE_TRAIL_3D()).unwrap();
    let (_, trail_uniform) = trail_module
        .global_variables
        .iter()
        .find(|(_, var)| {
            var.binding
                == Some(naga::ResourceBinding {
                    group: 0,
                    binding: 0,
                })
        })
        .unwrap();
    let naga::TypeInner::Struct { span, .. } = &trail_module.types[trail_uniform.ty].inner else {
        panic!("expected TrailUniform struct");
    };
    assert_eq!(
        *span as usize,
        size_of::<super::super::trail::TrailUniform>()
    );

    let (_, trail_interactors) = trail_module
        .global_variables
        .iter()
        .find(|(_, var)| {
            var.binding
                == Some(naga::ResourceBinding {
                    group: 0,
                    binding: 1,
                })
        })
        .unwrap();
    let naga::TypeInner::Array { stride, .. } = trail_module.types[trail_interactors.ty].inner
    else {
        panic!("expected TrailInteractor array");
    };
    assert_eq!(
        stride as usize,
        size_of::<super::super::trail::TrailInteractor>()
    );
}

impl FoliageGpu {
    pub(in crate::foliage::feature) fn admit_draw(
        &self,
        gpu: &GpuContext,
        view: &RenderFeature3dView<'_>,
        pass: BladePass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.pipelines.contains_key(&pass.key(view)) {
            return Ok(());
        }
        let entries = layout_entries();
        if matches!(pass, BladePass::Color(_)) {
            crate::gpu::PipelineKey::from(view).target(0).admit(
                gpu,
                "nara_foliage3d_draw",
                &[
                    &entries.render,
                    &crate::gpu::WorldLighting::layout_entries(true),
                    &entries.motion,
                    &nara_render_3d::scene_lighting_layout_entries(),
                ],
            )
        } else {
            pass.key(view).target(0).admit(
                gpu,
                "nara_foliage3d_depth",
                &[&entries.render, &[], &entries.motion],
            )
        }
    }
    pub(in crate::foliage::feature) fn new(
        gpu: &GpuContext,
        heightfield_buffers: SharedHeightfieldBuffers,
        budget: &mut crate::gpu::retention::EpochBudget,
        limit: u64,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let entries = layout_entries();
        use nara_render_core::gpu::PipelineTarget;
        for (size, shared) in [
            (FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE, 16),
            (
                FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE,
                8 * FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0],
            ),
            (FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE, 16),
        ] {
            PipelineTarget::admit_compute(
                gpu,
                "nara_foliage3d_cull",
                &[&entries.compute, &entries.scratch],
                size,
                shared,
            )?;
        }
        PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit(
            gpu,
            "nara_foliage3d_depth",
            &[&entries.render, &[], &entries.motion],
        )?;
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_cull"),
            entries: &entries.compute,
        });
        let scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_scan"),
            entries: &entries.scratch,
        });
        let compute_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_foliage3d_cull"),
                bind_group_layouts: &[Some(&compute_layout), Some(&scratch_layout)],
                immediate_size: 0,
            });
        let cull_shader = shader(device, "nara_foliage3d_cull", FOLIAGE_CULL_3D());
        let pipeline_cache = gpu.pipeline_cache();
        let compute = ["cs_count", "cs_scan", "cs_main"].map(|entry| {
            nara_render_core::gpu::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&compute_pipeline_layout),
                    module: &cull_shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: pipeline_cache,
                },
            )
        });
        let render_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_draw"),
            entries: &entries.render,
        });
        let motion_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_motion"),
            entries: &entries.motion,
        });
        let wind_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_foliage3d_wind_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let trail_sampler = trail_clamp_sampler(device);
        let lighting = crate::gpu::WorldLighting::with_directional_cookies(device);
        let depth_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_foliage3d_depth"),
            bind_group_layouts: &[Some(&render_layout), None, Some(&motion_layout)],
            immediate_size: 0,
        });
        let [_, (fallback_desc, fallback_view_desc)] =
            crate::gpu::fallback_descriptors(gpu.adapter().get_info().backend);
        let accumulation_fallback = device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_foliage3d_accumulation_fallback"),
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                ..fallback_desc
            })
            .create_view(&fallback_view_desc);
        Ok(Self {
            compute,
            compute_layout,
            scratch_layout,
            accumulation_fallback,
            scratch: None,
            sample_shader: Default::default(),
            render_shader: shader(device, "nara_foliage3d", FOLIAGE_3D()),
            pipeline_layout: None,
            depth_layout,
            lighting,
            render_layout,
            motion_layout,
            wind_sampler,
            trail_sampler,
            motion: HashMap::new(),
            pipeline_cache: pipeline_cache.cloned(),
            pipelines: HashMap::new(),
            heightfield_buffers,
            fields: HashMap::new(),
            indexed_splats: HashMap::new(),
            slots: Vec::new(),
            epoch: gpu.epoch(),
            budget: budget.resume(gpu.epoch(), limit),
        })
    }

    pub(in crate::foliage::feature) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: &RenderFeature3dView<'_>,
        pass: BladePass<'_>,
    ) -> wgpu::RenderPipeline {
        let module = if view.sample_count > 1 {
            self.sample_shader.get_or_init(|| {
                shader(
                    device,
                    "nara_foliage3d_msaa",
                    crate::shader::builtin::FOLIAGE_3D_MSAA(),
                )
            })
        } else {
            &self.render_shader
        };
        let velocity = matches!(pass, BladePass::Velocity);
        let shadow = matches!(pass, BladePass::Shadow { .. });
        let depth_coverage = matches!(pass, BladePass::Shadow { coverage: true });
        let format = (!shadow && !matches!(pass, BladePass::Depth)).then_some(view.color_format);
        let layout = if let BladePass::Color(scene_lighting) = pass {
            self.pipeline_layout.get_or_insert_with(|| {
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("nara_foliage3d_draw"),
                    bind_group_layouts: &[
                        Some(&self.render_layout),
                        Some(&self.lighting.layout),
                        Some(&self.motion_layout),
                        Some(scene_lighting),
                    ],
                    immediate_size: 0,
                })
            })
        } else {
            &self.depth_layout
        };
        self.pipelines
            .entry(pass.key(view))
            .or_insert_with(|| {
                let targets = format.map(|format| wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                });
                let fragment = if format.is_some() {
                    Some(wgpu::FragmentState {
                        module,
                        entry_point: Some(if velocity { "fs_velocity" } else { "fs_main" }),
                        compilation_options: Default::default(),
                        targets: std::slice::from_ref(&targets),
                    })
                } else if depth_coverage {
                    Some(wgpu::FragmentState {
                        module,
                        entry_point: Some("fs_depth_coverage"),
                        compilation_options: Default::default(),
                        targets: &[],
                    })
                } else {
                    None
                };
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(if depth_coverage {
                            "nara_foliage3d_depth_coverage"
                        } else {
                            "nara_foliage3d"
                        }),
                        layout: Some(layout),
                        vertex: wgpu::VertexState {
                            module,
                            entry_point: Some(if velocity { "vs_velocity" } else { "vs_main" }),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleStrip,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            depth_write_enabled: Some(!velocity),
                            bias: if shadow {
                                wgpu::DepthBiasState {
                                    constant: -2,
                                    slope_scale: -1.5,
                                    clamp: 0.0,
                                }
                            } else {
                                Default::default()
                            },
                            stencil: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment,
                        multiview_mask: None,
                        cache: self.pipeline_cache.as_ref(),
                    },
                )
            })
            .clone()
    }
}
fn shader(device: &wgpu::Device, label: &str, source: &'static str) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}
