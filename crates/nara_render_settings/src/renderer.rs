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
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GpuDrivenConfig {
    pub mode: GpuDrivenMode,
}

impl GpuDrivenConfig {
    #[must_use]
    pub const fn new(mode: GpuDrivenMode) -> Self {
        Self { mode }
    }
}

/// Idle GPU attachment memory available for texture reuse across frames.
/// An active window surface can raise this budget to cover its attachment footprint.
#[derive(Clone, Copy, Debug, Resource)]
pub struct RenderMemoryBudget {
    pub idle_texture_budget_bytes: u64,
}

impl Default for RenderMemoryBudget {
    fn default() -> Self {
        Self {
            idle_texture_budget_bytes: Self::DEFAULT_IDLE_BUDGET_BYTES,
        }
    }
}

impl RenderMemoryBudget {
    pub const DEFAULT_IDLE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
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
