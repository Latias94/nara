use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::Extent2d;

use super::{GpuContext, GpuEpoch, RenderTargetView, WgpuNativeWorkStats, WgpuRenderError};

const MAX_IDLE_TEXTURES: usize = 24;
const MAX_ACTIVE_TEXTURES: usize = 24;

/// Cumulative checkout statistics for pooled render targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureCacheStats {
    pub created: u64,
    pub reused: u64,
    pub idle: usize,
}

/// The complete creation descriptor for a reusable transient texture and its default view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PooledTextureDescriptor {
    pub size: wgpu::Extent3d,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
    pub dimension: wgpu::TextureDimension,
    /// `None` selects WGPU's default view dimension for the texture.
    pub view_dimension: Option<wgpu::TextureViewDimension>,
    pub view_aspect: wgpu::TextureAspect,
    pub sample_count: u32,
    pub mip_level_count: u32,
}

impl PooledTextureDescriptor {
    #[must_use]
    pub const fn target(extent: Extent2d, format: wgpu::TextureFormat) -> Self {
        Self {
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                .union(wgpu::TextureUsages::TEXTURE_BINDING)
                .union(wgpu::TextureUsages::COPY_SRC),
            dimension: wgpu::TextureDimension::D2,
            view_dimension: Some(wgpu::TextureViewDimension::D2),
            view_aspect: wgpu::TextureAspect::All,
            sample_count: 1,
            mip_level_count: 1,
        }
    }

    /// Resolves an omitted view dimension before comparing or storing the descriptor.
    pub(super) fn normalized(mut self) -> Self {
        self.view_dimension = Some(self.resolved_view_dimension());
        self
    }

    /// `COPY_DST` allows queue writes, which run before the whole submission.
    /// These textures may be reused after completion, not within the same submission.
    pub(super) fn can_alias(&self) -> bool {
        !self.usage.contains(wgpu::TextureUsages::COPY_DST)
    }

    fn resolved_view_dimension(self) -> wgpu::TextureViewDimension {
        use wgpu::{TextureDimension, TextureViewDimension};

        self.view_dimension.unwrap_or(match self.dimension {
            TextureDimension::D1 => TextureViewDimension::D1,
            TextureDimension::D2 if self.size.depth_or_array_layers == 1 => {
                TextureViewDimension::D2
            }
            TextureDimension::D2 => TextureViewDimension::D2Array,
            TextureDimension::D3 => TextureViewDimension::D3,
        })
    }

    pub(super) fn validate_on(self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        let device = context.device();
        let features = device.features();
        let adapter = context.adapter();
        // Match WGPU's selection between the backend and WebGPU format tables.
        let adapter_formats = features
            .contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
            || !adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::WEBGPU_TEXTURE_FORMAT_SUPPORT);
        self.validate(device.limits(), features, |format| {
            if adapter_formats {
                adapter.get_texture_format_features(format)
            } else {
                format.guaranteed_format_features(features)
            }
        })
    }

    fn validate(
        self,
        limits: wgpu::Limits,
        device_features: wgpu::Features,
        query_format: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> Result<(), WgpuRenderError> {
        use wgpu::TextureDimension::{D1, D2, D3};
        use wgpu::{TextureUsages, TextureViewDimension};

        let size = self.size;
        let allowed = match self.dimension {
            D1 => {
                size.width <= limits.max_texture_dimension_1d
                    && size.height == 1
                    && size.depth_or_array_layers == 1
            }
            D2 => {
                size.width.max(size.height) <= limits.max_texture_dimension_2d
                    && size.depth_or_array_layers <= limits.max_texture_array_layers
            }
            D3 => {
                size.width.max(size.height).max(size.depth_or_array_layers)
                    <= limits.max_texture_dimension_3d
            }
        };
        if !allowed || size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
            return Err(WgpuRenderError::Capacity("pooled texture extent"));
        }
        if (self.dimension != D2 && self.format.is_depth_stencil_format())
            || (self.dimension == D1
                && (self.format.is_compressed()
                    || self.usage.contains(TextureUsages::RENDER_ATTACHMENT)))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture dimension is incompatible with its format or usage",
            ));
        }
        if !device_features.contains(self.format.required_features()) {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture format requires features not enabled on the device",
            ));
        }
        let format = query_format(self.format);
        if self.mip_level_count == 0
            || self.mip_level_count > size.max_mips(self.dimension)
            || !format.flags.sample_count_supported(self.sample_count)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid pooled texture mip or sample count",
            ));
        }
        let (mut width_multiple, mut height_multiple) = if self.format.is_compressed() {
            self.format.block_dimensions()
        } else {
            self.format.size_multiple_requirement()
        };
        if self.format.is_multi_planar_format() {
            width_multiple <<= self.mip_level_count - 1;
            height_multiple <<= self.mip_level_count - 1;
        }
        if !size.width.is_multiple_of(width_multiple)
            || !size.height.is_multiple_of(height_multiple)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture extent is incompatible with its format",
            ));
        }
        let usage_supported = !self.usage.is_empty()
            && match self.format.planes() {
                // WGPU requires each plane's format to support the requested usage.
                Some(planes) => (0..planes).all(|plane| {
                    wgpu::TextureAspect::from_plane(plane)
                        .and_then(|aspect| self.format.aspect_specific_format(aspect))
                        .is_some_and(|format| {
                            device_features.contains(format.required_features())
                                && query_format(format).allowed_usages.contains(self.usage)
                        })
                }),
                None => format.allowed_usages.contains(self.usage),
            };
        if !usage_supported {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid pooled texture usage",
            ));
        }
        if self.usage.contains(TextureUsages::TRANSIENT_ATTACHMENT)
            && (self.dimension != D2
                || self.mip_level_count != 1
                || size.depth_or_array_layers != 1
                || self.usage
                    != TextureUsages::TRANSIENT_ATTACHMENT | TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "transient attachments require a single-mip, single-layer 2D render attachment",
            ));
        }

        let view_dimension = self.resolved_view_dimension();
        if self.sample_count > 1
            && (self.dimension != D2
                || view_dimension != TextureViewDimension::D2
                || self.mip_level_count != 1
                || size.depth_or_array_layers != 1
                || self.usage.contains(TextureUsages::STORAGE_BINDING)
                || !self.usage.contains(TextureUsages::RENDER_ATTACHMENT))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "multisampling requires a single-mip, single-layer 2D render attachment without storage usage",
            ));
        }
        if view_dimension.compatible_texture_dimension() != self.dimension {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled view dimension is incompatible with its texture",
            ));
        }
        let valid_cube = match view_dimension {
            TextureViewDimension::Cube => {
                size.width == size.height && size.depth_or_array_layers == 6
            }
            TextureViewDimension::CubeArray => {
                size.width == size.height && size.depth_or_array_layers.is_multiple_of(6)
            }
            _ => true,
        };
        if !valid_cube {
            return Err(WgpuRenderError::InvalidTarget(
                "cubemap views require square faces and six layers per cube",
            ));
        }
        if self
            .format
            .aspect_specific_format(self.view_aspect)
            .is_none()
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled view aspect is incompatible with its texture format",
            ));
        }
        Ok(())
    }
}

fn estimated_allocation_bytes(descriptor: &wgpu::TextureDescriptor<'_>) -> u64 {
    (0..descriptor.mip_level_count)
        .filter_map(|mip| descriptor.mip_level_size(mip))
        .map(|size| descriptor.format.theoretical_memory_footprint(size))
        .fold(0, u64::saturating_add)
        .saturating_mul(u64::from(descriptor.sample_count))
}

#[derive(Debug)]
struct CachedTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    residency: OnceLock<Arc<()>>,
    descriptor: PooledTextureDescriptor,
    estimated_bytes: u64,
}

#[derive(Debug)]
struct TexturePool {
    epoch: Option<GpuEpoch>,
    textures: VecDeque<CachedTexture>,
    idle_budget_bytes: u64,
    max_idle_textures: usize,
    max_active: usize,
    active: usize,
    created: u64,
    reused: u64,
}

impl Default for TexturePool {
    fn default() -> Self {
        Self {
            epoch: None,
            textures: VecDeque::new(),
            idle_budget_bytes: 0,
            max_idle_textures: MAX_IDLE_TEXTURES,
            max_active: MAX_ACTIVE_TEXTURES,
            active: 0,
            created: 0,
            reused: 0,
        }
    }
}

impl TexturePool {
    fn estimated_idle_bytes(&self) -> u64 {
        // Admission bounds this sum by the previous budget.
        self.textures
            .iter()
            .map(|texture| texture.estimated_bytes)
            .sum()
    }

    fn trim_idle(&mut self, budget_bytes: u64, retired: &mut Vec<CachedTexture>) {
        let mut idle_bytes = self.estimated_idle_bytes();
        while idle_bytes > budget_bytes {
            let Some(oldest) = self.textures.pop_front() else {
                break;
            };
            idle_bytes -= oldest.estimated_bytes;
            retired.push(oldest);
        }
    }
}

pub struct TextureCache(Arc<Mutex<TexturePool>>);

impl Default for TextureCache {
    fn default() -> Self {
        Self::with_idle_budget_bytes(Self::DEFAULT_IDLE_BUDGET_BYTES)
    }
}

impl TextureCache {
    pub const MAX_ACTIVE: usize = MAX_ACTIVE_TEXTURES;
    pub const DEFAULT_IDLE_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

    /// Creates a cache with a byte budget for the estimated backing memory of idle textures.
    #[must_use]
    pub fn with_idle_budget_bytes(budget_bytes: u64) -> Self {
        Self::with_limits(budget_bytes, MAX_ACTIVE_TEXTURES)
    }

    pub(super) fn with_max_active(max_active: usize) -> Self {
        Self::with_limits(Self::DEFAULT_IDLE_BUDGET_BYTES, max_active.max(2))
    }

    fn with_limits(budget_bytes: u64, max_active: usize) -> Self {
        Self(Arc::new(Mutex::new(TexturePool {
            idle_budget_bytes: budget_bytes,
            max_idle_textures: max_active.max(MAX_IDLE_TEXTURES),
            max_active,
            ..TexturePool::default()
        })))
    }

    /// Changes the idle byte budget and immediately evicts the oldest entries as needed.
    pub fn set_idle_budget_bytes(&self, budget_bytes: u64) {
        let mut retired = Vec::new();
        let mut pool = self.0.lock().unwrap_or_else(|error| error.into_inner());
        pool.idle_budget_bytes = budget_bytes;
        pool.trim_idle(budget_bytes, &mut retired);
    }

    pub(super) fn reset(&mut self) {
        let (budget, max_active) = {
            let pool = self.0.lock().unwrap_or_else(|error| error.into_inner());
            (pool.idle_budget_bytes, pool.max_active)
        };
        *self = Self::with_limits(budget, max_active);
    }

    pub fn stats(&self) -> TextureCacheStats {
        let idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
        TextureCacheStats {
            created: idle.created,
            reused: idle.reused,
            idle: idle.textures.len(),
        }
    }

    /// Estimated backing memory available for reuse in this texture pool.
    pub fn estimated_idle_bytes(&self) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .estimated_idle_bytes()
    }

    /// Check room for a frame's leases before acquiring any of them. Only the renderer acquires
    /// leases. The epoch owner returns completed leases before recording the next frame.
    pub fn check_available(&self, count: usize) -> Result<(), WgpuRenderError> {
        let pool = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if count > pool.max_active {
            return Err(WgpuRenderError::Capacity("render frame texture leases"));
        }
        if count > pool.max_active - pool.active {
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }

    /// Leases a texture from this device's pool with the requested view dimension and aspect.
    pub fn acquire(
        &self,
        context: &GpuContext,
        descriptor: PooledTextureDescriptor,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        context.callbacks().check_live()?;
        let device = context.device();
        let epoch = context.epoch();
        let descriptor = descriptor.normalized();
        let cached = {
            let mut idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
            check_pool(&idle, epoch)?;
            let cached = idle
                .textures
                .iter()
                .rposition(|entry| entry.descriptor == descriptor)
                .and_then(|index| idle.textures.remove(index));
            if cached.is_some() {
                idle.reused += 1;
                idle.active += 1;
            }
            cached
        };
        let cached = if let Some(cached) = cached {
            cached
        } else {
            descriptor.validate_on(context)?;
            {
                let mut idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
                check_pool(&idle, epoch)?;
                idle.epoch = Some(epoch);
                idle.active += 1;
                idle.created += 1;
            }
            let allocation = wgpu::TextureDescriptor {
                label: Some("nara_render_target"),
                size: descriptor.size,
                mip_level_count: descriptor.mip_level_count,
                sample_count: descriptor.sample_count,
                dimension: descriptor.dimension,
                format: descriptor.format,
                usage: descriptor.usage,
                view_formats: &[],
            };
            let texture = device.create_texture(&allocation);
            work.created_texture_calls += 1;
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: descriptor.view_dimension,
                aspect: descriptor.view_aspect,
                ..Default::default()
            });
            CachedTexture {
                texture,
                view,
                residency: OnceLock::new(),
                descriptor,
                estimated_bytes: estimated_allocation_bytes(&allocation),
            }
        };
        Ok(Arc::new(TextureLease {
            cache: Arc::downgrade(&self.0),
            unavailable: Arc::clone(context.unavailable_signal()),
            retirement: Arc::downgrade(&context.callbacks().ingress),
            discarded: AtomicBool::new(false),
            cached: Some(cached),
        }))
    }
}

fn check_pool(pool: &TexturePool, epoch: GpuEpoch) -> Result<(), WgpuRenderError> {
    if pool.epoch.is_some_and(|owner| owner != epoch) {
        return Err(WgpuRenderError::InvalidTarget(
            "texture pool belongs to another device",
        ));
    }
    if pool.active >= pool.max_active {
        return Err(WgpuRenderError::TargetsBusy);
    }
    Ok(())
}

/// The producer and any sampling consumers hold the same lease through their submissions.
pub struct TextureLease {
    cache: Weak<Mutex<TexturePool>>,
    unavailable: Arc<AtomicBool>,
    retirement: Weak<super::work::CallbackIngress>,
    discarded: AtomicBool,
    cached: Option<CachedTexture>,
}

impl std::fmt::Debug for TextureLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextureLease")
            .field("cached", &self.cached)
            .finish_non_exhaustive()
    }
}

impl TextureLease {
    /// Returns the creation descriptor with its view dimension resolved.
    pub fn descriptor(&self) -> PooledTextureDescriptor {
        self.cached
            .as_ref()
            .expect("texture lease is live")
            .descriptor
    }

    pub fn target(&self) -> RenderTargetView<'_> {
        let entry = self.cached.as_ref().expect("texture lease is live");
        RenderTargetView {
            view: &entry.view,
            extent: Extent2d {
                width: entry.descriptor.size.width,
                height: entry.descriptor.size.height,
            },
            format: entry.descriptor.format,
        }
    }

    pub fn texture(&self) -> Option<&wgpu::Texture> {
        self.is_live()
            .then(|| &self.cached.as_ref().expect("texture lease is live").texture)
    }

    fn is_live(&self) -> bool {
        !self.unavailable.load(Ordering::Acquire) && !self.discarded.load(Ordering::Acquire)
    }

    pub(super) fn is_live_on(&self, context: &GpuContext) -> bool {
        Arc::ptr_eq(&self.unavailable, context.unavailable_signal()) && self.is_live()
    }

    pub(super) fn weak_residency(&self) -> Weak<()> {
        if !self.is_live() {
            return Weak::new();
        }
        let entry = self.cached.as_ref().expect("texture lease is live");
        Arc::downgrade(entry.residency.get_or_init(|| Arc::new(())))
    }

    pub fn discard(&self) {
        self.discarded.store(true, Ordering::Release);
    }
}

impl Drop for TextureLease {
    fn drop(&mut self) {
        let Some(texture) = self.cached.take() else {
            return;
        };
        let mut retired = Vec::new();
        let mut texture = Some(texture);
        if let Some(cache) = self.cache.upgrade() {
            let mut idle = cache.lock().unwrap_or_else(|error| error.into_inner());
            idle.active -= 1;
            if self.is_live()
                && let Some(remaining) = idle
                    .idle_budget_bytes
                    .checked_sub(texture.as_ref().unwrap().estimated_bytes)
            {
                if idle.textures.len() == idle.max_idle_textures {
                    retired.extend(idle.textures.pop_front());
                }
                idle.trim_idle(remaining, &mut retired);
                idle.textures.extend(texture.take());
            }
        }
        retired.extend(texture);
        if retired.is_empty() {
            return;
        }
        for texture in &mut retired {
            texture.residency.take();
        }
        if let Some(owner) = self.retirement.upgrade() {
            owner.retire_resource(Box::new(retired));
        } else {
            super::work::retire_on_worker(retired);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::{
        TextureAspect, TextureDimension, TextureFormat, TextureUsages, TextureViewDimension,
    };

    fn target() -> PooledTextureDescriptor {
        PooledTextureDescriptor::target(Extent2d::new(8, 8).unwrap(), TextureFormat::Rgba8Unorm)
    }

    fn validate(descriptor: PooledTextureDescriptor) -> Result<(), WgpuRenderError> {
        let features = wgpu::Features::empty();
        descriptor.validate(wgpu::Limits::default(), features, |format| {
            format.guaranteed_format_features(features)
        })
    }

    #[test]
    fn normalizes_implicit_view_dimensions() {
        let target = target();
        for (dimension, layers, view) in [
            (TextureDimension::D1, 1, TextureViewDimension::D1),
            (TextureDimension::D2, 1, TextureViewDimension::D2),
            (TextureDimension::D2, 6, TextureViewDimension::D2Array),
            (TextureDimension::D3, 8, TextureViewDimension::D3),
        ] {
            let implicit = PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    height: 1,
                    depth_or_array_layers: layers,
                    ..target.size
                },
                usage: TextureUsages::TEXTURE_BINDING,
                dimension,
                view_dimension: None,
                ..target
            };
            let explicit = PooledTextureDescriptor {
                view_dimension: Some(view),
                ..implicit
            };
            assert_eq!(implicit.normalized(), explicit);
            assert_eq!(explicit.normalized(), explicit);
        }
        let single_layer_array = PooledTextureDescriptor {
            view_dimension: Some(TextureViewDimension::D2Array),
            ..target
        };
        assert_eq!(single_layer_array.normalized(), single_layer_array);
    }

    #[test]
    fn rejects_invalid_multisample_and_usage_combinations() {
        let target = target();
        let msaa = PooledTextureDescriptor {
            sample_count: 4,
            ..target
        };
        assert!(validate(msaa).is_ok());
        for invalid in [
            PooledTextureDescriptor {
                sample_count: 3,
                ..msaa
            },
            PooledTextureDescriptor {
                sample_count: 8,
                ..msaa
            },
            PooledTextureDescriptor {
                format: TextureFormat::Rgba32Float,
                ..msaa
            },
            PooledTextureDescriptor {
                mip_level_count: 2,
                ..msaa
            },
            PooledTextureDescriptor {
                dimension: TextureDimension::D3,
                view_dimension: Some(TextureViewDimension::D3),
                ..msaa
            },
            PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    depth_or_array_layers: 2,
                    ..target.size
                },
                ..msaa
            },
            PooledTextureDescriptor {
                view_dimension: Some(TextureViewDimension::D2Array),
                ..msaa
            },
            PooledTextureDescriptor {
                usage: msaa.usage | TextureUsages::STORAGE_BINDING,
                ..msaa
            },
            PooledTextureDescriptor {
                usage: TextureUsages::TEXTURE_BINDING,
                ..msaa
            },
            PooledTextureDescriptor {
                usage: TextureUsages::empty(),
                ..target
            },
        ] {
            assert!(
                matches!(validate(invalid), Err(WgpuRenderError::InvalidTarget(_))),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn rejects_unavailable_formats_and_format_specific_usages() {
        let compressed = PooledTextureDescriptor {
            format: TextureFormat::Bc1RgbaUnorm,
            usage: TextureUsages::TEXTURE_BINDING,
            ..target()
        };
        assert!(matches!(
            validate(compressed),
            Err(WgpuRenderError::InvalidTarget(_))
        ));

        let storage = PooledTextureDescriptor {
            usage: TextureUsages::STORAGE_BINDING,
            ..target()
        };
        assert!(validate(storage).is_ok());
        assert!(matches!(
            validate(PooledTextureDescriptor {
                format: TextureFormat::Rgba8UnormSrgb,
                ..storage
            }),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
    }

    #[test]
    fn rejects_incompatible_dimensions_and_multiplanar_mip_extents() {
        let target = target();
        for invalid in [
            PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    height: 1,
                    ..target.size
                },
                dimension: TextureDimension::D1,
                view_dimension: Some(TextureViewDimension::D1),
                ..target
            },
            PooledTextureDescriptor {
                format: TextureFormat::Depth32Float,
                dimension: TextureDimension::D3,
                view_dimension: Some(TextureViewDimension::D3),
                ..target
            },
        ] {
            assert!(matches!(
                validate(invalid),
                Err(WgpuRenderError::InvalidTarget(_))
            ));
        }

        let features = wgpu::Features::TEXTURE_FORMAT_NV12;
        for (width, valid) in [(8, true), (6, false), (7, false)] {
            let descriptor = PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    width,
                    ..target.size
                },
                format: TextureFormat::NV12,
                view_aspect: TextureAspect::Plane0,
                usage: TextureUsages::TEXTURE_BINDING,
                mip_level_count: 2,
                ..target
            };
            assert_eq!(
                descriptor
                    .validate(wgpu::Limits::default(), features, |format| {
                        format.guaranteed_format_features(features)
                    })
                    .is_ok(),
                valid,
                "{descriptor:?}"
            );
        }
    }

    #[test]
    fn validates_cube_views_and_texture_aspects() {
        let target = target();
        for (view, width, layers, valid) in [
            (TextureViewDimension::Cube, 8, 6, true),
            (TextureViewDimension::Cube, 4, 6, false),
            (TextureViewDimension::Cube, 8, 12, false),
            (TextureViewDimension::CubeArray, 8, 12, true),
            (TextureViewDimension::CubeArray, 4, 12, false),
            (TextureViewDimension::CubeArray, 8, 7, false),
            (TextureViewDimension::D3, 8, 1, false),
        ] {
            let descriptor = PooledTextureDescriptor {
                size: wgpu::Extent3d {
                    width,
                    depth_or_array_layers: layers,
                    ..target.size
                },
                usage: TextureUsages::TEXTURE_BINDING,
                view_dimension: Some(view),
                ..target
            };
            assert_eq!(validate(descriptor).is_ok(), valid, "{descriptor:?}");
        }

        let depth_view = PooledTextureDescriptor {
            view_aspect: TextureAspect::DepthOnly,
            ..target
        };
        assert!(matches!(
            validate(depth_view),
            Err(WgpuRenderError::InvalidTarget(_))
        ));
        let depth_view = PooledTextureDescriptor {
            format: TextureFormat::Depth24PlusStencil8,
            ..depth_view
        };
        assert!(validate(depth_view).is_ok());
    }

    #[test]
    fn byte_estimate_counts_whole_blocks_across_mips_layers_and_samples() {
        let compressed = wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 12,
                height: 12,
                depth_or_array_layers: 2,
            },
            mip_level_count: 4,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Bc1RgbaUnorm,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        assert_eq!(
            estimated_allocation_bytes(&compressed),
            (9 + 4 + 1 + 1) * 2 * 8
        );

        let msaa = wgpu::TextureDescriptor {
            size: target().size,
            mip_level_count: 1,
            sample_count: 4,
            format: TextureFormat::Rgba16Float,
            usage: TextureUsages::RENDER_ATTACHMENT,
            ..compressed
        };
        assert_eq!(estimated_allocation_bytes(&msaa), 8 * 8 * 8 * 4);
    }

    #[cfg(not(target_family = "wasm"))]
    fn gpu() -> GpuContext {
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap()
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn multisampling_uses_enabled_adapter_specific_sample_counts() {
        let default_context = gpu();
        let feature = wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        if !default_context.adapter().features().contains(feature) {
            return;
        }
        let context = GpuContext::request_with_requirements(
            default_context.instance().clone(),
            None,
            super::super::GpuDeviceRequirements {
                required_features: feature,
                ..Default::default()
            },
        )
        .unwrap();
        let target = target();
        let flags = context
            .adapter()
            .get_texture_format_features(target.format)
            .flags;
        let cache = TextureCache::default();
        let mut work = WgpuNativeWorkStats::default();
        for sample_count in [2, 4, 8, 16] {
            let result = cache.acquire(
                &context,
                PooledTextureDescriptor {
                    sample_count,
                    usage: TextureUsages::RENDER_ATTACHMENT,
                    ..target
                },
                &mut work,
            );
            if flags.sample_count_supported(sample_count) {
                assert!(result.is_ok(), "{sample_count} samples: {result:?}");
            } else {
                assert!(matches!(result, Err(WgpuRenderError::InvalidTarget(_))));
            }
        }
        context.check_signal(&mut 0).unwrap();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn reuses_implicit_and_explicit_views_but_distinguishes_aspects() {
        let context = gpu();
        let cache = TextureCache::default();
        let mut work = WgpuNativeWorkStats::default();
        let implicit = PooledTextureDescriptor {
            format: TextureFormat::Depth24PlusStencil8,
            usage: TextureUsages::TEXTURE_BINDING,
            view_dimension: None,
            ..target()
        };
        let lease = cache.acquire(&context, implicit, &mut work).unwrap();
        let all_aspects = lease.target().view.clone();
        drop(lease);

        let explicit = PooledTextureDescriptor {
            view_dimension: Some(TextureViewDimension::D2),
            ..implicit
        };
        let lease = cache.acquire(&context, explicit, &mut work).unwrap();
        assert_eq!(lease.descriptor(), explicit);
        assert_eq!(lease.target().view, &all_aspects);
        assert_eq!(work.created_texture_calls, 1);
        drop(lease);

        let depth = PooledTextureDescriptor {
            view_aspect: TextureAspect::DepthOnly,
            ..explicit
        };
        let lease = cache.acquire(&context, depth, &mut work).unwrap();
        assert_ne!(lease.target().view, &all_aspects);
        let layout = context
            .device()
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });
        let _group = context
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(lease.target().view),
                }],
            });
        context.check_signal(&mut 0).unwrap();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn idle_byte_budget_evicts_oldest_and_skips_oversized_leases() {
        const MSAA_BYTES: u64 = 8 * 8 * 4 * 4;
        const HDR_MIP_BYTES: u64 = (8 * 8 + 4 * 4) * 8;

        let context = gpu();
        let cache = TextureCache::with_idle_budget_bytes(MSAA_BYTES + HDR_MIP_BYTES);
        let mut work = WgpuNativeWorkStats::default();
        let target = target();
        let hdr = PooledTextureDescriptor {
            format: TextureFormat::Rgba16Float,
            mip_level_count: 2,
            ..target
        };
        let msaa = PooledTextureDescriptor {
            usage: TextureUsages::RENDER_ATTACHMENT,
            sample_count: 4,
            ..target
        };

        for descriptor in [target, hdr, msaa] {
            drop(cache.acquire(&context, descriptor, &mut work).unwrap());
        }
        assert_eq!(cache.stats().idle, 2);
        for descriptor in [hdr, msaa] {
            drop(cache.acquire(&context, descriptor, &mut work).unwrap());
        }
        assert_eq!(work.created_texture_calls, 3);

        cache.set_idle_budget_bytes(MSAA_BYTES);
        assert_eq!(cache.stats().idle, 1);
        let active = cache.acquire(&context, msaa, &mut work).unwrap();
        assert_eq!(work.created_texture_calls, 3);
        drop(cache.acquire(&context, target, &mut work).unwrap());
        cache.set_idle_budget_bytes(8 * 8 * 4);
        drop(active);
        assert_eq!(cache.stats().idle, 1);
        assert_eq!(work.created_texture_calls, 4);

        cache.set_idle_budget_bytes(0);
        assert_eq!(cache.stats().idle, 0);
        context.check_signal(&mut 0).unwrap();
    }
}
