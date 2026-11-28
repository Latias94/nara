use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::Extent2d;

use super::{GpuContext, RenderTargetView, WgpuNativeWorkStats, WgpuRenderError};

const MAX_IDLE_TEXTURES: usize = 24;
// Offscreen Bloom uses a full-size scene and output plus two half-size targets per frame.
// Two 3840 × 2160 frames need 41,472,000 pixels. One 5120 × 2880 frame needs 36,864,000.
const MAX_IDLE_PIXELS: u64 = 40 * 1024 * 1024;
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
    pub view_dimension: Option<wgpu::TextureViewDimension>,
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
            sample_count: 1,
            mip_level_count: 1,
        }
    }

    fn validate(self, limits: wgpu::Limits) -> Result<(), WgpuRenderError> {
        use wgpu::TextureDimension::{D1, D2, D3};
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
        if self.mip_level_count == 0
            || self.mip_level_count > size.max_mips(self.dimension)
            || self.sample_count == 0
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid pooled texture mip or sample count",
            ));
        }
        Ok(())
    }

    fn texels(self) -> u64 {
        (0..self.mip_level_count)
            .map(|level| {
                let size = self.size.mip_level_size(level, self.dimension);
                u64::from(size.width)
                    * u64::from(size.height)
                    * u64::from(size.depth_or_array_layers)
            })
            .sum::<u64>()
            .saturating_mul(u64::from(self.sample_count))
    }
}

#[derive(Debug)]
struct CachedTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    descriptor: PooledTextureDescriptor,
}

#[derive(Debug, Default)]
struct TexturePool {
    device: Option<wgpu::Device>,
    textures: VecDeque<CachedTexture>,
    active: usize,
    created: u64,
    reused: u64,
}

#[derive(Default)]
pub struct TextureCache(Arc<Mutex<TexturePool>>);

impl TextureCache {
    pub const MAX_ACTIVE: usize = MAX_ACTIVE_TEXTURES;

    pub fn stats(&self) -> TextureCacheStats {
        let idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
        TextureCacheStats {
            created: idle.created,
            reused: idle.reused,
            idle: idle.textures.len(),
        }
    }

    /// Check room for a frame's leases before acquiring any of them. Only the renderer acquires
    /// leases, so concurrent completion callbacks can only increase the available capacity.
    pub fn check_available(&self, count: usize) -> Result<(), WgpuRenderError> {
        let pool = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if count > MAX_ACTIVE_TEXTURES - pool.active {
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }

    /// Leases a texture from this device's pool. Its default view uses the requested dimension.
    pub fn acquire(
        &self,
        context: &GpuContext,
        descriptor: PooledTextureDescriptor,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        if context.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        let device = context.device();
        descriptor.validate(device.limits())?;
        let cached = {
            let mut idle = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if idle.device.get_or_insert_with(|| device.clone()) != device {
                return Err(WgpuRenderError::InvalidTarget(
                    "texture pool belongs to another device",
                ));
            }
            if idle.active == MAX_ACTIVE_TEXTURES {
                return Err(WgpuRenderError::TargetsBusy);
            }
            idle.active += 1;
            let cached = idle
                .textures
                .iter()
                .rposition(|entry| entry.descriptor == descriptor)
                .and_then(|index| idle.textures.remove(index));
            if cached.is_some() {
                idle.reused += 1;
            } else {
                idle.created += 1;
            }
            cached
        };
        let cached = cached.unwrap_or_else(|| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_render_target"),
                size: descriptor.size,
                mip_level_count: descriptor.mip_level_count,
                sample_count: descriptor.sample_count,
                dimension: descriptor.dimension,
                format: descriptor.format,
                usage: descriptor.usage,
                view_formats: &[],
            });
            work.created_texture_calls += 1;
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: descriptor.view_dimension,
                ..Default::default()
            });
            CachedTexture {
                texture,
                view,
                descriptor,
            }
        });
        Ok(Arc::new(TextureLease {
            cache: Arc::downgrade(&self.0),
            lost: Arc::clone(context.loss_signal()),
            discarded: AtomicBool::new(false),
            cached: Some(cached),
        }))
    }
}

/// The producer's queue callback and any sampling consumers hold the same lease.
#[derive(Debug)]
pub struct TextureLease {
    cache: Weak<Mutex<TexturePool>>,
    lost: Arc<AtomicBool>,
    discarded: AtomicBool,
    cached: Option<CachedTexture>,
}

impl TextureLease {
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
        (!self.lost.load(Ordering::Acquire))
            .then(|| &self.cached.as_ref().expect("texture lease is live").texture)
    }

    pub fn discard(&self) {
        self.discarded.store(true, Ordering::Release);
    }
}

impl Drop for TextureLease {
    fn drop(&mut self) {
        let (Some(cache), Some(texture)) = (self.cache.upgrade(), self.cached.take()) else {
            return;
        };
        let mut idle = cache.lock().unwrap_or_else(|error| error.into_inner());
        idle.active -= 1;
        if self.lost.load(Ordering::Acquire) || self.discarded.load(Ordering::Acquire) {
            return;
        }
        let pixels = |entry: &CachedTexture| entry.descriptor.texels();
        let new_pixels = pixels(&texture);
        if new_pixels > MAX_IDLE_PIXELS {
            return;
        }
        let mut idle_pixels = idle.textures.iter().map(pixels).sum::<u64>();
        while idle.textures.len() >= MAX_IDLE_TEXTURES || idle_pixels + new_pixels > MAX_IDLE_PIXELS
        {
            let Some(oldest) = idle.textures.pop_front() else {
                break;
            };
            idle_pixels -= pixels(&oldest);
        }
        idle.textures.push_back(texture);
    }
}
