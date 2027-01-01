use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nara_asset::{
    AssetLoadError, GpuStagingLease, RuntimeAssetSource,
    image::{
        AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent,
        ImageFormat, ImageMip, MipmapFilterMode, SamplerDescriptor,
    },
};
use nara_render_settings::{ImageMipDemand, PhysicalImageRevision};

use super::{
    GpuAllocation, GpuAllocationId, GpuContext, GpuEpoch, GpuSubmission, GpuWorkStatus,
    RenderPassContext, WgpuNativeWorkStats, WgpuRenderError,
};

mod admission;
pub(super) use admission::AttachmentBudget;
mod array;
pub use array::{gl_safe_d2_array_layers, is_gl_cube_ambiguous_d2_array};
mod bc;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/cache_image.rs"]
mod image_tests;
mod mesh;
pub use mesh::{GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload};
mod mip_streaming;

use mip_streaming::{MipStreamingState, ResolvedMipPlan, resolve_array_mip_plan, resolve_mip_plan};

const DEFAULT_STAGING_BYTES_PER_FRAME: usize = 16 * 1024 * 1024;

mod binding;
mod pipeline;
pub use binding::{BindingCache, SamplerCache};
use binding::{copy_extent, image_format, upload_format};
use pipeline::CacheEntries;
pub use pipeline::RenderPipelineCache;

#[derive(Clone)]
pub(super) struct ResidentImage {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) allocation: Arc<GpuAllocation>,
    pub(super) revision: PhysicalImageRevision,
    pub(super) asset: ImageAsset,
    pub(super) resident_base_mip: u32,
    reservation: admission::ImageReservation,
    pub(super) streamable: bool,
    history: mip_streaming::ResidencyHistory,
}

#[derive(Clone)]
pub(super) struct ResidentArray {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) allocation: Arc<GpuAllocation>,
    pub(super) revision: PhysicalImageRevision,
    pub(super) layers: Arc<[ImageAsset]>,
    pub(super) resident_base_mip: u32,
    reservation: admission::ImageReservation,
    pub(super) streamable: bool,
    history: mip_streaming::ResidencyHistory,
}

/// Device-local residency for immutable sampled images and image arrays, with transactional
/// mip-streaming promotions/demotions for streamable `NIMG v1` images.
///
/// The content digest includes the extent, format, color space, and pixels (or stable streamable
/// identity). Returned views retain their textures even after eviction. Treat backing textures as
/// read-only and invalidate cached bind groups whenever `(GpuAllocationId, PhysicalImageRevision)`
/// changes.
pub struct GpuImageCache {
    backend: wgpu::Backend,
    instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    epoch: GpuEpoch,
    unavailable: Arc<AtomicBool>,
    label: &'static str,
    images: CacheEntries<ImageContentHash, ResidentImage>,
    arrays: CacheEntries<array::ImageArrayKey, ResidentArray>,
    white: Option<(wgpu::TextureView, admission::ImageReservation)>,
    pending: HashMap<UploadKey, StagedImage>,
    sampled: super::GpuByteBudget,
    pub(super) attachments: Option<AttachmentBudget>,
    strip: bc::StripDecoder,
    asset_source: Option<RuntimeAssetSource>,
    staging_bytes_per_frame: usize,
    staging_frame: Option<u64>,
    pub(super) has_pending_queue_writes: bool,
    pub(super) staging_budget_deferred: bool,
    remaining: usize,
    streaming: MipStreamingState,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum UploadKey {
    Image(ImageContentHash),
    Array(array::ImageArrayKey),
}

impl UploadKey {
    fn order(self) -> (bool, [u8; 32]) {
        match self {
            Self::Image(hash) => (false, hash.as_bytes()),
            Self::Array(key) => (true, key.digest),
        }
    }
}

struct StagedImage {
    layers: Arc<[ImageAsset]>,
    texture: wgpu::Texture,
    base_mip: u32,
    reservation: admission::ImageReservation,
    cost: admission::ImageUploadCost,
    upload_end: u32,
    streamable: bool,
    /// Decoded prefix mip bytes keyed by `(layer_index, asset_level)` when `base_mip < tail_base_mip`.
    decoded_prefix: HashMap<(u32, u32), Vec<u8>>,
    progress: StripProgress,
    used_at: u64,
}

#[derive(Default)]
struct StripProgress {
    layer: u32,
    level: u32,
    row: u32,
}

impl GpuImageCache {
    /// `capacity` limits image and array views independently. Zero disables their retention.
    /// The lazily uploaded white fallback has its own slot.
    pub fn new(context: &GpuContext, label: &'static str, capacity: usize) -> Self {
        Self {
            backend: context.adapter().get_info().backend,
            instance: context.instance().clone(),
            device: context.device().clone(),
            queue: context.queue().clone(),
            epoch: context.epoch(),
            unavailable: Arc::clone(context.unavailable_signal()),
            label,
            images: CacheEntries::new(capacity),
            arrays: CacheEntries::new(capacity),
            white: None,
            pending: HashMap::new(),
            sampled: super::GpuByteBudget::new(
                nara_render_settings::RenderMemoryBudget::for_target()
                    .resolved_sampled_image_budget_bytes(),
            ),
            attachments: None,
            strip: bc::StripDecoder::default(),
            asset_source: None,
            staging_bytes_per_frame: DEFAULT_STAGING_BYTES_PER_FRAME,
            staging_frame: None,
            has_pending_queue_writes: false,
            staging_budget_deferred: false,
            remaining: 0,
            streaming: MipStreamingState::default(),
        }
    }

    /// Protect current-frame images and arrays independently up to the given ceiling.
    pub fn with_dynamic_ceiling(mut self, ceiling: usize) -> Self {
        self.images.enable_growth(ceiling);
        self.arrays.enable_growth(ceiling);
        self
    }

    /// Limits upload staging bytes across all requests in one frame. The budget must accommodate
    /// at least one aligned row of each image.
    pub fn with_staging_bytes_per_frame(mut self, bytes: usize) -> Self {
        self.set_staging_budget(Some(bytes));
        self
    }

    pub(super) fn set_staging_budget(&mut self, bytes: Option<usize>) {
        self.staging_bytes_per_frame = bytes.unwrap_or(DEFAULT_STAGING_BYTES_PER_FRAME);
        self.remaining = self.remaining.min(self.staging_bytes_per_frame);
        self.pending
            .retain(|_, staged| staged.cost.minimum_staging_bytes <= self.staging_bytes_per_frame);
        self.streaming
            .partial
            .retain(|_, staged| staged.cost.minimum_staging_bytes <= self.staging_bytes_per_frame);
    }

    /// Charges each queue write's source bytes, including strip padding, to the source's
    /// staging budget. The reservation is released when the queue write returns.
    pub fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.asset_source = source.cloned();
    }

    /// Checks instance and device identity before returning device-local views.
    pub fn check_device(&self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        if self.epoch != context.epoch() || self.instance != *context.instance() {
            return Err(different_device());
        }
        context.callbacks().check_live()?;
        require_device(&self.device, context.device())
    }

    /// Releases cached asset and fallback views. The cache stays bound to its original device.
    pub fn clear(&mut self) {
        self.images.clear();
        self.arrays.clear();
        self.white = None;
        self.pending.clear();
        self.staging_budget_deferred = false;
        self.strip = bc::StripDecoder::default();
        self.streaming.blocking_image = None;
        self.streaming.pending_migrations.clear();
        self.streaming.partial.clear();
        self.streaming.pending_migration_bytes = 0;
        self.streaming.demands.clear();
        self.streaming.array_demands.clear();
        self.streaming.unretired.clear();
        self.streaming.unretired_bytes = 0;
    }

    fn upload_image(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        hash: ImageContentHash,
        layers: &[ImageAsset],
        frame: u64,
        force_full_res: bool,
    ) -> Result<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision), WgpuRenderError> {
        let entry = self.upload_entry(
            context,
            work,
            UploadKey::Image(hash),
            layers,
            frame,
            force_full_res,
        )?;
        match entry {
            PublishedEntry::Image(entry) => Ok((entry.view, entry.allocation.id(), entry.revision)),
            PublishedEntry::Array(_) => unreachable!("image upload returned array entry"),
        }
    }

    fn upload_entry(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        key: UploadKey,
        layers: &[ImageAsset],
        frame: u64,
        force_full_res: bool,
    ) -> Result<PublishedEntry, WgpuRenderError> {
        // Check before consuming staging bytes or removing a completed, unpublished upload.
        let capacity = match key {
            UploadKey::Image(_) => self.images.check_admission(frame)?,
            UploadKey::Array(_) => self.arrays.check_admission(frame)?,
        };
        let first = &layers[0];
        let any_streamable = layers.iter().any(ImageAsset::is_streamable);
        let requested_base = if force_full_res || !self.streaming.config.enabled || !any_streamable
        {
            0
        } else {
            layers
                .iter()
                .filter(|layer| layer.is_streamable())
                .map(ImageAsset::tail_base_mip)
                .max()
                .unwrap_or(0)
        };
        let plan = match key {
            UploadKey::Image(_) => resolve_mip_plan(
                first,
                context.device().features(),
                requested_base,
                any_streamable,
            ),
            UploadKey::Array(_) => resolve_array_mip_plan(
                first,
                context.device().features(),
                self.backend,
                layers.len() as u32,
                requested_base,
                any_streamable,
            )
            .ok_or(WgpuRenderError::InvalidTarget(
                "wgpu's OpenGL backend cannot sample single-layer or cube-compatible 2D arrays",
            ))?,
        };
        self.start_upload_frame(frame);
        let mut staged = if let Some(staged) = self
            .pending
            .remove(&key)
            .filter(|s| !force_full_res || s.base_mip == 0)
        {
            self.check_staging(staged.cost)?;
            staged
        } else {
            self.make_pending_space(key, frame, capacity.max(1))?;
            self.allocate_upload(
                work,
                Arc::from(layers),
                &plan,
                first.mip_level_count(),
                false,
            )?
        };
        staged.used_at = frame;
        if !self.advance_strips(&mut staged, work)? {
            self.pending.insert(key, staged);
            self.staging_budget_deferred = true;
            return Err(WgpuRenderError::TargetsBusy);
        }
        self.check_upload_epoch(context)?;
        self.publish_entry(key, frame, staged)
    }

    fn allocate_upload(
        &mut self,
        work: &mut WgpuNativeWorkStats,
        layers: Arc<[ImageAsset]>,
        plan: &ResolvedMipPlan,
        upload_end: u32,
        shrinking_copy: bool,
    ) -> Result<StagedImage, WgpuRenderError> {
        let first = &layers[0];
        let count = layers.len() as u32;
        let cost = plan.upload_cost(first, count, upload_end)?;
        self.check_staging(cost)?;
        let reservation = self.reserve_image(cost, shrinking_copy)?;
        if self.remaining < cost.minimum_staging_bytes {
            self.staging_budget_deferred = true;
            return Err(WgpuRenderError::TargetsBusy);
        }
        let mut decoded_prefix = HashMap::new();
        for (index, layer) in layers.iter().enumerate() {
            for level in plan.base_mip..layer.tail_base_mip().min(upload_end) {
                let bytes = layer
                    .decode_mip(level)
                    .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                decoded_prefix.insert((index as u32, level), bytes);
            }
        }
        let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        if plan.streamable || first.mip_level_count() > 1 {
            usage |= wgpu::TextureUsages::COPY_SRC;
        }
        let texture = self.create_image_texture(
            work,
            plan.physical_extent,
            plan.format,
            first.mip_level_count() - plan.base_mip,
            count,
            usage,
        )?;
        Ok(StagedImage {
            layers,
            texture,
            reservation,
            cost,
            upload_end,
            base_mip: plan.base_mip,
            streamable: plan.streamable,
            decoded_prefix,
            progress: StripProgress::default(),
            used_at: self.staging_frame.unwrap_or_default(),
        })
    }

    fn make_pending_space(
        &mut self,
        key: UploadKey,
        frame: u64,
        capacity: usize,
    ) -> Result<(), WgpuRenderError> {
        if self.pending.len() >= capacity {
            let same_kind = self
                .pending
                .iter()
                .filter(|(k, _)| k.order().0 == key.order().0);
            if same_kind.clone().count() >= capacity {
                let (&oldest, _) = same_kind
                    .filter(|(_, s)| s.used_at < frame)
                    .min_by_key(|(k, s)| (s.used_at, k.order()))
                    .ok_or(WgpuRenderError::TargetsBusy)?;
                self.pending.remove(&oldest);
            }
        }
        Ok(())
    }

    fn publish_entry(
        &mut self,
        key: UploadKey,
        frame: u64,
        staged: StagedImage,
    ) -> Result<PublishedEntry, WgpuRenderError> {
        let StagedImage {
            texture,
            layers,
            base_mip,
            streamable,
            reservation,
            ..
        } = staged;
        match key {
            UploadKey::Image(hash) => self
                .images
                .get_or_try_create(hash, frame, || {
                    let view = texture.create_view(&Default::default());
                    Ok(ResidentImage {
                        texture,
                        view,
                        allocation: Arc::new(GpuAllocation::default()),
                        revision: PhysicalImageRevision::ZERO,
                        asset: layers[0].clone(),
                        resident_base_mip: base_mip,
                        reservation,
                        streamable,
                        history: mip_streaming::ResidencyHistory::new(frame),
                    })
                })
                .map(PublishedEntry::Image),
            UploadKey::Array(array_key) => self
                .arrays
                .get_or_try_create(array_key, frame, || {
                    let view = array::array_texture_view(&texture);
                    Ok(ResidentArray {
                        texture,
                        view,
                        allocation: Arc::new(GpuAllocation::default()),
                        revision: PhysicalImageRevision::ZERO,
                        layers,
                        resident_base_mip: base_mip,
                        reservation,
                        streamable,
                        history: mip_streaming::ResidencyHistory::new(frame),
                    })
                })
                .map(PublishedEntry::Array),
        }
    }

    fn check_upload_epoch(&mut self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        self.check_device(context).inspect_err(|_| {
            self.pending.clear();
            self.streaming.partial.clear();
            self.rollback_pending_migrations();
            if self.unavailable.load(Ordering::Acquire) {
                self.clear();
            }
        })
    }

    /// Returns whether the most recent frame deferred texture uploads across the
    /// per-frame staging budget or still holds partially uploaded textures.
    #[must_use]
    pub fn has_deferred_uploads(&self) -> bool {
        self.staging_budget_deferred || !self.pending.is_empty()
    }

    fn start_upload_frame(&mut self, frame: u64) {
        if self.staging_frame.is_none_or(|previous| frame > previous) {
            self.staging_frame = Some(frame);
            self.remaining = self.staging_bytes_per_frame;
        }
    }

    fn advance_strips(
        &mut self,
        staged: &mut StagedImage,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<bool, WgpuRenderError> {
        let StagedImage {
            texture,
            layers,
            decoded_prefix,
            progress,
            ..
        } = staged;
        let base_mip = staged.base_mip;
        let format = texture.format();
        let (bw, bh) = format.block_dimensions();
        let block_bytes = format.block_copy_size(None).expect("color format");
        for (layer_offset, image) in layers.iter().enumerate().skip(progress.layer as usize) {
            let total_local_mips = staged.upload_end.saturating_sub(base_mip);
            let decode = !format.is_compressed() && !image.format().is_uncompressed();
            while progress.level < total_local_mips {
                let asset_level = base_mip + progress.level;
                let mip =
                    resolve_asset_mip(image, layer_offset as u32, asset_level, decoded_prefix)?;
                let size = copy_extent(mip.extent, format);
                let pitch = size.width / bw * block_bytes;
                let mut limit = if decode { bc::STRIP_BUDGET } else { usize::MAX };
                while progress.row < size.height {
                    if self.unavailable.load(Ordering::Acquire) {
                        return Err(WgpuRenderError::DeviceUnavailable);
                    }
                    let strip = if decode {
                        let Some(strip) = self.strip.decode(
                            image.format(),
                            mip,
                            progress.row,
                            self.remaining.min(limit),
                        )?
                        else {
                            return Ok(false);
                        };
                        strip
                    } else {
                        let pitch_usize = pitch as usize;
                        let budget_rows = self.remaining / pitch_usize;
                        if budget_rows == 0 {
                            return Ok(false);
                        }
                        let start = (progress.row / bh) as usize * pitch_usize;
                        let rows = ((size.height - progress.row) / bh) as usize;
                        let rows = rows.min(limit / pitch_usize).min(budget_rows);
                        bc::Strip {
                            bytes: &mip.bytes[start..start + rows * pitch_usize],
                            pitch,
                            rows: rows as u32,
                        }
                    };
                    let _staging =
                        match reserve_upload(self.asset_source.as_ref(), strip.bytes.len()) {
                            Err(WgpuRenderError::Capacity(_)) if strip.rows > 1 => {
                                limit = (strip.rows / 2) as usize * strip.pitch as usize;
                                continue;
                            }
                            // Return the same incomplete state for contention and frame exhaustion.
                            Err(WgpuRenderError::TargetsBusy) => return Ok(false),
                            result => result?,
                        };
                    self.has_pending_queue_writes = true;
                    self.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            mip_level: progress.level,
                            origin: wgpu::Origin3d {
                                x: 0,
                                y: progress.row,
                                z: progress.layer,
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
                    progress.row += strip.rows * bh;
                }
                progress.level += 1;
                progress.row = 0;
            }
            progress.layer += 1;
            progress.level = 0;
        }
        Ok(true)
    }

    fn advance_previous_frame(
        &mut self,
        work: &mut WgpuNativeWorkStats,
        target_frame: Option<u64>,
    ) {
        self.prune_partial_migrations();
        let Some(previous) = self.staging_frame else {
            return;
        };
        if target_frame.is_some_and(|frame| frame <= previous) {
            return;
        }
        self.staging_frame = Some(target_frame.unwrap_or_else(|| previous.saturating_add(1)));
        self.remaining = self.staging_bytes_per_frame;
        if self.images.capacity == 0 && self.arrays.capacity == 0 {
            return;
        }
        let mut requested: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&key, staged)| (staged.used_at == previous).then_some(key))
            .collect();
        requested.sort_unstable_by_key(|key| key.order());
        for key in requested {
            let mut staged = self.pending.remove(&key).expect("pending image");
            match self.advance_strips(&mut staged, work) {
                // A previous-frame hit may have claimed the last slot. Keep the completed
                // texture until its requester can admit it against the new frame's usage.
                Ok(true) if !self.unavailable.load(Ordering::Acquire) => {
                    let can_publish = match key {
                        UploadKey::Image(_) => self.images.check_admission(previous).is_ok(),
                        UploadKey::Array(_) => self.arrays.check_admission(previous).is_ok(),
                    };
                    if can_publish {
                        let _ = self.publish_entry(key, previous, staged);
                    } else {
                        self.pending.insert(key, staged);
                    }
                }
                Err(WgpuRenderError::DeviceUnavailable) => {
                    self.clear();
                    break;
                }
                _ => {
                    self.pending.insert(key, staged);
                }
            }
        }
    }

    /// Retains views by content and last-used frame. For each array, the predicate sees its
    /// first layer's hash and the array's last-used frame. The white fallback stays resident.
    /// A renderer calls this once at the frame boundary, before recording passes. Surviving
    /// uploads requested in the preceding frame get first use of the new strip budget.
    pub fn retain(&mut self, mut keep: impl FnMut(Option<ImageContentHash>, u64) -> bool) {
        let mut work = WgpuNativeWorkStats::default();
        self.images.retain(|hash, frame| keep(Some(*hash), frame));
        self.arrays
            .retain(|key, frame| keep(Some(key.first_layer), frame));
        if self.unavailable.load(Ordering::Acquire) {
            self.clear();
        } else {
            self.pending
                .retain(|_, s| keep(Some(s.layers[0].content_hash()), s.used_at));
            self.advance_previous_frame(&mut work, None);
        }
        super::work::observe_work(&self.device, |active| {
            active.issued_texture_write_calls += work.issued_texture_write_calls;
            active.total_uploaded_bytes = active
                .total_uploaded_bytes
                .saturating_add(work.total_uploaded_bytes);
        });
    }

    /// Retains views using a streamability-aware predicate at frame boundaries so streamable
    /// textures stay resident long enough to demote gracefully to their tail after
    /// `unused_evict_frames` rather than hard-evicting after 3 frames.
    pub(in crate::gpu) fn retain_for_frame(&mut self, frame: u64) {
        let unused_grace = u64::from(self.streaming.config.unused_evict_frames).saturating_mul(2);
        let mut work = WgpuNativeWorkStats::default();
        self.images.retain_with_value(|_, entry, used_at| {
            if entry.streamable && self.streaming.config.enabled {
                frame.saturating_sub(used_at) <= unused_grace.max(3)
            } else {
                frame.saturating_sub(used_at) <= 3
            }
        });
        self.arrays.retain_with_value(|_, entry, used_at| {
            if entry.streamable && self.streaming.config.enabled {
                frame.saturating_sub(used_at) <= unused_grace.max(3)
            } else {
                frame.saturating_sub(used_at) <= 3
            }
        });
        if self.unavailable.load(Ordering::Acquire) {
            self.clear();
        } else {
            self.pending
                .retain(|_, s| frame.saturating_sub(s.used_at) <= 3);
            self.advance_previous_frame(&mut work, Some(frame));
        }
        super::work::observe_work(&self.device, |active| {
            active.issued_texture_write_calls += work.issued_texture_write_calls;
            active.total_uploaded_bytes = active
                .total_uploaded_bytes
                .saturating_add(work.total_uploaded_bytes);
        });
    }
}

enum PublishedEntry {
    Image(ResidentImage),
    Array(ResidentArray),
}

fn resolve_asset_mip<'a>(
    image: &'a ImageAsset,
    layer_idx: u32,
    asset_level: u32,
    decoded_prefix: &'a HashMap<(u32, u32), Vec<u8>>,
) -> Result<ImageMip<'a>, WgpuRenderError> {
    if asset_level >= image.tail_base_mip() {
        let offset = (asset_level - image.tail_base_mip()) as usize;
        image
            .resident_mips()
            .nth(offset)
            .map(|(_, mip)| mip)
            .ok_or(WgpuRenderError::InvalidTarget("resident mip out of range"))
    } else {
        let extent = image
            .extent()
            .mip_extent(asset_level)
            .ok_or(WgpuRenderError::InvalidTarget("mip extent out of range"))?;
        let bytes = decoded_prefix
            .get(&(layer_idx, asset_level))
            .ok_or(WgpuRenderError::InvalidTarget("missing decoded prefix mip"))?;
        Ok(ImageMip { extent, bytes })
    }
}

fn reserve_upload(
    source: Option<&RuntimeAssetSource>,
    bytes: usize,
) -> Result<Option<GpuStagingLease>, WgpuRenderError> {
    match source {
        Some(source) => source
            .reserve_gpu_staging(bytes)
            .map_err(|error| match error {
                AssetLoadError::GpuStagingBusy { .. } => WgpuRenderError::TargetsBusy,
                _ => WgpuRenderError::Capacity("GPU image staging budget"),
            }),
        None => Ok(None),
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/cache_sampler_tests.rs"]
mod sampler_tests;

fn require_device(expected: &wgpu::Device, actual: &wgpu::Device) -> Result<(), WgpuRenderError> {
    if expected == actual {
        Ok(())
    } else {
        Err(different_device())
    }
}

fn different_device() -> WgpuRenderError {
    WgpuRenderError::Validation("GPU cache belongs to a different device".into())
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/cache.rs"]
mod tests;
