use std::{borrow::Cow, collections::HashMap, hash::Hash};

use nara_asset::image::{
    AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent,
    ImageFormat, MipmapFilterMode, SamplerDescriptor,
};

use super::{GpuContext, RenderPassContext, WgpuNativeWorkStats, WgpuRenderError};

mod bc;
#[cfg(all(test, not(target_family = "wasm")))]
mod image_tests;
mod mesh;
pub use mesh::{GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload};

/// Device-local residency for immutable sampled images.
///
/// The content digest includes the extent, format, color space, and pixels. Different asset
/// revisions can share an upload when those match. Returned views retain their textures even
/// after eviction. Treat the backing textures as read-only and let WGPU release them when the
/// last handle and GPU use are gone.
pub struct GpuImageCache {
    instance: wgpu::Instance,
    device: wgpu::Device,
    label: &'static str,
    images: CacheEntries<ImageContentHash, wgpu::TextureView>,
    white: Option<wgpu::TextureView>,
}

impl GpuImageCache {
    /// `capacity` counts asset views, with zero disabling their retention. The lazily uploaded
    /// white fallback has its own slot.
    pub fn new(context: &GpuContext, label: &'static str, capacity: usize) -> Self {
        Self {
            instance: context.instance().clone(),
            device: context.device().clone(),
            label,
            images: CacheEntries::new(capacity),
            white: None,
        }
    }

    /// Checks instance and device identity before returning device-local views.
    pub fn check_device(&self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        if self.instance != *context.instance() {
            return Err(different_device());
        }
        require_device(&self.device, context.device())
    }

    /// Releases cached asset and fallback views. The cache stays bound to its original device.
    pub fn clear(&mut self) {
        self.images.clear();
        self.white = None;
    }

    /// Returns or uploads a view. Use an increasing frame counter to age entries.
    pub fn view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_device(context)?;
        let label = self.label;
        self.images
            .get_or_try_create(image.content_hash(), frame, || {
                upload_image(context, work, label, image)
            })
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
        self.check_device(context)?;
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
        let white = upload_image(context, work, self.label, &image)?;
        self.white = Some(white.clone());
        Ok(white)
    }

    /// Examines a resident view without marking it as used. `None` selects white.
    pub fn resident_view(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        match hash {
            Some(hash) => self.images.get(&hash),
            None => self.white.as_ref(),
        }
    }

    /// Retains asset views by content and last-used frame. The predicate sees `Some(hash)` for
    /// each asset view. The white fallback stays resident independently of this policy.
    pub fn retain(&mut self, mut keep: impl FnMut(Option<ImageContentHash>, u64) -> bool) {
        self.images.retain(|hash, frame| keep(Some(*hash), frame));
    }
}

fn upload_image(
    context: &GpuContext,
    work: &mut WgpuNativeWorkStats,
    label: &'static str,
    image: &ImageAsset,
) -> Result<wgpu::TextureView, WgpuRenderError> {
    let device = context.device();
    let ImageExtent { width, height } = image.extent();
    if width.max(height) > device.limits().max_texture_dimension_2d {
        return Err(WgpuRenderError::Capacity(label));
    }
    let bc = device
        .features()
        .contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
    let format = image_format(image.format(), image.color_space(), bc);
    let block_bytes = format.block_copy_size(None).expect("sampled color format");
    let (block_width, block_height) = format.block_dimensions();
    let copy_extent = |extent: ImageExtent| {
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        }
        .physical_size(format)
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: copy_extent(image.extent()),
        mip_level_count: image.mip_level_count(),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    work.created_texture_calls += 1;
    for (level, mip) in image.mips().enumerate() {
        let bytes = if !bc && image.format() != ImageFormat::Rgba8 {
            Cow::Owned(bc::expand(image.format(), mip)?)
        } else {
            Cow::Borrowed(mip.bytes)
        };
        let size = copy_extent(mip.extent);
        context.queue().write_texture(
            wgpu::TexelCopyTextureInfo {
                mip_level: level as u32,
                ..texture.as_image_copy()
            },
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.width / block_width * block_bytes),
                rows_per_image: Some(size.height / block_height),
            },
            size,
        );
        work.issued_texture_write_calls += 1;
    }
    Ok(texture.create_view(&wgpu::TextureViewDescriptor::default()))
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

    #[cfg(target_family = "wasm")]
    pub(crate) fn resident(&mut self, key: &K, frame: u64) -> Option<(wgpu::RenderPipeline, T)> {
        self.pipelines.resident(key, frame)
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
