use super::*;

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
        self.get_or_create_bounded(key, frame, 256, create)
    }

    /// Use the admitted working set for caches owned by a single history chain.
    pub fn get_or_create_bounded(
        &mut self,
        key: &K,
        frame: u64,
        capacity: usize,
        create: impl FnOnce() -> V,
    ) -> &V {
        while self.0.len() >= capacity.max(1)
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

#[test]
fn ninety_views_keep_all_three_admitted_versions() {
    let mut chains: Vec<BindingCache<usize, ()>> =
        (0..90).map(|_| BindingCache::default()).collect();
    let mut calls = 0;
    for frame in 0..12 {
        for chain in &mut chains {
            chain.get_or_create_bounded(&(frame as usize % 3), frame, 3, || calls += 1);
        }
    }
    assert_eq!(calls, 270);
}

impl GpuImageCache {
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
        if let Some(entry) = self.images.resident(&hash, frame) {
            let view = if entry.resident_base_mip == 0 {
                Some(entry.view)
            } else if let Some(view) = self.pending_full_res_view(hash) {
                Some(view)
            } else {
                self.check_full_res_promotion(&entry)?;
                None
            };
            self.submit_mip_demand(ImageMipDemand::pinned(hash));
            if let Some(view) = view {
                return Ok(view);
            }
            self.streaming.blocking_image = Some(hash);
            if let Some(waker) = context.callbacks().redraw_waker() {
                waker.wake_by_ref();
            }
            return Err(WgpuRenderError::TargetsBusy);
        }
        self.submit_mip_demand(ImageMipDemand::pinned(hash));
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
        if let Some((white, _)) = &self.white {
            return Ok(white.clone());
        }
        let pixel = [255u8; 4];
        let reservation = self.reserve_backing(pixel.len() as u64, true)?;
        let _staging = reserve_upload(self.asset_source.as_ref(), pixel.len())?;
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let extent = ImageExtent::new(1, 1);
        let texture = self.create_image_texture(
            work,
            extent,
            format,
            1,
            1,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        )?;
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
        self.white = Some((white.clone(), reservation));
        Ok(white)
    }

    /// Examines a resident view without marking it as used. `None` selects white.
    pub fn resident_view(&self, hash: Option<ImageContentHash>) -> Option<&wgpu::TextureView> {
        if self.unavailable.load(Ordering::Acquire) {
            return None;
        }
        match hash {
            Some(hash) => self.images.get(&hash).map(|entry| &entry.view),
            None => self.white.as_ref().map(|(view, _)| view),
        }
    }

    pub(super) fn create_image_texture(
        &self,
        _work: &mut WgpuNativeWorkStats,
        extent: ImageExtent,
        format: wgpu::TextureFormat,
        mip_level_count: u32,
        layer_count: u32,
        usage: wgpu::TextureUsages,
    ) -> Result<wgpu::Texture, WgpuRenderError> {
        let device = &self.device;
        let label = self.label;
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
            texture_binding_view_dimension: None,
        });
        #[cfg(feature = "gpu-resource-stats")]
        {
            _work.created_texture_calls += 1;
            crate::gpu::trace_gpu_alloc(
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
}

pub(super) fn copy_extent(extent: ImageExtent, format: wgpu::TextureFormat) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: extent.width,
        height: extent.height,
        depth_or_array_layers: 1,
    }
    .physical_size(format)
}

pub(super) fn upload_format(image: &ImageAsset, features: wgpu::Features) -> wgpu::TextureFormat {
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

pub(super) fn image_format(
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
