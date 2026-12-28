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

pub(super) struct Exposure {
    groups: super::bindings::PassBindings,
    layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    pipelines: [Option<wgpu::ComputePipeline>; 2],
    histogram: Option<wgpu::Buffer>,
}

impl Exposure {
    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        use nara_render_core::gpu::LayoutEntries;
        let dim = wgpu::TextureViewDimension::D2;
        let read = LayoutEntries::sampled(
            wgpu::TextureSampleType::Float { filterable: false },
            dim,
            false,
        );
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_auto_exposure"),
            entries: &LayoutEntries(wgpu::ShaderStages::COMPUTE).sequential([
                LayoutEntries::uniform::<Params>(false),
                LayoutEntries::storage::<[u32; BIN_COUNT as usize]>(false, false),
                read,
                read,
                LayoutEntries::storage_texture(
                    wgpu::StorageTextureAccess::WriteOnly,
                    wgpu::TextureFormat::Rgba32Float,
                    dim,
                ),
            ]),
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
            groups: super::bindings::PassBindings::new(256, 4),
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
        hdr: nara_render_core::gpu::GraphTexture<'_>,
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
        let history_ids = [pair.prev_residency, Some(pair.current_residency)];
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
        let (uniform, uniform_id) = context.upload_buffer_with_allocation(
            "nara_auto_exposure",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&params),
        )?;
        use nara_render_core::gpu::{BindGroupKind, binding, buffer_binding, texture_binding};
        let group = self.groups.group(
            context.device,
            &self.layout,
            (
                BindGroupKind::Other,
                "nara_auto_exposure",
                &[
                    buffer_binding(
                        0,
                        &uniform,
                        0,
                        wgpu::BufferSize::new(size_of::<Params>() as u64),
                    ),
                    binding(1, histogram.as_entire_binding()),
                    texture_binding(2, hdr.target.view),
                    texture_binding(3, previous.as_ref().unwrap_or(hdr.target.view)),
                    texture_binding(4, &current),
                ],
            ),
            [
                Some(uniform_id),
                hdr.allocation_id,
                history_ids[0],
                history_ids[1],
            ],
        );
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
                &group,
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
