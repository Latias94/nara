use super::MipStreamingConfig;
use nara_core::MemoryCeilingProfile;
use nara_ecs::Resource;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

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
