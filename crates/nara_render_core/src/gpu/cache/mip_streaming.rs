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

fn is_fatal_migration_error(error: &WgpuRenderError) -> bool {
    matches!(
        error,
        WgpuRenderError::DeviceLost | WgpuRenderError::DeviceUnavailable
    )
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

    /// Plans and encodes transactional mip promote/demote migrations onto a pre-consumer
    /// upload `encoder` WITHOUT mutating the live cache entries yet.
    ///
    /// Call [`Self::commit_pending_migrations`] after `queue.submit` succeeds, or
    /// [`Self::rollback_pending_migrations`] if the submission is aborted, fails, or is skipped.
    pub fn stage_pending_migrations(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        frame: u64,
    ) -> Result<usize, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        if !self.streaming.pending_migrations.is_empty() {
            self.rollback_pending_migrations();
        }
        self.settle_retired(context);
        self.start_upload_frame(frame);
        let config = self.streaming.config;
        if !config.enabled || config.max_mip_transitions_per_frame == 0 {
            self.streaming.partial.clear();
            self.histories().for_each(ResidencyHistory::pause);
            self.streaming.clear_demands();
            return Ok(0);
        }
        let active = self.active_bytes();
        let device = MipDevice {
            features: context.device().features(),
            backend: self.backend,
        };
        if let Some(hash) = self.streaming.blocking_image {
            self.submit_mip_demand(ImageMipDemand::pinned(hash));
        }
        self.plan_migrations(device, frame, active);
        self.streaming.clear_demands();

        self.streaming.partial.retain(|target, staged| {
            self.streaming
                .planner
                .candidates
                .iter()
                .any(|c| c.target == *target && c.target_mip == staged.base_mip)
        });
        let mut committed_active = active;
        // Copy one small CPU descriptor at a time. Scratch never leaves the state,
        // even when a fatal device error unwinds the staging loop.
        for index in 0..self.streaming.planner.candidates.len() {
            if self.streaming.pending_migrations.len()
                >= config.max_mip_transitions_per_frame as usize
            {
                break;
            }
            let candidate = self.streaming.planner.candidates[index];
            let Some((plan, oversized)) = self.choose_step(device, candidate, committed_active)?
            else {
                continue;
            };
            let staged = self.stage_migration(context, encoder, work, candidate, plan, oversized);
            match staged {
                Ok(Some(migration)) => {
                    committed_active = committed_active
                        .saturating_sub(candidate.resident_bytes)
                        .saturating_add(migration.bytes());
                    self.streaming.pending_migration_bytes = self
                        .streaming
                        .pending_migration_bytes
                        .saturating_add(migration.bytes());
                    self.streaming.pending_migrations.push(migration);
                }
                Err(error)
                    if is_fatal_migration_error(&error)
                        || matches!(error, WgpuRenderError::ByteBudget { .. }) =>
                {
                    return Err(error);
                }
                Ok(None) | Err(_) => {}
            }
        }
        Ok(self.streaming.pending_migrations.len())
    }

    fn plan_migrations(&mut self, device: MipDevice, frame: u64, active: u64) {
        let policy = FramePolicy {
            config: self.streaming.config,
            pressure: self.streaming.pressure,
            frame,
        };
        let planner = &mut self.streaming.planner;
        planner.begin(active, self.sampled.limit());
        for (&hash, entry) in self.images.iter_mut() {
            if !entry.streamable {
                continue;
            }
            let source = MipSource::image(&entry.asset, &entry.texture);
            let resident = Residency {
                target: MigrationTarget::Image(hash),
                mip: entry.resident_base_mip,
                bytes: entry.reservation.bytes(),
                tail: source.tail(entry.asset.tail_base_mip(), policy.config),
            };
            planner.consider(
                policy,
                resident,
                entry.history.stage(),
                self.streaming.demands.get(&hash).copied(),
                |mip| source.cost(device, mip),
            );
        }
        for (&key, entry) in self.arrays.iter_mut() {
            if !entry.streamable {
                continue;
            }
            let Some(source) = MipSource::array(&entry.layers, &entry.texture) else {
                continue;
            };
            let mut tail = 0;
            let mut demand = self.streaming.array_demands.get(&key).copied();
            for layer in entry.layers.iter() {
                if layer.is_streamable() {
                    tail = tail.max(layer.tail_base_mip());
                }
                if let Some(&layer_demand) = self.streaming.demands.get(&layer.content_hash()) {
                    demand = Some(demand.map_or(layer_demand, |d| d.merge(layer_demand)));
                }
            }
            let resident = Residency {
                target: MigrationTarget::Array(key),
                mip: entry.resident_base_mip,
                bytes: entry.reservation.bytes(),
                tail: source.tail(tail, policy.config),
            };
            planner.consider(policy, resident, entry.history.stage(), demand, |mip| {
                source.cost(device, mip)
            });
        }
        planner.finish(|target, mip| target.source(&self.images, &self.arrays)?.cost(device, mip));
        // A blocking consumer rolls back every demotion until its mip-0 view exists.
        // Reserve the first attempt for that pin, still subject to normal admission.
        if let Some(hash) = self.streaming.blocking_image
            && let Some(index) = planner
                .candidates
                .iter()
                .position(|c| c.target == MigrationTarget::Image(hash))
        {
            planner.candidates[..=index].rotate_right(1);
        }
    }

    fn choose_step(
        &self,
        device: MipDevice,
        candidate: MigrationCandidate,
        active: u64,
    ) -> Result<Option<(ResolvedMipPlan, bool)>, WgpuRenderError> {
        let Some(source) = candidate.target.source(&self.images, &self.arrays) else {
            return Ok(None);
        };
        let first = self.streaming.pending_migrations.is_empty();
        let end = if candidate.promotion() {
            candidate.resident_mip
        } else {
            candidate.target_mip + 1
        };
        for mip in candidate.target_mip..end {
            let Some(plan) = source.resolve(device, mip) else {
                continue;
            };
            if plan.format == source.format
                && (if candidate.promotion() {
                    plan.base_mip >= candidate.resident_mip
                } else {
                    plan.base_mip <= candidate.resident_mip
                })
            {
                break;
            }
            let range = migration_upload_range(
                candidate.resident_mip,
                source.format,
                plan.base_mip,
                plan.format,
                source.asset.mip_level_count(),
            );
            let cost = plan.upload_cost(source.asset, source.layers, range.end)?;
            let bytes = cost.resident_bytes;
            let mut oversized = false;
            if candidate.promotion() {
                if !candidate.pinned
                    && active.saturating_add(bytes.saturating_sub(candidate.resident_bytes))
                        > self.sampled.limit()
                {
                    continue;
                }
                self.check_staging(cost)?;
                if !cost.decoded_fallback && cost.staging_bytes > self.remaining {
                    oversized = self.remaining == self.staging_bytes_per_frame
                        && ((first && mip + 1 == candidate.resident_mip)
                            || (candidate.pinned && plan.base_mip == 0));
                    if !oversized {
                        continue;
                    }
                }
            }
            if !first
                && !candidate.pinned
                && !candidate.forced_budget
                && self.streaming.pending_migration_bytes.saturating_add(bytes)
                    > self.streaming.config.migration_headroom_bytes
            {
                break;
            }
            return Ok(Some((plan, oversized)));
        }
        Ok(None)
    }

    fn stage_migration(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        candidate: MigrationCandidate,
        plan: ResolvedMipPlan,
        oversized: bool,
    ) -> Result<Option<PendingMigration>, WgpuRenderError> {
        let (layers, old, revision, history) = match candidate.target {
            MigrationTarget::Image(hash) => {
                let entry = self.images.get(&hash).expect("planned image");
                (
                    Arc::from([entry.asset.clone()]),
                    entry.texture.clone(),
                    entry.revision,
                    entry.history,
                )
            }
            MigrationTarget::Array(key) => {
                let entry = self.arrays.get(&key).expect("planned array");
                (
                    entry.layers.clone(),
                    entry.texture.clone(),
                    entry.revision,
                    entry.history,
                )
            }
        };
        let total = layers[0].mip_level_count();
        let base = plan.base_mip;
        let range = migration_upload_range(
            candidate.resident_mip,
            old.format(),
            base,
            plan.format,
            total,
        );
        let mut staged = if let Some(staged) = self
            .streaming
            .partial
            .remove(&candidate.target)
            .filter(|s| s.base_mip == base && s.upload_end == range.end)
        {
            self.check_staging(staged.cost)?;
            staged
        } else {
            self.allocate_upload(
                context,
                work,
                layers,
                &plan,
                range.end,
                base > candidate.resident_mip,
            )?
        };
        // Only the native single-step exception can exceed a frame's staging allowance.
        if oversized {
            self.remaining = staged.cost.staging_bytes;
        }
        let complete = self.advance_strips(&mut staged, work);
        if oversized {
            self.remaining = 0;
        }
        if !complete? {
            self.streaming.partial.insert(candidate.target, staged);
            return Ok(None);
        }
        let StagedImage {
            layers,
            texture,
            reservation,
            streamable,
            ..
        } = staged;
        for level in range.end.max(base)..total {
            let extent = layers[0].extent().mip_extent(level).expect("validated mip");
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    mip_level: level - candidate.resident_mip,
                    ..old.as_image_copy()
                },
                wgpu::TexelCopyTextureInfo {
                    mip_level: level - base,
                    ..texture.as_image_copy()
                },
                wgpu::Extent3d {
                    depth_or_array_layers: layers.len() as u32,
                    ..copy_extent(extent, plan.format)
                },
            );
        }
        let is_promotion = candidate.promotion();
        let revision = revision.next();
        let history = history.migrated();
        let allocation = Arc::new(GpuAllocation::default());
        Ok(Some(match candidate.target {
            MigrationTarget::Image(hash) => PendingMigration::Image {
                hash,
                is_promotion,
                new_entry: ResidentImage {
                    view: texture.create_view(&Default::default()),
                    texture,
                    allocation,
                    revision,
                    asset: layers[0].clone(),
                    resident_base_mip: base,
                    reservation,
                    streamable,
                    history,
                },
            },
            MigrationTarget::Array(key) => PendingMigration::Array {
                key,
                is_promotion,
                new_entry: ResidentArray {
                    view: array::array_texture_view(&texture),
                    texture,
                    allocation,
                    revision,
                    layers,
                    resident_base_mip: base,
                    reservation,
                    streamable,
                    history,
                },
            },
        }))
    }

    /// Atomically publishes all staged mip migrations after `queue.submit` succeeds.
    ///
    /// Old textures move to the deferred retirement queue (`unretired_bytes`) tied to
    /// `submission`, while old [`GpuAllocation`] tokens drop immediately so every bind-group cache
    /// observes `is_live() == false` and the bumped [`PhysicalImageRevision`] on the next frame.
    pub fn commit_pending_migrations(&mut self, submission: Option<&GpuSubmission>) -> usize {
        self.streaming.blocking_image = None;
        self.histories().for_each(|history| history.finish(true));
        let mut pending = std::mem::take(&mut self.streaming.pending_migrations);
        self.streaming.pending_migration_bytes = 0;
        let mut committed = 0usize;
        for migration in pending.drain(..) {
            match migration {
                PendingMigration::Image {
                    hash,
                    new_entry,
                    is_promotion,
                } => {
                    if let Some(old) = self.images.replace_value(&hash, new_entry) {
                        self.enqueue_retired(old.texture, old.view, old.reservation, submission);
                        if is_promotion {
                            self.streaming.promotions = self.streaming.promotions.saturating_add(1);
                        } else {
                            self.streaming.demotions = self.streaming.demotions.saturating_add(1);
                        }
                        committed += 1;
                    }
                }
                PendingMigration::Array {
                    key,
                    new_entry,
                    is_promotion,
                } => {
                    if let Some(old) = self.arrays.replace_value(&key, new_entry) {
                        self.enqueue_retired(old.texture, old.view, old.reservation, submission);
                        if is_promotion {
                            self.streaming.promotions = self.streaming.promotions.saturating_add(1);
                        } else {
                            self.streaming.demotions = self.streaming.demotions.saturating_add(1);
                        }
                        committed += 1;
                    }
                }
            }
        }
        self.streaming.pending_migrations = pending;
        committed
    }

    fn histories(&mut self) -> impl Iterator<Item = &mut ResidencyHistory> {
        self.images
            .iter_mut()
            .filter(|(_, entry)| entry.streamable)
            .map(|(_, entry)| &mut entry.history)
            .chain(
                self.arrays
                    .iter_mut()
                    .filter(|(_, entry)| entry.streamable)
                    .map(|(_, entry)| &mut entry.history),
            )
    }

    fn enqueue_retired(
        &mut self,
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        reservation: super::admission::ImageReservation,
        submission: Option<&GpuSubmission>,
    ) {
        let still_pending = submission.is_some_and(|s| s.status() == GpuWorkStatus::Pending);
        if still_pending {
            let bytes = reservation.bytes();
            self.streaming.unretired_bytes = self.streaming.unretired_bytes.saturating_add(bytes);
            self.streaming.unretired.push(UnretiredTexture {
                texture,
                view,
                bytes,
                _backing: reservation.backing,
                submission: submission.cloned(),
            });
        }
        // When `submission` is `None` or already `Complete`, dropping `(texture, view)` releases
        // them immediately and `unretired_bytes` stays 0.
    }

    /// Release incomplete queue uploads once their source leaves the working set.
    pub(super) fn prune_partial_migrations(&mut self) {
        self.streaming
            .partial
            .retain(|target, _| target.source(&self.images, &self.arrays).is_some());
    }

    /// Queue-written partial strips have no encoded copies and can resume on the next
    /// demand. Cancelling the demand, eviction or device loss releases their backing.
    /// Discards all uncommitted staged mip migrations (e.g., on `TargetsBusy`, encoder discard,
    /// `abort_frame`, or device loss), leaving previous live textures and allocation IDs intact.
    pub fn rollback_pending_migrations(&mut self) -> usize {
        self.histories().for_each(|history| history.finish(false));
        let count = self.streaming.pending_migrations.len();
        self.streaming.pending_migrations.clear();
        self.streaming.pending_migration_bytes = 0;
        count
    }

    /// Keeps old textures alive inside the submission's `retained` list until GPU copies finish.
    pub(in crate::gpu) fn retain_migration_sources(
        &self,
        retained: &mut Vec<Box<dyn Send + Sync>>,
    ) {
        for migration in &self.streaming.pending_migrations {
            match migration {
                PendingMigration::Image { hash, .. } => {
                    if let Some(old) = self.images.get(hash) {
                        retained.push(Box::new(old.texture.clone()) as Box<dyn Send + Sync>);
                    }
                }
                PendingMigration::Array { key, .. } => {
                    if let Some(old) = self.arrays.get(key) {
                        retained.push(Box::new(old.texture.clone()) as Box<dyn Send + Sync>);
                    }
                }
            }
        }
    }
}
