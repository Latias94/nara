use super::*;

struct ShadowBindings {
    image: wgpu::TextureView,
    residency: GpuAllocationId,
    wind_noise: wgpu::TextureView,
    wind_residency: GpuAllocationId,
    group: wgpu::BindGroup,
}

pub(super) struct CloudPipelines {
    pub(super) device: wgpu::Device,
    pub(super) shader: wgpu::ShaderModule,
    pub(super) shadow: Option<wgpu::ComputePipeline>,
    pub(super) volume: Option<VolumePipelines>,
}
impl CloudPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: shader_module(device, CLOUD_LABEL, CLOUDS_3D()),
            shadow: None,
            volume: None,
        }
    }
    pub(super) fn volume(&mut self, cache: Option<&wgpu::PipelineCache>) -> &mut VolumePipelines {
        self.volume.get_or_insert_with(|| {
            VolumePipelines::new(
                &self.device,
                cache,
                CLOUD_LABEL,
                self.shader.clone(),
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                true,
                &raymarch_inputs(),
            )
        })
    }
    pub(super) fn shadow(&mut self, cache: Option<&wgpu::PipelineCache>) -> &wgpu::ComputePipeline {
        self.shadow.get_or_insert_with(|| {
            single_group_compute(
                &self.device,
                cache,
                &self.shader,
                "project_shadow",
                &shadow_entries(),
            )
        })
    }
}

pub(super) struct CloudGpu {
    pub(super) pass: Option<VolumePass>,
    shadow_uniform: wgpu::Buffer,
    pub(super) noise: wgpu::TextureView,
    pub(super) weather: wgpu::TextureView,
    pub(super) weather_override: Option<(
        wgpu::TextureView,
        nara_render_core::gpu::GpuAllocationId,
        nara_render_core::gpu::PhysicalImageRevision,
    )>,
    pub(super) sampler: wgpu::Sampler,
    pub(super) generate: wgpu::ComputePipeline,
    pub(super) weather_bindings: wgpu::BindGroup,
    pub(super) initialization: GpuInitialization,
    shadow_bindings: Vec<ShadowBindings>,
}

pub(crate) fn raymarch_inputs() -> [wgpu::BindGroupLayoutEntry; 4] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        texture_layout(
            4,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D3,
        ),
        sampler_layout(5, compute, wgpu::SamplerBindingType::Filtering),
        texture_layout(
            14,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
        texture_layout(
            11,
            compute,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
    ]
}

#[test]
fn cloud_auxiliary_layouts() {
    use nara_render_core::gpu::PipelineTarget::Compute;
    nara_render_core::gpu::adapter_matrix::check(
        Compute,
        &[&shadow_entries()],
        (0, 1),
        "Restricted-1",
    );
    for i in 0..2 {
        nara_render_core::gpu::adapter_matrix::check(
            Compute,
            &[&[crate::gpu::volume_noise::noise_entry(i)]],
            (0, 1),
            "Restricted-1",
        );
    }
}

fn shadow_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    let [noise, sampler, procedural, weather] = raymarch_inputs();
    [
        crate::gpu::buffer_layout(
            0,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Uniform,
        ),
        noise,
        sampler,
        crate::gpu::storage_image_layout(10),
        weather,
        wgpu::BindGroupLayoutEntry {
            binding: 12,
            ..weather
        },
        procedural,
    ]
}

pub(super) fn admit_cloud(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    stage: Option<VolumeStage>,
) -> Result<(), WgpuRenderError> {
    match stage {
        Some(stage) => VolumePipelines::admit(device, true, &raymarch_inputs(), stage, WORKGROUPS),
        None => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "project_shadow",
            &[&shadow_entries()],
            crate::shader::builtin::CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
            0,
        ),
    }
}

pub(super) fn admit_cloud_pass(
    gpu: &RenderFeature3dPrepare<'_, '_>,
    shadow_only: bool,
) -> Result<(), WgpuRenderError> {
    if !shadow_only {
        for stage in [VolumeStage::Raymarch, VolumeStage::Resolve] {
            admit_cloud(gpu.gpu_context().into(), Some(stage))?;
        }
    }
    nara_render_core::gpu::PipelineTarget::admit_compute(
        gpu.gpu_context(),
        "generate_weather",
        &[&[crate::gpu::volume_noise::noise_entry(1)]],
        crate::shader::builtin::CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
        0,
    )
}

impl CloudGpu {
    pub(super) fn prune_bindings(&mut self, config: Option<VolumetricClouds3d>) {
        if let Some(pass) = &mut self.pass {
            pass.prune_bindings(config.is_some());
        }
        if config.is_none() {
            self.weather_override = None;
        }
        if config.is_none_or(|clouds| clouds.shadow_strength == 0.0) {
            self.shadow_bindings.clear();
        }
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        shared: &WorldVolumeNoise,
        noise: wgpu::TextureView,
        pipelines: Option<&mut CloudPipelines>,
    ) -> Result<Self, WgpuRenderError> {
        let device = gpu.device();
        let weather = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_cloud_weather"),
                size: wgpu::Extent3d {
                    width: WEATHER_SIZE,
                    height: WEATHER_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&Default::default());
        let pipeline_cache = gpu.pipeline_cache();
        let generate = shared.weather_pipeline(gpu)?;
        let weather_bindings = nara_render_core::gpu::GpuContext::create_bind_group(
            device,
            &wgpu::BindGroupDescriptor {
                label: Some(NOISE_LABEL),
                layout: &generate.get_bind_group_layout(0),
                entries: &[texture_entry(1, &weather)],
            },
        );
        let sampler = repeat_linear_sampler(device, NOISE_LABEL);
        let pass = pipelines.map(|pipelines| {
            pipelines.volume(pipeline_cache);
            VolumePass::new::<CloudUniform>(
                gpu,
                CLOUD_LABEL,
                pipelines.volume.take().unwrap(),
                true,
                (CLOUD_HISTORY, WORKGROUPS),
            )
        });
        let shadow_uniform = pass.as_ref().map_or_else(
            || crate::gpu::uniform_buffer::<CloudUniform>(gpu, crate::CLOUD_LIGHT_MASK.name),
            |pass| pass.uniform().clone(),
        );
        Ok(Self {
            pass,
            shadow_uniform,
            noise,
            weather,
            weather_override: None,
            sampler,
            generate,
            weather_bindings,
            initialization: GpuInitialization::default(),
            shadow_bindings: Vec::new(),
        })
    }

    pub(super) fn select_weather(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        authored: Option<&Weather>,
    ) -> Result<(), WgpuRenderError> {
        let next = authored
            .map(|weather| {
                gpu.submit_mip_demand(nara_render_core::gpu::ImageMipDemand::new(
                    weather.image.content_hash(),
                    0,
                    WEATHER_SIZE,
                ));
                gpu.sampled_image_with_residency(&weather.image)
            })
            .transpose()?;
        if next != self.weather_override {
            // VolumePass's shared key covers depth and history. Evict when its weather input changes.
            if let Some(pass) = &mut self.pass {
                pass.prune_bindings(false);
            }
            self.shadow_bindings.clear();
            self.weather_override = next;
        }
        Ok(())
    }

    pub(super) fn generate_weather(&self, gpu: &mut RenderFeature3dPrepare<'_, '_>) {
        self.initialization.run(gpu, |gpu| {
            gpu.record_scope("world.clouds.weather", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(NOISE_LABEL),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.generate);
                pass.set_bind_group(0, &self.weather_bindings, &[]);
                let [x, y, z] = dispatch::dispatch_workgroups_2d(
                    [WEATHER_SIZE; 2],
                    CLOUDS_NOISE_3D_GENERATE_WEATHER_WORKGROUP_SIZE,
                );
                pass.dispatch_workgroups(x, y, z);
            });
        });
    }

    pub(super) fn project_shadow(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        shadow: &wgpu::ComputePipeline,
        image: &wgpu::TextureView,
        residency: GpuAllocationId,
        wind: &WindField3d,
        uniform: &CloudUniform,
    ) -> Result<(), WgpuRenderError> {
        self.generate_weather(gpu);
        self.shadow_bindings
            .retain(|entry| entry.residency.is_live() && entry.wind_residency.is_live());
        let cached = self.shadow_bindings.iter().position(|entry| {
            entry.image == *image
                && entry.residency == residency
                && entry.wind_noise == wind.noise
                && entry.wind_residency == wind.noise_residency
        });
        let bindings = if let Some(index) = cached {
            self.shadow_bindings.remove(index)
        } else {
            let [weather, procedural] = authored::weather_bindings(
                self.weather_override.as_ref().map(|v| &v.0),
                &self.weather,
            );
            let group = nara_render_core::gpu::GpuContext::create_bind_group(
                gpu.device(),
                &wgpu::BindGroupDescriptor {
                    label: Some(crate::CLOUD_LIGHT_MASK.name),
                    layout: &shadow.get_bind_group_layout(0),
                    entries: &[
                        uniform_entry::<CloudUniform>(&self.shadow_uniform, 0),
                        texture_entry(4, &self.noise),
                        sampler_entry(5, &self.sampler),
                        texture_entry(10, image),
                        weather,
                        texture_entry(12, &wind.noise),
                        procedural,
                    ],
                },
            );
            ShadowBindings {
                image: image.clone(),
                residency,
                wind_noise: wind.noise.clone(),
                wind_residency: wind.noise_residency,
                group,
            }
        };
        copy_uniform(
            gpu,
            crate::CLOUD_LIGHT_MASK.name,
            &self.shadow_uniform,
            uniform,
        )?;
        gpu.record_scope("world.clouds.project_shadow", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(crate::CLOUD_LIGHT_MASK.name),
                timestamp_writes: None,
            });
            pass.set_pipeline(shadow);
            pass.set_bind_group(0, &bindings.group, &[]);
            let [x, y, z] = dispatch::dispatch_workgroups_2d(
                [SHADOW_SIZE; 2],
                CLOUDS_3D_PROJECT_SHADOW_WORKGROUP_SIZE,
            );
            pass.dispatch_workgroups(x, y, z);
        });
        if self.shadow_bindings.len() == 8 {
            self.shadow_bindings.remove(0);
        }
        self.shadow_bindings.push(bindings);
        Ok(())
    }
}
