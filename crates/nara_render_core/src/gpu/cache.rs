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
        ImageFormat, MipmapFilterMode, SamplerDescriptor,
    },
};

use super::{GpuContext, GpuEpoch, RenderPassContext, WgpuNativeWorkStats, WgpuRenderError};

mod array;
mod bc;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/cache_image.rs"]
mod image_tests;
mod mesh;
pub use mesh::{GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload};

const DEFAULT_STAGING_BYTES_PER_FRAME: usize = 4 * 1024 * 1024;

/// Device-local residency for immutable sampled images and image arrays.
///
/// The content digest includes the extent, format, color space, and pixels. Different asset
/// revisions can share an upload when those match. Returned views retain their textures even
/// after eviction. Treat the backing textures as read-only and let WGPU release them when the
/// last handle and GPU use are gone.
pub struct GpuImageCache {
    instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    epoch: GpuEpoch,
    unavailable: Arc<AtomicBool>,
    label: &'static str,
    images: CacheEntries<ImageContentHash, wgpu::TextureView>,
    arrays: CacheEntries<array::ImageArrayKey, wgpu::TextureView>,
    white: Option<wgpu::TextureView>,
    pending: HashMap<ImageContentHash, StagedImage>,
    pending_arrays: HashMap<array::ImageArrayKey, StagedImage<Arc<[ImageAsset]>>>,
    strip: bc::StripDecoder,
    asset_source: Option<RuntimeAssetSource>,
    staging_bytes_per_frame: usize,
    staging_frame: Option<u64>,
    remaining: usize,
    unreported_strip_writes: u64,
}

struct StagedImage<I = ImageAsset> {
    image: I,
    texture: wgpu::Texture,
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
            pending_arrays: HashMap::new(),
            strip: bc::StripDecoder::default(),
            asset_source: None,
            staging_bytes_per_frame: DEFAULT_STAGING_BYTES_PER_FRAME,
            staging_frame: None,
            remaining: 0,
            unreported_strip_writes: 0,
        }
    }

    /// Limits padded BC fallback uploads across all requests in one frame. The budget must
    /// accommodate at least one aligned row of each image.
    pub fn with_staging_bytes_per_frame(mut self, bytes: usize) -> Self {
        self.staging_bytes_per_frame = bytes;
        self.remaining = self.remaining.min(bytes);
        self
    }

    /// Charges each queue write's source bytes, including strip padding, to the source's
    /// staging budget. The reservation is released when the queue write returns.
    pub fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.asset_source = source.cloned();
    }

    /// Checks instance and device identity before returning device-local views.
    pub fn check_device(&self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        if self.epoch != context.epoch() {
            return Err(different_device());
        }
        context.callbacks().check_live()?;
        if self.instance != *context.instance() {
            return Err(different_device());
        }
        require_device(&self.device, context.device())
    }

    /// Releases cached asset and fallback views. The cache stays bound to its original device.
    pub fn clear(&mut self) {
        self.images.clear();
        self.arrays.clear();
        self.white = None;
        self.pending.clear();
        self.pending_arrays.clear();
        self.unreported_strip_writes = 0;
        self.strip = bc::StripDecoder::default();
    }

    /// Returns or uploads a view. Use an increasing frame counter to age entries.
    /// `TargetsBusy` means a fallback upload needs another frame. Pending textures never
    /// escape as views, so callers cannot cache a partial mip chain or a substitute under its key.
    pub fn view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        self.report_strip_writes(work);
        let hash = image.content_hash();
        if let Some(view) = self.images.resident(&hash, frame) {
            return Ok(view);
        }
        let bc = context
            .device()
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
        let format = image_format(image.format(), image.color_space(), bc);
        let view = if bc || image.format() == ImageFormat::Rgba8 {
            upload_image(
                context,
                work,
                self.label,
                image,
                format,
                self.asset_source.as_ref(),
            )?
        } else {
            self.upload_fallback(context, work, image, format, frame)?
        };
        self.check_upload_epoch(context)?;
        self.images.get_or_try_create(hash, frame, || Ok(view))
    }

    fn check_upload_epoch(&mut self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        self.check_device(context).inspect_err(|_| {
            self.pending.clear();
            self.pending_arrays.clear();
            if self.unavailable.load(Ordering::Acquire) {
                self.clear();
            }
        })
    }

    fn upload_fallback(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        format: wgpu::TextureFormat,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let pitch = self.start_strip_upload(image, format, frame)?;
        let hash = image.content_hash();
        let mut staged = if let Some(staged) = self.pending.remove(&hash) {
            staged
        } else {
            if self.remaining < pitch {
                return Err(WgpuRenderError::TargetsBusy);
            }
            make_pending_space(&mut self.pending, self.images.capacity, frame, |hash| {
                hash.as_bytes()
            })?;
            StagedImage {
                image: image.clone(),
                texture: create_image_texture(context, work, self.label, image, format, 1)?,
                progress: StripProgress::default(),
                used_at: frame,
            }
        };
        staged.used_at = frame;
        let advanced = self.advance_strips(
            &staged.texture,
            std::slice::from_ref(&staged.image),
            &mut staged.progress,
        );
        self.report_strip_writes(work);
        if advanced? {
            Ok(staged.texture.create_view(&Default::default()))
        } else {
            self.pending.insert(hash, staged);
            Err(WgpuRenderError::TargetsBusy)
        }
    }

    fn report_strip_writes(&mut self, work: &mut WgpuNativeWorkStats) {
        work.issued_texture_write_calls += std::mem::take(&mut self.unreported_strip_writes);
    }

    fn start_strip_upload(
        &mut self,
        image: &ImageAsset,
        format: wgpu::TextureFormat,
        frame: u64,
    ) -> Result<usize, WgpuRenderError> {
        if self.staging_frame.is_none_or(|previous| frame > previous) {
            self.staging_frame = Some(frame);
            self.remaining = self.staging_bytes_per_frame;
        }
        let channels = format.block_copy_size(None).expect("sampled color format") as usize;
        let pitch = bc::aligned_pitch(image.extent().width as usize, channels)?;
        if pitch > self.staging_bytes_per_frame {
            return Err(WgpuRenderError::Capacity("BC staging frame budget"));
        }
        Ok(pitch)
    }

    fn advance_strips(
        &mut self,
        texture: &wgpu::Texture,
        layers: &[ImageAsset],
        progress: &mut StripProgress,
    ) -> Result<bool, WgpuRenderError> {
        for image in layers.iter().skip(progress.layer as usize) {
            for mip in image.mips().skip(progress.level as usize) {
                while progress.row < mip.extent.height {
                    if self.unavailable.load(Ordering::Acquire) {
                        return Err(WgpuRenderError::DeviceUnavailable);
                    }
                    let Some(strip) =
                        self.strip
                            .decode(image.format(), mip, progress.row, self.remaining)?
                    else {
                        return Ok(false);
                    };
                    let _staging = reserve_upload(self.asset_source.as_ref(), strip.bytes.len())?;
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
                            width: mip.extent.width,
                            height: strip.rows,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.unreported_strip_writes += 1;
                    self.remaining -= strip.bytes.len();
                    progress.row += strip.rows;
                }
                progress.level += 1;
                progress.row = 0;
            }
            progress.layer += 1;
            progress.level = 0;
        }
        Ok(true)
    }

    fn advance_previous_frame(&mut self) {
        let Some(previous) = self.staging_frame else {
            return;
        };
        self.staging_frame = Some(previous.saturating_add(1));
        self.remaining = self.staging_bytes_per_frame;
        if self.images.capacity == 0 {
            return;
        }
        self.advance_previous_images(previous);
        self.advance_previous_arrays(previous);
    }

    fn advance_previous_images(&mut self, previous: u64) {
        if self.pending.is_empty() {
            return;
        }
        let mut requested: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&hash, staged)| (staged.used_at == previous).then_some(hash))
            .collect();
        requested.sort_unstable_by_key(|hash| hash.as_bytes());
        for hash in requested {
            if self.remaining < bc::ROW_ALIGNMENT {
                break;
            }
            let mut staged = self.pending.remove(&hash).expect("pending image");
            match self.advance_strips(
                &staged.texture,
                std::slice::from_ref(&staged.image),
                &mut staged.progress,
            ) {
                Ok(true) if !self.unavailable.load(Ordering::Acquire) => {
                    let view = staged.texture.create_view(&Default::default());
                    let _ = self
                        .images
                        .get_or_try_create(hash, staged.used_at, || Ok(view));
                }
                Err(WgpuRenderError::DeviceUnavailable) => {
                    self.clear();
                    break;
                }
                Ok(_) | Err(_) => {
                    self.pending.insert(hash, staged);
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

    /// Returns or uploads the one-texel linear white fallback, retained until the cache clears.
    pub fn white_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        _frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_upload_epoch(context)?;
        self.report_strip_writes(work);
        if let Some(white) = &self.white {
            return Ok(white.clone());
        }
        let image = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4],
        )
        .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
        let white = upload_image(
            context,
            work,
            self.label,
            &image,
            wgpu::TextureFormat::Rgba8Unorm,
            self.asset_source.as_ref(),
        )?;
        self.white = Some(white.clone());
        Ok(white)
    }

    /// Examines a resident view without marking it as used. `None` selects white.
    pub fn resident_view(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        match hash {
            Some(hash) => self.images.get(&hash),
            None => self.white.as_ref(),
        }
    }

    /// Retains views by content and last-used frame. For each array, the predicate sees its
    /// first layer's hash and the array's last-used frame. The white fallback stays resident.
    /// A renderer calls this once at the frame boundary, before recording passes. Surviving
    /// uploads requested in the preceding frame get first use of the new strip budget.
    pub fn retain(&mut self, mut keep: impl FnMut(Option<ImageContentHash>, u64) -> bool) {
        self.images.retain(|hash, frame| keep(Some(*hash), frame));
        self.arrays
            .retain(|key, frame| keep(Some(key.first_layer), frame));
        if self.unavailable.load(Ordering::Acquire) {
            self.clear();
        } else {
            self.pending
                .retain(|hash, staged| keep(Some(*hash), staged.used_at));
            self.pending_arrays
                .retain(|key, staged| keep(Some(key.first_layer), staged.used_at));
            self.advance_previous_frame();
        }
    }
}

fn make_pending_space<K: Copy + Eq + Hash, I>(
    pending: &mut HashMap<K, StagedImage<I>>,
    capacity: usize,
    frame: u64,
    digest: impl Fn(&K) -> [u8; 32],
) -> Result<(), WgpuRenderError> {
    if pending.len() >= capacity.max(1) {
        let oldest = pending
            .iter()
            .filter(|(_, staged)| staged.used_at < frame)
            .min_by_key(|(key, staged)| (staged.used_at, digest(key)))
            .map(|(&key, _)| key)
            .ok_or(WgpuRenderError::TargetsBusy)?;
        pending.remove(&oldest);
    }
    Ok(())
}

fn create_image_texture(
    context: &GpuContext,
    work: &mut WgpuNativeWorkStats,
    label: &'static str,
    image: &ImageAsset,
    format: wgpu::TextureFormat,
    layer_count: u32,
) -> Result<wgpu::Texture, WgpuRenderError> {
    let device = context.device();
    let ImageExtent { width, height } = image.extent();
    if width.max(height) > device.limits().max_texture_dimension_2d {
        return Err(WgpuRenderError::Capacity(label));
    }
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            depth_or_array_layers: layer_count,
            ..copy_extent(image.extent(), format)
        },
        mip_level_count: image.mip_level_count(),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    work.created_texture_calls += 1;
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

fn upload_image(
    context: &GpuContext,
    work: &mut WgpuNativeWorkStats,
    label: &'static str,
    image: &ImageAsset,
    format: wgpu::TextureFormat,
    source: Option<&RuntimeAssetSource>,
) -> Result<wgpu::TextureView, WgpuRenderError> {
    let texture = create_image_texture(context, work, label, image, format, 1)?;
    upload_image_layer(context, work, &texture, image, 0, source)?;
    Ok(texture.create_view(&wgpu::TextureViewDescriptor::default()))
}

fn upload_image_layer(
    context: &GpuContext,
    work: &mut WgpuNativeWorkStats,
    texture: &wgpu::Texture,
    image: &ImageAsset,
    layer: u32,
    source: Option<&RuntimeAssetSource>,
) -> Result<(), WgpuRenderError> {
    let format = texture.format();
    let block_bytes = format.block_copy_size(None).expect("sampled color format");
    let (block_width, block_height) = format.block_dimensions();
    for (level, mip) in image.mips().enumerate() {
        let size = copy_extent(mip.extent, format);
        let pitch = size.width / block_width * block_bytes;
        let rows = size.height / block_height;
        let mut row = 0;
        let mut stripe_rows = rows;
        while row < rows {
            let count = stripe_rows.min(rows - row);
            let start = row as usize * pitch as usize;
            let bytes = &mip.bytes[start..start + count as usize * pitch as usize];
            let _staging = match reserve_upload(source, bytes.len()) {
                Err(WgpuRenderError::Capacity(_))
                    if image.format() == ImageFormat::Rgba8 && count > 1 =>
                {
                    // Each queue write copies its source bytes before returning.
                    stripe_rows = count / 2;
                    continue;
                }
                result => result?,
            };
            context.queue().write_texture(
                wgpu::TexelCopyTextureInfo {
                    mip_level: level as u32,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: row * block_height,
                        z: layer,
                    },
                    ..texture.as_image_copy()
                },
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(count),
                },
                wgpu::Extent3d {
                    height: count * block_height,
                    ..size
                },
            );
            work.issued_texture_write_calls += 1;
            row += count;
        }
    }
    Ok(())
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

fn image_format(
    format: ImageFormat,
    color_space: ImageColorSpace,
    bc: bool,
) -> wgpu::TextureFormat {
    match (format, bc) {
        (ImageFormat::Bc4, true) => wgpu::TextureFormat::Bc4RUnorm,
        (ImageFormat::Bc4, false) => wgpu::TextureFormat::R8Unorm,
        (ImageFormat::Bc5, true) => wgpu::TextureFormat::Bc5RgUnorm,
        (ImageFormat::Bc5, false) => wgpu::TextureFormat::Rg8Unorm,
        (ImageFormat::Bc7, true) => match color_space {
            ImageColorSpace::Linear => wgpu::TextureFormat::Bc7RgbaUnorm,
            ImageColorSpace::Srgb => wgpu::TextureFormat::Bc7RgbaUnormSrgb,
        },
        (ImageFormat::Bc7, false) | (ImageFormat::Rgba8, _) => match color_space {
            ImageColorSpace::Linear => wgpu::TextureFormat::Rgba8Unorm,
            ImageColorSpace::Srgb => wgpu::TextureFormat::Rgba8UnormSrgb,
        },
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
mod sampler_tests {
    use nara_asset::image::AnisotropyClamp;

    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn sampler_cache_uses_only_effective_anisotropy() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let mut cache = SamplerCache::new(gpu.device());
        let linear = SamplerDescriptor::LINEAR_CLAMP;
        let anisotropic = SamplerDescriptor {
            anisotropy_clamp: AnisotropyClamp::MAX,
            ..linear
        };
        let sampler = cache.get_or_create(anisotropic).clone();
        assert_ne!(cache.get_or_create(linear), &sampler);
        assert_eq!(cache.get_or_create(anisotropic), &sampler);

        for mixed in [
            SamplerDescriptor {
                min_filter: FilterMode::Nearest,
                ..linear
            },
            SamplerDescriptor {
                mag_filter: FilterMode::Nearest,
                ..linear
            },
            SamplerDescriptor {
                mipmap_filter: MipmapFilterMode::Nearest,
                ..linear
            },
        ] {
            let baseline = cache.get_or_create(mixed).clone();
            assert_eq!(
                cache.get_or_create(SamplerDescriptor {
                    anisotropy_clamp: AnisotropyClamp::MAX,
                    ..mixed
                }),
                &baseline,
            );
        }
        gpu.check_signal(&mut 0).unwrap();
    }
}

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

    pub(crate) fn prune(&mut self, frame: u64, grace_frames: u64) {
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
    capacity: usize,
    entries: HashMap<K, (V, (u64, u128))>,
    sequence: u128,
}

impl<K: Clone + Eq + Hash, V: Clone> CacheEntries<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            sequence: 0,
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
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
        self.entries
            .retain(|key, (_, (frame, _))| keep(key, *frame));
    }

    fn clear(&mut self) {
        self.entries.clear();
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
        let value = create()?;
        if self.capacity != 0 {
            if self.entries.len() == self.capacity
                && let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, used_at))| *used_at)
                    .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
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
mod tests {
    use super::*;

    #[test]
    fn eviction_uses_frame_then_sequence_and_both_hit_paths_refresh_it() {
        let mut cache = CacheEntries::new(3);
        for (key, frame) in [('a', 1), ('b', 2), ('c', 2)] {
            cache.get_or_try_create(key, frame, || Ok(key)).unwrap();
        }

        assert_eq!(cache.resident(&'a', 1), Some('a'));
        assert_eq!(cache.get_or_try_create('b', 2, || Ok('!')).unwrap(), 'b');
        cache.get_or_try_create('d', 2, || Ok('d')).unwrap();
        assert_eq!(cache.get(&'a'), None);

        cache.get_or_try_create('e', 2, || Ok('e')).unwrap();
        assert_eq!(cache.get(&'c'), None);
        assert_eq!(cache.resident(&'b', 2), Some('b'));
        cache.get_or_try_create('f', 2, || Ok('f')).unwrap();
        assert_eq!(cache.get(&'d'), None);
        assert_eq!(cache.get(&'b'), Some(&'b'));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn white_fallback_outlives_asset_eviction_and_checks_the_device_on_hits() {
        let request = || {
            GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .unwrap()
        };
        let gpu = request();
        let other = request();
        let [red, green] = [[255, 0, 0, 255], [0, 255, 0, 255]].map(|pixel| {
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                pixel.to_vec(),
            )
            .unwrap()
        });

        for capacity in [0, 1] {
            let mut cache = GpuImageCache::new(&gpu, "nara_image_cache_test", capacity);
            let mut work = WgpuNativeWorkStats::default();
            let white = cache.white_view(&gpu, &mut work, 1).unwrap();
            cache.view(&gpu, &mut work, &red, 1).unwrap();
            let asset = cache.view(&gpu, &mut work, &green, 1).unwrap();
            assert_eq!(cache.resident_view(Some(red.content_hash())), None);
            assert_eq!(
                cache.resident_view(Some(green.content_hash())),
                (capacity == 1).then_some(&asset),
            );
            let uploaded = work;
            assert!(matches!(
                cache.view(&other, &mut work, &green, 2),
                Err(WgpuRenderError::Validation(_))
            ));
            assert!(matches!(
                cache.white_view(&other, &mut work, 2),
                Err(WgpuRenderError::Validation(_))
            ));
            cache.retain(|_, _| false);
            assert_eq!(cache.resident_view(Some(green.content_hash())), None);
            assert_eq!(cache.resident_view(None), Some(&white));
            assert_eq!(cache.white_view(&gpu, &mut work, 100).unwrap(), white);
            assert_eq!(work, uploaded);

            cache.view(&gpu, &mut work, &green, 100).unwrap();
            cache.clear();
            assert_eq!(cache.resident_view(Some(green.content_hash())), None);
            assert_eq!(cache.resident_view(None), None);
            assert_ne!(cache.white_view(&gpu, &mut work, 101).unwrap(), white);
        }
    }
}
