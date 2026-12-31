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

mod array;
pub use array::{gl_safe_d2_array_layers, is_gl_cube_ambiguous_d2_array};
mod bc;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/cache_image.rs"]
mod image_tests;
mod mesh;
pub use mesh::{GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload};
mod mip_streaming;

use mip_streaming::{
    MipStreamingState, resolve_array_mip_plan, resolve_mip_plan, texture_mip_chain_bytes,
};

const DEFAULT_STAGING_BYTES_PER_FRAME: usize = 16 * 1024 * 1024;

/// Frame-aged bind group cache shared by fullscreen passes.
pub struct BindingCache<K, V>(HashMap<K, (V, u64)>);

impl<K, V> Default for BindingCache<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Clone + Eq + Hash, V> BindingCache<K, V> {
    /// Releases all retained bindings.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Retains only bindings whose key satisfies `keep`.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.0.retain(|key, _| keep(key));
    }

    /// Releases entries not used within the last four frames.
    ///
    /// Native swapchains (notably DX12 `AutoVsync`) and pooled upload rings can keep 3–4 frames
    /// in flight, so a pooled texture or buffer used on frame `N` may not return to the idle pool
    /// until frame `N + 3` or `N + 4`, after `begin_frame` has pruned.
    pub fn prune(&mut self, frame: u64) {
        // Bind groups keep resources alive. Release working sets that the pool may have evicted.
        self.0
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 4);
    }

    /// Returns the cached binding for `key`, inserting `create()` when absent.
    pub fn get_or_create(&mut self, key: &K, frame: u64, create: impl FnOnce() -> V) -> &V {
        const MAX_CACHED_BINDINGS: usize = 256;
        if self.0.len() == MAX_CACHED_BINDINGS
            && !self.0.contains_key(key)
            && let Some(oldest) = self
                .0
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone())
        {
            self.0.remove(&oldest);
        }
        let (value, used) = self
            .0
            .entry(key.clone())
            .or_insert_with(|| (create(), frame));
        *used = frame;
        value
    }
}

#[derive(Clone)]
pub(super) struct ResidentImage {
    pub(super) texture: wgpu::Texture,
    pub(super) view: wgpu::TextureView,
    pub(super) allocation: Arc<GpuAllocation>,
    pub(super) revision: PhysicalImageRevision,
    pub(super) asset: ImageAsset,
    pub(super) resident_base_mip: u32,
    pub(super) resident_bytes: u64,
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
    pub(super) resident_bytes: u64,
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
    white: Option<wgpu::TextureView>,
    pending: HashMap<UploadKey, StagedImage>,
    strip: bc::StripDecoder,
    asset_source: Option<RuntimeAssetSource>,
    staging_bytes_per_frame: usize,
    staging_frame: Option<u64>,
    pub(super) has_pending_queue_writes: bool,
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
    physical_extent: ImageExtent,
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
            strip: bc::StripDecoder::default(),
            asset_source: None,
            staging_bytes_per_frame: DEFAULT_STAGING_BYTES_PER_FRAME,
            staging_frame: None,
            has_pending_queue_writes: false,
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
        self.strip = bc::StripDecoder::default();
        self.streaming.blocking_image = None;
        self.streaming.pending_migrations.clear();
        self.streaming.pending_migration_bytes = 0;
        self.streaming.demands.clear();
        self.streaming.array_demands.clear();
        self.streaming.unretired.clear();
        self.streaming.unretired_bytes = 0;
    }

    /// Returns or uploads a view. Use an increasing frame counter to age entries.
    /// `TargetsBusy` means a staged upload needs another frame. Pending textures never
    /// escape as views, so callers cannot cache a partial mip chain or a substitute under its key.
    pub fn view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.view_with_residency(context, work, image, frame)
            .map(|(view, _, _)| view)
    }

    /// Returns or uploads a sampled view alongside its physical [`GpuAllocationId`] and
    /// [`PhysicalImageRevision`] so downstream bind-group caches invalidate immediately after
    /// any committed mip migration.
    pub fn view_with_residency(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision), WgpuRenderError> {
        self.check_upload_epoch(context)?;
        let hash = image.content_hash();
        if let Some(entry) = self.images.resident(&hash, frame) {
            return Ok((entry.view, entry.allocation.id(), entry.revision));
        }
        let layers = std::slice::from_ref(image);
        self.upload_image(context, work, hash, layers, frame, false)
    }

    /// Returns a guaranteed full-resolution (`resident_base_mip == 0`) view for fixed consumers
    /// (`ScalarPacker`, `IBL`, `ColorGradingLut`, `UI`).
    ///
    /// Always records [`ImageMipDemand::pinned`]. If a streamable image is currently resident
    /// only at a coarse tail mip, returns [`WgpuRenderError::TargetsBusy`] (waking the redraw
    /// waker if present) so the caller never bakes a tail mip into a derived atlas or cubemap.
    pub fn full_res_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        let hash = image.content_hash();
        self.submit_mip_demand(ImageMipDemand::pinned(hash));
        if let Some(entry) = self.images.resident(&hash, frame) {
            if entry.resident_base_mip == 0 {
                return Ok(entry.view);
            }
            if let Some(pending_view) = self.pending_full_res_view(hash) {
                return Ok(pending_view);
            }
            self.streaming.blocking_image = Some(hash);
            if let Some(waker) = context.callbacks().redraw_waker() {
                waker.wake_by_ref();
            }
            return Err(WgpuRenderError::TargetsBusy);
        }
        let layers = std::slice::from_ref(image);
        match self.upload_entry(context, work, UploadKey::Image(hash), layers, frame, true)? {
            PublishedEntry::Image(entry) => {
                debug_assert_eq!(entry.resident_base_mip, 0);
                if entry.resident_base_mip != 0 {
                    if let Some(waker) = context.callbacks().redraw_waker() {
                        waker.wake_by_ref();
                    }
                    return Err(WgpuRenderError::TargetsBusy);
                }
                Ok(entry.view)
            }
            PublishedEntry::Array(_) => unreachable!("image upload returned array entry"),
        }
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
        let pitch = self.start_upload_budget(first, plan.physical_extent, plan.format, frame)?;
        let existing_pending = self
            .pending
            .remove(&key)
            .filter(|s| !force_full_res || s.base_mip == 0);
        let (texture, mut progress, saved, base_mip, physical_extent, streamable, decoded_prefix) =
            if let Some(s) = existing_pending {
                (
                    s.texture,
                    s.progress,
                    Some(s.layers),
                    s.base_mip,
                    s.physical_extent,
                    s.streamable,
                    s.decoded_prefix,
                )
            } else {
                if self.remaining < pitch {
                    return Err(WgpuRenderError::TargetsBusy);
                }
                self.make_pending_space(key, frame, capacity.max(1))?;
                // Pre-decode any prefix mips finer than `tail_base_mip` before creating the GPU
                // texture so decode/IO failures never leak a texture.
                let mut decoded_prefix = HashMap::new();
                for (layer_idx, layer) in layers.iter().enumerate() {
                    let tail = layer.tail_base_mip();
                    if plan.base_mip < tail {
                        for level in plan.base_mip..tail {
                            let bytes = layer
                                .decode_mip(level)
                                .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                            decoded_prefix.insert((layer_idx as u32, level), bytes);
                        }
                    }
                }
                let count = layers.len() as u32;
                let mip_count = first.mip_level_count().saturating_sub(plan.base_mip).max(1);
                let usage = if plan.streamable || first.mip_level_count() > 1 {
                    wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC
                } else {
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST
                };
                let texture = create_image_texture_with_plan(
                    context,
                    work,
                    self.label,
                    plan.physical_extent,
                    plan.format,
                    mip_count,
                    count,
                    usage,
                )?;
                (
                    texture,
                    StripProgress::default(),
                    None,
                    plan.base_mip,
                    plan.physical_extent,
                    plan.streamable,
                    decoded_prefix,
                )
            };
        if !self.advance_strips(
            &texture,
            layers,
            base_mip,
            &decoded_prefix,
            &mut progress,
            work,
        )? {
            let layers = saved.unwrap_or_else(|| Arc::from(layers));
            let staged = StagedImage {
                layers,
                texture,
                base_mip,
                physical_extent,
                streamable,
                decoded_prefix,
                progress,
                used_at: frame,
            };
            self.pending.insert(key, staged);
            return Err(WgpuRenderError::TargetsBusy);
        }
        self.check_upload_epoch(context)?;
        let saved_layers = saved.unwrap_or_else(|| Arc::from(layers));
        self.publish_entry(
            key,
            frame,
            texture,
            saved_layers,
            base_mip,
            physical_extent,
            streamable,
        )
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

    #[allow(clippy::too_many_arguments)]
    fn publish_entry(
        &mut self,
        key: UploadKey,
        frame: u64,
        texture: wgpu::Texture,
        layers: Arc<[ImageAsset]>,
        base_mip: u32,
        physical_extent: ImageExtent,
        streamable: bool,
    ) -> Result<PublishedEntry, WgpuRenderError> {
        let format = texture.format();
        let mip_count = texture.mip_level_count();
        let layer_count = texture.depth_or_array_layers();
        let resident_bytes =
            texture_mip_chain_bytes(physical_extent, format, mip_count, layer_count);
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
                        resident_bytes,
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
                        resident_bytes,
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
            self.rollback_pending_migrations();
            if self.unavailable.load(Ordering::Acquire) {
                self.clear();
            }
        })
    }

    fn start_upload_budget(
        &mut self,
        image: &ImageAsset,
        base_extent: ImageExtent,
        format: wgpu::TextureFormat,
        frame: u64,
    ) -> Result<usize, WgpuRenderError> {
        if self.staging_frame.is_none_or(|previous| frame > previous) {
            self.staging_frame = Some(frame);
            self.remaining = self.staging_bytes_per_frame;
        }
        let decode = !format.is_compressed() && !image.format().is_uncompressed();
        if decode {
            let channels = format.block_copy_size(None).expect("sampled color format") as usize;
            let pitch = bc::aligned_pitch(base_extent.width as usize, channels)?;
            if pitch > self.staging_bytes_per_frame {
                return Err(WgpuRenderError::Capacity("block staging frame budget"));
            }
            return Ok(pitch);
        }
        let size = copy_extent(base_extent, format);
        let (bw, _) = format.block_dimensions();
        let block_bytes = format.block_copy_size(None).expect("sampled color format") as usize;
        let pitch = (size.width / bw) as usize * block_bytes;
        if pitch > self.staging_bytes_per_frame {
            return Err(WgpuRenderError::Capacity("image staging frame budget"));
        }
        Ok(pitch)
    }

    fn advance_strips(
        &mut self,
        texture: &wgpu::Texture,
        layers: &[ImageAsset],
        base_mip: u32,
        decoded_prefix: &HashMap<(u32, u32), Vec<u8>>,
        progress: &mut StripProgress,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<bool, WgpuRenderError> {
        let format = texture.format();
        let (bw, bh) = format.block_dimensions();
        let block_bytes = format.block_copy_size(None).expect("color format");
        for (layer_offset, image) in layers.iter().enumerate().skip(progress.layer as usize) {
            let total_local_mips = image.mip_level_count().saturating_sub(base_mip);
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

    fn advance_previous_frame(&mut self, work: &mut WgpuNativeWorkStats) {
        let Some(previous) = self.staging_frame else {
            return;
        };
        self.staging_frame = Some(previous.saturating_add(1));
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
            match self.advance_strips(
                &staged.texture,
                &staged.layers,
                staged.base_mip,
                &staged.decoded_prefix,
                &mut staged.progress,
                work,
            ) {
                // A previous-frame hit may have claimed the last slot. Keep the completed
                // texture until its requester can admit it against the new frame's usage.
                Ok(true) if !self.unavailable.load(Ordering::Acquire) => {
                    let can_publish = match key {
                        UploadKey::Image(_) => self.images.check_admission(previous).is_ok(),
                        UploadKey::Array(_) => self.arrays.check_admission(previous).is_ok(),
                    };
                    if can_publish {
                        let _ = self.publish_entry(
                            key,
                            previous,
                            staged.texture,
                            staged.layers,
                            staged.base_mip,
                            staged.physical_extent,
                            staged.streamable,
                        );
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

    /// Resolves the pixels captured by a render packet independently of current asset storage.
    #[cfg(feature = "render-prepare")]
    pub fn prepared_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &crate::image::PreparedImageResource,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.view(context, work, image.image(), frame)
    }

    /// Resolves the pixels captured by a render packet along with its physical allocation identity
    /// and revision.
    #[cfg(feature = "render-prepare")]
    pub fn prepared_view_with_residency(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &crate::image::PreparedImageResource,
        frame: u64,
    ) -> Result<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision), WgpuRenderError> {
        self.view_with_residency(context, work, image.image(), frame)
    }

    /// Returns or uploads the one-texel linear white fallback, retained until the cache clears.
    pub fn white_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        _frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        if let Some(white) = &self.white {
            return Ok(white.clone());
        }
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let extent = ImageExtent::new(1, 1);
        let texture = create_image_texture_with_plan(
            context,
            work,
            self.label,
            extent,
            format,
            1,
            1,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        )?;
        let pixel = [255u8; 4];
        let _staging = reserve_upload(self.asset_source.as_ref(), pixel.len())?;
        self.has_pending_queue_writes = true;
        self.queue.write_texture(
            texture.as_image_copy(),
            &pixel,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        if cfg!(feature = "gpu-resource-stats") {
            work.issued_texture_write_calls += 1;
            work.record_upload(pixel.len());
        }
        let white = texture.create_view(&Default::default());
        self.white = Some(white.clone());
        Ok(white)
    }

    /// Examines a resident view without marking it as used. `None` selects white.
    pub fn resident_view(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        match hash {
            Some(hash) => self.images.get(&hash).map(|entry| &entry.view),
            None => self.white.as_ref(),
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
            self.advance_previous_frame(&mut work);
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
            self.advance_previous_frame(&mut work);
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

#[allow(clippy::too_many_arguments)]
fn create_image_texture_with_plan(
    context: &GpuContext,
    _work: &mut WgpuNativeWorkStats,
    label: &'static str,
    extent: ImageExtent,
    format: wgpu::TextureFormat,
    mip_level_count: u32,
    layer_count: u32,
    usage: wgpu::TextureUsages,
) -> Result<wgpu::Texture, WgpuRenderError> {
    let device = context.device();
    let ImageExtent { width, height } = extent;
    if width.max(height) > device.limits().max_texture_dimension_2d {
        return Err(WgpuRenderError::Capacity(label));
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            depth_or_array_layers: layer_count,
            ..copy_extent(extent, format)
        },
        mip_level_count,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    });
    #[cfg(feature = "gpu-resource-stats")]
    {
        _work.created_texture_calls += 1;
        super::trace_gpu_alloc(
            "image_cache_texture",
            Some(label),
            format_args!(
                "size={}x{}x{} fmt={format:?} mips={mip_level_count}",
                extent.width, extent.height, layer_count
            ),
        );
    }
    Ok(texture)
}

fn copy_extent(extent: ImageExtent, format: wgpu::TextureFormat) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: extent.width,
        height: extent.height,
        depth_or_array_layers: 1,
    }
    .physical_size(format)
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

fn upload_format(image: &ImageAsset, features: wgpu::Features) -> wgpu::TextureFormat {
    let format = image.format();
    let native = image_format(format, image.color_space(), true);
    let side = format.block_width();
    let ImageExtent { width, height } = image.extent();
    // WebGPU requires aligned base dimensions. Padding would change normalized
    // coordinates and mip extents, so retain the logical size by expanding instead.
    if features.contains(native.required_features())
        && width.is_multiple_of(side)
        && height.is_multiple_of(side)
    {
        native
    } else {
        image_format(format, image.color_space(), false)
    }
}

fn image_format(
    format: ImageFormat,
    color_space: ImageColorSpace,
    native: bool,
) -> wgpu::TextureFormat {
    use ImageFormat::*;
    use wgpu::{AstcBlock, AstcChannel, TextureFormat as T};
    let astc = |block| T::Astc {
        block,
        channel: AstcChannel::Unorm,
    };
    let linear = match (format, native) {
        (Bc4, true) => T::Bc4RUnorm,
        (Bc4, false) => T::R8Unorm,
        (Bc5, true) => T::Bc5RgUnorm,
        (Bc5, false) => T::Rg8Unorm,
        (Bc7, true) => T::Bc7RgbaUnorm,
        (Etc2Rgb8Unorm | Etc2Rgb8UnormSrgb, true) => T::Etc2Rgb8Unorm,
        (Etc2Rgba8Unorm | Etc2Rgba8UnormSrgb, true) => T::Etc2Rgba8Unorm,
        (Astc4x4Unorm | Astc4x4UnormSrgb, true) => astc(AstcBlock::B4x4),
        (Astc6x6Unorm | Astc6x6UnormSrgb, true) => astc(AstcBlock::B6x6),
        (Astc8x8Unorm | Astc8x8UnormSrgb, true) => astc(AstcBlock::B8x8),
        (Rgba16Float, _) => T::Rgba16Float,
        (Rgba8, _) | (_, false) => T::Rgba8Unorm,
    };
    if color_space == ImageColorSpace::Srgb {
        linear.add_srgb_suffix()
    } else {
        linear
    }
}

/// Device-local samplers keyed by the asset descriptor with effective anisotropy.
/// Only all-linear filters admit more than one clamp, bounding the cache at 243 entries.
pub struct SamplerCache {
    device: wgpu::Device,
    entries: HashMap<SamplerDescriptor, wgpu::Sampler>,
}

impl SamplerCache {
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            entries: HashMap::new(),
        }
    }

    /// Checks that `device` owns the cached handles before handing them to a renderer.
    pub fn check_device(&self, device: &wgpu::Device) -> Result<(), WgpuRenderError> {
        require_device(&self.device, device)
    }

    /// Releases cached samplers. The cache stays bound to its original device.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn get_or_create(&mut self, descriptor: SamplerDescriptor) -> &wgpu::Sampler {
        let descriptor = SamplerDescriptor {
            anisotropy_clamp: descriptor.effective_anisotropy_clamp(),
            ..descriptor
        };
        self.entries.entry(descriptor).or_insert_with(|| {
            let (mipmap_filter, lod_max_clamp) = match descriptor.mipmap_filter {
                MipmapFilterMode::BaseOnly => (wgpu::MipmapFilterMode::Nearest, 0.0),
                MipmapFilterMode::Nearest => (wgpu::MipmapFilterMode::Nearest, 32.0),
                MipmapFilterMode::Linear => (wgpu::MipmapFilterMode::Linear, 32.0),
            };
            let filter = |mode| match mode {
                FilterMode::Nearest => wgpu::FilterMode::Nearest,
                FilterMode::Linear => wgpu::FilterMode::Linear,
            };
            let address = |mode| match mode {
                AddressMode::ClampToEdge => wgpu::AddressMode::ClampToEdge,
                AddressMode::Repeat => wgpu::AddressMode::Repeat,
                AddressMode::MirrorRepeat => wgpu::AddressMode::MirrorRepeat,
            };
            self.device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("nara_sampled_image_sampler"),
                address_mode_u: address(descriptor.address_mode_u),
                address_mode_v: address(descriptor.address_mode_v),
                mag_filter: filter(descriptor.mag_filter),
                min_filter: filter(descriptor.min_filter),
                mipmap_filter,
                lod_max_clamp,
                anisotropy_clamp: u16::from(descriptor.anisotropy_clamp.get()),
                ..Default::default()
            })
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/cache_sampler_tests.rs"]
mod sampler_tests;

/// Device-local render pipelines and any companion state needed to bind them.
///
/// The caller's key must cover all varying state, including shader and layout identity,
/// target formats, and sample count. At capacity, entries are evicted by least recent use
/// within the oldest frame.
pub struct RenderPipelineCache<K, T = ()> {
    device: wgpu::Device,
    pipelines: CacheEntries<K, (wgpu::RenderPipeline, T)>,
}

impl<K: Clone + Eq + Hash, T: Clone> RenderPipelineCache<K, T> {
    /// Creates a cache for one device. A zero capacity disables retention.
    pub fn new(device: &wgpu::Device, capacity: usize) -> Self {
        Self {
            device: device.clone(),
            pipelines: CacheEntries::new(capacity),
        }
    }

    /// Checks that `device` owns the cached handles before handing them to a renderer.
    pub fn check_device(&self, device: &wgpu::Device) -> Result<(), WgpuRenderError> {
        require_device(&self.device, device)
    }

    /// Releases cached pipelines and companion state. The cache stays bound to its device.
    pub fn clear(&mut self) {
        self.pipelines.clear();
    }

    /// Evicts cached pipelines unused for more than `grace_frames` frames.
    pub fn prune(&mut self, frame: u64, grace_frames: u64) {
        self.pipelines
            .retain(|_, used| frame.saturating_sub(used) <= grace_frames);
    }

    /// Looks up an admitted pipeline and keeps it resident for this frame.
    pub fn resident(&mut self, key: &K, frame: u64) -> Option<(wgpu::RenderPipeline, T)> {
        self.pipelines.resident(key, frame)
    }

    /// Raises the retention capacity to admit a host-requested prewarm inventory.
    pub fn ensure_capacity(&mut self, minimum: usize) {
        self.pipelines.capacity = self.pipelines.capacity.max(minimum);
    }

    /// Runs `create` on a miss. The closure must use the supplied device for the pipeline and
    /// any companion handles. Errors leave existing entries intact.
    pub fn get_or_try_create(
        &mut self,
        key: K,
        frame: u64,
        create: impl FnOnce(&wgpu::Device) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError>,
    ) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError> {
        self.pipelines
            .get_or_try_create(key, frame, || create(&self.device))
    }
}

struct CacheEntries<K, V> {
    soft: Option<usize>,
    // Rank idle entries once per frame on demand. Hits can invalidate queued victims.
    victims: Vec<K>,
    ranked_at: Option<u64>,
    capacity: usize,
    entries: HashMap<K, (V, (u64, u128))>,
    sequence: u128,
}

impl<K: Clone + Eq + Hash, V: Clone> CacheEntries<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            soft: None,
            ranked_at: None,
            victims: Vec::new(),
            entries: HashMap::new(),
            sequence: 0,
        }
    }

    fn enable_growth(&mut self, ceiling: usize) {
        self.soft = Some(self.soft.unwrap_or(self.capacity).min(ceiling));
        self.capacity = ceiling;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.entries
            .iter_mut()
            .map(|(key, (value, _))| (key, value))
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.values().map(|(value, _)| value)
    }

    fn check_admission(&self, frame: u64) -> Result<usize, WgpuRenderError> {
        let len = self.entries.len();
        if self.soft.is_some()
            && (len > self.capacity
                || len == self.capacity
                    && self.entries.values().all(|(_, (used, _))| *used >= frame))
        {
            return Err(WgpuRenderError::Capacity("active GPU cache entries"));
        }
        Ok(self.capacity)
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    fn replace_value(&mut self, key: &K, value: V) -> Option<V> {
        let (slot, _) = self.entries.get_mut(key)?;
        Some(std::mem::replace(slot, value))
    }

    fn resident(&mut self, key: &K, frame: u64) -> Option<V> {
        self.resident_mut(key, frame).map(|value| value.clone())
    }

    fn resident_mut(&mut self, key: &K, frame: u64) -> Option<&mut V> {
        let (value, used_at) = self.entries.get_mut(key)?;
        self.sequence += 1;
        *used_at = (frame, self.sequence);
        Some(value)
    }

    fn retain(&mut self, mut keep: impl FnMut(&K, u64) -> bool) {
        self.victims.clear();
        self.ranked_at = None;
        self.entries
            .retain(|key, (_, (frame, _))| keep(key, *frame));
    }

    fn retain_with_value(&mut self, mut keep: impl FnMut(&K, &V, u64) -> bool) {
        self.victims.clear();
        self.ranked_at = None;
        self.entries
            .retain(|key, (value, (frame, _))| keep(key, value, *frame));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.victims.clear();
        self.ranked_at = None;
        self.sequence = 0;
    }

    fn get_or_try_create(
        &mut self,
        key: K,
        frame: u64,
        create: impl FnOnce() -> Result<V, WgpuRenderError>,
    ) -> Result<V, WgpuRenderError> {
        if let Some(value) = self.resident(&key, frame) {
            return Ok(value);
        }
        self.check_admission(frame)?;
        let victim = if let Some(soft) = self.soft
            && self.entries.len() >= soft
        {
            if self.ranked_at != Some(frame) {
                self.ranked_at = Some(frame);
                self.victims.clear();
                self.victims.extend(
                    self.entries
                        .iter()
                        .filter(|(_, (_, (used, _)))| *used < frame)
                        .map(|(k, _)| k.clone()),
                );
                self.victims
                    .sort_unstable_by_key(|k| std::cmp::Reverse(self.entries[k].1));
            }
            std::iter::from_fn(|| self.victims.pop()).find(|k| {
                self.entries
                    .get(k)
                    .is_some_and(|(_, (used, _))| *used < frame)
            })
        } else if self.entries.len() == self.capacity {
            self.entries
                .iter()
                .min_by_key(|(_, (_, age))| *age)
                .map(|(k, _)| k.clone())
        } else {
            None
        };
        let value = create().inspect_err(|_| self.ranked_at = None)?;
        if self.capacity != 0 {
            if let Some(key) = victim {
                self.entries.remove(&key);
            }
            self.sequence += 1;
            self.entries
                .insert(key, (value.clone(), (frame, self.sequence)));
        }
        Ok(value)
    }
}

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
