use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use nara_asset::image::{ImageAsset, ImageContentHash, ImageExtent, MipBasePlan, plan_mip_base};
use nara_core::MemoryPressureLevel;
use nara_render_settings::{
    ImageMipDemand, MipResidencyStats, MipStreamingConfig, PhysicalImageRevision,
};

use super::{
    GpuAllocation, GpuAllocationId, GpuContext, GpuImageCache, GpuSubmission, GpuWorkStatus,
    ResidentArray, ResidentImage, StagedImage, WgpuNativeWorkStats, WgpuRenderError, array,
    copy_extent, image_format, upload_format,
};

mod migration;
mod planner;
use planner::{FramePolicy, MigrationCandidate, MigrationTarget, Planner, Residency};

#[derive(Clone, Copy, Default)]
pub(super) struct DemandHistory {
    applied_pressure: MemoryPressureLevel,
    coarse_demand_frames: u32,
    unused_frames: u32,
    last_demanded_frame: u64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ResidencyHistory {
    committed: DemandHistory,
    staged: Option<DemandHistory>,
}

impl ResidencyHistory {
    pub(super) fn new(last_demanded_frame: u64) -> Self {
        Self {
            committed: DemandHistory {
                last_demanded_frame,
                ..Default::default()
            },
            staged: None,
        }
    }

    fn stage(&mut self) -> &mut DemandHistory {
        self.staged.insert(self.committed)
    }

    fn pause(&mut self) {
        // A committed pause breaks both streaks, preserving eviction recency.
        self.staged = Some(DemandHistory {
            last_demanded_frame: self.committed.last_demanded_frame,
            ..Default::default()
        });
    }

    fn finish(&mut self, submitted: bool) {
        if let Some(next) = self.staged.take()
            && submitted
        {
            self.committed = next;
        }
    }

    fn migrated(self) -> Self {
        Self::new(self.staged.unwrap_or(self.committed).last_demanded_frame)
    }
}

#[derive(Clone, Copy)]
struct MipDevice {
    features: wgpu::Features,
    backend: wgpu::Backend,
}

struct MipSource<'a> {
    asset: &'a ImageAsset,
    format: wgpu::TextureFormat,
    layers: u32,
    array: bool,
}

impl MigrationTarget {
    fn source<'a>(
        self,
        images: &'a super::CacheEntries<ImageContentHash, ResidentImage>,
        arrays: &'a super::CacheEntries<array::ImageArrayKey, ResidentArray>,
    ) -> Option<MipSource<'a>> {
        match self {
            Self::Image(hash) => {
                let entry = images.get(&hash)?;
                Some(MipSource::image(&entry.asset, &entry.texture))
            }
            Self::Array(key) => {
                let entry = arrays.get(&key)?;
                MipSource::array(&entry.layers, &entry.texture)
            }
        }
    }
}

impl<'a> MipSource<'a> {
    fn image(asset: &'a ImageAsset, texture: &wgpu::Texture) -> Self {
        Self {
            asset,
            format: texture.format(),
            layers: 1,
            array: false,
        }
    }
    fn array(layers: &'a [ImageAsset], texture: &wgpu::Texture) -> Option<Self> {
        Some(Self {
            asset: layers.first()?,
            format: texture.format(),
            layers: texture.depth_or_array_layers(),
            array: true,
        })
    }
    fn tail(&self, asset_tail: u32, config: MipStreamingConfig) -> u32 {
        let count = self.asset.mip_level_count();
        asset_tail
            .max(mip_for_max_extent(
                self.asset.extent(),
                count,
                config.tail_max_extent,
            ))
            .min(count.saturating_sub(1))
    }
    fn resolve(&self, device: MipDevice, mip: u32) -> Option<ResolvedMipPlan> {
        if self.array {
            resolve_array_mip_plan(
                self.asset,
                device.features,
                device.backend,
                self.layers,
                mip,
                true,
            )
        } else {
            Some(resolve_mip_plan(self.asset, device.features, mip, true))
        }
    }
    fn cost(&self, device: MipDevice, mip: u32) -> Option<(u32, u64)> {
        let plan = self.resolve(device, mip)?;
        Some((
            plan.base_mip,
            plan.upload_cost(self.asset, self.layers, 0)
                .ok()?
                .resident_bytes,
        ))
    }
}

pub(super) enum PendingMigration {
    Image {
        hash: ImageContentHash,
        new_entry: ResidentImage,
        is_promotion: bool,
    },
    Array {
        key: array::ImageArrayKey,
        new_entry: ResidentArray,
        is_promotion: bool,
    },
}

impl PendingMigration {
    pub(super) fn bytes(&self) -> u64 {
        match self {
            Self::Image { new_entry, .. } => new_entry.reservation.bytes(),
            Self::Array { new_entry, .. } => new_entry.reservation.bytes(),
        }
    }
}

pub(super) struct UnretiredTexture {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) bytes: u64,
    _backing: Option<nara_render_settings::GpuByteReservation>,
    pub(super) submission: Option<GpuSubmission>,
}

pub(super) struct MipStreamingState {
    pub(super) config: MipStreamingConfig,
    pub(super) pressure: MemoryPressureLevel,
    pub(super) demands: HashMap<ImageContentHash, ImageMipDemand>,
    pub(super) array_demands: HashMap<array::ImageArrayKey, ImageMipDemand>,
    planner: Planner,
    pub(super) partial: HashMap<MigrationTarget, StagedImage>,
    pub(super) blocking_image: Option<ImageContentHash>,
    pub(super) pending_migrations: Vec<PendingMigration>,
    pub(super) pending_migration_bytes: u64,
    pub(super) unretired: Vec<UnretiredTexture>,
    pub(super) unretired_bytes: u64,
    pub(super) promotions: u64,
    pub(super) demotions: u64,
}

impl MipStreamingState {
    fn clear_demands(&mut self) {
        self.demands.clear();
        self.array_demands.clear();
    }
}

impl Default for MipStreamingState {
    fn default() -> Self {
        Self {
            config: MipStreamingConfig::default(),
            pressure: MemoryPressureLevel::Nominal,
            demands: HashMap::new(),
            array_demands: HashMap::new(),
            planner: Planner::default(),
            partial: HashMap::new(),
            blocking_image: None,
            pending_migrations: Vec::new(),
            pending_migration_bytes: 0,
            unretired: Vec::new(),
            unretired_bytes: 0,
            promotions: 0,
            demotions: 0,
        }
    }
}

pub(super) struct ResolvedMipPlan {
    pub(super) base_mip: u32,
    pub(super) physical_extent: ImageExtent,
    pub(super) format: wgpu::TextureFormat,
    pub(super) streamable: bool,
}

/// Resolves the physical base mip, extent, and `wgpu::TextureFormat` for `image` targeting
/// `requested_base_mip`, handling BC/ETC2/ASTC block alignment, narrow tails, NPOT, and expansion.
pub(super) fn resolve_mip_plan(
    image: &ImageAsset,
    features: wgpu::Features,
    requested_base_mip: u32,
    allow_streaming: bool,
) -> ResolvedMipPlan {
    let native_fmt = image_format(image.format(), image.color_space(), true);
    let supports_native = features.contains(native_fmt.required_features());
    let plan = plan_mip_base(
        image.extent(),
        image.format(),
        image.mip_level_count(),
        requested_base_mip,
        supports_native,
    );
    let can_stream = allow_streaming && image.mip_level_count() > 1;
    match plan {
        MipBasePlan::NativeBase {
            base_mip,
            physical_extent,
        } => ResolvedMipPlan {
            base_mip,
            physical_extent,
            format: native_fmt,
            streamable: can_stream,
        },
        MipBasePlan::PinnedFullRes => ResolvedMipPlan {
            base_mip: 0,
            physical_extent: image.extent(),
            format: upload_format(image, features),
            streamable: false,
        },
        MipBasePlan::ExpandToRgba8 { base_mip } => {
            let extent = image
                .extent()
                .mip_extent(base_mip)
                .unwrap_or(image.extent());
            ResolvedMipPlan {
                base_mip,
                physical_extent: extent,
                format: image_format(image.format(), image.color_space(), false),
                streamable: can_stream,
            }
        }
    }
}

/// Resolves the physical base mip, extent, and `wgpu::TextureFormat` for a `D2Array` targeting
/// `requested_base_mip`, walking finer toward mip 0 on `wgpu::Backend::Gl` if a coarser mip of a
/// non-square 6-layer array collapsed to a square cube-ambiguous extent (e.g., `1x1`).
pub(super) fn resolve_array_mip_plan(
    first: &ImageAsset,
    features: wgpu::Features,
    backend: wgpu::Backend,
    physical_layers: u32,
    requested_base_mip: u32,
    allow_streaming: bool,
) -> Option<ResolvedMipPlan> {
    let plan = resolve_mip_plan(first, features, requested_base_mip, allow_streaming);
    if backend != wgpu::Backend::Gl
        || !array::is_gl_cube_ambiguous_d2_array(
            plan.physical_extent.width,
            plan.physical_extent.height,
            physical_layers,
        )
    {
        return Some(plan);
    }
    let mut walk = plan.base_mip;
    while walk > 0 {
        walk -= 1;
        let candidate = resolve_mip_plan(first, features, walk, allow_streaming);
        if !array::is_gl_cube_ambiguous_d2_array(
            candidate.physical_extent.width,
            candidate.physical_extent.height,
            physical_layers,
        ) {
            return Some(candidate);
        }
    }
    None
}

fn migration_upload_range(
    old_base: u32,
    old_format: wgpu::TextureFormat,
    new_base: u32,
    new_format: wgpu::TextureFormat,
    total_mips: u32,
) -> std::ops::Range<u32> {
    if old_format == new_format {
        new_base..old_base.min(total_mips)
    } else {
        new_base..total_mips
    }
}

/// Computes the mip level whose largest axis is `<= max_extent` (clamped to `mip_level_count - 1`).
pub(super) fn mip_for_max_extent(
    extent: ImageExtent,
    mip_level_count: u32,
    max_extent: u32,
) -> u32 {
    if mip_level_count <= 1 || max_extent == 0 {
        return mip_level_count.saturating_sub(1);
    }
    let max_dim = extent.width.max(extent.height);
    if max_dim <= max_extent {
        return 0;
    }
    let mut level = 0u32;
    while level + 1 < mip_level_count {
        let Some(ext) = extent.mip_extent(level) else {
            break;
        };
        if ext.width.max(ext.height) <= max_extent {
            break;
        }
        level += 1;
    }
    level
}

impl GpuImageCache {
    pub fn set_mip_streaming_config(&mut self, config: MipStreamingConfig) {
        if !config.enabled || config.max_mip_transitions_per_frame == 0 {
            self.streaming.partial.clear();
        }
        self.streaming.config = config;
    }

    #[must_use]
    pub const fn mip_streaming_config(&self) -> MipStreamingConfig {
        self.streaming.config
    }

    pub fn set_sampled_image_budget_bytes(&mut self, budget_bytes: u64) {
        if budget_bytes < self.sampled.limit() && self.sampled.used() > budget_bytes {
            self.pending.clear();
            self.streaming.partial.clear();
        }
        self.sampled.set_limit(budget_bytes);
    }

    pub fn set_memory_pressure(&mut self, pressure: MemoryPressureLevel) {
        self.streaming.pressure = pressure;
    }

    /// Submits a discrete mip residency demand for `demand.hash`, merging via
    /// [`ImageMipDemand::merge`] so pinned uses (`ScalarPacker`, `IBL`, `UI`, `BaseOnly`)
    /// always beat ordinary screen-coverage demands.
    pub fn submit_mip_demand(&mut self, demand: ImageMipDemand) {
        self.streaming
            .demands
            .entry(demand.hash)
            .and_modify(|existing| *existing = existing.merge(demand))
            .or_insert(demand);
    }

    /// Submits a continuous quarter-mip demand (`quarter_mips = floor(lod * 4.0)`) so
    /// [`MipStreamingConfig::hysteresis_quarter_mips`] prevents sub-mip oscillation cleanly.
    pub fn submit_mip_demand_quarter_mips(
        &mut self,
        hash: ImageContentHash,
        quarter_mips: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.submit_mip_demand(if pinned {
            ImageMipDemand::pinned(hash)
        } else {
            ImageMipDemand::from_quarter_mips(hash, quarter_mips, priority)
        });
    }

    /// Submits a coherent mip demand for a resident 2D texture array identified by `layers`.
    pub fn submit_array_mip_demand(
        &mut self,
        layers: &[ImageAsset],
        desired_mip: u32,
        pinned: bool,
        priority: u32,
    ) {
        let Some(first) = layers.first() else {
            return;
        };
        let key = array::ImageArrayKey::new(first, layers);
        let demand = if pinned {
            ImageMipDemand::pinned(key.first_layer)
        } else {
            ImageMipDemand::new(key.first_layer, desired_mip, priority)
        };
        self.streaming
            .array_demands
            .entry(key)
            .and_modify(|existing| *existing = existing.merge(demand))
            .or_insert(demand);
    }

    /// Current physical allocation ID for a resident sampled image.
    #[must_use]
    pub fn allocation_id(&self, hash: ImageContentHash) -> Option<GpuAllocationId> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        self.images.get(&hash).map(|entry| entry.allocation.id())
    }

    /// Current monotonic physical revision for a resident sampled image (bumped on mip migration).
    #[must_use]
    pub fn physical_revision(&self, hash: ImageContentHash) -> Option<PhysicalImageRevision> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        self.images.get(&hash).map(|entry| entry.revision)
    }

    /// Currently resident base mip level (`0` = full resolution) for a resident sampled image.
    #[must_use]
    pub fn resident_base_mip(&self, hash: ImageContentHash) -> Option<u32> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        self.images.get(&hash).map(|entry| entry.resident_base_mip)
    }

    /// Returns `true` if `hash` is currently resident at full resolution (`base_mip == 0`).
    #[must_use]
    pub fn is_full_res_resident(&self, hash: ImageContentHash) -> bool {
        self.resident_base_mip(hash) == Some(0)
    }

    /// Returns `true` when staged mip migrations are awaiting queue submission commit/rollback.
    #[must_use]
    pub fn has_pending_migrations(&self) -> bool {
        !self.streaming.pending_migrations.is_empty()
    }

    /// Reject impossible pins before requesting a redraw. Only the current source
    /// must coexist with its replacement regardless of other work in the next frame.
    pub(super) fn check_full_res_promotion(
        &self,
        entry: &ResidentImage,
    ) -> Result<(), WgpuRenderError> {
        let image = &entry.asset;
        let target = MigrationTarget::Image(image.content_hash());
        if self
            .streaming
            .partial
            .get(&target)
            .is_some_and(|s| s.base_mip == 0)
        {
            return Ok(());
        }
        let plan = resolve_mip_plan(image, self.device.features(), 0, true);
        let range = migration_upload_range(
            entry.resident_base_mip,
            entry.texture.format(),
            0,
            plan.format,
            image.mip_level_count(),
        );
        let cost = plan.upload_cost(image, 1, range.end)?;
        self.check_staging(cost)?;
        let requested = cost.resident_bytes;
        let used = entry.reservation.bytes();
        let limit = self.sampled.limit();
        if requested > limit.saturating_sub(used) {
            return Err(WgpuRenderError::ByteBudget {
                resource: "sampled images",
                requested,
                used,
                limit,
            });
        }
        if cost.decoded_fallback
            && let Some(budget) = &self.attachments
            && requested > budget.limit
        {
            return Err(WgpuRenderError::ByteBudget {
                resource: "decoded image backing",
                requested,
                used: 0,
                limit: budget.limit,
            });
        }
        Ok(())
    }

    /// Returns a staged mip-0 view for `hash` when `nara_mip_migrations` has already encoded
    /// promotion to full resolution ahead of all consumer passes in this submission.
    pub(super) fn pending_full_res_view(
        &self,
        hash: ImageContentHash,
    ) -> Option<wgpu::TextureView> {
        self.streaming
            .pending_migrations
            .iter()
            .find_map(|m| match m {
                PendingMigration::Image {
                    hash: pending_hash,
                    new_entry,
                    ..
                } if *pending_hash == hash && new_entry.resident_base_mip == 0 => {
                    Some(new_entry.view.clone())
                }
                _ => None,
            })
    }

    /// Returns current active GPU bytes across all resident sampled images and arrays.
    #[must_use]
    pub fn active_bytes(&self) -> u64 {
        let image_bytes: u64 = self
            .images
            .values()
            .map(|entry| entry.reservation.bytes())
            .sum();
        let array_bytes: u64 = self
            .arrays
            .values()
            .map(|entry| entry.reservation.bytes())
            .sum();
        image_bytes
            .saturating_add(array_bytes)
            .saturating_add(self.white.as_ref().map_or(0, |(_, r)| r.bytes()))
    }

    /// Returns telemetry counters describing sampled-image mip residency on the GPU.
    #[must_use]
    pub fn mip_residency_stats(&self) -> MipResidencyStats {
        let stats = MipResidencyStats {
            active_bytes: self.active_bytes(),
            pending_upload_bytes: self.pending.values().map(|s| s.reservation.bytes()).sum(),
            pending_migration_bytes: self.streaming.pending_migration_bytes
                + self
                    .streaming
                    .partial
                    .values()
                    .map(|s| s.reservation.bytes())
                    .sum::<u64>(),
            unretired_bytes: self.streaming.unretired_bytes,
            resident_images: self.images.len()
                + self.arrays.len()
                + usize::from(self.white.is_some()),
            promotions: self.streaming.promotions,
            demotions: self.streaming.demotions,
        };
        debug_assert_eq!(
            self.sampled.used(),
            stats.active_bytes + stats.pending_upload_bytes + stats.pending_migration_bytes
        );
        stats
    }

    /// Retires replaced textures whose GPU submission has finished, reclaiming `unretired_bytes`.
    pub fn settle_retired(&mut self, context: &GpuContext) {
        let mut finished = Vec::new();
        let mut i = 0;
        while i < self.streaming.unretired.len() {
            let done = self.streaming.unretired[i]
                .submission
                .as_ref()
                .is_none_or(|ticket| ticket.status() != GpuWorkStatus::Pending);
            if done {
                let item = self.streaming.unretired.swap_remove(i);
                self.streaming.unretired_bytes =
                    self.streaming.unretired_bytes.saturating_sub(item.bytes);
                finished.push((item.texture, item.view));
            } else {
                i += 1;
            }
        }
        if !finished.is_empty() {
            context.clone().retire_on_worker(finished);
        }
    }
}
