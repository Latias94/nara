use std::{path::Path, sync::Arc};

use nara_ecs::World;
#[cfg(feature = "scene-preview")]
use nara_editor_gizmo::{
    EditorOverlay3dPass, EditorOverlayPass, OverlayFrame, OverlayFrame3d, OverlayState,
    OverlayState3d,
};
#[cfg(feature = "scene-preview")]
use nara_render_2d::gpu::SpriteTilePass;
use nara_render_core::gpu::{
    DEFAULT_GPU_TIMEOUT, FrameReadback, GpuContext, GpuResidencySnapshot, GpuTimingState,
    PlatformTier, RenderInput, RenderReport, Renderer, SubmissionTicket, TextureCacheStats,
    WgpuImageOutput, WgpuRenderError, default_memory_hints_for_tier, request_native_device_raw,
    resolve_device_limits,
};
use nara_render_host::encode_rgba8_png;

#[derive(Debug, thiserror::Error)]
pub enum ViewportError {
    #[error(transparent)]
    Render(#[from] WgpuRenderError),
    #[error("all viewport targets are still in use")]
    TargetsBusy,
    #[error("the renderer did not export a usable native viewport texture")]
    InvalidOutput,
}

/// A native device and its negotiated requirements for use by the viewport and its host.
pub struct ViewportDevice {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub required_features: wgpu::Features,
    pub required_limits: wgpu::Limits,
}

/// Requests a device suitable for viewport rendering. The host can install its callbacks on the
/// raw device before creating a shared context.
pub fn request_viewport_device() -> Result<ViewportDevice, WgpuRenderError> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let (adapter, device, queue, required_features, required_limits) = request_native_device_raw(
        &instance,
        true,
        "Nara Editor Shared Device",
        |adapter| {
            let required_limits = resolve_device_limits(adapter, PlatformTier::Desktop);
            // Both passes target WebGPU core. Wireframe is shader-based, including on software adapters.
            let optional = wgpu::Features::TIMESTAMP_QUERY
                | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
                | wgpu::Features::PIPELINE_CACHE;
            (adapter.features() & optional, required_limits)
        },
        default_memory_hints_for_tier(PlatformTier::Desktop),
    )?;

    Ok(ViewportDevice {
        instance,
        adapter,
        device,
        queue,
        required_features,
        required_limits,
    })
}

pub struct RenderedFrame {
    /// Keep this owner alive until the host has finished sampling the texture on the GPU.
    pub output: Arc<WgpuImageOutput>,
    pub report: RenderReport,
    pub texture_cache: TextureCacheStats,
    pub residency: Option<GpuResidencySnapshot>,
    pub sample_age_frames: u32,
}

pub struct ViewportGpuTiming {
    pub session_epoch: u64,
    pub epoch: u64,
    pub serial: u64,
    pub duration_ns: u64,
    pub frame_ms: Option<f32>,
    pub passes: Vec<nara_app::profiling::GpuTraceSpan>,
}

#[cfg(feature = "scene-preview")]
pub(crate) fn enable_pass_profiling(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    use nara_render_core::gpu::{GpuProfilerConfig, init_telemetry_resources};

    init_telemetry_resources(app)?;
    if let Some(mut config) = app.world_mut()?.get_resource_mut::<GpuProfilerConfig>() {
        config.pass_profiling = true;
    }
    Ok(())
}

/// Owns the renderer and overlay passes for one device generation.
pub struct ViewportGpu {
    gpu: GpuContext,
    renderer: Renderer,
    timestamps: bool,
    trace: nara_app::profiling::ChromeTraceRecorder,
    residency: Option<GpuResidencySnapshot>,
    age: u32,
    session_epoch: u64,
    // Retain only the submission identity, never the frame packet or its resources.
    reports: std::collections::VecDeque<(u64, SubmissionTicket)>,
    #[cfg(feature = "scene-preview")]
    overlay: OverlayState,
    #[cfg(feature = "scene-preview")]
    overlay_3d: OverlayState3d,
    #[cfg(feature = "scene-preview")]
    spatial_overlay_active: bool,
}

impl ViewportGpu {
    pub fn new(gpu: GpuContext) -> Result<Self, ViewportError> {
        let renderer = Renderer::new(gpu.clone());
        #[cfg(feature = "scene-preview")]
        let (renderer, overlay, overlay_3d) = {
            let mut renderer = renderer;
            nara_post_process::register_stock_post_process(renderer.passes_mut());
            SpriteTilePass::register(renderer.passes_mut())?;
            let (pass, overlay) = EditorOverlayPass::new();
            pass.register(renderer.passes_mut())
                .map_err(WgpuRenderError::from)?;
            let mut pass_3d = nara_render_3d::Gpu3dPass::default();
            nara_sprite_3d::install_sprite_3d_features(&mut pass_3d);
            pass_3d.register(renderer.passes_mut())?;
            let (pass, overlay_3d) = EditorOverlay3dPass::new();
            pass.register(renderer.passes_mut())
                .map_err(WgpuRenderError::from)?;
            (renderer, overlay, overlay_3d)
        };
        Ok(Self {
            #[cfg(feature = "scene-preview")]
            overlay_3d,
            #[cfg(feature = "scene-preview")]
            spatial_overlay_active: false,
            gpu,
            timestamps: false,
            trace: nara_app::profiling::ChromeTraceRecorder::new(0),
            residency: None,
            age: 0,
            session_epoch: renderer.context().epoch().get(),
            reports: Default::default(),
            renderer,
            #[cfg(feature = "scene-preview")]
            overlay,
        })
    }

    pub fn timestamps_supported(&self) -> bool {
        self.timestamps
    }

    pub fn retain_report(&mut self, _frame_index: u64, report: RenderReport) {
        if self.timestamps {
            // Match the editor history capacity even if readbacks stall.
            if self.reports.len() >= 240 {
                self.reports.pop_front();
            }
            self.reports
                .push_back((self.session_epoch, report.ticket.ticket()));
        }
    }

    pub fn has_pending_timings(&self) -> bool {
        !self.reports.is_empty()
    }

    /// Retire a failed readback without consuming any pending or successful tickets.
    pub fn take_failed_timing(&mut self) -> Option<(u64, SubmissionTicket)> {
        let index = self.reports.iter().position(|&(session, id)| {
            let state = self.renderer.timing_status(id);
            session == self.session_epoch && !state.is_pending() && state.value().is_none()
        })?;
        self.reports.remove(index)
    }

    pub fn sample_gpu(&mut self) -> Option<ViewportGpuTiming> {
        let (index, timing) =
            self.reports
                .iter()
                .enumerate()
                .find_map(|(index, &(session_epoch, id))| {
                    if session_epoch != self.session_epoch {
                        return None;
                    }
                    let (frame, passes) = self.renderer.gpu_timings_for_submission(id)?;
                    Some((
                        index,
                        ViewportGpuTiming {
                            session_epoch,
                            epoch: id.epoch.get(),
                            serial: id.serial,
                            duration_ns: frame.duration.as_nanos() as u64,
                            frame_ms: Some(frame.duration.as_secs_f32() * 1000.),
                            passes: passes.map_or_else(Vec::new, |p| p.to_trace_spans(&self.trace)),
                        },
                    ))
                })?;
        self.reports.remove(index);
        Some(timing)
    }

    #[cfg(feature = "scene-preview")]
    pub fn update_overlay(&self, overlay: OverlayFrame) {
        self.overlay.update(overlay);
    }

    #[cfg(feature = "scene-preview")]
    pub fn update_spatial_overlay(&mut self, frame: Option<OverlayFrame3d>) {
        if frame.is_some() || self.spatial_overlay_active {
            self.spatial_overlay_active = frame.is_some();
            self.overlay_3d.update(frame.unwrap_or_default());
        }
    }

    #[cfg(feature = "scene-preview")]
    pub fn spatial_overlay_active(&self) -> bool {
        self.spatial_overlay_active
    }

    pub fn render(
        &mut self,
        world: &World,
        input: &RenderInput,
    ) -> Result<RenderedFrame, ViewportError> {
        let (output, report) = self
            .renderer
            .render_to_image(world, input)
            .map_err(|error| match error {
                WgpuRenderError::TargetsBusy => ViewportError::TargetsBusy,
                other => other.into(),
            })?;

        self.timestamps = matches!(
            self.renderer
                .populate_gpu_budget(&mut Default::default(), &report),
            GpuTimingState::Pending | GpuTimingState::Collected
        );
        if output.native_texture().is_none() {
            return Err(ViewportError::InvalidOutput);
        }

        if self.age == 0 {
            self.residency = self.renderer.residency_snapshot();
        }
        let sample_age_frames = self.age;
        self.age = (self.age + 1) % 30;
        Ok(RenderedFrame {
            output: Arc::new(output),
            report,
            texture_cache: self.renderer.texture_cache_stats(),
            residency: self.residency,
            sample_age_frames,
        })
    }

    pub fn read_pixels(&mut self, output: &WgpuImageOutput) -> Result<Vec<u8>, WgpuRenderError> {
        let rgba =
            FrameReadback::default().read_image_rgba8(&self.gpu, output, DEFAULT_GPU_TIMEOUT)?;
        self.renderer.check_errors()?;
        Ok(rgba)
    }

    pub fn save_viewport_png(&self, output: &WgpuImageOutput, path: &Path) -> anyhow::Result<()> {
        let extent = output.extent();
        let rgba =
            FrameReadback::default().read_image_rgba8(&self.gpu, output, DEFAULT_GPU_TIMEOUT)?;
        let png = encode_rgba8_png(extent.width, extent.height, &rgba)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, png)?;
        Ok(())
    }

    /// Access the renderer to register passes and configure the viewport's render pipeline.
    pub fn renderer_mut(&mut self) -> &mut Renderer {
        &mut self.renderer
    }

    pub fn gpu_context(&self) -> &GpuContext {
        &self.gpu
    }
}
