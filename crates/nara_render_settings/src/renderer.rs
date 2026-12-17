//! Device-independent render submission settings and their resolved counters.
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

/// Per-renderer GPU residency and upload budgets, sampled each submission.
/// An active window surface can raise the idle budget to cover its attachment footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Resource)]
pub struct RenderMemoryBudget {
    pub idle_texture_budget_bytes: u64,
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
}

impl Default for RenderMemoryBudget {
    fn default() -> Self {
        Self {
            idle_texture_budget_bytes: Self::DEFAULT_IDLE_BUDGET_BYTES,
            max_active_textures: None,
            staging_bytes_per_frame: None,
            max_history_pairs: None,
            mesh_pool_max_bytes: None,
        }
    }
}

impl RenderMemoryBudget {
    pub const DEFAULT_IDLE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

    /// Compact GPU cache limits suited for small offscreen unit and integration tests.
    pub const fn minimal_test() -> Self {
        Self {
            idle_texture_budget_bytes: 32 * 1024 * 1024,
            max_active_textures: None,
            staging_bytes_per_frame: Some(4 * 1024 * 1024),
            max_history_pairs: Some(16),
            mesh_pool_max_bytes: Some(16 * 1024 * 1024),
        }
    }

    pub fn for_surfaces(self, max_pixels: u64) -> u64 {
        self.idle_texture_budget_bytes
            .max(max_pixels.saturating_mul(128))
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
