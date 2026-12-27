use bytemuck::{Pod, Zeroable};
use nara_render_core::{
    Extent2d, ExtractedView, ViewportRect,
    gpu::{PooledTextureDescriptor, RenderPassContext, ViewTemporalContext, WgpuRenderError},
};

use nara_render_data_3d::AutoExposure3d;

const BIN_COUNT: u64 = 64;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    viewport: [u32; 4],
    ev: [f32; 4],
    adaptation: [f32; 4],
    high_percentile: f32,
    history_valid: u32,
    low_light_threshold_ev: f32,
    low_light_bias_ev: f32,
}

impl Params {
    fn new(settings: AutoExposure3d, viewport: ViewportRect, delta: f32) -> Self {
        let finite = |value: f32, fallback| if value.is_finite() { value } else { fallback };
        let defaults = AutoExposure3d::default();
        let min = finite(settings.min_ev, defaults.min_ev).clamp(-20.0, 20.0);
        let max = finite(settings.max_ev, defaults.max_ev).clamp(-20.0, 20.0);
        let low = finite(settings.low_percentile, defaults.low_percentile).clamp(0.0, 1.0);
        let high = finite(settings.high_percentile, defaults.high_percentile).clamp(0.0, 1.0);
        let (low, high) = if low < high {
            (low, high)
        } else {
            (defaults.low_percentile, defaults.high_percentile)
        };
        Self {
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            ev: [
                min.min(max),
                min.max(max),
                finite(settings.exposure_compensation_ev, 0.0).clamp(-20.0, 20.0),
                low,
            ],
            adaptation: [
                finite(settings.adaptation_speed_up, defaults.adaptation_speed_up).max(0.0),
                finite(
                    settings.adaptation_speed_down,
                    defaults.adaptation_speed_down,
                )
                .max(0.0),
                finite(delta, 0.0).clamp(0.0, 0.25),
                0.0,
            ],
            high_percentile: high,
            history_valid: 0,
            low_light_threshold_ev: finite(
                settings.low_light_threshold_ev,
                defaults.low_light_threshold_ev,
            )
            .clamp(-20.0, 20.0),
            low_light_bias_ev: finite(settings.low_light_bias_ev, defaults.low_light_bias_ev)
                .clamp(-20.0, 0.0),
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct ExposureInputs {
    uniform: wgpu::Buffer,
    hdr: wgpu::TextureView,
    previous: Option<wgpu::TextureView>,
    current: wgpu::TextureView,
}

pub(super) struct Exposure {
    clock: nara_render_core::gpu::SubmissionSequence,
    groups: nara_render_core::gpu::post_process::BindingCache<ExposureInputs, wgpu::BindGroup>,
    layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    pipelines: [Option<wgpu::ComputePipeline>; 2],
    histogram: Option<wgpu::Buffer>,
}

impl Exposure {
    pub(super) fn begin_frame(&mut self) {
        self.groups.prune(self.clock.advance());
    }
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty,
            count: None,
        };
        let buffer = |ty| wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let read_texture = wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_auto_exposure"),
            entries: &[
                entry(0, buffer(wgpu::BufferBindingType::Uniform)),
                entry(
                    1,
                    buffer(wgpu::BufferBindingType::Storage { read_only: false }),
                ),
                entry(2, read_texture),
                entry(3, read_texture),
                entry(
                    4,
                    wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba32Float,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                ),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_auto_exposure"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::AUTO_EXPOSURE().into()),
        });
        Self {
            shader,
            cache: cache.cloned(),
            pipelines: Default::default(),
            layout,
            histogram: None,
            groups: Default::default(),
            clock: Default::default(),
        }
    }

    pub(super) fn prewarm(&mut self, device: &wgpu::Device, index: usize) -> bool {
        let hit = self.pipelines[index].is_some();
        self.pipelines[index].get_or_insert_with(|| {
            nara_render_core::gpu::compute_pipeline(
                device,
                &self.shader,
                &self.layout,
                ["build_histogram", "adapt_exposure"][index],
                self.cache.as_ref(),
            )
        });
        hit
    }
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        hdr: &wgpu::TextureView,
        temporal: ViewTemporalContext,
        settings: AutoExposure3d,
    ) -> Result<(), WgpuRenderError> {
        for i in 0..2 {
            self.prewarm(context.device, i);
        }
        let viewport = view.viewport;
        let (slot, descriptor) = history_texture();
        let [pair] = context
            .prepare_history_group(view.id, [(slot, descriptor, temporal.reset_lighting)])?;
        let (previous, current, valid) =
            (pair.prev.cloned(), pair.current.clone(), pair.history_valid);
        let histogram = self.histogram.get_or_insert_with(|| {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_luminance_histogram"),
                size: BIN_COUNT * 4,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let mut params = Params::new(settings, viewport, temporal.delta_seconds);
        params.history_valid = valid.into();
        let uniform = context.upload_buffer(
            "nara_auto_exposure",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&params),
        )?;
        use nara_render_core::gpu::{bind_group, binding, buffer_binding, texture_binding};
        let frame = self.clock.current();
        let inputs = ExposureInputs {
            uniform: uniform.clone(),
            hdr: hdr.clone(),
            previous: previous.clone(),
            current: current.clone(),
        };
        let group = self.groups.get_or_create(&inputs, frame, || {
            bind_group(
                context.device,
                "nara_auto_exposure",
                &self.layout,
                &[
                    buffer_binding(
                        0,
                        &uniform,
                        0,
                        wgpu::BufferSize::new(size_of::<Params>() as u64),
                    ),
                    binding(1, histogram.as_entire_binding()),
                    texture_binding(2, hdr),
                    texture_binding(3, previous.as_ref().unwrap_or(hdr)),
                    texture_binding(4, &current),
                ],
            )
        });
        context.encoder.clear_buffer(histogram, 0, None);
        for (pipeline, groups) in [
            (
                self.pipelines[0].as_ref().unwrap(),
                crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                    [viewport.physical_width, viewport.physical_height],
                    crate::shader::builtin::AUTO_EXPOSURE_BUILD_HISTOGRAM_WORKGROUP_SIZE,
                ),
            ),
            (
                self.pipelines[1].as_ref().unwrap(),
                crate::shader::builtin::dispatch::dispatch_workgroups_1d(
                    1,
                    crate::shader::builtin::AUTO_EXPOSURE_ADAPT_EXPOSURE_WORKGROUP_SIZE,
                ),
            ),
        ] {
            nara_render_core::gpu::dispatch_compute(
                context.encoder,
                Some("nara_auto_exposure"),
                pipeline,
                group,
                groups,
            );
        }
        context.mark_history_written(view.id, slot);
        context.publish_view_exposure(view.id, current);
        Ok(())
    }
}

pub(super) fn history_texture() -> (&'static str, PooledTextureDescriptor) {
    (
        "nara.3d.exposure",
        PooledTextureDescriptor {
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            ..PooledTextureDescriptor::target(
                Extent2d {
                    width: 1,
                    height: 1,
                },
                wgpu::TextureFormat::Rgba32Float,
            )
        },
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/passes/auto_exposure.rs"]
mod tests;
