use nara_asset_formats::image::ImageContentHash;

/// Configuration for screen-coverage-driven `NIMG v1` mip residency streaming.
///
/// Uses integer quarter-mip hysteresis (`hysteresis_quarter_mips`) so [`super::RenderMemoryBudget`]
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
