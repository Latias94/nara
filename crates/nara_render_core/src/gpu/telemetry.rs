use std::collections::HashMap;

use nara_app::{App, PluginError};
use nara_asset::Handle;
use nara_ecs::{Entity, Resource};

use crate::{RenderTarget, RenderViewId, shader::PostProcessShaderAsset};

#[cfg(feature = "timestamp-support")]
use super::{GpuCounterSample, GpuFrameTiming, GpuPassTimings, GpuProfilerConfig, GpuScopeTimings};
use super::{
    PostProcessShaderDiagnostic, PostProcessStage, SubmissionTicket, WgpuNativeWorkStats,
    WgpuRenderError,
};

/// Selects how the main 3D raster submits static opaque and masked geometry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GpuDrivenMode {
    /// Use indirect draws on devices with the required WebGPU capabilities.
    #[default]
    Auto,
    /// Request indirect draws, falling back to direct draws on an incapable device.
    Indirect,
    /// Use CPU frustum culling and direct draws for all instances.
    CpuDirect,
}

/// Counters from the most recent submission of one 3D view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuDrivenStats {
    pub requested_mode: GpuDrivenMode,
    /// The resolved device mode, which can still submit individual draws directly.
    pub active_mode: GpuDrivenMode,
    /// Main color draw commands eligible for GPU culling, including zero-count commands.
    pub eligible_indirect_draws: usize,
    /// Main color draw commands submitted directly, after CPU frustum culling and batching.
    pub cpu_fallback_draws: usize,
    /// Previous Hi-Z was available for temporal occlusion testing.
    pub hiz_pass1_active: bool,
    /// Current Hi-Z was used for disocclusion recovery.
    pub hiz_pass2_active: bool,
    /// Device-wide geometry pool residency at the time of submission.
    pub pool_pages: usize,
    pub pool_bytes: u64,
}

/// GPU observations published by the desktop and offscreen hosts. GPU readbacks can arrive
/// after submission. Each sample retains its original frame or submission identity.
#[derive(Debug, Default, Resource)]
pub struct GpuTelemetry {
    /// CPU-side work and its submission identity, available before GPU timings settle.
    pub native_work: Option<(SubmissionTicket, WgpuNativeWorkStats)>,
    #[cfg(feature = "timestamp-support")]
    pub frame_timing: Option<GpuFrameTiming>,
    #[cfg(feature = "timestamp-support")]
    pub pass_timings: Option<GpuPassTimings>,
    #[cfg(feature = "timestamp-support")]
    pub counters: Option<GpuCounterSample>,
    pub gpu_driven_stats: HashMap<(RenderTarget, RenderViewId), GpuDrivenStats>,
}

impl GpuTelemetry {
    #[cfg(feature = "timestamp-support")]
    pub fn scope_timings(&self) -> Option<&GpuScopeTimings> {
        Some(self.pass_timings.as_ref()?.scopes())
    }

    /// Converts the latest scope tree to hierarchical trace spans on this recorder's clock.
    #[cfg(feature = "timestamp-support")]
    pub fn trace_spans(
        &self,
        recorder: &nara_app::profiling::ChromeTraceRecorder,
    ) -> Vec<nara_app::profiling::GpuTraceSpan> {
        self.scope_timings()
            .map_or_else(Vec::new, |scopes| scopes.to_trace_spans(recorder))
    }
}

/// Shader validation errors currently observed by the host's render passes.
#[derive(Debug, Default, Resource)]
pub struct RenderShaderErrors {
    pub material_pipeline_errors: HashMap<Entity, WgpuRenderError>,
    pub custom_post_process_errors: Vec<PostProcessShaderDiagnostic>,
}

impl RenderShaderErrors {
    pub fn material_pipeline_error(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.material_pipeline_errors.get(&entity)
    }

    pub fn custom_post_process_error(
        &self,
        view: RenderViewId,
        stage: PostProcessStage,
        shader: Handle<PostProcessShaderAsset>,
    ) -> Option<&WgpuRenderError> {
        self.custom_post_process_errors
            .iter()
            .find(|error| {
                error.view == view && error.stage == stage && error.shader == Some(shader)
            })
            .map(|error| &error.error)
    }
}

pub(crate) fn init_resources(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<GpuTelemetry>()?
        .init_resource::<RenderShaderErrors>()?;
    #[cfg(feature = "timestamp-support")]
    app.init_resource::<GpuProfilerConfig>()?;
    Ok(())
}
