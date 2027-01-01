//! Device-independent render submission settings and their resolved counters.
use nara_ecs::Resource;
use std::{collections::HashMap, num::NonZeroU32, ops::Range};

mod budget;
mod mip;
#[cfg(test)]
mod tests;

pub use budget::{GpuByteBudget, GpuByteReservation, PlatformTier, RenderMemoryBudget};
pub use mip::{ImageMipDemand, MipResidencyStats, MipStreamingConfig, PhysicalImageRevision};

pub const GPU_COUNTER_COUNT: usize = 128;

/// An exclusive contiguous range of `u32` indices in the renderer's counter buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuCounterRange {
    start: u32,
    count: NonZeroU32,
}

impl GpuCounterRange {
    pub const fn indices(self) -> Range<u32> {
        self.start..self.start + self.count.get()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GpuCounterReservationError {
    #[error(
        "GPU counter range {name:?} was reserved with {existing} counters, requested {requested}"
    )]
    SizeMismatch {
        name: &'static str,
        existing: u32,
        requested: u32,
    },
    #[error("GPU counter range {name:?} needs {requested} counters, {remaining} remaining")]
    Capacity {
        name: &'static str,
        requested: u32,
        remaining: u32,
    },
}

/// Profiling options sampled from ECS on each render submission.
#[derive(Debug, Default, Resource)]
pub struct GpuProfilerConfig {
    /// Records graph passes and their containing target and view intervals.
    pub pass_profiling: bool,
    /// Records nested feature scopes in addition to graph passes.
    pub scope_profiling: bool,
    ranges: HashMap<&'static str, GpuCounterRange>,
    next_counter: u32,
}

impl GpuProfilerConfig {
    /// Reserves stable, non-overlapping indices in the submission's `array<atomic<u32>>`.
    /// Reserving the same name and size returns the same range and enables GPU readback.
    pub fn reserve_gpu_counters(
        &mut self,
        name: &'static str,
        count: NonZeroU32,
    ) -> Result<GpuCounterRange, GpuCounterReservationError> {
        let requested = count.get();
        if let Some(&range) = self.ranges.get(name) {
            return if range.count == count {
                Ok(range)
            } else {
                Err(GpuCounterReservationError::SizeMismatch {
                    name,
                    existing: range.count.get(),
                    requested,
                })
            };
        }
        let remaining = GPU_COUNTER_COUNT as u32 - self.next_counter;
        if requested > remaining {
            return Err(GpuCounterReservationError::Capacity {
                name,
                requested,
                remaining,
            });
        }
        let range = GpuCounterRange {
            start: self.next_counter,
            count,
        };
        self.next_counter += requested;
        self.ranges.insert(name, range);
        Ok(range)
    }

    pub fn counter_range(&self, name: &str) -> Option<GpuCounterRange> {
        self.ranges.get(name).copied()
    }

    pub fn uses_counters(&self) -> bool {
        self.next_counter > 0
    }
}

/// Selects how the main 3D raster submits static opaque and masked geometry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GpuDrivenMode {
    /// Use indirect draws on devices with the required WebGPU capabilities.
    #[default]
    Auto,
    /// Request indirect draws, falling back to direct draws on an incapable device.
    Indirect,
    /// Use CPU frustum culling and direct draws for all instances.
    CpuDirect,
}

/// Per-frame white-box bindless material admission and fallback breakdown.
///
/// Counts live materials in the target frame's material table so developers and
/// profiling tools can diagnose why any material stayed on Tier 1 bindful bindings
/// instead of joining the shared Bindless `LeanPbr` table (zero silent performance cliffs).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BindlessAdmissionStats {
    /// Stock `LeanPbr` materials admitted to the shared bindless Group 2 table.
    pub admitted: usize,
    /// Distinct active texture slots reserved for the admitted set (including fixed fallbacks).
    pub active_textures: u32,
    /// Negotiated texture binding-array capacity (`0` when bindless is disabled).
    pub texture_capacity: u32,
    /// Distinct active sampler slots reserved for the admitted set.
    pub active_samplers: u32,
    /// Negotiated sampler binding-array capacity (`0` when bindless is disabled).
    pub sampler_capacity: u32,
    /// Live materials kept bindful because the device/tier does not enable bindless.
    pub fallback_unsupported_device: usize,
    /// Live materials kept bindful because they are `FullPbr`, `UnlitCustom`, `MToon`, or custom.
    pub fallback_non_lean: usize,
    /// Stock `LeanPbr` materials kept bindful because at least one slot samples a `RenderTarget`.
    pub fallback_render_target: usize,
    /// Stock `LeanPbr` materials kept bindful because adding their textures exceeded `texture_capacity`.
    pub fallback_texture_overflow: usize,
    /// Stock `LeanPbr` materials kept bindful because adding their samplers exceeded `sampler_capacity`.
    pub fallback_sampler_overflow: usize,
}

/// Recorded mesh commands for one submitted camera view, including shadow layers,
/// depth, recovery, color and geometry replays. Excludes probes, selection, fullscreen
/// passes and feature-owned draws. Indirect calls count even when the GPU culls all instances.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MaterialSubmissionStats {
    pub direct_draw_calls: usize,
    pub indirect_draw_calls: usize,
    /// Actual vertex buffer slot-1 (draw_slots) binds for indirect draws, excluding clears.
    pub indirect_slot_binds: usize,
    pub native_mdi_calls: usize,
    pub pipeline_binds: usize,
    pub material_group_binds: usize,
    /// Group 3 changes including explicit clears.
    pub custom_group_binds: usize,
    /// One per mesh vertex/index binding operation, including standalone meshes and LODs.
    pub mesh_page_binds: usize,
    /// Main view batches counted once, independent of replay or shadow multiplicity.
    pub draw_batches: usize,
    /// Shared target frame surface table payload, including the empty-table fallback.
    /// Each view reports the same upload. Count it once per target.
    pub surface_upload_bytes: u64,
    /// Shared target frame bindless admission and fallback cause breakdown.
    pub bindless: BindlessAdmissionStats,
}

/// Counters from the most recent submission of one 3D view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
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

/// Selects how the renderer schedules command recording and GPU submission relative to simulation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderThreadingMode {
    /// Record and submit on the calling thread within the same frame (deterministic, minimal latency).
    #[default]
    SingleThreaded,
    /// Record independent graph passes (such as shadow cascades and multi-views) in parallel on
    /// worker threads within the same frame with zero added frame latency.
    SameFrameParallel,
    /// Freeze an immutable extract snapshot on the main thread and hand command recording plus
    /// submission to a dedicated background render thread with bounded depth `1` (maximum CPU/GPU
    /// overlap; up to one frame of presentation latency).
    Pipelined,
}

/// World resource controlling renderer threading policy, sampled on each render submission.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RenderThreadingConfig {
    pub mode: RenderThreadingMode,
}

impl RenderThreadingConfig {
    #[must_use]
    pub const fn new(mode: RenderThreadingMode) -> Self {
        Self { mode }
    }
}

/// Explicit cause reported whenever effective threading downgrades from the requested mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RenderThreadingFallback {
    /// Target platform does not support OS worker threads (such as single-threaded Wasm).
    UnsupportedPlatform,
    /// A synchronous barrier was requested for this frame (readback, surface resize, capture, or pick).
    SyncBarrierRequested,
    /// Active render passes or custom hooks require main-thread execution.
    MainThreadPassRequired,
    /// Render workload stayed below the parallel encoder fan-out threshold.
    BelowParallelThreshold,
    /// Dedicated background render thread is not active on this host or offscreen driver.
    RenderThreadUnavailable,
}

/// White-box telemetry describing the requested vs. effective threading mode for a submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RenderThreadingStatus {
    pub requested: RenderThreadingMode,
    pub effective: RenderThreadingMode,
    pub fallback_reason: Option<RenderThreadingFallback>,
    /// Number of parallel command encoders merged for this submission (`1` when serial).
    pub parallel_encoders: u32,
    /// Number of frames currently queued behind the pipelined render thread (`0` or `1`).
    pub pipelined_depth: u32,
}

impl Default for RenderThreadingStatus {
    fn default() -> Self {
        Self {
            requested: RenderThreadingMode::SingleThreaded,
            effective: RenderThreadingMode::SingleThreaded,
            fallback_reason: None,
            parallel_encoders: 1,
            pipelined_depth: 0,
        }
    }
}

impl RenderThreadingStatus {
    #[must_use]
    pub const fn single_threaded(
        requested: RenderThreadingMode,
        fallback_reason: Option<RenderThreadingFallback>,
    ) -> Self {
        Self {
            requested,
            effective: RenderThreadingMode::SingleThreaded,
            fallback_reason,
            parallel_encoders: 1,
            pipelined_depth: 0,
        }
    }
}

/// World resource read at the start of each render submission.
#[derive(Resource, Debug, Clone, Copy, PartialEq)]
pub struct GpuDrivenConfig {
    pub mode: GpuDrivenMode,
    /// Conservative minimum projected screen diameter in physical pixels for main-view small-feature
    /// culling. Values `<= 0.0` (the default) disable small-feature culling.
    pub min_screen_pixels: f32,
    /// Conservative minimum projected shadow-map diameter in shadow texels for shadow small-feature
    /// culling. Values `<= 0.0` (the default) disable shadow sub-texel culling.
    pub shadow_min_texels: f32,
    /// Use GPU-driven single-pass atomic indirect culling for eligible shadow casters whenever
    /// indirect rendering is active on the device.
    pub shadow_indirect: bool,
}

impl Default for GpuDrivenConfig {
    fn default() -> Self {
        Self::new(GpuDrivenMode::Auto)
    }
}

impl GpuDrivenConfig {
    #[must_use]
    pub const fn new(mode: GpuDrivenMode) -> Self {
        Self {
            mode,
            min_screen_pixels: 0.0,
            shadow_min_texels: 0.0,
            shadow_indirect: true,
        }
    }

    #[must_use]
    pub const fn for_quality_tier(tier: crate::RenderQualityTier) -> Self {
        tier.apply_to_gpu_driven(Self::new(GpuDrivenMode::Auto))
    }

    #[must_use]
    pub const fn with_min_screen_pixels(mut self, pixels: f32) -> Self {
        self.min_screen_pixels = pixels;
        self
    }

    #[must_use]
    pub const fn with_shadow_min_texels(mut self, texels: f32) -> Self {
        self.shadow_min_texels = texels;
        self
    }

    #[must_use]
    pub const fn with_shadow_indirect(mut self, enabled: bool) -> Self {
        self.shadow_indirect = enabled;
        self
    }

    #[must_use]
    pub fn resolved_min_screen_pixels(self) -> f32 {
        if self.min_screen_pixels.is_finite() && self.min_screen_pixels > 0.0 {
            self.min_screen_pixels
        } else {
            0.0
        }
    }

    #[must_use]
    pub fn resolved_shadow_min_texels(self) -> f32 {
        if self.shadow_min_texels.is_finite() && self.shadow_min_texels > 0.0 {
            self.shadow_min_texels
        } else {
            0.0
        }
    }
}

/// A step within a view pipeline. Independent pipelines can reuse step names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewStepId(&'static str);

impl ViewStepId {
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }
}

/// A name for a texture binding within a graph pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphResourceKey {
    pub domain: &'static str,
    pub name: &'static str,
    index: usize,
    scope: Option<std::num::NonZeroU64>,
}

impl GraphResourceKey {
    pub const SCENE_COLOR: Self = Self::new("nara.view", "scene_color");

    pub const fn new(domain: &'static str, name: &'static str) -> Self {
        Self {
            domain,
            name,
            index: 0,
            scope: None,
        }
    }

    /// Partitions a submission texture by the stable identity of its source set.
    pub const fn scoped(self, identity: std::num::NonZeroU64) -> Self {
        Self {
            scope: Some(identity),
            ..self
        }
    }
    pub const fn is_scoped(self) -> bool {
        self.scope.is_some()
    }

    /// Names an element of a repeated resource such as a canvas layer or a probe face.
    pub const fn indexed(self, index: usize) -> Self {
        Self { index, ..self }
    }
}
