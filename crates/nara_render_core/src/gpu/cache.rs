use std::{collections::HashMap, hash::Hash};

use nara_asset::image::{
    AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent,
    ImageFormat, SamplerDescriptor,
};

use super::{GpuContext, RenderPassContext, WgpuNativeWorkStats, WgpuRenderError};

mod mesh;
pub use mesh::{GpuMesh, GpuMeshCache, GpuMeshIndexBuffer, GpuMeshUpload};

/// Device-local residency for immutable, single-mip sampled images.
///
/// The content digest includes the extent, format, color space, and pixels. Different asset
/// revisions can share an upload when those match. Returned views retain their textures even
/// after eviction. Treat the backing textures as read-only and let WGPU release them when the
/// last handle and GPU use are gone.
pub struct GpuImageCache {
    device: wgpu::Device,
    label: &'static str,
    images: CacheEntries<ImageContentHash, wgpu::TextureView>,
    white: Option<wgpu::TextureView>,
}

impl GpuImageCache {
    /// `capacity` counts asset views, with zero disabling their retention. The lazily uploaded
    /// white fallback has its own slot.
    pub fn new(device: &wgpu::Device, label: &'static str, capacity: usize) -> Self {
        Self {
            device: device.clone(),
            label,
            images: CacheEntries::new(capacity),
            white: None,
        }
    }

    /// Checks that `device` owns the cached handles.
    pub fn check_device(&self, device: &wgpu::Device) -> Result<(), WgpuRenderError> {
        require_device(&self.device, device)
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
        self.get_or_upload(
            context,
            work,
            image.content_hash(),
            image.extent(),
            image_format(image.format(), image.color_space()),
            image.pixels(),
            frame,
        )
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
        self.get_or_upload(
            context,
            work,
            image.content_hash(),
            image.extent(),
            image_format(image.format(), image.color_space()),
            image.pixels(),
            frame,
        )
    }

    /// Returns or uploads the one-texel linear white fallback, retained until the cache clears.
    pub fn white_view(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        _frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_device(context.device())?;
        if let Some(white) = &self.white {
            return Ok(white.clone());
        }
        let white = upload_image(
            context,
            work,
            self.label,
            ImageExtent::new(1, 1),
            wgpu::TextureFormat::Rgba8Unorm,
            &[255; 4],
        )?;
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

    fn get_or_upload(
        &mut self,
        context: &GpuContext,
        work: &mut WgpuNativeWorkStats,
        hash: ImageContentHash,
        extent: ImageExtent,
        format: wgpu::TextureFormat,
        pixels: &[u8],
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.check_device(context.device())?;
        let label = self.label;
        self.images.get_or_try_create(hash, frame, || {
            upload_image(context, work, label, extent, format, pixels)
        })
    }
}

fn upload_image(
    context: &GpuContext,
    work: &mut WgpuNativeWorkStats,
    label: &'static str,
    extent: ImageExtent,
    format: wgpu::TextureFormat,
    pixels: &[u8],
) -> Result<wgpu::TextureView, WgpuRenderError> {
    let ImageExtent { width, height } = extent;
    let maximum = context.device().limits().max_texture_dimension_2d;
    let row_bytes = width
        .checked_mul(4)
        .filter(|_| width != 0 && height != 0 && width <= maximum && height <= maximum)
        .ok_or(WgpuRenderError::Capacity(label))?;
    if u64::from(row_bytes) * u64::from(height) != pixels.len() as u64 {
        return Err(WgpuRenderError::Validation(format!(
            "{label}: invalid RGBA payload"
        )));
    }
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = super::pass::create_sampled_texture(context.device(), label, size, format);
    work.created_texture_calls += 1;
    context.queue().write_texture(
        texture.as_image_copy(),
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(row_bytes),
            rows_per_image: Some(height),
        },
        size,
    );
    work.issued_texture_write_calls += 1;
    Ok(texture.create_view(&wgpu::TextureViewDescriptor::default()))
}

fn image_format(format: ImageFormat, color_space: ImageColorSpace) -> wgpu::TextureFormat {
    match (format, color_space) {
        (ImageFormat::Rgba8, ImageColorSpace::Linear) => wgpu::TextureFormat::Rgba8Unorm,
        (ImageFormat::Rgba8, ImageColorSpace::Srgb) => wgpu::TextureFormat::Rgba8UnormSrgb,
    }
}

/// Device-local samplers keyed by Nara's asset sampler descriptor.
/// The descriptor has 72 possible values, which bounds the cache.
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
        self.entries.entry(descriptor).or_insert_with(|| {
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
                mipmap_filter: match descriptor.mipmap_filter {
                    FilterMode::Nearest => wgpu::MipmapFilterMode::Nearest,
                    FilterMode::Linear => wgpu::MipmapFilterMode::Linear,
                },
                ..Default::default()
            })
        })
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
        let (value, used_at) = self.entries.get_mut(key)?;
        self.sequence += 1;
        *used_at = (frame, self.sequence);
        Some(value.clone())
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
        Err(WgpuRenderError::Validation(
            "GPU cache belongs to a different device".into(),
        ))
    }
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
            let mut cache = GpuImageCache::new(gpu.device(), "nara_image_cache_test", capacity);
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
