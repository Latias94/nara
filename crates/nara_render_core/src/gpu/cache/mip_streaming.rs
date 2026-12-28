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

#[derive(Clone, Copy, Debug)]
pub(super) struct AggregatedDemand {
    pub(super) demand: ImageMipDemand,
    pub(super) desired_quarter_mips: u32,
}

impl AggregatedDemand {
    pub(super) fn from_demand(demand: ImageMipDemand) -> Self {
        Self {
            demand,
            desired_quarter_mips: demand.desired_quarter_mips(),
        }
    }

    pub(super) fn from_quarter_mips(
        hash: ImageContentHash,
        quarter_mips: u32,
        pinned: bool,
        priority: u32,
    ) -> Self {
        let demand = if pinned {
            ImageMipDemand::pinned(hash)
        } else {
            ImageMipDemand::from_quarter_mips(hash, quarter_mips, priority)
        };
        Self::from_demand(demand)
    }

    pub(super) fn merge(self, other: Self) -> Self {
        Self::from_demand(self.demand.merge(other.demand))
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
    pub(super) demands: HashMap<ImageContentHash, AggregatedDemand>,
    pub(super) array_demands: HashMap<array::ImageArrayKey, (u32, bool, u32)>,
    pub(super) pending_migrations: Vec<PendingMigration>,
    pub(super) pending_migration_bytes: u64,
    pub(super) unretired: Vec<UnretiredTexture>,
    pub(super) unretired_bytes: u64,
    pub(super) promotions: u64,
    pub(super) demotions: u64,
}

impl Default for MipStreamingState {
    fn default() -> Self {
        Self {
            config: MipStreamingConfig::default(),
            budget_bytes: RenderMemoryBudget::DEFAULT_DESKTOP_SAMPLED_IMAGE_BUDGET_BYTES,
            pressure: MemoryPressureLevel::Nominal,
            demands: HashMap::new(),
            array_demands: HashMap::new(),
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
        let aggregated = AggregatedDemand::from_demand(demand);
        self.streaming
            .demands
            .entry(demand.hash)
            .and_modify(|existing| *existing = existing.merge(aggregated))
            .or_insert(aggregated);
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
        let aggregated = AggregatedDemand::from_quarter_mips(hash, quarter_mips, pinned, priority);
        self.streaming
            .demands
            .entry(hash)
            .and_modify(|existing| *existing = existing.merge(aggregated))
            .or_insert(aggregated);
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
        let desired = if pinned { 0 } else { desired_mip };
        let prio = if pinned { u32::MAX } else { priority };
        self.streaming
            .array_demands
            .entry(key)
            .and_modify(|(existing_mip, existing_pin, existing_prio)| {
                *existing_pin |= pinned;
                *existing_mip = if *existing_pin {
                    0
                } else {
                    (*existing_mip).min(desired)
                };
                *existing_prio = (*existing_prio).max(prio);
            })
            .or_insert((desired, pinned, prio));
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
        let demands = std::mem::take(&mut self.streaming.demands);
        let array_demands = std::mem::take(&mut self.streaming.array_demands);
        let config = self.streaming.config;
        if !config.enabled || config.max_mip_transitions_per_frame == 0 {
            return Ok(0);
        }

        let features = context.device().features();
        let backend = context.adapter().get_info().backend;
        let limits = context.device().limits();
        let max_transitions = config.max_mip_transitions_per_frame as usize;
        let pressure = self.streaming.pressure;
        let budget_bytes = self.streaming.budget_bytes;

        struct TransitionCandidate {
            hash: ImageContentHash,
            target_mip: u32,
            pinned: bool,
            priority: u32,
            forced_budget: bool,
        }

        struct ArrayTransitionCandidate {
            key: array::ImageArrayKey,
            target_mip: u32,
            pinned: bool,
            priority: u32,
            forced_budget: bool,
        }

        let mut demotions: Vec<TransitionCandidate> = Vec::new();
        let mut promotions: Vec<TransitionCandidate> = Vec::new();
        let mut demoting_set: HashMap<ImageContentHash, u32> = HashMap::new();

        let mut array_demotions: Vec<ArrayTransitionCandidate> = Vec::new();
        let mut array_promotions: Vec<ArrayTransitionCandidate> = Vec::new();
        let mut array_demoting_set: HashMap<array::ImageArrayKey, u32> = HashMap::new();
        let mut array_demand_meta: HashMap<array::ImageArrayKey, (bool, u32)> = HashMap::new();

        // Collect keys deterministically so hysteresis and eviction decisions are reproducible.
        let mut image_keys: Vec<ImageContentHash> = self.images.keys().copied().collect();
        image_keys.sort_unstable_by_key(|hash| hash.as_bytes());

        let mut array_keys: Vec<array::ImageArrayKey> = self.arrays.keys().copied().collect();
        array_keys.sort_unstable_by_key(|key| key.digest);

        for &hash in &image_keys {
            let Some(entry) = self.images.get_mut(&hash) else {
                continue;
            };
            if !entry.streamable {
                continue;
            }
            let max_mip = entry.asset.mip_level_count().saturating_sub(1);
            let effective_tail_mip = entry
                .asset
                .tail_base_mip()
                .max(mip_for_max_extent(
                    entry.asset.extent(),
                    entry.asset.mip_level_count(),
                    config.tail_max_extent,
                ))
                .min(max_mip);

            if let Some(&agg) = demands.get(&hash) {
                entry.unused_frames = 0;
                entry.last_demanded_frame = frame;
                let pinned = agg.demand.pinned;
                let priority = agg.demand.priority;
                let (target_mip, target_quarter, bypass_grace) = if pinned {
                    (0, 0, false)
                } else {
                    match pressure {
                        MemoryPressureLevel::Nominal => (
                            agg.demand.desired_mip().min(effective_tail_mip),
                            agg.desired_quarter_mips
                                .min(effective_tail_mip.saturating_mul(4)),
                            false,
                        ),
                        MemoryPressureLevel::Elevated => (
                            agg.demand
                                .desired_mip()
                                .saturating_add(1)
                                .min(effective_tail_mip),
                            agg.desired_quarter_mips
                                .saturating_add(4)
                                .min(effective_tail_mip.saturating_mul(4)),
                            false,
                        ),
                        MemoryPressureLevel::Critical => (
                            effective_tail_mip,
                            effective_tail_mip.saturating_mul(4),
                            true,
                        ),
                    }
                };

                if target_mip < entry.resident_base_mip {
                    entry.coarse_demand_frames = 0;
                    promotions.push(TransitionCandidate {
                        hash,
                        target_mip,
                        pinned,
                        priority,
                        forced_budget: false,
                    });
                } else if target_mip > entry.resident_base_mip {
                    let hysteresis_threshold = entry
                        .resident_base_mip
                        .saturating_add(1)
                        .saturating_mul(4)
                        .saturating_add(u32::from(config.hysteresis_quarter_mips));
                    if bypass_grace {
                        entry.coarse_demand_frames = 0;
                        demoting_set.insert(hash, target_mip);
                        demotions.push(TransitionCandidate {
                            hash,
                            target_mip,
                            pinned,
                            priority,
                            forced_budget: false,
                        });
                    } else if target_quarter >= hysteresis_threshold {
                        entry.coarse_demand_frames = entry.coarse_demand_frames.saturating_add(1);
                        if entry.coarse_demand_frames >= config.demote_grace_frames {
                            demoting_set.insert(hash, target_mip);
                            demotions.push(TransitionCandidate {
                                hash,
                                target_mip,
                                pinned,
                                priority,
                                forced_budget: false,
                            });
                        }
                    } else {
                        // Inside hysteresis band: hold steady with zero oscillation.
                        entry.coarse_demand_frames = 0;
                    }
                } else {
                    entry.coarse_demand_frames = 0;
                }
            } else {
                entry.unused_frames = entry.unused_frames.saturating_add(1);
                if entry.resident_base_mip < effective_tail_mip
                    && (entry.unused_frames >= config.unused_evict_frames
                        || pressure == MemoryPressureLevel::Critical)
                {
                    demoting_set.insert(hash, effective_tail_mip);
                    demotions.push(TransitionCandidate {
                        hash,
                        target_mip: effective_tail_mip,
                        pinned: false,
                        priority: 0,
                        forced_budget: false,
                    });
                }
            }
        }

        // Classify D2Array transitions and track per-array unused frame aging.
        for &key in &array_keys {
            let Some(entry) = self.arrays.get_mut(&key) else {
                continue;
            };
            if !entry.streamable || entry.layers.is_empty() {
                continue;
            }
            let first = &entry.layers[0];
            let max_mip = first.mip_level_count().saturating_sub(1);
            let effective_tail_mip = entry
                .layers
                .iter()
                .filter(|layer| layer.is_streamable())
                .map(ImageAsset::tail_base_mip)
                .max()
                .unwrap_or(0)
                .max(mip_for_max_extent(
                    first.extent(),
                    first.mip_level_count(),
                    config.tail_max_extent,
                ))
                .min(max_mip);

            let mut combined: Option<(u32, bool, u32)> = array_demands.get(&key).copied();
            for layer in entry.layers.iter() {
                if let Some(agg) = demands.get(&layer.content_hash()) {
                    combined = Some(match combined {
                        None => (
                            agg.demand.desired_mip(),
                            agg.demand.pinned,
                            agg.demand.priority,
                        ),
                        Some((m, p, prio)) => {
                            let pinned = p || agg.demand.pinned;
                            (
                                if pinned {
                                    0
                                } else {
                                    m.min(agg.demand.desired_mip())
                                },
                                pinned,
                                if pinned {
                                    u32::MAX
                                } else {
                                    prio.max(agg.demand.priority)
                                },
                            )
                        }
                    });
                }
            }

            if let Some((desired_mip, pinned, priority)) = combined {
                entry.unused_frames = 0;
                entry.last_demanded_frame = frame;
                array_demand_meta.insert(key, (pinned, priority));
                let target_mip = if pinned {
                    0
                } else {
                    match pressure {
                        MemoryPressureLevel::Nominal => desired_mip.min(effective_tail_mip),
                        MemoryPressureLevel::Elevated => {
                            desired_mip.saturating_add(1).min(effective_tail_mip)
                        }
                        MemoryPressureLevel::Critical => effective_tail_mip,
                    }
                };
                if target_mip < entry.resident_base_mip {
                    array_promotions.push(ArrayTransitionCandidate {
                        key,
                        target_mip,
                        pinned,
                        priority,
                        forced_budget: false,
                    });
                } else if target_mip > entry.resident_base_mip {
                    array_demoting_set.insert(key, target_mip);
                    array_demotions.push(ArrayTransitionCandidate {
                        key,
                        target_mip,
                        pinned,
                        priority,
                        forced_budget: false,
                    });
                }
            } else {
                entry.unused_frames = entry.unused_frames.saturating_add(1);
                if entry.resident_base_mip < effective_tail_mip
                    && (entry.unused_frames >= config.unused_evict_frames
                        || pressure == MemoryPressureLevel::Critical)
                {
                    array_demoting_set.insert(key, effective_tail_mip);
                    array_demotions.push(ArrayTransitionCandidate {
                        key,
                        target_mip: effective_tail_mip,
                        pinned: false,
                        priority: 0,
                        forced_budget: false,
                    });
                }
            }
        }

        // Compute projected active bytes after natural image + array demotions; if still above
        // the sampled image budget, forcefully schedule graceful demotions of lowest-priority
        // unpinned textures and arrays toward their tail without producing blank white fallbacks.
        let mut projected_active = self.active_bytes();
        for cand in &demotions {
            if let Some(entry) = self.images.get(&cand.hash) {
                let plan = resolve_mip_plan(&entry.asset, features, cand.target_mip, true);
                let new_mips = entry.asset.mip_level_count().saturating_sub(plan.base_mip);
                let new_bytes =
                    texture_mip_chain_bytes(plan.physical_extent, plan.format, new_mips, 1);
                projected_active = projected_active
                    .saturating_sub(entry.resident_bytes)
                    .saturating_add(new_bytes);
            }
        }
        for cand in &array_demotions {
            if let Some(entry) = self.arrays.get(&cand.key)
                && let Some(first) = entry.layers.first()
            {
                let physical_layers = entry.texture.depth_or_array_layers();
                if let Some(plan) = resolve_array_mip_plan(
                    first,
                    features,
                    backend,
                    physical_layers,
                    cand.target_mip,
                    true,
                ) {
                    let new_mips = first.mip_level_count().saturating_sub(plan.base_mip);
                    let new_bytes = texture_mip_chain_bytes(
                        plan.physical_extent,
                        plan.format,
                        new_mips,
                        physical_layers,
                    );
                    projected_active = projected_active
                        .saturating_sub(entry.resident_bytes)
                        .saturating_add(new_bytes);
                }
            }
        }

        if projected_active > budget_bytes {
            #[derive(Clone, Copy)]
            enum VictimTarget {
                Image(ImageContentHash),
                Array(array::ImageArrayKey),
            }
            impl VictimTarget {
                fn sort_key(self) -> (bool, [u8; 32]) {
                    match self {
                        Self::Image(hash) => (false, hash.as_bytes()),
                        Self::Array(key) => (true, key.digest),
                    }
                }
            }
            struct BudgetVictim {
                pinned: bool,
                priority: u32,
                last_demanded_frame: u64,
                max_savings: u64,
                target: VictimTarget,
                already_at: u32,
                already_at_bytes: u64,
                tail_mip: u32,
            }
            let mut budget_victims: Vec<BudgetVictim> = Vec::new();
            for &hash in &image_keys {
                let Some(entry) = self.images.get(&hash) else {
                    continue;
                };
                if !entry.streamable {
                    continue;
                }
                let max_mip = entry.asset.mip_level_count().saturating_sub(1);
                let effective_tail_mip = entry
                    .asset
                    .tail_base_mip()
                    .max(mip_for_max_extent(
                        entry.asset.extent(),
                        entry.asset.mip_level_count(),
                        config.tail_max_extent,
                    ))
                    .min(max_mip);
                let already_at = demoting_set
                    .get(&hash)
                    .copied()
                    .unwrap_or(entry.resident_base_mip);
                if already_at >= effective_tail_mip {
                    continue;
                }
                let pinned = demands.get(&hash).is_some_and(|agg| agg.demand.pinned);
                if pinned {
                    continue;
                }
                let priority = demands.get(&hash).map_or(0, |agg| agg.demand.priority);
                let already_at_bytes = if already_at == entry.resident_base_mip {
                    entry.resident_bytes
                } else {
                    let cur_plan = resolve_mip_plan(&entry.asset, features, already_at, true);
                    let cur_mips = entry
                        .asset
                        .mip_level_count()
                        .saturating_sub(cur_plan.base_mip);
                    texture_mip_chain_bytes(cur_plan.physical_extent, cur_plan.format, cur_mips, 1)
                };
                let tail_plan = resolve_mip_plan(&entry.asset, features, effective_tail_mip, true);
                let tail_mips = entry
                    .asset
                    .mip_level_count()
                    .saturating_sub(tail_plan.base_mip);
                let tail_bytes = texture_mip_chain_bytes(
                    tail_plan.physical_extent,
                    tail_plan.format,
                    tail_mips,
                    1,
                );
                let savings = already_at_bytes.saturating_sub(tail_bytes);
                if savings == 0 {
                    continue;
                }
                budget_victims.push(BudgetVictim {
                    pinned,
                    priority,
                    last_demanded_frame: entry.last_demanded_frame,
                    max_savings: savings,
                    target: VictimTarget::Image(hash),
                    already_at,
                    already_at_bytes,
                    tail_mip: effective_tail_mip,
                });
            }
            for &key in &array_keys {
                let Some(entry) = self.arrays.get(&key) else {
                    continue;
                };
                if !entry.streamable || entry.layers.is_empty() {
                    continue;
                }
                let first = &entry.layers[0];
                let physical_layers = entry.texture.depth_or_array_layers();
                let max_mip = first.mip_level_count().saturating_sub(1);
                let effective_tail_mip = entry
                    .layers
                    .iter()
                    .filter(|layer| layer.is_streamable())
                    .map(ImageAsset::tail_base_mip)
                    .max()
                    .unwrap_or(0)
                    .max(mip_for_max_extent(
                        first.extent(),
                        first.mip_level_count(),
                        config.tail_max_extent,
                    ))
                    .min(max_mip);
                let already_at = array_demoting_set
                    .get(&key)
                    .copied()
                    .unwrap_or(entry.resident_base_mip);
                if already_at >= effective_tail_mip {
                    continue;
                }
                let (pinned, priority) = array_demand_meta.get(&key).copied().unwrap_or((false, 0));
                if pinned {
                    continue;
                }
                let already_at_bytes = if already_at == entry.resident_base_mip {
                    entry.resident_bytes
                } else if let Some(cur_plan) = resolve_array_mip_plan(
                    first,
                    features,
                    backend,
                    physical_layers,
                    already_at,
                    true,
                ) {
                    let cur_mips = first.mip_level_count().saturating_sub(cur_plan.base_mip);
                    texture_mip_chain_bytes(
                        cur_plan.physical_extent,
                        cur_plan.format,
                        cur_mips,
                        physical_layers,
                    )
                } else {
                    entry.resident_bytes
                };
                let Some(tail_plan) = resolve_array_mip_plan(
                    first,
                    features,
                    backend,
                    physical_layers,
                    effective_tail_mip,
                    true,
                ) else {
                    continue;
                };
                let tail_mips = first.mip_level_count().saturating_sub(tail_plan.base_mip);
                let tail_bytes = texture_mip_chain_bytes(
                    tail_plan.physical_extent,
                    tail_plan.format,
                    tail_mips,
                    physical_layers,
                );
                let savings = already_at_bytes.saturating_sub(tail_bytes);
                if savings == 0 {
                    continue;
                }
                budget_victims.push(BudgetVictim {
                    pinned,
                    priority,
                    last_demanded_frame: entry.last_demanded_frame,
                    max_savings: savings,
                    target: VictimTarget::Array(key),
                    already_at,
                    already_at_bytes,
                    tail_mip: tail_plan.base_mip,
                });
            }
            budget_victims.sort_unstable_by_key(|v| {
                (
                    v.pinned,
                    v.priority,
                    v.last_demanded_frame,
                    Reverse(v.max_savings),
                    v.target.sort_key(),
                )
            });
            for victim in budget_victims {
                let BudgetVictim {
                    priority,
                    target,
                    already_at,
                    already_at_bytes,
                    tail_mip,
                    ..
                } = victim;
                if projected_active <= budget_bytes {
                    break;
                }
                let excess = projected_active.saturating_sub(budget_bytes);
                match target {
                    VictimTarget::Image(hash) => {
                        let Some(entry) = self.images.get(&hash) else {
                            continue;
                        };
                        // Choose the finest mip level `> already_at` and `<= tail_mip` whose
                        // incremental savings relative to `already_at_bytes` clear `excess`.
                        let mut chosen_mip = tail_mip;
                        let mut chosen_savings = 0u64;
                        for cand_mip in (already_at + 1)..=tail_mip {
                            let cand_plan =
                                resolve_mip_plan(&entry.asset, features, cand_mip, true);
                            if cand_plan.base_mip <= already_at {
                                continue;
                            }
                            let cand_mips = entry
                                .asset
                                .mip_level_count()
                                .saturating_sub(cand_plan.base_mip);
                            let cand_bytes = texture_mip_chain_bytes(
                                cand_plan.physical_extent,
                                cand_plan.format,
                                cand_mips,
                                1,
                            );
                            let cand_savings = already_at_bytes.saturating_sub(cand_bytes);
                            chosen_mip = cand_plan.base_mip;
                            chosen_savings = cand_savings;
                            if cand_savings >= excess {
                                break;
                            }
                        }
                        if chosen_savings == 0 {
                            continue;
                        }
                        if let Some(existing) = demotions.iter_mut().find(|c| c.hash == hash) {
                            existing.target_mip = existing.target_mip.max(chosen_mip);
                            existing.forced_budget = true;
                        } else {
                            demotions.push(TransitionCandidate {
                                hash,
                                target_mip: chosen_mip,
                                pinned: false,
                                priority,
                                forced_budget: true,
                            });
                        }
                        demoting_set.insert(hash, chosen_mip);
                        promotions.retain(|p| p.hash != hash);
                        projected_active = projected_active.saturating_sub(chosen_savings);
                    }
                    VictimTarget::Array(key) => {
                        let Some(entry) = self.arrays.get(&key) else {
                            continue;
                        };
                        let Some(first) = entry.layers.first() else {
                            continue;
                        };
                        let physical_layers = entry.texture.depth_or_array_layers();
                        let mut chosen_mip = tail_mip;
                        let mut chosen_savings = 0u64;
                        for cand_mip in (already_at + 1)..=tail_mip {
                            let Some(cand_plan) = resolve_array_mip_plan(
                                first,
                                features,
                                backend,
                                physical_layers,
                                cand_mip,
                                true,
                            ) else {
                                continue;
                            };
                            if cand_plan.base_mip <= already_at {
                                continue;
                            }
                            let cand_mips =
                                first.mip_level_count().saturating_sub(cand_plan.base_mip);
                            let cand_bytes = texture_mip_chain_bytes(
                                cand_plan.physical_extent,
                                cand_plan.format,
                                cand_mips,
                                physical_layers,
                            );
                            let cand_savings = already_at_bytes.saturating_sub(cand_bytes);
                            chosen_mip = cand_plan.base_mip;
                            chosen_savings = cand_savings;
                            if cand_savings >= excess {
                                break;
                            }
                        }
                        if chosen_savings == 0 {
                            continue;
                        }
                        if let Some(existing) = array_demotions.iter_mut().find(|c| c.key == key) {
                            existing.target_mip = existing.target_mip.max(chosen_mip);
                            existing.forced_budget = true;
                        } else {
                            array_demotions.push(ArrayTransitionCandidate {
                                key,
                                target_mip: chosen_mip,
                                pinned: false,
                                priority,
                                forced_budget: true,
                            });
                        }
                        array_demoting_set.insert(key, chosen_mip);
                        array_promotions.retain(|p| p.key != key);
                        projected_active = projected_active.saturating_sub(chosen_savings);
                    }
                }
            }
        }

        // Order demotions (forced-budget first, then largest byte savings) and promotions
        // (pinned first, then highest priority, then deterministic hash).
        demotions.sort_unstable_by_key(|cand| {
            let bytes = self
                .images
                .get(&cand.hash)
                .map_or(0, |entry| entry.resident_bytes);
            (
                Reverse(cand.forced_budget),
                cand.priority,
                Reverse(bytes),
                cand.hash.as_bytes(),
            )
        });
        array_demotions.sort_unstable_by_key(|cand| {
            let bytes = self
                .arrays
                .get(&cand.key)
                .map_or(0, |entry| entry.resident_bytes);
            (
                Reverse(cand.forced_budget),
                cand.priority,
                Reverse(bytes),
                cand.key.digest,
            )
        });
        promotions.sort_unstable_by_key(|cand| {
            (
                Reverse(cand.pinned),
                Reverse(cand.priority),
                cand.hash.as_bytes(),
            )
        });
        array_promotions.sort_unstable_by_key(|cand| {
            (
                Reverse(cand.pinned),
                Reverse(cand.priority),
                cand.key.digest,
            )
        });

        let mut staged_count = 0usize;
        let mut staged_bytes = 0u64;
        let mut committed_active_estimate = self.active_bytes();

        // 1a. Stage single-image demotions first so shrinking residency frees budget for promotions.
        for cand in demotions {
            if staged_count >= max_transitions {
                break;
            }
            let Some(old_entry) = self.images.get(&cand.hash).cloned() else {
                continue;
            };
            let plan = resolve_mip_plan(&old_entry.asset, features, cand.target_mip, true);
            if plan.base_mip <= old_entry.resident_base_mip
                && plan.format == old_entry.texture.format()
            {
                continue;
            }
            let new_mips = old_entry
                .asset
                .mip_level_count()
                .saturating_sub(plan.base_mip);
            let new_bytes = texture_mip_chain_bytes(plan.physical_extent, plan.format, new_mips, 1);
            if staged_count > 0
                && !cand.forced_budget
                && staged_bytes.saturating_add(new_bytes) > config.migration_headroom_bytes
            {
                continue;
            }
            match self.stage_single_image_migration(
                context, encoder, work, &old_entry, plan, &limits, false,
            ) {
                Ok(Some(new_entry)) => {
                    committed_active_estimate = committed_active_estimate
                        .saturating_sub(old_entry.resident_bytes)
                        .saturating_add(new_entry.resident_bytes);
                    staged_bytes = staged_bytes.saturating_add(new_entry.resident_bytes);
                    self.streaming
                        .pending_migrations
                        .push(PendingMigration::Image {
                            hash: cand.hash,
                            new_entry,
                            is_promotion: false,
                        });
                    staged_count += 1;
                }
                Ok(None) => {}
                Err(error) if !is_fatal_migration_error(&error) => {}
                Err(error) => return Err(error),
            }
        }

        // 1b. Stage D2Array demotions before promotions so freed array VRAM is immediately reusable.
        for cand in array_demotions {
            if staged_count >= max_transitions {
                break;
            }
            let Some(old_entry) = self.arrays.get(&cand.key).cloned() else {
                continue;
            };
            let Some(first) = old_entry.layers.first() else {
                continue;
            };
            let physical_layers = old_entry.texture.depth_or_array_layers();
            let Some(plan) = resolve_array_mip_plan(
                first,
                features,
                backend,
                physical_layers,
                cand.target_mip,
                true,
            ) else {
                continue;
            };
            if plan.base_mip <= old_entry.resident_base_mip
                && plan.format == old_entry.texture.format()
            {
                continue;
            }
            let new_mips = first.mip_level_count().saturating_sub(plan.base_mip);
            let new_bytes = texture_mip_chain_bytes(
                plan.physical_extent,
                plan.format,
                new_mips,
                physical_layers,
            );
            if staged_count > 0
                && !cand.forced_budget
                && staged_bytes.saturating_add(new_bytes) > config.migration_headroom_bytes
            {
                continue;
            }
            match self
                .stage_array_migration(context, encoder, work, &old_entry, plan, &limits, false)
            {
                Ok(Some(new_entry)) => {
                    committed_active_estimate = committed_active_estimate
                        .saturating_sub(old_entry.resident_bytes)
                        .saturating_add(new_entry.resident_bytes);
                    staged_bytes = staged_bytes.saturating_add(new_entry.resident_bytes);
                    self.streaming
                        .pending_migrations
                        .push(PendingMigration::Array {
                            key: cand.key,
                            new_entry,
                            is_promotion: false,
                        });
                    staged_count += 1;
                }
                Ok(None) => {}
                Err(error) if !is_fatal_migration_error(&error) => {}
                Err(error) => return Err(error),
            }
        }

        // 2. Stage single-image promotions (pinned first, progressive multi-frame staging steps,
        // and one-per-frame oversized single-level promotion when a single mip exceeds the cap).
        for cand in promotions {
            if staged_count >= max_transitions {
                break;
            }
            let Some(old_entry) = self.images.get(&cand.hash).cloned() else {
                continue;
            };
            let total_mips = old_entry.asset.mip_level_count();
            let mut chosen_plan = None;
            let start_mip = cand.target_mip;
            for try_mip in start_mip..old_entry.resident_base_mip {
                let plan = resolve_mip_plan(&old_entry.asset, features, try_mip, true);
                if plan.base_mip >= old_entry.resident_base_mip
                    && plan.format == old_entry.texture.format()
                {
                    break;
                }
                let new_mips = total_mips.saturating_sub(plan.base_mip);
                let new_bytes =
                    texture_mip_chain_bytes(plan.physical_extent, plan.format, new_mips, 1);
                let delta = new_bytes.saturating_sub(old_entry.resident_bytes);
                if !cand.pinned && committed_active_estimate.saturating_add(delta) > budget_bytes {
                    continue;
                }
                let upload_range = migration_upload_range(
                    old_entry.resident_base_mip,
                    old_entry.texture.format(),
                    plan.base_mip,
                    plan.format,
                    total_mips,
                );
                let needed_staging = if upload_range.is_empty() {
                    0
                } else {
                    match staging_bytes_for_levels(&old_entry.asset, plan.format, upload_range, 1) {
                        Ok(bytes) => bytes,
                        Err(error) if !is_fatal_migration_error(&error) => continue,
                        Err(error) => return Err(error),
                    }
                };
                if needed_staging <= self.remaining {
                    chosen_plan = Some((plan, new_bytes, false));
                    break;
                }
                let is_single_finest_step = try_mip + 1 == old_entry.resident_base_mip;
                let allow_oversized_single = is_single_finest_step
                    && needed_staging > self.staging_bytes_per_frame
                    && staged_count == 0
                    && self.remaining == self.staging_bytes_per_frame;
                let allow_oversized_pinned = cand.pinned
                    && plan.base_mip == 0
                    && needed_staging > self.staging_bytes_per_frame
                    && self.remaining == self.staging_bytes_per_frame;
                if allow_oversized_single || allow_oversized_pinned {
                    chosen_plan = Some((plan, new_bytes, true));
                    break;
                }
            }
            let Some((plan, new_bytes, allow_oversized)) = chosen_plan else {
                continue;
            };
            if staged_count > 0
                && !cand.pinned
                && staged_bytes.saturating_add(new_bytes) > config.migration_headroom_bytes
            {
                continue;
            }
            match self.stage_single_image_migration(
                context,
                encoder,
                work,
                &old_entry,
                plan,
                &limits,
                allow_oversized,
            ) {
                Ok(Some(new_entry)) => {
                    committed_active_estimate = committed_active_estimate
                        .saturating_sub(old_entry.resident_bytes)
                        .saturating_add(new_entry.resident_bytes);
                    staged_bytes = staged_bytes.saturating_add(new_entry.resident_bytes);
                    self.streaming
                        .pending_migrations
                        .push(PendingMigration::Image {
                            hash: cand.hash,
                            new_entry,
                            is_promotion: true,
                        });
                    staged_count += 1;
                }
                Ok(None) => {}
                Err(error) if !is_fatal_migration_error(&error) => {}
                Err(error) => return Err(error),
            }
        }

        // 3. Stage coherent D2Array promotions with progressive staging stepping and oversized
        // single-level fallback so 4-layer 1024^2 arrays never starve under 16/8 MiB staging caps.
        for cand in array_promotions {
            if staged_count >= max_transitions {
                break;
            }
            let Some(old_entry) = self.arrays.get(&cand.key).cloned() else {
                continue;
            };
            let Some(first) = old_entry.layers.first() else {
                continue;
            };
            let total_mips = first.mip_level_count();
            let physical_layers = old_entry.texture.depth_or_array_layers();
            let mut chosen_plan = None;
            for try_mip in cand.target_mip..old_entry.resident_base_mip {
                let Some(plan) = resolve_array_mip_plan(
                    first,
                    features,
                    backend,
                    physical_layers,
                    try_mip,
                    true,
                ) else {
                    continue;
                };
                if plan.base_mip >= old_entry.resident_base_mip
                    && plan.format == old_entry.texture.format()
                {
                    break;
                }
                let new_mips = total_mips.saturating_sub(plan.base_mip);
                let new_bytes = texture_mip_chain_bytes(
                    plan.physical_extent,
                    plan.format,
                    new_mips,
                    physical_layers,
                );
                let delta = new_bytes.saturating_sub(old_entry.resident_bytes);
                if !cand.pinned && committed_active_estimate.saturating_add(delta) > budget_bytes {
                    continue;
                }
                let upload_range = migration_upload_range(
                    old_entry.resident_base_mip,
                    old_entry.texture.format(),
                    plan.base_mip,
                    plan.format,
                    total_mips,
                );
                let needed_staging = if upload_range.is_empty() {
                    0
                } else {
                    match staging_bytes_for_levels(
                        first,
                        plan.format,
                        upload_range,
                        physical_layers,
                    ) {
                        Ok(bytes) => bytes,
                        Err(error) if !is_fatal_migration_error(&error) => continue,
                        Err(error) => return Err(error),
                    }
                };
                if needed_staging <= self.remaining {
                    chosen_plan = Some((plan, new_bytes, false));
                    break;
                }
                let is_single_finest_step = try_mip + 1 == old_entry.resident_base_mip;
                let allow_oversized_single = is_single_finest_step
                    && needed_staging > self.staging_bytes_per_frame
                    && staged_count == 0
                    && self.remaining == self.staging_bytes_per_frame;
                let allow_oversized_pinned = cand.pinned
                    && plan.base_mip == 0
                    && needed_staging > self.staging_bytes_per_frame
                    && self.remaining == self.staging_bytes_per_frame;
                if allow_oversized_single || allow_oversized_pinned {
                    chosen_plan = Some((plan, new_bytes, true));
                    break;
                }
            }
            let Some((plan, new_bytes, allow_oversized)) = chosen_plan else {
                continue;
            };
            if staged_count > 0
                && !cand.pinned
                && staged_bytes.saturating_add(new_bytes) > config.migration_headroom_bytes
            {
                continue;
            }
            match self.stage_array_migration(
                context,
                encoder,
                work,
                &old_entry,
                plan,
                &limits,
                allow_oversized,
            ) {
                Ok(Some(new_entry)) => {
                    committed_active_estimate = committed_active_estimate
                        .saturating_sub(old_entry.resident_bytes)
                        .saturating_add(new_entry.resident_bytes);
                    staged_bytes = staged_bytes.saturating_add(new_entry.resident_bytes);
                    self.streaming
                        .pending_migrations
                        .push(PendingMigration::Array {
                            key: cand.key,
                            new_entry,
                            is_promotion: true,
                        });
                    staged_count += 1;
                }
                Ok(None) => {}
                Err(error) if !is_fatal_migration_error(&error) => {}
                Err(error) => return Err(error),
            }
        }

        self.streaming.pending_migration_bytes = self
            .streaming
            .pending_migrations
            .iter()
            .map(PendingMigration::bytes)
            .sum();
        Ok(staged_count)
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
            coarse_demand_frames: 0,
            unused_frames: 0,
            last_demanded_frame: old.last_demanded_frame,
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
            unused_frames: 0,
            last_demanded_frame: old.last_demanded_frame,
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
        let pending = std::mem::take(&mut self.streaming.pending_migrations);
        self.streaming.pending_migration_bytes = 0;
        let mut committed = 0usize;
        for migration in pending {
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
        committed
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
