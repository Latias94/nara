use std::num::NonZeroU32;

use nara::{
    GpuScopeKind, GpuScopeTimings, GpuTimingScope, MAX_PROFILED_SCOPES,
    render_wgpu::{self, GpuCounterRange, GpuCounterReservationError, GpuProfilerConfig, Renderer},
};

#[test]
fn renderer_profiling_types_are_available_through_the_facade() {
    let _: fn(&Renderer) -> Option<&GpuScopeTimings> = Renderer::latest_gpu_scope_timings;
    let _: fn(&GpuScopeTimings) -> &[GpuTimingScope] = GpuScopeTimings::flat;
    let _: render_wgpu::GpuScopeKind = GpuScopeKind::Frame;
    let _: [(); MAX_PROFILED_SCOPES] = [(); render_wgpu::MAX_PROFILED_SCOPES];
    let _: fn(
        &mut GpuProfilerConfig,
        &'static str,
        NonZeroU32,
    ) -> Result<GpuCounterRange, GpuCounterReservationError> =
        GpuProfilerConfig::reserve_gpu_counters;
}
