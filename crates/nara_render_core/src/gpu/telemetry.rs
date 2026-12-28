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

pub use nara_render_settings::{GpuDrivenMode, GpuDrivenStats};
/// GPU observations published by the desktop and offscreen hosts. GPU readbacks can arrive
/// after submission. Each sample retains its original frame or submission identity.
#[derive(Debug, Default, Resource)]
pub struct GpuTelemetry {
    /// CPU-side work and its submission identity, available before GPU timings settle.
    pub native_work: Option<(SubmissionTicket, WgpuNativeWorkStats)>,
    #[cfg(feature = "timestamp-support")]
    pub timing_ticket: Option<SubmissionTicket>,
    #[cfg(feature = "timestamp-support")]
    pub frame_timing: Option<GpuFrameTiming>,
    #[cfg(feature = "timestamp-support")]
    pub pass_timings: Option<GpuPassTimings>,
    #[cfg(feature = "timestamp-support")]
    pub counters: Option<GpuCounterSample>,
    #[cfg(not(feature = "gpu-resource-stats"))]
    pub gpu_driven_stats: DisabledGpuDrivenStats,
    #[cfg(feature = "gpu-resource-stats")]
    pub gpu_driven_stats: HashMap<(RenderTarget, RenderViewId), GpuDrivenStats>,
}

/// Keeps shader diagnostics live without materializing the optional stats iterator.
#[cfg(not(feature = "gpu-resource-stats"))]
#[derive(Debug, Default)]
pub struct DisabledGpuDrivenStats;
#[cfg(not(feature = "gpu-resource-stats"))]
impl DisabledGpuDrivenStats {
    pub fn clear(&mut self) {}
    pub fn extend(
        &mut self,
        _: impl IntoIterator<Item = ((RenderTarget, RenderViewId), GpuDrivenStats)>,
    ) {
    }
}
impl GpuTelemetry {
    #[cfg(feature = "timestamp-support")]
    pub(super) fn publish_completed(
        &mut self,
        timing: Option<(SubmissionTicket, GpuFrameTiming, Option<&GpuPassTimings>)>,
        counters: Option<GpuCounterSample>,
    ) {
        self.timing_ticket = timing.map(|t| t.0);
        self.frame_timing = timing.map(|t| t.1);
        self.pass_timings = timing.and_then(|t| t.2.cloned());
        self.counters = counters;
    }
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

/// Initializes telemetry resources published by desktop and offscreen render hosts.
pub fn init_resources(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<GpuTelemetry>()?
        .init_resource::<RenderShaderErrors>()?;
    #[cfg(feature = "timestamp-support")]
    app.init_resource::<GpuProfilerConfig>()?;
    Ok(())
}
