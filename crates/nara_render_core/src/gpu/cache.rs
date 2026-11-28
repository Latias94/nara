use std::{collections::HashMap, hash::Hash};

use nara_asset::image::{
    AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent,
    ImageFormat, SamplerDescriptor,
};

use super::{RenderPassContext, WgpuNativeWorkStats, WgpuRenderError};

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
    images: CacheEntries<Option<ImageContentHash>, wgpu::TextureView>,
}

impl GpuImageCache {
    /// `capacity` counts cached views, including the fallback white view. Zero disables retention.
    pub fn new(device: &wgpu::Device, label: &'static str, capacity: usize) -> Self {
        Self {
            device: device.clone(),
            label,
            images: CacheEntries::new(capacity),
        }
    }

    /// Returns or uploads a view. Use an increasing frame counter to age entries.
    pub fn view(
        &mut self,
        queue: &wgpu::Queue,
        work: &mut WgpuNativeWorkStats,
        image: &ImageAsset,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.get_or_upload(
            queue,
            work,
            Some(image.content_hash()),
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
        queue: &wgpu::Queue,
        work: &mut WgpuNativeWorkStats,
        image: &crate::image::PreparedImageResource,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.get_or_upload(
            queue,
            work,
            Some(image.content_hash()),
            image.extent(),
            image_format(image.format(), image.color_space()),
            image.pixels(),
            frame,
        )
    }

    /// Returns or uploads the one-texel linear white fallback.
    pub fn white_view(
        &mut self,
        queue: &wgpu::Queue,
        work: &mut WgpuNativeWorkStats,
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.get_or_upload(
            queue,
            work,
            None,
            ImageExtent::new(1, 1),
            wgpu::TextureFormat::Rgba8Unorm,
            &[255; 4],
            frame,
        )
    }

    /// Examines a resident view without updating its last-used frame. `None` selects white.
    pub fn resident_view(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        self.images.entries.get(&hash).map(|(view, _)| view)
    }

    /// Retains views by content and last-used frame. A `None` key denotes white.
    /// The cache owner sets this policy for every consumer of the cache.
    pub fn retain(&mut self, mut keep: impl FnMut(Option<ImageContentHash>, u64) -> bool) {
        self.images
            .entries
            .retain(|hash, (_, frame)| keep(*hash, *frame));
    }

    fn get_or_upload(
        &mut self,
        queue: &wgpu::Queue,
        work: &mut WgpuNativeWorkStats,
        hash: Option<ImageContentHash>,
        extent: ImageExtent,
        format: wgpu::TextureFormat,
        pixels: &[u8],
        frame: u64,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let label = self.label;
        self.images.get_or_try_create(hash, frame, || {
            let ImageExtent { width, height } = extent;
            let maximum = self.device.limits().max_texture_dimension_2d;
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
            let texture = super::pass::create_sampled_texture(&self.device, label, size, format);
            work.created_texture_calls += 1;
            queue.write_texture(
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
        })
    }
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
/// target formats, and sample count. At capacity, the least recently used frame is evicted.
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

    /// Runs `create` on a miss with the owning device. Errors leave existing entries intact.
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
    entries: HashMap<K, (V, u64)>,
}

impl<K: Clone + Eq + Hash, V: Clone> CacheEntries<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
        }
    }

    fn get_or_try_create(
        &mut self,
        key: K,
        frame: u64,
        create: impl FnOnce() -> Result<V, WgpuRenderError>,
    ) -> Result<V, WgpuRenderError> {
        if let Some((value, used_at)) = self.entries.get_mut(&key) {
            *used_at = frame;
            return Ok(value.clone());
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
            self.entries.insert(key, (value.clone(), frame));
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
