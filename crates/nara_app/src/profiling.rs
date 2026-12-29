//! Frame and resource budgets, with optional CPU and GPU Chrome Trace capture.
//!
//! With the `profiling` feature, install a subscriber before creating the app and adding plugins.
//! Spans under `nara_app::profiling` cover frames and schedule invocations, including fixed ticks.
//! Bevy emits `system` and `system_commands` spans for system work and command application.

use nara_ecs::World;

#[cfg(feature = "telemetry")]
mod runtime;
#[cfg(feature = "profiling")]
use crate::{FixedTime, FrameExecutionStart};
#[cfg(feature = "profiling")]
use nara_ecs::bevy_ecs::schedule::InternedScheduleLabel;
#[cfg(feature = "profiling")]
pub(crate) use runtime::Invocation;
#[cfg(feature = "telemetry")]
pub use runtime::RuntimeTelemetry;

/// Enter a CPU phase until the end of the enclosing block. Without the app's
/// profiling feature the span and its fields compile away in all consumers.
#[cfg(feature = "profiling")]
#[macro_export]
macro_rules! profile_scope {
    ($($fields:tt)*) => {
        let _phase = if $crate::profiling::has_active_subscriber() {
            Some($crate::profiling::info_span!($($fields)*).entered())
        } else {
            None
        };
    };
}

#[cfg(not(feature = "profiling"))]
#[macro_export]
macro_rules! profile_scope {
    ($($fields:tt)*) => {};
}

#[cfg(feature = "profiling")]
#[inline]
#[doc(hidden)]
pub fn has_active_subscriber() -> bool {
    tracing::dispatcher::get_default(|dispatch| !dispatch.is::<tracing::subscriber::NoSubscriber>())
}

#[cfg(feature = "profiling")]
pub use tracing::info_span;

mod trace;
pub use bevy_platform::time::Instant as TraceInstant;
pub use trace::{ChromeTraceRecorder, TraceValue};

#[cfg(feature = "profiling")]
pub(crate) fn frame_span(world: &World) -> tracing::Span {
    let frame = world
        .get_resource::<FrameExecutionStart>()
        .map(|start| start.frame());
    tracing::info_span!("frame", frame)
}

#[cfg(feature = "profiling")]
pub(crate) fn stage_span(world: &World, stage: InternedScheduleLabel) -> tracing::Span {
    let frame = world
        .get_resource::<FrameExecutionStart>()
        .map(|start| start.frame());
    let tick = world.get_resource::<FixedTime>().map(FixedTime::tick);
    tracing::info_span!("stage", ?stage, frame, tick)
}

/// A GPU scope and its paired CPU encoding interval on the recorder's timeline, in microseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuTraceSpan {
    pub label: String,
    pub target: String,
    pub start_us: u64,
    pub duration_us: u64,
    pub frame_index: u64,
    /// Scope and parent indices are local to the sampled submission.
    pub scope_index: u16,
    pub parent: Option<u16>,
    pub depth: u8,
    pub cpu_start_us: u64,
    pub cpu_duration_us: u64,
}

/// Measurements for one frame, with optional metrics for services that may be absent.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct RuntimeBudgetSnapshot {
    pub frame_index: u64,
    pub cpu_frame_ms: f64,
    pub gpu_frame_ms: Option<f64>,
    pub entity_count: u64,
    pub archetype_count: u64,
    /// Buffers created while recording this frame.
    pub gpu_created_buffers: u64,
    /// Textures created while recording this frame.
    pub gpu_created_textures: u64,
    pub gpu_idle_texture_bytes: u64,
    pub gpu_active_textures: u64,
    pub resident_asset_bytes: Option<u64>,
}

/// Inclusive upper bounds. `None` leaves a metric unrestricted.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct RuntimeBudgetLimits {
    pub cpu_frame_ms: Option<f64>,
    pub gpu_frame_ms: Option<f64>,
    pub entity_count: Option<u64>,
    pub archetype_count: Option<u64>,
    pub gpu_created_buffers: Option<u64>,
    pub gpu_created_textures: Option<u64>,
    pub gpu_idle_texture_bytes: Option<u64>,
    pub gpu_active_textures: Option<u64>,
    pub resident_asset_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BudgetMetric {
    CpuFrameMs,
    GpuFrameMs,
    EntityCount,
    ArchetypeCount,
    GpuCreatedBuffers,
    GpuCreatedTextures,
    GpuIdleTextureBytes,
    GpuActiveTextures,
    ResidentAssetBytes,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BudgetValue {
    Milliseconds(f64),
    Count(u64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetViolation {
    pub metric: BudgetMetric,
    pub actual: BudgetValue,
    pub limit: BudgetValue,
}

impl RuntimeBudgetSnapshot {
    /// Counts spawned non-resource entities and non-resource archetypes, including empty
    /// archetypes. Bevy ECS stores resources as internal entities marked with `IS_RESOURCE`;
    /// excluding them keeps game entity and archetype budgets independent of internal engine
    /// resources.
    pub fn from_world(world: &World, frame_index: u64, cpu_frame_ms: f64) -> Self {
        let mut entity_count = 0_u64;
        let mut archetype_count = 0_u64;
        for archetype in world.archetypes().iter() {
            if archetype.contains(nara_ecs::bevy_ecs::resource::IS_RESOURCE) {
                continue;
            }
            entity_count += u64::from(archetype.len());
            archetype_count += 1;
        }
        Self {
            frame_index,
            cpu_frame_ms,
            entity_count,
            archetype_count,
            ..Self::default()
        }
    }

    /// Reports every exceeded limit in metric order. Missing measurements are skipped.
    pub fn check_limits(&self, limits: &RuntimeBudgetLimits) -> Result<(), Vec<BudgetViolation>> {
        use BudgetMetric as Metric;
        use BudgetValue::{Count, Milliseconds};

        let mut violations = Vec::new();
        for (metric, actual, limit) in [
            (
                Metric::CpuFrameMs,
                Some(self.cpu_frame_ms),
                limits.cpu_frame_ms,
            ),
            (Metric::GpuFrameMs, self.gpu_frame_ms, limits.gpu_frame_ms),
        ] {
            if let (Some(actual), Some(limit)) = (actual, limit)
                && (!actual.is_finite() || limit.is_nan() || actual > limit)
            {
                violations.push(BudgetViolation {
                    metric,
                    actual: Milliseconds(actual),
                    limit: Milliseconds(limit),
                });
            }
        }
        for (metric, actual, limit) in [
            (
                Metric::EntityCount,
                Some(self.entity_count),
                limits.entity_count,
            ),
            (
                Metric::ArchetypeCount,
                Some(self.archetype_count),
                limits.archetype_count,
            ),
            (
                Metric::GpuCreatedBuffers,
                Some(self.gpu_created_buffers),
                limits.gpu_created_buffers,
            ),
            (
                Metric::GpuCreatedTextures,
                Some(self.gpu_created_textures),
                limits.gpu_created_textures,
            ),
            (
                Metric::GpuIdleTextureBytes,
                Some(self.gpu_idle_texture_bytes),
                limits.gpu_idle_texture_bytes,
            ),
            (
                Metric::GpuActiveTextures,
                Some(self.gpu_active_textures),
                limits.gpu_active_textures,
            ),
            (
                Metric::ResidentAssetBytes,
                self.resident_asset_bytes,
                limits.resident_asset_bytes,
            ),
        ] {
            if let (Some(actual), Some(limit)) = (actual, limit)
                && actual > limit
            {
                violations.push(BudgetViolation {
                    metric,
                    actual: Count(actual),
                    limit: Count(limit),
                });
            }
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }
}

/// Compile a host instrumentation block only when the runtime collector is linked.
#[cfg(feature = "telemetry")]
#[macro_export]
macro_rules! with_telemetry {
    ($body:block) => {
        $body
    };
    ($body:block,$fallback:expr) => {
        $body
    };
}
#[cfg(not(feature = "telemetry"))]
#[macro_export]
macro_rules! with_telemetry {
    ($body:block) => {{}};
    ($body:block,$fallback:expr) => {
        $fallback
    };
}
