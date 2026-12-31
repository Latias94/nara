//! Device-independent render submission settings and their resolved counters.
use nara_asset_formats::image::ImageContentHash;
use nara_core::MemoryCeilingProfile;
use nara_ecs::Resource;
use std::{
    collections::HashMap,
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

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

/// Platform tier governing automatic resource budgets and streaming ceilings.
///
/// Stock engine features target WebGPU Core (Tier 0), while Desktop automatically scales up
/// memory budgets, pool ceilings, and thread counts without inheriting browser limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformTier {
    /// Native desktop workstation/PC defaults.
    Desktop,
    /// Standard desktop-browser WebGPU budget (~1 GiB combined CPU + GPU).
    WasmStandard,
    /// Constrained mobile/Safari browser WebGPU budget (~512 MiB combined CPU + GPU).
    WasmConstrained,
    /// Compact deterministic test profile.
    MinimalTest,
}

impl Default for PlatformTier {
    fn default() -> Self {
        Self::for_target()
    }
}

impl PlatformTier {
    #[must_use]
    pub const fn for_target() -> Self {
        #[cfg(target_family = "wasm")]
        {
            Self::WasmStandard
        }
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Desktop
        }
    }

    #[must_use]
    pub const fn memory_ceiling_profile(self) -> MemoryCeilingProfile {
        match self {
            Self::Desktop => MemoryCeilingProfile::Desktop,
            Self::WasmStandard => MemoryCeilingProfile::WasmStandard,
            Self::WasmConstrained => MemoryCeilingProfile::WasmConstrained,
            Self::MinimalTest => MemoryCeilingProfile::MinimalTest,
        }
    }
}

/// Configuration for screen-coverage-driven `NIMG v1` mip residency streaming.
///
/// Uses integer quarter-mip hysteresis (`hysteresis_quarter_mips`) so [`RenderMemoryBudget`]
/// retains `Eq` and deterministic comparisons across platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MipStreamingConfig {
    pub enabled: bool,
    /// Maximum width/height (in texels) kept permanently resident as the cold tail mip chain.
    pub tail_max_extent: u32,
    /// Demotion hysteresis band measured in quarter-mips (`2` = `0.5` mip levels).
    pub hysteresis_quarter_mips: u8,
    /// Consecutive submissions a coarser demand must persist before demoting a resident mip.
    pub demote_grace_frames: u32,
    /// Consecutive unused submissions before an unreferenced texture demotes to its tail.
    pub unused_evict_frames: u32,
    /// Maximum mip promote/demote GPU migrations admitted per submission.
    pub max_mip_transitions_per_frame: u32,
    /// Temporary GPU headroom reserved while copying between old and new mip allocations.
    pub migration_headroom_bytes: u64,
}

impl Default for MipStreamingConfig {
    fn default() -> Self {
        Self::desktop()
    }
}

impl MipStreamingConfig {
    #[must_use]
    pub const fn desktop() -> Self {
        Self {
            enabled: true,
            tail_max_extent: 64,
            hysteresis_quarter_mips: 2,
            demote_grace_frames: 30,
            unused_evict_frames: 120,
            max_mip_transitions_per_frame: 8,
            migration_headroom_bytes: 16 * 1024 * 1024,
        }
    }

    #[must_use]
    pub const fn wasm_standard() -> Self {
        Self {
            enabled: true,
            tail_max_extent: 64,
            hysteresis_quarter_mips: 2,
            demote_grace_frames: 20,
            unused_evict_frames: 90,
            max_mip_transitions_per_frame: 4,
            migration_headroom_bytes: 8 * 1024 * 1024,
        }
    }

    #[must_use]
    pub const fn wasm_constrained() -> Self {
        Self {
            enabled: true,
            tail_max_extent: 32,
            hysteresis_quarter_mips: 2,
            demote_grace_frames: 12,
            unused_evict_frames: 45,
            max_mip_transitions_per_frame: 2,
            migration_headroom_bytes: 4 * 1024 * 1024,
        }
    }

    #[must_use]
    pub const fn minimal_test() -> Self {
        Self {
            enabled: true,
            tail_max_extent: 64,
            hysteresis_quarter_mips: 2,
            demote_grace_frames: 4,
            unused_evict_frames: 16,
            max_mip_transitions_per_frame: 4,
            migration_headroom_bytes: 4 * 1024 * 1024,
        }
    }

    /// Hysteresis band expressed in floating-point mip levels (`quarter_mips / 4.0`).
    #[must_use]
    pub fn hysteresis_mips(self) -> f32 {
        f32::from(self.hysteresis_quarter_mips) * 0.25
    }
}

/// Requested mip residency for one sampled image during a submission.
///
/// Stores the demand at quarter-mip precision (`desired_quarter_mips = floor(lod * 4)`) so
/// integer base mip selection and sub-mip demotion hysteresis share a single source of truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageMipDemand {
    pub hash: ImageContentHash,
    desired_quarter_mips: u32,
    /// When `true`, forces full-resolution residency (`desired_mip() == 0`) ahead of unpinned draws
    /// (used for `ScalarPacker`, `IBL`, `ColorGradingLut`, `UI`, and `BaseOnly` pixel art).
    pub pinned: bool,
    /// Tie-breaking priority (higher values win promotion/retention under budget pressure).
    pub priority: u32,
}

impl ImageMipDemand {
    #[must_use]
    pub const fn new(hash: ImageContentHash, desired_mip: u32, priority: u32) -> Self {
        Self {
            hash,
            desired_quarter_mips: desired_mip.saturating_mul(4),
            pinned: false,
            priority,
        }
    }

    #[must_use]
    pub const fn from_quarter_mips(
        hash: ImageContentHash,
        desired_quarter_mips: u32,
        priority: u32,
    ) -> Self {
        Self {
            hash,
            desired_quarter_mips,
            pinned: false,
            priority,
        }
    }

    /// Constructs a fractional screen-coverage mip demand from a floating-point LOD
    /// (`log2(tex_extent / screen_px)`), preserving quarter-mip precision for hysteresis.
    #[must_use]
    pub fn from_lod(hash: ImageContentHash, lod: f32, max_mip: u32, priority: u32) -> Self {
        let max_quarter = max_mip.saturating_mul(4);
        let desired_quarter_mips = if lod.is_finite() && lod > 0.0 {
            ((lod * 4.0).floor() as u32).min(max_quarter)
        } else {
            0
        };
        Self {
            hash,
            desired_quarter_mips,
            pinned: false,
            priority,
        }
    }

    #[must_use]
    pub const fn pinned(hash: ImageContentHash) -> Self {
        Self {
            hash,
            desired_quarter_mips: 0,
            pinned: true,
            priority: u32::MAX,
        }
    }

    /// Coarsest acceptable integer base mip level (`0` = full resolution).
    #[must_use]
    pub const fn desired_mip(self) -> u32 {
        if self.pinned {
            0
        } else {
            self.desired_quarter_mips / 4
        }
    }

    /// Coarsest acceptable demand in quarter-mip units (`0` = full resolution).
    #[must_use]
    pub const fn desired_quarter_mips(self) -> u32 {
        if self.pinned {
            0
        } else {
            self.desired_quarter_mips
        }
    }

    /// Merges two demands for the same image across views/targets within one submission.
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        let pinned = self.pinned || other.pinned;
        let desired_quarter_mips = if pinned {
            0
        } else if self.desired_quarter_mips <= other.desired_quarter_mips {
            self.desired_quarter_mips
        } else {
            other.desired_quarter_mips
        };
        let priority = if self.priority >= other.priority {
            self.priority
        } else {
            other.priority
        };
        Self {
            hash: self.hash,
            desired_quarter_mips,
            pinned,
            priority,
        }
    }
}

/// Telemetry counters describing sampled-image mip residency on the GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MipResidencyStats {
    /// Bytes currently active in resident sampled image allocations.
    pub active_bytes: u64,
    /// Backing held by first-time uploads awaiting publication.
    pub pending_upload_bytes: u64,
    /// Temporary bytes allocated for in-flight pending mip migrations.
    pub pending_migration_bytes: u64,
    /// Retired bytes still queued on the GPU until submission completion.
    pub unretired_bytes: u64,
    /// Number of resident sampled images in the cache.
    pub resident_images: usize,
    /// Cumulative mip promotions committed.
    pub promotions: u64,
    /// Cumulative mip demotions committed.
    pub demotions: u64,
}

/// Monotonic revision stamped on physical GPU image reallocations (such as mip migrations) so
/// material, sprite, and terrain bind-group caches invalidate immediately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysicalImageRevision(u64);

impl PhysicalImageRevision {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// Per-renderer GPU residency and upload budgets, sampled each submission.
/// Idle texture retention is capped independently of surface size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Resource)]
pub struct RenderMemoryBudget {
    /// Base residency policy. Category overrides retain this preset for dependent renderers.
    pub preset: crate::RenderBudgetPreset,
    /// Allow the three reflectance attachments alongside multisampled scene color.
    /// Independent of the active byte cap, which games may customize.
    pub allow_ssr_with_msaa: bool,
    pub idle_texture_budget_bytes: u64,
    /// Per-submission backing for graph slots, internal images, new producer leases and
    /// new decoded image backing and new or resized history and field pairs. None disables byte admission.
    pub max_active_texture_bytes: Option<u64>,
    /// Aggregate glyph atlas ceiling across UI surfaces, reserved for the UI allocator.
    pub max_total_ui_atlas_bytes: Option<u64>,
    /// Optional cap on simultaneously active transient render textures. `None` (default,
    /// matching Bevy/Godot) scales naturally with viewports and in-flight frames up to the
    /// engine safety limit.
    pub max_active_textures: Option<usize>,
    /// Padded block fallback bytes per frame (default 16 MiB). Must fit one aligned row.
    pub staging_bytes_per_frame: Option<usize>,
    /// Maximum active history pairs, including replacements. Defaults to 1024, clamped to 1..=1024.
    pub max_history_pairs: Option<usize>,
    /// Static mesh page budget (default 256 MiB). Zero disables pooling for static meshes.
    /// Standalone indirect meshes remain available.
    pub mesh_pool_max_bytes: Option<u64>,
    /// Sampled image GPU residency budget (`None` uses the platform tier default).
    pub sampled_image_budget_bytes: Option<u64>,
    /// Per-frame dynamic upload ring buffer cache budget (`None` uses the platform tier default).
    pub frame_ring_budget_bytes: Option<u64>,
    /// Largest single buffer retained inside the frame ring buffer (`None` uses tier default).
    pub frame_ring_max_single_bytes: Option<u64>,
    /// Maximum slots retained inside the frame ring buffer (`None` uses tier default).
    pub frame_ring_max_slots: Option<usize>,
    /// PBR scalar atlas budget (`None` uses the platform tier default).
    pub scalar_atlas_budget_bytes: Option<u64>,
    /// Idle completed reflection captures retained across frames.
    pub reflection_capture_budget_bytes: u64,
    /// FFT ocean maps and working buffers.
    pub ocean_budget_bytes: Option<u64>,
    /// Foliage trail history shared across views.
    pub foliage_trail_budget_bytes: Option<u64>,
    /// Total GPU particle residency.
    pub vfx_gpu_budget_bytes: Option<u64>,
    /// Hidden particle pools within the total particle budget.
    pub vfx_hidden_pool_budget_bytes: Option<u64>,
    /// Decoded video queue per player.
    pub video_decoded_budget_bytes: Option<u64>,
    /// Video upload slots per texture, clamped to 2..=3.
    pub video_upload_slots: Option<usize>,
    /// Screen-coverage-driven mip streaming policy.
    pub mip_streaming: MipStreamingConfig,
}

impl Default for RenderMemoryBudget {
    fn default() -> Self {
        Self::for_tier(PlatformTier::Desktop)
    }
}

impl RenderMemoryBudget {
    pub const DEFAULT_IDLE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
    pub const DEFAULT_DESKTOP_SAMPLED_IMAGE_BUDGET_BYTES: u64 = 1024 * 1024 * 1024;
    pub const DEFAULT_DESKTOP_FRAME_RING_BUDGET_BYTES: u64 = 384 * 1024 * 1024;
    pub const DEFAULT_DESKTOP_FRAME_RING_SINGLE_BYTES: u64 = 32 * 1024 * 1024;
    pub const DEFAULT_DESKTOP_FRAME_RING_SLOTS: usize = 128;
    pub const DEFAULT_DESKTOP_SCALAR_ATLAS_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

    pub const DEFAULT_DESKTOP_OCEAN_BUDGET_BYTES: u64 = 96 << 20;
    pub const DEFAULT_DESKTOP_FOLIAGE_TRAIL_BUDGET_BYTES: u64 = 64 << 20;
    pub const DEFAULT_DESKTOP_VFX_GPU_BUDGET_BYTES: u64 = 256 << 20;
    pub const DEFAULT_DESKTOP_VFX_HIDDEN_POOL_BUDGET_BYTES: u64 = 32 << 20;
    pub const DEFAULT_DESKTOP_VIDEO_DECODED_BUDGET_BYTES: u64 = 96 << 20;
    pub const DEFAULT_DESKTOP_VIDEO_UPLOAD_SLOTS: usize = 3;

    /// Explicit high-retention desktop policy for reusing a full 4K MSAA working set.
    /// The standard Desktop preset instead caps idle retention at 512 MiB.
    #[must_use]
    pub const fn desktop() -> Self {
        Self {
            preset: crate::RenderBudgetPreset::Desktop,
            idle_texture_budget_bytes: 1024 << 20,
            allow_ssr_with_msaa: true,
            max_active_texture_bytes: Some(768 << 20),
            max_total_ui_atlas_bytes: Some(64 << 20),
            max_active_textures: None,
            staging_bytes_per_frame: None,
            max_history_pairs: None,
            mesh_pool_max_bytes: None,
            sampled_image_budget_bytes: None,
            frame_ring_budget_bytes: None,
            frame_ring_max_single_bytes: None,
            frame_ring_max_slots: None,
            scalar_atlas_budget_bytes: None,
            reflection_capture_budget_bytes: 64 << 20,
            ocean_budget_bytes: Some(Self::DEFAULT_DESKTOP_OCEAN_BUDGET_BYTES),
            foliage_trail_budget_bytes: Some(Self::DEFAULT_DESKTOP_FOLIAGE_TRAIL_BUDGET_BYTES),
            vfx_gpu_budget_bytes: Some(Self::DEFAULT_DESKTOP_VFX_GPU_BUDGET_BYTES),
            vfx_hidden_pool_budget_bytes: Some(Self::DEFAULT_DESKTOP_VFX_HIDDEN_POOL_BUDGET_BYTES),
            video_decoded_budget_bytes: Some(Self::DEFAULT_DESKTOP_VIDEO_DECODED_BUDGET_BYTES),
            video_upload_slots: Some(Self::DEFAULT_DESKTOP_VIDEO_UPLOAD_SLOTS),
            mip_streaming: MipStreamingConfig::desktop(),
        }
    }

    /// Standard WebGPU browser budget (~512 MiB GPU tier within 1 GiB combined ceiling).
    #[must_use]
    pub const fn wasm_standard() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            preset: crate::RenderBudgetPreset::BalancedUma,
            idle_texture_budget_bytes: 128 * MIB,
            allow_ssr_with_msaa: true,
            max_active_texture_bytes: Some(288 << 20),
            max_total_ui_atlas_bytes: Some(24 << 20),
            max_active_textures: None,
            staging_bytes_per_frame: Some(8 * 1024 * 1024),
            max_history_pairs: Some(128),
            mesh_pool_max_bytes: Some(128 * MIB),
            sampled_image_budget_bytes: Some(192 * MIB),
            frame_ring_budget_bytes: Some(96 * MIB),
            frame_ring_max_single_bytes: Some(16 * MIB),
            frame_ring_max_slots: Some(64),
            scalar_atlas_budget_bytes: Some(16 * MIB),
            reflection_capture_budget_bytes: 16 << 20,
            ocean_budget_bytes: Some(48 * MIB),
            foliage_trail_budget_bytes: Some(32 * MIB),
            vfx_gpu_budget_bytes: Some(96 * MIB),
            vfx_hidden_pool_budget_bytes: Some(16 * MIB),
            video_decoded_budget_bytes: Some(48 * MIB),
            video_upload_slots: Some(3),
            mip_streaming: MipStreamingConfig::wasm_standard(),
        }
    }

    /// Constrained mobile/Safari browser WebGPU budget (~256 MiB GPU tier within 512 MiB ceiling).
    #[must_use]
    pub const fn wasm_constrained() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            preset: crate::RenderBudgetPreset::CompactTbdr,
            idle_texture_budget_bytes: 64 * MIB,
            allow_ssr_with_msaa: false,
            max_active_texture_bytes: Some(96 << 20),
            max_total_ui_atlas_bytes: Some(8 << 20),
            max_active_textures: None,
            staging_bytes_per_frame: Some(4 * 1024 * 1024),
            max_history_pairs: Some(64),
            mesh_pool_max_bytes: Some(64 * MIB),
            sampled_image_budget_bytes: Some(96 * MIB),
            frame_ring_budget_bytes: Some(48 * MIB),
            frame_ring_max_single_bytes: Some(8 * MIB),
            frame_ring_max_slots: Some(48),
            scalar_atlas_budget_bytes: Some(8 * MIB),
            reflection_capture_budget_bytes: 8 << 20,
            ocean_budget_bytes: Some(16 * MIB),
            foliage_trail_budget_bytes: Some(8 * MIB),
            vfx_gpu_budget_bytes: Some(32 * MIB),
            vfx_hidden_pool_budget_bytes: Some(4 * MIB),
            video_decoded_budget_bytes: Some(24 * MIB),
            video_upload_slots: Some(2),
            mip_streaming: MipStreamingConfig::wasm_constrained(),
        }
    }

    /// Compact GPU cache limits suited for small offscreen unit and integration tests.
    #[must_use]
    pub const fn minimal_test() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            idle_texture_budget_bytes: 32 * MIB,
            max_active_texture_bytes: Some(32 << 20),
            max_total_ui_atlas_bytes: Some(4 << 20),
            max_history_pairs: Some(16),
            mesh_pool_max_bytes: Some(16 * MIB),
            sampled_image_budget_bytes: Some(32 * MIB),
            frame_ring_budget_bytes: Some(16 * MIB),
            frame_ring_max_single_bytes: Some(4 * MIB),
            frame_ring_max_slots: Some(32),
            scalar_atlas_budget_bytes: Some(4 * MIB),
            mip_streaming: MipStreamingConfig::minimal_test(),
            ..Self::wasm_constrained()
        }
    }

    #[must_use]
    pub const fn for_tier(tier: PlatformTier) -> Self {
        match tier {
            PlatformTier::MinimalTest => Self::minimal_test(),
            _ => Self::for_preset(crate::RuntimeRenderProfile::for_tier(tier).budget),
        }
    }

    #[must_use]
    pub const fn for_target() -> Self {
        Self::for_tier(PlatformTier::for_target())
    }

    #[must_use]
    pub const fn resolved_sampled_image_budget_bytes(self) -> u64 {
        match self.sampled_image_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_SAMPLED_IMAGE_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_frame_ring_budget_bytes(self) -> u64 {
        match self.frame_ring_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_FRAME_RING_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_frame_ring_max_single_bytes(self) -> u64 {
        match self.frame_ring_max_single_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_FRAME_RING_SINGLE_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_frame_ring_max_slots(self) -> usize {
        match self.frame_ring_max_slots {
            Some(slots) => slots,
            None => Self::DEFAULT_DESKTOP_FRAME_RING_SLOTS,
        }
    }

    #[must_use]
    pub const fn resolved_scalar_atlas_budget_bytes(self) -> u64 {
        match self.scalar_atlas_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_SCALAR_ATLAS_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_ocean_budget_bytes(self) -> u64 {
        match self.ocean_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_OCEAN_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_foliage_trail_budget_bytes(self) -> u64 {
        match self.foliage_trail_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_FOLIAGE_TRAIL_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_vfx_gpu_budget_bytes(self) -> u64 {
        match self.vfx_gpu_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_VFX_GPU_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_vfx_hidden_pool_budget_bytes(self) -> u64 {
        match self.vfx_hidden_pool_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_VFX_HIDDEN_POOL_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_video_decoded_budget_bytes(self) -> u64 {
        match self.video_decoded_budget_bytes {
            Some(bytes) => bytes,
            None => Self::DEFAULT_DESKTOP_VIDEO_DECODED_BUDGET_BYTES,
        }
    }

    #[must_use]
    pub const fn resolved_video_upload_slots(self) -> usize {
        match self.video_upload_slots {
            Some(0..=2) => 2,
            Some(_) => 3,
            None => Self::DEFAULT_DESKTOP_VIDEO_UPLOAD_SLOTS,
        }
    }

    /// Scale larger pools for the biggest window, always within the configured ceiling.
    #[must_use]
    pub fn for_surfaces(self, max_pixels: u64) -> u64 {
        let target = max_pixels
            .saturating_mul(128)
            .max(Self::DEFAULT_IDLE_BUDGET_BYTES);
        target.min(self.idle_texture_budget_bytes)
    }
}

/// Logical backing bytes reserved by resident allocations and encoded GPU work.
pub struct GpuByteBudget {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl GpuByteBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Changes future admission without revoking outstanding reservations.
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, bytes: u64) -> Option<GpuByteReservation> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .ok()?;
        Some(GpuByteReservation(Arc::new(ReservedBytes {
            bytes,
            used: self.used.clone(),
        })))
    }
}

/// Clones keep one reservation charged until its last owner, including submitted work, releases it.
#[derive(Clone)]
pub struct GpuByteReservation(Arc<ReservedBytes>);

impl GpuByteReservation {
    /// Bytes that dropping this handle alone would release at the time of inspection.
    pub fn releasable_bytes(&self) -> u64 {
        if Arc::strong_count(&self.0) == 1 {
            self.bytes()
        } else {
            0
        }
    }

    pub fn bytes(&self) -> u64 {
        self.0.bytes
    }
}

struct ReservedBytes {
    bytes: u64,
    used: Arc<AtomicU64>,
}

impl Drop for ReservedBytes {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderQualityTier;

    #[test]
    fn byte_budget_resize_preserves_outstanding_charges() {
        let mut budget = GpuByteBudget::new(8);
        let first = budget.reserve(8).unwrap();
        assert!(budget.reserve(1).is_none());
        budget.set_limit(12);
        let second = budget.reserve(4).unwrap();
        budget.set_limit(5);
        assert_eq!(budget.limit(), 5);
        assert_eq!(budget.used(), 12);
        assert!(budget.reserve(0).is_none());
        assert!(budget.reserve(u64::MAX).is_none());
        let submitted = first.clone();
        drop(first);
        assert!(budget.reserve(1).is_none());
        drop(submitted);
        assert_eq!(budget.used(), 4);
        assert!(budget.reserve(1).is_some());
        drop(second);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn render_memory_budget_tiers_and_mip_demand_merge() {
        let desktop = RenderMemoryBudget::desktop();
        let wasm_std = RenderMemoryBudget::wasm_standard();
        let wasm_low = RenderMemoryBudget::wasm_constrained();
        assert!(
            desktop.resolved_sampled_image_budget_bytes()
                > wasm_std.resolved_sampled_image_budget_bytes()
        );
        assert!(
            wasm_std.resolved_sampled_image_budget_bytes()
                > wasm_low.resolved_sampled_image_budget_bytes()
        );
        assert_eq!(desktop.mip_streaming.hysteresis_mips(), 0.5);

        let hash = ImageContentHash::for_streamable(
            nara_asset_formats::image::ImageExtent::new(512, 512),
            nara_asset_formats::image::ImageFormat::Rgba8,
            nara_asset_formats::image::ImageColorSpace::Srgb,
            nara_asset_formats::image::ImageFlags::empty(),
            10,
            [7u8; 32],
            b"asset-a",
        );
        let far = ImageMipDemand::new(hash, 4, 10);
        let near = ImageMipDemand::from_lod(hash, 1.5, 9, 25);
        assert_eq!(near.desired_mip(), 1);
        assert_eq!(near.desired_quarter_mips(), 6);
        assert_eq!(
            far.merge(near),
            ImageMipDemand::from_quarter_mips(hash, 6, 25)
        );
        let pinned = ImageMipDemand::pinned(hash);
        let merged = far.merge(pinned);
        assert!(merged.pinned);
        assert_eq!(merged.desired_mip(), 0);
        assert_eq!(merged.desired_quarter_mips(), 0);
    }

    #[test]
    fn gpu_driven_config_quality_tiers_and_sanitization() {
        let default = GpuDrivenConfig::default();
        assert_eq!(default.mode, GpuDrivenMode::Auto);
        assert_eq!(default.resolved_min_screen_pixels(), 0.0);
        assert_eq!(default.resolved_shadow_min_texels(), 0.0);
        assert!(default.shadow_indirect);

        let tiers = [
            (RenderQualityTier::Low, 2.0, 3.0),
            (RenderQualityTier::Medium, 1.25, 2.0),
            (RenderQualityTier::High, 0.75, 1.25),
            (RenderQualityTier::Ultra, 0.0, 0.0),
        ];
        for (tier, screen_px, shadow_tex) in tiers {
            let cfg = GpuDrivenConfig::for_quality_tier(tier);
            assert_eq!(cfg.mode, GpuDrivenMode::Auto);
            assert_eq!(cfg.resolved_min_screen_pixels(), screen_px);
            assert_eq!(cfg.resolved_shadow_min_texels(), shadow_tex);
            assert!(cfg.shadow_indirect);
        }

        let sanitized = GpuDrivenConfig::new(GpuDrivenMode::Indirect)
            .with_min_screen_pixels(f32::NAN)
            .with_shadow_min_texels(-2.5)
            .with_shadow_indirect(false);
        assert_eq!(sanitized.resolved_min_screen_pixels(), 0.0);
        assert_eq!(sanitized.resolved_shadow_min_texels(), 0.0);
        assert!(!sanitized.shadow_indirect);
    }

    #[test]
    fn render_threading_status_reports_defaults_and_fallbacks() {
        let cfg = RenderThreadingConfig::default();
        assert_eq!(cfg.mode, RenderThreadingMode::SingleThreaded);

        let default_status = RenderThreadingStatus::default();
        assert_eq!(
            default_status.requested,
            RenderThreadingMode::SingleThreaded
        );
        assert_eq!(
            default_status.effective,
            RenderThreadingMode::SingleThreaded
        );
        assert_eq!(default_status.fallback_reason, None);
        assert_eq!(default_status.parallel_encoders, 1);
        assert_eq!(default_status.pipelined_depth, 0);

        let downgraded = RenderThreadingStatus::single_threaded(
            RenderThreadingMode::Pipelined,
            Some(RenderThreadingFallback::SyncBarrierRequested),
        );
        assert_eq!(downgraded.requested, RenderThreadingMode::Pipelined);
        assert_eq!(downgraded.effective, RenderThreadingMode::SingleThreaded);
        assert_eq!(
            downgraded.fallback_reason,
            Some(RenderThreadingFallback::SyncBarrierRequested)
        );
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
