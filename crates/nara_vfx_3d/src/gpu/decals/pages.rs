use super::*;
pub(super) struct Page {
    pub(super) allocation: GpuAllocation,
    charge: GpuByteReservation,
    pub(super) extent: [u32; 2],
    pub(super) hashes: Vec<ImageContentHash>,
    view: wgpu::TextureView,
    last_used: u64,
}
pub(super) fn page_layers(backend: wgpu::Backend, [width, height]: [u32; 2], count: usize) -> u32 {
    nara_render_core::gpu::gl_safe_d2_array_layers(backend, width, height, count.max(1) as u32)
}
pub(super) fn page_fits(
    backend: wgpu::Backend,
    extent: [u32; 2],
    count: usize,
    limits: &wgpu::Limits,
) -> bool {
    let layers = page_layers(backend, extent, count);
    layers <= limits.max_texture_array_layers
        && extent.iter().all(|&v| v <= limits.max_texture_dimension_2d)
        && u64::from(extent[0]) * u64::from(extent[1]) <= (16 * 1024 * 1024) / u64::from(layers)
}
pub(super) fn decal_pixels(
    image: &nara_asset::image::ImageAsset,
) -> nara_render_data_3d::DecalPixels {
    use nara_render_data_3d::{DecalPixels, DecalTextureRole3d};
    DecalPixels::new(image, DecalTextureRole3d::Albedo).unwrap_or_else(|_| {
        // UVs are already packed for this layer. Fill its complete sampled rectangle.
        let size = image.extent();
        DecalPixels {
            width: size.width,
            height: size.height,
            pixels: vec![[0x3c00; 4]; size.width as usize * size.height as usize],
        }
    })
}

pub(super) struct DecalPageCache {
    pub(super) entries: Vec<Page>,
    epoch: Option<nara_render_core::gpu::GpuEpoch>,
    budget: GpuByteBudget,
    neutral: Option<wgpu::TextureView>,
}
impl Default for DecalPageCache {
    fn default() -> Self {
        Self {
            entries: vec![],
            epoch: None,
            budget: GpuByteBudget::new(0),
            neutral: None,
        }
    }
}
impl DecalPageCache {
    pub(super) fn bind_epoch(&mut self, epoch: nara_render_core::gpu::GpuEpoch) {
        if self.epoch != Some(epoch) {
            let limit = self.budget.limit();
            self.entries.clear();
            self.neutral = None;
            self.budget = GpuByteBudget::new(limit);
            self.epoch = Some(epoch);
        }
    }
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.neutral = None;
    }
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.entries
            .retain(|p| frame.saturating_sub(p.last_used) <= IDLE_PAGE_FRAMES);
    }
    pub(super) fn set_limit(&mut self, limit: u64) {
        self.budget.set_limit(limit);
        self.make_room(0);
    }
    fn make_room(&mut self, needed: u64) {
        if needed > self.budget.limit() {
            return;
        }
        while self.budget.used().saturating_add(needed) > self.budget.limit() {
            let Some((index, _)) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, p)| p.charge.releasable_bytes() > 0)
                .min_by_key(|(_, p)| p.last_used)
            else {
                break;
            };
            self.entries.swap_remove(index);
        }
    }
    pub(super) fn binding(
        &self,
        id: Option<GpuAllocationId>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        match id {
            Some(id) => self
                .entries
                .iter()
                .find(|p| p.allocation.id() == id)
                .map(|p| &p.view),
            None => self.neutral.as_ref(),
        }
        .cloned()
        .ok_or(CAPACITY)
    }
}
impl GpuDecals {
    pub(super) fn resolve_pages(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scene: &DecalScene,
        frame: u64,
        backend: wgpu::Backend,
    ) -> Result<(), WgpuRenderError> {
        let cache = &mut self.pages;
        // Pin all hits before any miss can evict them. Submission owns the charge until completion.
        for id in self.runs.iter().filter_map(|run| run.page) {
            let page = cache
                .entries
                .iter_mut()
                .find(|p| p.allocation.id() == id)
                .ok_or(CAPACITY)?;
            page.last_used = frame;
            context.retain_for_submission(page.charge.clone());
        }
        for run in self.runs.iter_mut().filter(|run| run.page.is_none()) {
            let sources = &self.sources[run.sources.clone()];
            let hashes = || sources.iter().filter_map(|&i| scene.items[i].image_hash());
            if !sources.is_empty() {
                if let Some(page) = cache
                    .entries
                    .iter_mut()
                    .find(|p| p.extent == run.extent && p.hashes.iter().copied().eq(hashes()))
                {
                    page.last_used = frame;
                    run.page = Some(page.allocation.id());
                    context.retain_for_submission(page.charge.clone());
                    continue;
                }
                let layers = page_layers(backend, run.extent, sources.len());
                let bytes =
                    8 * u64::from(layers) * u64::from(run.extent[0]) * u64::from(run.extent[1]);
                cache.make_room(bytes);
                if let Some(charge) = cache.budget.reserve(bytes) {
                    let allocation = GpuAllocation::default();
                    run.page = Some(allocation.id());
                    context.retain_for_submission(charge.clone());
                    let view = upload(context, scene, sources, run.extent, layers);
                    cache.entries.push(Page {
                        allocation,
                        charge,
                        extent: run.extent,
                        hashes: hashes().collect(),
                        view,
                        last_used: frame,
                    });
                    continue;
                }
                for record in &mut self.data[run.records.clone()] {
                    self.stats.texture_budget_fallbacks += usize::from(record.flags != 0);
                    record.flags = 0;
                }
            }
            // Untextured records bypass sampling. One device-local white array satisfies the layout.
            cache.neutral.get_or_insert_with(|| {
                upload(context, scene, &[], [1, 1], page_layers(backend, [1, 1], 1))
            });
        }
        Ok(())
    }
}
fn upload(
    context: &mut RenderPassContext<'_>,
    scene: &DecalScene,
    sources: &[usize],
    [width, height]: [u32; 2],
    depth_or_array_layers: u32,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers,
    };
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some(LABEL),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    if sources.is_empty() {
        context.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(&[0x3c00u16; 4]),
            wgpu::TexelCopyBufferLayout::default(),
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }
    for (z, &index) in sources.iter().enumerate() {
        let pixels = decal_pixels(scene.items[index].image.as_ref().unwrap());
        let mut dest = texture.as_image_copy();
        dest.origin.z = z as u32;
        context.write_texture(
            dest,
            bytemuck::cast_slice(&pixels.pixels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pixels.width * 8),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: pixels.width,
                height: pixels.height,
                depth_or_array_layers: 1,
            },
        );
    }
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

#[test]
fn lru_eviction_respects_in_flight_page_charges() {
    let (device, _) = wgpu::Device::noop(&Default::default());
    let mut cache = DecalPageCache::default();
    cache.set_limit(24);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    for last_used in [2, 1, 3] {
        cache.entries.push(Page {
            allocation: Default::default(),
            charge: cache.budget.reserve(8).unwrap(),
            extent: [1, 1],
            hashes: vec![],
            view: texture.create_view(&Default::default()),
            last_used,
        });
    }
    let ticket = cache.entries[1].charge.clone();
    let evicted = cache.entries[0].allocation.id();
    cache.make_room(8);
    assert_eq!(cache.budget.used(), 16);
    assert!(!evicted.is_live());
    assert!(cache.entries.iter().any(|p| p.last_used == 1));
    drop(ticket);
    cache.make_room(16);
    assert_eq!(cache.budget.used(), 8);
    assert_eq!(cache.entries[0].last_used, 3);
    cache.clear();
    assert_eq!(cache.budget.used(), 0);
}
