use super::*;
pub(super) const PARTICLE_WORKGROUPS: [[u32; 3]; 13] = [
    crate::shader::builtin::GPU_PARTICLES_CS_BEGIN_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_EXPAND_EVENTS_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_PREFIX_DEAD_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_SIMULATE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_RANK_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_PREFIX_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_SCATTER_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_UPDATE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_COMPACT_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_PREFIX_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_SCATTER_WORKGROUP_SIZE,
];
pub(super) const COMPUTE: [&str; 13] = [
    "cs_begin",
    "cs_expand_events",
    "cs_rank_dead",
    "cs_prefix_dead",
    "cs_simulate",
    "cs_rank_alive",
    "cs_prefix_alive",
    "cs_scatter_alive",
    "cs_trail_update",
    "cs_trail_compact",
    "cs_trail_rank",
    "cs_trail_prefix",
    "cs_trail_scatter",
];
impl DeviceParticles {
    pub(super) fn shader(&self) -> &wgpu::ShaderModule {
        self.shader.get_or_init(|| {
            self.device_state
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(LABEL),
                    source: wgpu::ShaderSource::Wgsl(GPU_PARTICLES().into()),
                })
        })
    }

    pub(super) fn admit_compute(
        i: usize,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Result<(), WgpuRenderError> {
        let size = PARTICLE_WORKGROUPS[i];
        let shared = match COMPUTE[i] {
            "cs_rank_dead" | "cs_expand_events" | "cs_prefix_dead" | "cs_prefix_alive"
            | "cs_trail_prefix" => size[0] * 4 + 16,
            "cs_rank_alive" | "cs_trail_rank" => size[0] * 4,
            _ => 0,
        };
        nara_render_core::gpu::PipelineTarget::admit_compute(
            gpu,
            COMPUTE[i],
            &[entries],
            size,
            shared,
        )
    }

    pub(super) fn admit_visible(
        state: Option<&Self>,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        plans: &[EmitterPlan],
    ) -> Result<(), WgpuRenderError> {
        let needs_compute = |i: usize| state.is_none_or(|s| s.compute[i].is_none());
        if (0..8).any(needs_compute) {
            let (simulation, _) = particle_layout_entries();
            let expansion = expansion_entries();
            for i in (0..8).filter(|&i| needs_compute(i)) {
                Self::admit_compute(i, gpu, if i == 1 { &expansion } else { &simulation })?;
            }
        }
        if state.is_none_or(|s| s.draw_layout.is_none()) {
            Self::admit_draw_group(gpu, &draw_entries(false))?;
        }
        let mut compute = [false; COMPUTE.len()];
        let mut draws = std::collections::HashSet::new();
        let mut ribbon_group_admitted = state.is_some_and(|s| s.ribbon_layout.is_some());
        for plan in plans {
            let mut check_draw = |key: DrawKey| -> Result<(), WgpuRenderError> {
                for key in std::iter::once(key).chain(plan.reactive.then_some(key.mask_key())) {
                    if state.is_none_or(|s| !s.draws.contains_key(&key)) && draws.insert(key) {
                        key.admit(gpu)?;
                    }
                }
                Ok(())
            };
            if plan.trail.is_some() {
                for &i in trails::stages(plan.key.blend) {
                    if needs_compute(i) && !compute[i] {
                        Self::admit_compute(i, gpu, &trail_layout_entries())?;
                        compute[i] = true;
                    }
                }
                check_draw(plan.ribbon_key())?;
                if !ribbon_group_admitted {
                    Self::admit_draw_group(gpu, &draw_entries(true))?;
                    ribbon_group_admitted = true;
                }
            }
            if plan.draw_particles {
                check_draw(plan.key)?;
            }
        }
        Ok(())
    }

    pub(super) fn ensure_base(
        &mut self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.ensure_draw_group(gpu, false)?;
        for i in 0..8 {
            self.ensure_compute(i, gpu)?;
        }
        Ok(())
    }

    pub(super) fn admit_draw_group(
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Result<(), WgpuRenderError> {
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit(gpu, LABEL, &[&[froxel_lut_layout(8)], entries])
    }

    pub(super) fn ensure_compute(
        &mut self,
        i: usize,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.compute[i].is_some() {
            return Ok(());
        }
        let (slot, entries): (_, &[_]) = match i {
            1 => (&mut self.expansion_layout, &expansion_entries()),
            0..8 => (&mut self.compute_layout, &particle_layout_entries().0),
            _ => (&mut self.trail_layout, &trail_layout_entries()),
        };
        Self::admit_compute(i, gpu, entries)?;
        let group = slot.get_or_insert_with(|| {
            self.device_state
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(COMPUTE[i]),
                    entries,
                })
        });
        let layout = pipeline_layout(&self.device_state.device, group);
        self.compute[i] = Some(create_compute_pipeline(
            &self.device_state.device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(LABEL),
                layout: Some(&layout),
                module: self.shader(),
                entry_point: Some(COMPUTE[i]),
                compilation_options: Default::default(),
                cache: self.device_state.value.as_ref(),
            },
        ));
        Ok(())
    }

    pub(super) fn ensure_draw_group(
        &mut self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        ribbon: bool,
    ) -> Result<(), WgpuRenderError> {
        let slot = if ribbon {
            &mut self.ribbon_layout
        } else {
            &mut self.draw_layout
        };
        if slot.is_none() {
            let entries = draw_entries(ribbon);
            Self::admit_draw_group(gpu, &entries)?;
            self.fog_layout.get_or_insert_with(|| {
                self.device_state.device.create_bind_group_layout(
                    &wgpu::BindGroupLayoutDescriptor {
                        label: Some(LABEL),
                        entries: &[froxel_lut_layout(8)],
                    },
                )
            });
            *slot = Some(self.device_state.device.create_bind_group_layout(
                &wgpu::BindGroupLayoutDescriptor {
                    label: Some(LABEL),
                    entries: &entries,
                },
            ));
        }
        Ok(())
    }

    pub(super) fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        limit: u64,
    ) -> Self {
        Self {
            device_state: DeviceState::new(device, pipeline_cache.cloned()),
            shader: Default::default(),
            expansion_layout: None,
            compute_layout: None,
            fog_layout: None,
            draw_layout: None,
            trail_layout: None,
            ribbon_layout: None,
            compute: Default::default(),
            fields: None,
            budget: GpuByteBudget::new(limit),
            pending_views: Vec::new(),
            events: HashMap::new(),
            hidden: Vec::new(),
            scratch: Default::default(),
            resetting: Default::default(),
            draws: HashMap::new(),
            compact_indices: HashMap::new(),
            emitters: HashMap::new(),
            collision: CollisionDepths::default(),
        }
    }
}

pub(in crate::gpu::vfx) fn expansion_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let (entries, _) = particle_layout_entries();
    [0, 3, 4, 17].map(|binding| *entries.iter().find(|e| e.binding == binding).unwrap())
}

pub(in crate::gpu::vfx) fn particle_layout_entries() -> (
    [wgpu::BindGroupLayoutEntry; 16],
    [wgpu::BindGroupLayoutEntry; 7],
) {
    use wgpu::{BufferBindingType as Buffer, ShaderStages as Stages};
    let storage = Buffer::Storage { read_only: false };
    let readonly = Buffer::Storage { read_only: true };
    let uniform_size = wgpu::BufferSize::new(size_of::<Params>() as u64);
    let buffer = |binding, visibility, ty, min_binding_size| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        count: None,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size,
        },
    };
    let depth = |visibility| wgpu::BindGroupLayoutEntry {
        binding: 5,
        visibility,
        count: None,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
    };
    let sampled = |binding, visibility, view_dimension, filterable| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        count: None,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension,
            multisampled: false,
        },
    };
    use wgpu::TextureViewDimension::{D2, D2Array};
    (
        [
            buffer(0, Stages::COMPUTE, Buffer::Uniform, uniform_size),
            buffer(16, Stages::COMPUTE, readonly, None),
            buffer(17, Stages::COMPUTE, readonly, None),
            buffer(18, Stages::COMPUTE, storage, None),
            sampled(19, Stages::COMPUTE, wgpu::TextureViewDimension::D3, true),
            wgpu::BindGroupLayoutEntry {
                visibility: Stages::COMPUTE,
                ..sampler_layout_entry(20)
            },
            buffer(1, Stages::COMPUTE, storage, None),
            buffer(2, Stages::COMPUTE, storage, None),
            buffer(3, Stages::COMPUTE, storage, None),
            buffer(4, Stages::COMPUTE, storage, None),
            depth(Stages::COMPUTE),
            sampled(9, Stages::COMPUTE, D2, false),
            sampled(10, Stages::COMPUTE, D2, false),
            sampled(11, Stages::COMPUTE, D2Array, false),
            sampled(12, Stages::COMPUTE, D2, true),
            wgpu::BindGroupLayoutEntry {
                visibility: Stages::COMPUTE,
                ..sampler_layout_entry(13)
            },
        ],
        [
            buffer(0, Stages::VERTEX_FRAGMENT, Buffer::Uniform, uniform_size),
            depth(Stages::FRAGMENT),
            buffer(6, Stages::VERTEX, readonly, None),
            buffer(7, Stages::VERTEX, readonly, None),
            froxel_lut_layout(8),
            sampled(14, Stages::FRAGMENT, D2, true),
            sampler_layout_entry(15),
        ],
    )
}

pub(super) fn pipeline_layout(
    device: &wgpu::Device,
    group: &wgpu::BindGroupLayout,
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(LABEL),
        bind_group_layouts: &[Some(group)],
        immediate_size: 0,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DrawGeometry {
    Billboard,
    Mesh,
    Atlas,
    Ribbon,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DrawKey {
    pub(super) format: wgpu::TextureFormat,
    pub(super) depth: wgpu::TextureFormat,
    pub(super) samples: u32,
    pub(super) blend: VfxBlendMode,
    pub(super) geometry: DrawGeometry,
    pub(super) lit: bool,
    pub(super) mask: bool,
}

impl DrawKey {
    pub(super) fn admit(
        self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        let target = nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[self.format],
            depth: Some(self.depth),
            samples: self.samples,
            vertex_buffers: u32::from(self.geometry == DrawGeometry::Mesh),
        };
        let layout = (self.geometry == DrawGeometry::Mesh).then_some(Vertex::LAYOUT);
        let draw = draw_entries(self.geometry == DrawGeometry::Ribbon);
        if self.lit {
            target.admit_with_vertices(
                gpu,
                "lit GPU particles",
                &[&nara_render_3d::scene_lighting_layout_entries(), &draw],
                layout.as_slice(),
            )
        } else {
            target.admit_with_vertices(
                gpu,
                "unlit GPU particles",
                &[&[froxel_lut_layout(8)], &draw],
                layout.as_slice(),
            )
        }
    }

    pub(super) fn mask_key(self) -> Self {
        Self {
            lit: false,
            mask: true,
            format: wgpu::TextureFormat::R8Unorm,
            // The reactive mask uses resolved depth even for an MSAA view.
            samples: 1,
            blend: VfxBlendMode::Alpha,
            ..self
        }
    }
    pub(super) fn pipeline(
        self,
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        group: &wgpu::BindGroupLayout,
        scene: &wgpu::BindGroupLayout,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        let (vertex, fragment, buffers): (_, _, &[_]) = match self.geometry {
            DrawGeometry::Billboard => ("vs_quad", "fs_billboard", &[]),
            DrawGeometry::Mesh => ("vs_mesh", "fs_mesh", &[Some(Vertex::LAYOUT)]),
            DrawGeometry::Ribbon => ("vs_ribbon", "fs_ribbon", &[]),
            DrawGeometry::Atlas => ("vs_atlas", "fs_atlas", &[]),
        };
        let fragment = match (self.mask, self.lit, self.geometry) {
            (true, _, DrawGeometry::Billboard) => "fs_mask_billboard",
            (true, _, DrawGeometry::Atlas) => "fs_mask_atlas",
            (true, _, DrawGeometry::Mesh) => "fs_mask_mesh",
            (true, _, DrawGeometry::Ribbon) => "fs_mask_ribbon",
            (_, true, DrawGeometry::Billboard) => "fs_lit_billboard",
            (_, true, DrawGeometry::Atlas) => "fs_lit_atlas",
            (_, true, DrawGeometry::Mesh) => "fs_lit_mesh",
            (_, true, DrawGeometry::Ribbon) => "fs_lit_ribbon",
            _ => fragment,
        };
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        RasterPipeline {
            vertex: (shader, vertex),
            buffers,
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(LABEL),
                    bind_group_layouts: &[Some(scene), Some(group)],
                    immediate_size: 0,
                }),
            ),
            depth: Some(depth_state(
                self.depth,
                false,
                wgpu::CompareFunction::GreaterEqual,
            )),
            samples: self.samples,
            cache,
            ..RasterPipeline::fullscreen(
                LABEL,
                shader,
                fragment,
                &[Some(wgpu::ColorTargetState {
                    blend: Some(if self.mask {
                        wgpu::BlendState {
                            color: max,
                            alpha: max,
                        }
                    } else {
                        blend_state(self.blend)
                    }),
                    ..self.format.into()
                })],
            )
        }
        .create(device)
    }
}

pub(super) struct SimulationDispatch {
    pub(super) groups: u32,
    pub(super) compute: wgpu::BindGroup,
    pub(super) expansion: Option<wgpu::BindGroup>,
    pub(super) trail: Option<(wgpu::BindGroup, TrailSize, VfxBlendMode)>,
}
impl DeviceParticles {
    pub(super) fn dispatch(
        &self,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        work: &mut Vec<SimulationDispatch>,
    ) {
        if work.is_empty() {
            return;
        }
        ctx.record_scope("3d.particles.simulate", |ctx| {
            let mut pass = ctx.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(LABEL),
                timestamp_writes: None,
            });
            for job in work.drain(..) {
                let n = job.groups;
                pass.set_bind_group(0, &job.compute, &[]);
                for (i, count) in [1, 1, n, 1, n, n, 1, n].into_iter().enumerate() {
                    if i == 1 {
                        let Some(group) = &job.expansion else {
                            continue;
                        };
                        pass.set_bind_group(0, group, &[]);
                    } else if i == 2 && job.expansion.is_some() {
                        pass.set_bind_group(0, &job.compute, &[]);
                    }
                    pass.set_pipeline(self.compute[i].as_ref().unwrap());
                    pass.dispatch_workgroups(count, 1, 1);
                }
                if let Some((group, size, blend)) = job.trail {
                    pass.set_bind_group(0, &group, &[]);
                    for (i, count) in size.dispatches(blend) {
                        pass.set_pipeline(self.compute[i].as_ref().unwrap());
                        pass.dispatch_workgroups(count, 1, 1);
                    }
                }
            }
        });
    }
}
