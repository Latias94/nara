use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use nara_asset::image::{
    ImageAsset, ImageContentHash, ImageExtent, ImageMip, MipBasePlan, plan_mip_base,
};
use nara_core::MemoryPressureLevel;
use nara_render_settings::{
    ImageMipDemand, MipResidencyStats, MipStreamingConfig, PhysicalImageRevision,
    RenderMemoryBudget,
};

use super::{
    GpuAllocation, GpuAllocationId, GpuContext, GpuImageCache, GpuSubmission, GpuWorkStatus,
    ResidentArray, ResidentImage, WgpuNativeWorkStats, WgpuRenderError, array, bc, copy_extent,
    image_format, reserve_upload, upload_format,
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
    fn bytes(&self, plan: &ResolvedMipPlan) -> u64 {
        texture_mip_chain_bytes(
            plan.physical_extent,
            plan.format,
            self.asset.mip_level_count().saturating_sub(plan.base_mip),
            self.layers,
        )
    }
    fn cost(&self, device: MipDevice, mip: u32) -> Option<(u32, u64)> {
        let plan = self.resolve(device, mip)?;
        Some((plan.base_mip, self.bytes(&plan)))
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
            Self::Image { new_entry, .. } => new_entry.resident_bytes,
            Self::Array { new_entry, .. } => new_entry.resident_bytes,
        }
    }
}

pub(super) struct UnretiredTexture {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) bytes: u64,
    pub(super) submission: Option<GpuSubmission>,
}

pub(super) struct MipStreamingState {
    pub(super) config: MipStreamingConfig,
    pub(super) budget_bytes: u64,
    pub(super) pressure: MemoryPressureLevel,
    pub(super) demands: HashMap<ImageContentHash, ImageMipDemand>,
    pub(super) array_demands: HashMap<array::ImageArrayKey, ImageMipDemand>,
    planner: Planner,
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
            budget_bytes: RenderMemoryBudget::DEFAULT_DESKTOP_SAMPLED_IMAGE_BUDGET_BYTES,
            pressure: MemoryPressureLevel::Nominal,
            demands: HashMap::new(),
            array_demands: HashMap::new(),
            planner: Planner::default(),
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

/// Estimates exact resident GPU bytes of a 2D / 2D-array texture mip chain including block alignment.
pub(super) fn texture_mip_chain_bytes(
    base_extent: ImageExtent,
    format: wgpu::TextureFormat,
    mip_level_count: u32,
    layers: u32,
) -> u64 {
    let (bw, bh) = format.block_dimensions();
    let block_bytes = u64::from(format.block_copy_size(None).unwrap_or(4));
    let mut total = 0u64;
    for level in 0..mip_level_count {
        let w = (base_extent.width >> level).max(1);
        let h = (base_extent.height >> level).max(1);
        let bx = u64::from(w.div_ceil(bw));
        let by = u64::from(h.div_ceil(bh));
        total = total.saturating_add(bx.saturating_mul(by).saturating_mul(block_bytes));
    }
    total.saturating_mul(u64::from(layers.max(1)))
}

/// Estimates staging bytes needed to upload `mip_levels` of `asset` in `target_format`.
fn staging_bytes_for_levels(
    asset: &ImageAsset,
    target_format: wgpu::TextureFormat,
    levels: std::ops::Range<u32>,
    layer_count: u32,
) -> Result<usize, WgpuRenderError> {
    let decode = !target_format.is_compressed() && !asset.format().is_uncompressed();
    let (bw, bh) = target_format.block_dimensions();
    let block_bytes = target_format.block_copy_size(None).unwrap_or(4) as usize;
    let mut total = 0usize;
    for level in levels {
        let ext = asset
            .extent()
            .mip_extent(level)
            .ok_or(WgpuRenderError::InvalidTarget("mip level out of range"))?;
        let level_bytes = if decode {
            let channels = target_format
                .block_copy_size(None)
                .expect("sampled color format") as usize;
            let pitch = bc::aligned_pitch(ext.width as usize, channels)?;
            pitch.saturating_mul(ext.height as usize)
        } else {
            let phys = copy_extent(ext, target_format);
            let row_bytes = (phys.width / bw) as usize * block_bytes;
            let block_rows = (phys.height / bh) as usize;
            row_bytes.saturating_mul(block_rows)
        };
        total = total.saturating_add(level_bytes.saturating_mul(layer_count as usize));
    }
    Ok(total)
}

impl GpuImageCache {
    pub fn set_mip_streaming_config(&mut self, config: MipStreamingConfig) {
        self.streaming.config = config;
    }

    #[must_use]
    pub const fn mip_streaming_config(&self) -> MipStreamingConfig {
        self.streaming.config
    }

    pub fn set_sampled_image_budget_bytes(&mut self, budget_bytes: u64) {
        self.streaming.budget_bytes = budget_bytes;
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
        let image_bytes: u64 = self.images.values().map(|entry| entry.resident_bytes).sum();
        let array_bytes: u64 = self.arrays.values().map(|entry| entry.resident_bytes).sum();
        image_bytes.saturating_add(array_bytes)
    }

    /// Returns telemetry counters describing sampled-image mip residency on the GPU.
    #[must_use]
    pub fn mip_residency_stats(&self) -> MipResidencyStats {
        MipResidencyStats {
            active_bytes: self.active_bytes(),
            pending_migration_bytes: self.streaming.pending_migration_bytes,
            unretired_bytes: self.streaming.unretired_bytes,
            resident_images: self.images.len() + self.arrays.len(),
            promotions: self.streaming.promotions,
            demotions: self.streaming.demotions,
        }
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
        if self.staging_frame.is_none_or(|previous| frame > previous) {
            self.staging_frame = Some(frame);
            self.remaining = self.staging_bytes_per_frame;
        }
        let config = self.streaming.config;
        if !config.enabled || config.max_mip_transitions_per_frame == 0 {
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

        let limits = context.device().limits();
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
            let is_promotion = candidate.promotion();
            let staged = match candidate.target {
                MigrationTarget::Image(hash) => {
                    let Some(old) = self.images.get(&hash).cloned() else {
                        continue;
                    };
                    self.stage_single_image_migration(
                        context, encoder, work, &old, plan, &limits, oversized,
                    )
                    .map(|entry| {
                        entry.map(|new_entry| PendingMigration::Image {
                            hash,
                            new_entry,
                            is_promotion,
                        })
                    })
                }
                MigrationTarget::Array(key) => {
                    let Some(old) = self.arrays.get(&key).cloned() else {
                        continue;
                    };
                    self.stage_array_migration(
                        context, encoder, work, &old, plan, &limits, oversized,
                    )
                    .map(|entry| {
                        entry.map(|new_entry| PendingMigration::Array {
                            key,
                            new_entry,
                            is_promotion,
                        })
                    })
                }
            };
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
                Err(error) if is_fatal_migration_error(&error) => return Err(error),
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
        planner.begin(active, self.streaming.budget_bytes);
        for (&hash, entry) in self.images.iter_mut() {
            if !entry.streamable {
                continue;
            }
            let source = MipSource::image(&entry.asset, &entry.texture);
            let resident = Residency {
                target: MigrationTarget::Image(hash),
                mip: entry.resident_base_mip,
                bytes: entry.resident_bytes,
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
                bytes: entry.resident_bytes,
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
            let bytes = source.bytes(&plan);
            let mut oversized = false;
            if candidate.promotion() {
                if !candidate.pinned
                    && active.saturating_add(bytes.saturating_sub(candidate.resident_bytes))
                        > self.streaming.budget_bytes
                {
                    continue;
                }
                let range = migration_upload_range(
                    candidate.resident_mip,
                    source.format,
                    plan.base_mip,
                    plan.format,
                    source.asset.mip_level_count(),
                );
                let needed =
                    match staging_bytes_for_levels(source.asset, plan.format, range, source.layers)
                    {
                        Ok(bytes) => bytes,
                        Err(error) if !is_fatal_migration_error(&error) => continue,
                        Err(error) => return Err(error),
                    };
                if needed > self.remaining {
                    // A single oversized step or a full-res pin must still make progress.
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

    #[allow(clippy::too_many_arguments)]
    fn stage_single_image_migration(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        old: &ResidentImage,
        plan: ResolvedMipPlan,
        limits: &wgpu::Limits,
        allow_oversized: bool,
    ) -> Result<Option<ResidentImage>, WgpuRenderError> {
        let total_mips = old.asset.mip_level_count();
        let new_base = plan.base_mip;
        let new_mips = total_mips.saturating_sub(new_base);
        if new_mips == 0
            || plan.physical_extent.width.max(plan.physical_extent.height)
                > limits.max_texture_dimension_2d
        {
            return Ok(None);
        }
        let same_format = old.texture.format() == plan.format;
        let upload_range = migration_upload_range(
            old.resident_base_mip,
            old.texture.format(),
            new_base,
            plan.format,
            total_mips,
        );
        let needed_staging = if upload_range.is_empty() {
            0
        } else {
            staging_bytes_for_levels(&old.asset, plan.format, upload_range.clone(), 1)?
        };
        if !allow_oversized && needed_staging > self.remaining {
            return Ok(None);
        }

        // Decode newly needed fine mip levels BEFORE creating the GPU texture so an I/O or decode
        // error leaves zero leaked GPU objects.
        let mut decoded_mips: Vec<(u32, Vec<u8>)> = Vec::with_capacity(upload_range.len());
        for level in upload_range.clone() {
            let bytes = old
                .asset
                .decode_mip(level)
                .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
            decoded_mips.push((level, bytes));
        }

        let new_texture = context.device().create_texture(&wgpu::TextureDescriptor {
            label: Some(self.label),
            size: copy_extent(plan.physical_extent, plan.format),
            mip_level_count: new_mips,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: plan.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        #[cfg(feature = "gpu-resource-stats")]
        {
            work.created_texture_calls += 1;
        }

        for (level, bytes) in &decoded_mips {
            let ext = old
                .asset
                .extent()
                .mip_extent(*level)
                .expect("validated mip extent");
            let local_mip = level - new_base;
            self.upload_mip_slice(
                &new_texture,
                &old.asset,
                0,
                local_mip,
                ImageMip { extent: ext, bytes },
                work,
                allow_oversized,
            )?;
        }
        if allow_oversized {
            self.remaining = 0;
        }

        if same_format {
            let overlap_start = new_base.max(old.resident_base_mip);
            for level in overlap_start..total_mips {
                let ext = old
                    .asset
                    .extent()
                    .mip_extent(level)
                    .expect("validated mip extent");
                let copy_size = copy_extent(ext, plan.format);
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &old.texture,
                        mip_level: level - old.resident_base_mip,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &new_texture,
                        mip_level: level - new_base,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    copy_size,
                );
            }
        }

        let new_view = new_texture.create_view(&Default::default());
        let resident_bytes =
            texture_mip_chain_bytes(plan.physical_extent, plan.format, new_mips, 1);
        Ok(Some(ResidentImage {
            texture: new_texture,
            view: new_view,
            allocation: Arc::new(GpuAllocation::default()),
            revision: old.revision.next(),
            asset: old.asset.clone(),
            resident_base_mip: new_base,
            resident_bytes,
            streamable: plan.streamable,
            history: old.history.migrated(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_array_migration(
        &mut self,
        context: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
        old: &ResidentArray,
        plan: ResolvedMipPlan,
        limits: &wgpu::Limits,
        allow_oversized: bool,
    ) -> Result<Option<ResidentArray>, WgpuRenderError> {
        let first = &old.layers[0];
        let total_mips = first.mip_level_count();
        let new_base = plan.base_mip;
        let new_mips = total_mips.saturating_sub(new_base);
        let layer_count = old.layers.len() as u32;
        if new_mips == 0
            || plan.physical_extent.width.max(plan.physical_extent.height)
                > limits.max_texture_dimension_2d
            || layer_count > limits.max_texture_array_layers
        {
            return Ok(None);
        }
        let same_format = old.texture.format() == plan.format;
        let upload_range = migration_upload_range(
            old.resident_base_mip,
            old.texture.format(),
            new_base,
            plan.format,
            total_mips,
        );
        let needed_staging = if upload_range.is_empty() {
            0
        } else {
            staging_bytes_for_levels(first, plan.format, upload_range.clone(), layer_count)?
        };
        if !allow_oversized && needed_staging > self.remaining {
            return Ok(None);
        }

        let mut decoded_layers: Vec<(u32, u32, Vec<u8>)> =
            Vec::with_capacity(upload_range.len() * old.layers.len());
        for (layer_idx, layer) in old.layers.iter().enumerate() {
            for level in upload_range.clone() {
                let bytes = layer
                    .decode_mip(level)
                    .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                decoded_layers.push((layer_idx as u32, level, bytes));
            }
        }

        let mut size = copy_extent(plan.physical_extent, plan.format);
        size.depth_or_array_layers = layer_count;
        let new_texture = context.device().create_texture(&wgpu::TextureDescriptor {
            label: Some(self.label),
            size,
            mip_level_count: new_mips,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: plan.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        #[cfg(feature = "gpu-resource-stats")]
        {
            work.created_texture_calls += 1;
        }

        for (layer_idx, level, bytes) in &decoded_layers {
            let ext = first
                .extent()
                .mip_extent(*level)
                .expect("validated mip extent");
            self.upload_mip_slice(
                &new_texture,
                &old.layers[*layer_idx as usize],
                *layer_idx,
                level - new_base,
                ImageMip { extent: ext, bytes },
                work,
                allow_oversized,
            )?;
        }
        if allow_oversized {
            self.remaining = 0;
        }

        if same_format {
            let overlap_start = new_base.max(old.resident_base_mip);
            for level in overlap_start..total_mips {
                let ext = first
                    .extent()
                    .mip_extent(level)
                    .expect("validated mip extent");
                let mut copy_size = copy_extent(ext, plan.format);
                copy_size.depth_or_array_layers = layer_count;
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &old.texture,
                        mip_level: level - old.resident_base_mip,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &new_texture,
                        mip_level: level - new_base,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    copy_size,
                );
            }
        }

        let new_view = array::array_texture_view(&new_texture);
        let resident_bytes =
            texture_mip_chain_bytes(plan.physical_extent, plan.format, new_mips, layer_count);
        Ok(Some(ResidentArray {
            texture: new_texture,
            view: new_view,
            allocation: Arc::new(GpuAllocation::default()),
            revision: old.revision.next(),
            layers: Arc::clone(&old.layers),
            resident_base_mip: new_base,
            resident_bytes,
            streamable: plan.streamable,
            history: old.history.migrated(),
        }))
    }

    /// Uploads one complete mip level into `texture` at `(layer, local_mip)`, honoring both the
    /// unified frame staging budget (`self.remaining`) and asset-source staging leases.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn upload_mip_slice(
        &mut self,
        texture: &wgpu::Texture,
        image: &ImageAsset,
        layer: u32,
        local_mip: u32,
        mip: ImageMip<'_>,
        work: &mut WgpuNativeWorkStats,
        allow_oversized: bool,
    ) -> Result<(), WgpuRenderError> {
        let format = texture.format();
        let decode = !format.is_compressed() && !image.format().is_uncompressed();
        let size = copy_extent(mip.extent, format);
        let (bw, bh) = format.block_dimensions();
        let pitch = size.width / bw * format.block_copy_size(None).expect("color format");
        let mut row = 0u32;
        let mut limit = if decode { bc::STRIP_BUDGET } else { usize::MAX };
        while row < size.height {
            if self.unavailable.load(Ordering::Acquire) {
                return Err(WgpuRenderError::DeviceUnavailable);
            }
            let budget = if allow_oversized {
                usize::MAX
            } else {
                self.remaining
            };
            let strip = if decode {
                self.strip
                    .decode(image.format(), mip, row, budget.min(limit))?
                    .ok_or(WgpuRenderError::TargetsBusy)?
            } else {
                let pitch_usize = pitch as usize;
                let max_rows = (budget / pitch_usize)
                    .min(limit / pitch_usize)
                    .min(((size.height - row) / bh) as usize);
                if max_rows == 0 {
                    return Err(WgpuRenderError::TargetsBusy);
                }
                let start = (row / bh) as usize * pitch_usize;
                bc::Strip {
                    bytes: &mip.bytes[start..start + max_rows * pitch_usize],
                    pitch,
                    rows: max_rows as u32,
                }
            };
            let _staging = match reserve_upload(self.asset_source.as_ref(), strip.bytes.len()) {
                Err(WgpuRenderError::Capacity(_)) if strip.rows > 1 => {
                    limit = (strip.rows / 2) as usize * strip.pitch as usize;
                    continue;
                }
                result => result?,
            };
            self.has_pending_queue_writes = true;
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    mip_level: local_mip,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: row,
                        z: layer,
                    },
                    ..texture.as_image_copy()
                },
                strip.bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(strip.pitch),
                    rows_per_image: Some(strip.rows),
                },
                wgpu::Extent3d {
                    height: strip.rows * bh,
                    ..size
                },
            );
            if cfg!(feature = "gpu-resource-stats") {
                work.issued_texture_write_calls += 1;
                work.record_upload(strip.bytes.len());
            }
            self.remaining = self.remaining.saturating_sub(strip.bytes.len());
            row += strip.rows * bh;
        }
        Ok(())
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
                        self.enqueue_retired(old.texture, old.view, old.resident_bytes, submission);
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
                        self.enqueue_retired(old.texture, old.view, old.resident_bytes, submission);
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
        bytes: u64,
        submission: Option<&GpuSubmission>,
    ) {
        let still_pending = submission.is_some_and(|s| s.status() == GpuWorkStatus::Pending);
        if still_pending {
            self.streaming.unretired_bytes = self.streaming.unretired_bytes.saturating_add(bytes);
            self.streaming.unretired.push(UnretiredTexture {
                texture,
                view,
                bytes,
                submission: submission.cloned(),
            });
        }
        // When `submission` is `None` or already `Complete`, dropping `(texture, view)` releases
        // them immediately and `unretired_bytes` stays 0.
    }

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
