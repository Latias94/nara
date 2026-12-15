use bytemuck::{Pod, Zeroable};
use nara_render_core::{
    Extent2d, ExtractedView, ViewportRect,
    gpu::{PooledTextureDescriptor, RenderPassContext, ViewTemporalContext, WgpuRenderError},
};

use crate::AutoExposure3d;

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
    groups: nara_render_core::gpu::post_process::BindingCache<ExposureInputs, wgpu::BindGroup>,
    layout: wgpu::BindGroupLayout,
    build: wgpu::ComputePipeline,
    adapt: wgpu::ComputePipeline,
    histogram: Option<wgpu::Buffer>,
}

impl Exposure {
    pub(super) fn new(device: &wgpu::Device) -> Self {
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
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_auto_exposure"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_auto_exposure"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::AUTO_EXPOSURE.into()),
        });
        let pipeline = |entry| {
            nara_render_core::gpu::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                },
            )
        };
        Self {
            layout,
            build: pipeline("build_histogram"),
            adapt: pipeline("adapt_exposure"),
            histogram: None,
            groups: Default::default(),
        }
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        hdr: &wgpu::TextureView,
        temporal: ViewTemporalContext,
        settings: AutoExposure3d,
    ) -> Result<(), WgpuRenderError> {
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
        let binding = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let frame = context.frame.frame_index();
        self.groups.prune(frame);
        let inputs = ExposureInputs {
            uniform: uniform.clone(),
            hdr: hdr.clone(),
            previous: previous.clone(),
            current: current.clone(),
        };
        let group = self.groups.get_or_create(&inputs, frame, || {
            nara_render_core::gpu::GpuContext::create_bind_group(
                context.device,
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_auto_exposure"),
                    layout: &self.layout,
                    entries: &[
                        binding(
                            0,
                            wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &uniform,
                                offset: 0,
                                size: wgpu::BufferSize::new(size_of::<Params>() as u64),
                            }),
                        ),
                        binding(1, histogram.as_entire_binding()),
                        binding(2, wgpu::BindingResource::TextureView(hdr)),
                        binding(
                            3,
                            wgpu::BindingResource::TextureView(previous.as_ref().unwrap_or(hdr)),
                        ),
                        binding(4, wgpu::BindingResource::TextureView(&current)),
                    ],
                },
            )
        });
        context.encoder.clear_buffer(histogram, 0, None);
        for (pipeline, [x, y, z]) in [
            (
                &self.build,
                crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                    [viewport.physical_width, viewport.physical_height],
                    crate::shader::builtin::AUTO_EXPOSURE_BUILD_HISTOGRAM_WORKGROUP_SIZE,
                ),
            ),
            (
                &self.adapt,
                crate::shader::builtin::dispatch::dispatch_workgroups_1d(
                    1,
                    crate::shader::builtin::AUTO_EXPOSURE_ADAPT_EXPOSURE_WORKGROUP_SIZE,
                ),
            ),
        ] {
            let mut pass = context.encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(x, y, z);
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
#[path = "../../tests/unit/gpu/auto_exposure.rs"]
mod tests;
