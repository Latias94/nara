use super::*;
impl GpuDecals {
    pub(in crate::gpu) fn prewarm(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        view: nara_render_3d::EffectPsoView3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::PsoPrewarmOutcome::*;
        match self.pipeline(
            ctx,
            ctx.device.into(),
            (view.color_format, view.sample_count),
            0,
        ) {
            Ok(Some((_, hit))) => Resident { cache_hit: hit },
            Ok(None) => Pending,
            Err(
                WgpuRenderError::PipelineRequirements { .. }
                | WgpuRenderError::Device(_)
                | WgpuRenderError::InvalidTarget(_),
            ) => Unsupported,
            Err(_) => Failed,
        }
    }

    pub(super) fn pipeline(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        key: (wgpu::TextureFormat, u32),
        frame: u64,
    ) -> Result<Option<(DecalPipeline, bool)>, WgpuRenderError> {
        let (format, count) = key;
        if !matches!(count, 1 | 4) {
            return Err(WgpuRenderError::InvalidTarget(
                "unsupported decal MSAA sample count",
            ));
        }
        common::admit_samples(count, ctx.per_sample_shading)?;
        if self.gpu.as_ref().is_some_and(|g| g.stale(ctx.device, None)) {
            self.clear_caches();
        }
        if let Some(hit) = self
            .gpu
            .as_mut()
            .and_then(|g| g.value.pipelines.resident(&key, frame))
        {
            return Ok(Some((hit, true)));
        }
        let entries = decal_entries(count == 4);
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[format],
            samples: count,
            depth: None,
            vertex_buffers: 0,
        }
        .admit(gpu, LABEL, &[&entries])?;
        if !ctx.allow_dispatch {
            return Ok(None);
        }
        let pipelines = self.gpu.get_or_insert_with(|| {
            DeviceState::new(
                ctx.device,
                DecalPipelines::new(ctx.device, ctx.per_sample_shading, ctx.pipeline_cache),
            )
        });
        Ok(Some((
            pipelines.value.get(&entries, format, count, frame)?,
            false,
        )))
    }
}
#[test]
fn decal_adapter_matrix() {
    for samples in [1, 4] {
        nara_render_core::gpu::adapter_matrix::check(
            nara_render_core::gpu::PipelineTarget::Raster {
                colors: &[wgpu::TextureFormat::Rgba16Float],
                depth: None,
                samples,
                vertex_buffers: 0,
            },
            &[&decal_entries(samples > 1)],
            (2, 0),
            "Restricted-2",
        );
    }
}

fn decal_entries(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 7] {
    use wgpu::{BindingType as B, BufferBindingType as Buffer};
    let buffer = |ty| B::Buffer {
        ty,
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    let depth = B::Texture {
        sample_type: wgpu::TextureSampleType::Depth,
        view_dimension: wgpu::TextureViewDimension::D2,
        multisampled,
    };
    let storage = buffer(Buffer::Storage { read_only: true });
    let types = [
        buffer(Buffer::Uniform),
        depth,
        storage,
        storage,
        depth,
        B::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        B::Sampler(wgpu::SamplerBindingType::Filtering),
    ];
    std::array::from_fn(|i| wgpu::BindGroupLayoutEntry {
        binding: i as u32,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: types[i],
        count: None,
    })
}

type DecalPipeline = (wgpu::RenderPipeline, wgpu::BindGroupLayout);

pub(super) struct DecalPipelines {
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, u32), wgpu::BindGroupLayout>,
}

impl DecalPipelines {
    fn new(
        device: &wgpu::Device,
        sample_shading: bool,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Self {
        let source = if sample_shading {
            DECALS()
        } else {
            DECALS_1X()
        };
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            }),
            pipeline_cache: cache.cloned(),
            pipelines: RenderPipelineCache::new(device, 8),
        }
    }

    fn get(
        &mut self,
        entries: &[wgpu::BindGroupLayoutEntry],
        format: wgpu::TextureFormat,
        count: u32,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        let multisampled = count == 4;
        let shader = &self.shader;
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.pipelines
            .get_or_try_create((format, count), frame, |device| {
                let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(LABEL),
                    entries,
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some(LABEL),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
                let pipeline = RasterPipeline {
                    layout: Some(&pipeline_layout),
                    vertex: (
                        shader,
                        if multisampled {
                            "vs_fullscreen_msaa"
                        } else {
                            "vs_fullscreen"
                        },
                    ),
                    samples: count,
                    cache: pipeline_cache,
                    ..RasterPipeline::fullscreen(
                        LABEL,
                        shader,
                        if multisampled {
                            "fs_decals_msaa"
                        } else {
                            "fs_decals"
                        },
                        &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    )
                }
                .create(device);
                Ok((pipeline, layout))
            })
    }
}
