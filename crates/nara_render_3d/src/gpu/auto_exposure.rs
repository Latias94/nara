use crate::gpu::GpuResult;
use crate::gpu::bindings;
use bytemuck::{Pod, Zeroable};
use nara_render_core::{
    Extent2d, ExtractedView, ViewportRect,
    gpu::{PooledTextureDescriptor, RenderPassContext, ViewTemporalContext},
};

use nara_render_data_3d::AutoExposure3d;

pub(super) const OUTPUT: nara_render_core::gpu::GraphResourceKey =
    nara_render_core::gpu::GraphResourceKey::new("nara.3d", "display_exposure");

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

const ENTRY_POINTS: [&str; 2] = ["build_histogram", "adapt_exposure"];
// Cache both stages across uniform rotation and the two history textures.
const GROUP_CAPACITY: usize = 512;
const GROUP_TTL: u64 = 8;

pub(super) fn layout_entries() -> (
    [wgpu::BindGroupLayoutEntry; 3],
    [wgpu::BindGroupLayoutEntry; 4],
) {
    use nara_render_core::gpu::LayoutEntries;
    type Histogram = [u32; BIN_COUNT as usize];
    let compute = LayoutEntries(wgpu::ShaderStages::COMPUTE);
    let dim = wgpu::TextureViewDimension::D2;
    let read = LayoutEntries::sampled(
        wgpu::TextureSampleType::Float { filterable: false },
        dim,
        false,
    );
    let uniform = compute.at(0, LayoutEntries::uniform::<Params>(false));
    let build = [
        uniform,
        compute.at(1, LayoutEntries::storage::<Histogram>(false, false)),
        compute.at(2, read),
    ];
    let adapt = [
        uniform,
        compute.at(3, read),
        compute.at(
            4,
            LayoutEntries::storage_texture(
                wgpu::StorageTextureAccess::WriteOnly,
                wgpu::TextureFormat::Rgba32Float,
                dim,
            ),
        ),
        compute.at(5, LayoutEntries::storage::<Histogram>(true, false)),
    ];
    (build, adapt)
}

pub(super) fn stage(
    index: usize,
) -> (
    Vec<wgpu::BindGroupLayoutEntry>,
    nara_render_core::gpu::PipelineRequirements,
) {
    use super::binding_budget::compute;
    use crate::shader::builtin::*;
    let (build, adapt) = layout_entries();
    if index == 0 {
        let bytes = size_of::<[u32; BIN_COUNT as usize]>() as u32;
        (
            build.to_vec(),
            compute(&build, AUTO_EXPOSURE_BUILD_HISTOGRAM_WORKGROUP_SIZE, bytes),
        )
    } else {
        (
            adapt.to_vec(),
            compute(&adapt, AUTO_EXPOSURE_ADAPT_EXPOSURE_WORKGROUP_SIZE, 0),
        )
    }
}

pub(super) struct Exposure {
    groups: super::bindings::PassBindings,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    pipelines: [Option<ExposureStage>; 2],
    histogram: Option<wgpu::Buffer>,
}

struct ExposureStage {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl ExposureStage {
    fn ensure<'a>(
        slot: &'a mut Option<Self>,
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        cache: Option<&wgpu::PipelineCache>,
        index: usize,
    ) -> &'a mut Self {
        slot.get_or_insert_with(|| {
            let entry = ENTRY_POINTS[index];
            let layout = bindings::layout(device, entry, &stage(index).0);
            let pipeline =
                nara_render_core::gpu::compute_pipeline(device, shader, &layout, entry, cache);
            Self { pipeline, layout }
        })
    }
}

impl Exposure {
    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = bindings::shader(
            device,
            "nara_auto_exposure",
            crate::shader::builtin::AUTO_EXPOSURE(),
        );
        Self {
            shader,
            cache: cache.cloned(),
            pipelines: Default::default(),
            histogram: None,
            groups: super::bindings::PassBindings::new(GROUP_CAPACITY, GROUP_TTL),
        }
    }

    pub(super) fn prewarm(&mut self, device: &wgpu::Device, index: usize) -> bool {
        let hit = self.pipelines[index].is_some();
        ExposureStage::ensure(
            &mut self.pipelines[index],
            device,
            &self.shader,
            self.cache.as_ref(),
            index,
        );
        hit
    }
    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        hdr: nara_render_core::gpu::GraphTexture<'_>,
        temporal: ViewTemporalContext,
        settings: AutoExposure3d,
        display: &wgpu::Texture,
    ) -> GpuResult {
        let [histogram_stage, adapt_stage] = &mut self.pipelines;
        let stages = [
            ExposureStage::ensure(
                histogram_stage,
                context.device,
                &self.shader,
                self.cache.as_ref(),
                0,
            ),
            ExposureStage::ensure(
                adapt_stage,
                context.device,
                &self.shader,
                self.cache.as_ref(),
                1,
            ),
        ];
        let viewport = view.viewport;
        let (slot, descriptor) = history_texture();
        let [pair] = context
            .prepare_history_group(view.id, [(slot, descriptor, temporal.reset_lighting)])?;
        let history_ids = [pair.prev_residency, Some(pair.current_residency)];
        let (previous, current, valid) =
            (pair.prev.cloned(), pair.current.clone(), pair.history_valid);
        let histogram = self.histogram.get_or_insert_with(|| {
            bindings::buffer(
                context,
                "nara_luminance_histogram",
                BIN_COUNT * 4,
                bindings::STORAGE_UPLOAD,
            )
        });
        let mut params = Params::new(settings, viewport, temporal.delta_seconds);
        params.history_valid = valid.into();
        let (uniform, uniform_id) =
            crate::gpu::bindings::uniform(context, "nara_auto_exposure", &params)?;
        use nara_render_core::gpu::{BindGroupKind, binding, buffer_binding, texture_binding};
        let params = buffer_binding(
            0,
            &uniform,
            0,
            wgpu::BufferSize::new(size_of::<Params>() as u64),
        );
        let build = self.groups.group(
            context.device,
            &stages[0].layout,
            (
                BindGroupKind::Other,
                "nara_auto_exposure_histogram",
                &[
                    params.clone(),
                    binding(1, histogram.as_entire_binding()),
                    texture_binding(2, hdr.target.view),
                ],
            ),
            [Some(uniform_id), hdr.allocation_id],
        );
        let adapt = self.groups.group(
            context.device,
            &stages[1].layout,
            (
                BindGroupKind::Other,
                "nara_auto_exposure_adapt",
                &[
                    params,
                    texture_binding(3, previous.as_ref().unwrap_or(hdr.target.view)),
                    texture_binding(4, &current),
                    binding(5, histogram.as_entire_binding()),
                ],
            ),
            [
                Some(uniform_id),
                history_ids[0].or(hdr.allocation_id),
                history_ids[1],
            ],
        );
        context.encoder.clear_buffer(histogram, 0, None);
        // Each dispatch has its own usage scope. Rebinding the histogram read-only
        // makes the storage write -> read dependency visible inside this pass.
        let mut pass = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_auto_exposure"),
            timestamp_writes: None,
        });
        let workgroups = [
            crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [viewport.physical_width, viewport.physical_height],
                crate::shader::builtin::AUTO_EXPOSURE_BUILD_HISTOGRAM_WORKGROUP_SIZE,
            ),
            crate::shader::builtin::dispatch::dispatch_workgroups_1d(
                1,
                crate::shader::builtin::AUTO_EXPOSURE_ADAPT_EXPOSURE_WORKGROUP_SIZE,
            ),
        ];
        for (index, (group, [x, y, z])) in [build, adapt].iter().zip(workgroups).enumerate() {
            pass.set_pipeline(&stages[index].pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.dispatch_workgroups(x, y, z);
        }
        drop(pass);
        context.encoder.copy_texture_to_texture(
            current.texture().as_image_copy(),
            display.as_image_copy(),
            display.size(),
        );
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
