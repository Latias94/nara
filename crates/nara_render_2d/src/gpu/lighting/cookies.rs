use std::collections::{HashMap, HashSet};

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
};
use nara_core::{Color, Vec2, Vec4};
use nara_render_core::gpu::{
    GpuAllocation, GpuAllocationId, LayoutEntries, RasterPipeline, RenderPipelineCache,
    texture_binding,
};

use crate::lighting::LightingBudgetCount2d;
use crate::shader::builtin::LIGHT_COOKIE_2D;

use super::{RenderPassContext, WgpuRenderError};

const LABEL: &str = "nara_2d_cookie_atlas";
const MAX_ATLAS_AXIS: u32 = 2048;

/// One base-level atlas with a replicated border per image. Author order breaks ties
/// between equally sized sources. Zero-sized regions in light records mean white.
#[derive(Default, PartialEq)]
pub(super) struct CookiePlan {
    size: [u32; 2],
    tiles: Vec<CookieTile>,
    regions: HashMap<ImageContentHash, [u32; 4]>,
    submitted: usize,
}

struct CookieTile {
    image: ImageAsset,
    rect: [u32; 4],
    source: CookieSource,
}

impl PartialEq for CookieTile {
    fn eq(&self, other: &Self) -> bool {
        self.rect == other.rect
            && self.source == other.source
            && self.image.content_hash() == other.image.content_hash()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CookieSource {
    Base,
    Mip(u32),
    ResampleRgba8,
}

impl CookieSource {
    fn select(image: &ImageAsset, max_axis: u32) -> Option<Self> {
        let base = image.extent();
        if base.width.max(base.height) <= max_axis {
            return Some(Self::Base);
        }
        // Inspect the full logical mip pyramid (or resident mips) without mistaking a streamable
        // image's `tail_base_mip` for mip 0 (`CookieSource::Base`).
        for (level, mip) in image.resident_mips() {
            if mip.extent.width.max(mip.extent.height) <= max_axis {
                // Check if an even finer non-resident mip fits `<= max_axis`.
                let finest_fitting = (1..level).find(|&cand| {
                    base.mip_extent(cand)
                        .is_some_and(|ext| ext.width.max(ext.height) <= max_axis)
                });
                return Some(Self::Mip(finest_fitting.unwrap_or(level)));
            }
        }
        for level in 1..image.mip_level_count() {
            if let Some(ext) = base.mip_extent(level)
                && ext.width.max(ext.height) <= max_axis
            {
                return Some(Self::Mip(level));
            }
        }
        (image.format() == ImageFormat::Rgba8).then_some(Self::ResampleRgba8)
    }
}

impl CookieTile {
    fn upload_image<'a>(
        &'a self,
        converted: &'a mut HashMap<[u32; 4], ImageAsset>,
    ) -> Result<&'a ImageAsset, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        if self.source == CookieSource::Base {
            return Ok(&self.image);
        }
        match converted.entry(self.rect) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let [_, _, width, height] = self.rect;
                let source = match self.source {
                    CookieSource::Base => unreachable!(),
                    CookieSource::Mip(level) => {
                        if let Some((_, mip)) =
                            self.image.resident_mips().find(|(l, _)| *l == level)
                        {
                            ImageAsset::new(
                                mip.extent,
                                self.image.format(),
                                self.image.color_space(),
                                mip.bytes.to_vec(),
                            )
                            .map_err(|err| WgpuRenderError::Validation(err.to_string()))?
                        } else {
                            let extent = self
                                .image
                                .extent()
                                .mip_extent(level)
                                .ok_or(WgpuRenderError::InvalidTarget("selected cookie mip"))?;
                            let bytes = self
                                .image
                                .decode_mip(level)
                                .map_err(|err| WgpuRenderError::Validation(err.to_string()))?;
                            ImageAsset::new(
                                extent,
                                self.image.format(),
                                self.image.color_space(),
                                bytes,
                            )
                            .map_err(|err| WgpuRenderError::Validation(err.to_string()))?
                        }
                    }
                    CookieSource::ResampleRgba8 => {
                        resample_rgba8(&self.image, ImageExtent::new(width, height))?
                    }
                };
                Ok(entry.insert(source.with_flags(self.image.flags())))
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CookiePackScratch {
    unique: HashSet<ImageContentHash>,
    order: Vec<(std::cmp::Reverse<u32>, usize, usize)>,
}

impl CookiePlan {
    #[cfg(test)]
    pub(super) fn pack<'a>(images: impl Iterator<Item = &'a ImageAsset>, max_axis: u32) -> Self {
        let images: Vec<_> = images.collect();
        let mut plan = Self::default();
        let mut scratch = CookiePackScratch::default();
        plan.pack_into(
            &mut scratch,
            images.len(),
            |index| Some(images[index]),
            max_axis,
        );
        plan
    }

    pub(super) fn pack_into<'a>(
        &mut self,
        scratch: &mut CookiePackScratch,
        count: usize,
        get: impl Fn(usize) -> Option<&'a ImageAsset>,
        max_axis: u32,
    ) {
        self.size = [0, 0];
        self.tiles.clear();
        self.regions.clear();
        scratch.unique.clear();
        scratch.order.clear();
        let limit = max_axis.min(MAX_ATLAS_AXIS);
        let mut rank = 0usize;
        for index in 0..count {
            let Some(image) = get(index) else {
                continue;
            };
            if scratch.unique.insert(image.content_hash()) {
                scratch
                    .order
                    .push((std::cmp::Reverse(image.extent().height), rank, index));
                rank += 1;
            }
        }
        self.submitted = scratch.order.len();
        if scratch.order.is_empty() {
            return;
        }
        // Preserve light priority for equal-height tiles when the atlas fills.
        scratch
            .order
            .sort_unstable_by_key(|&(height, rank, _)| (height, rank));
        let (mut x, mut y, mut row_height) = (0, 0, 0);
        for &(_, _, index) in &scratch.order {
            let image = get(index).expect("indexed cookie image");
            let extent = image.extent();
            let Some(source) = CookieSource::select(image, max_axis) else {
                continue;
            };
            let Some([tile_width, tile_height]) =
                fitted_extent([extent.width, extent.height], limit)
            else {
                continue;
            };
            let (width, height) = (tile_width + 2, tile_height + 2);
            if x + width > limit {
                x = 0;
                y += row_height;
                row_height = 0;
            }
            if y + height > limit {
                continue;
            }
            let rect = [x + 1, y + 1, tile_width, tile_height];
            self.regions.insert(image.content_hash(), rect);
            self.tiles.push(CookieTile {
                image: image.clone(),
                rect,
                source,
            });
            self.size[0] = self.size[0].max(x + width);
            self.size[1] = self.size[1].max(y + height);
            row_height = row_height.max(height);
            x += width;
        }
    }

    pub(super) fn region(&self, image: Option<&ImageAsset>) -> [u32; 4] {
        image
            .and_then(|image| self.regions.get(&image.content_hash()))
            .copied()
            .unwrap_or([0; 4])
    }

    pub(super) fn budget(&self) -> LightingBudgetCount2d {
        LightingBudgetCount2d {
            submitted: self.submitted,
            applied: self.tiles.len(),
        }
    }

    pub(super) fn clear_tiles(&mut self) {
        self.size = [0, 0];
        self.tiles.clear();
        self.regions.clear();
        self.submitted = 0;
    }

    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize) {
        (self.tiles.capacity(), self.regions.capacity())
    }

    #[cfg(test)]
    pub(super) fn tiles_ptr(&self) -> usize {
        self.tiles.as_ptr() as usize
    }
}

fn fitted_extent(extent: [u32; 2], padded_limit: u32) -> Option<[u32; 2]> {
    let limit = padded_limit.checked_sub(2).filter(|&size| size != 0)?;
    let longest = extent[0].max(extent[1]);
    Some(extent.map(|axis| {
        (u64::from(axis) * u64::from(longest.min(limit)) / u64::from(longest)).max(1) as u32
    }))
}

// Images beyond the device's texture axis cannot be resized in the atlas pass. Reuse
// authored mips where available and preserve linear-light filtering for raw RGBA8 sources.
fn resample_rgba8(image: &ImageAsset, extent: ImageExtent) -> Result<ImageAsset, WgpuRenderError> {
    let srgb = image.color_space() == ImageColorSpace::Srgb;
    let linear = srgb.then(|| {
        std::array::from_fn::<_, 256, _>(|code| Color::from_srgb_u8(code as u8, 0, 0, 0).r)
    });
    let decoded_owned;
    let (source, raw_bytes): (ImageExtent, &[u8]) =
        if let Some(base_pixels) = image.try_resident_base_pixels() {
            (image.extent(), base_pixels)
        } else if let Some((_, mip)) = image
            .resident_mips()
            .find(|(_, mip)| mip.extent.width >= extent.width && mip.extent.height >= extent.height)
        {
            (mip.extent, mip.bytes)
        } else {
            decoded_owned = image
                .decode_mip(0)
                .map_err(|err| WgpuRenderError::Validation(err.to_string()))?;
            (image.extent(), &decoded_owned)
        };
    let pixels = raw_bytes.as_chunks::<4>().0;
    let sample = |x: usize, y: usize| {
        let rgba = pixels[y * source.width as usize + x];
        let [r, g, b, a] = rgba.map(|channel| f32::from(channel) / 255.0);
        linear.as_ref().map_or(Vec4::new(r, g, b, a), |lut| {
            Vec4::new(
                lut[rgba[0] as usize],
                lut[rgba[1] as usize],
                lut[rgba[2] as usize],
                a,
            )
        })
    };
    let size = Vec2::new(source.width as f32, source.height as f32);
    let scale = size / Vec2::new(extent.width as f32, extent.height as f32);
    let mut resized = Vec::new();
    resized
        .try_reserve_exact(extent.pixel_count() as usize * 4)
        .map_err(|_| WgpuRenderError::Capacity("downsampled 2D cookie"))?;
    for y in 0..extent.height {
        for x in 0..extent.width {
            let pos =
                ((Vec2::new(x as f32, y as f32) + 0.5) * scale - 0.5).clamp(Vec2::ZERO, size - 1.0);
            let [lo_x, lo_y] = pos.as_uvec2().to_array().map(|axis| axis as usize);
            let hi_x = (lo_x + 1).min(source.width as usize - 1);
            let hi_y = (lo_y + 1).min(source.height as usize - 1);
            let weight = pos.fract();
            let top = sample(lo_x, lo_y).lerp(sample(hi_x, lo_y), weight.x);
            let bottom = sample(lo_x, hi_y).lerp(sample(hi_x, hi_y), weight.x);
            let rgba = top.lerp(bottom, weight.y).to_array();
            let bytes = if srgb {
                let [r, g, b, a] = rgba;
                Color::rgba(r, g, b, a).to_srgb_u8()
            } else {
                rgba.map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8)
            };
            resized.extend_from_slice(&bytes);
        }
    }
    ImageAsset::new(extent, ImageFormat::Rgba8, image.color_space(), resized)
        .map_err(|err| WgpuRenderError::Validation(err.to_string()))
}

#[derive(Default)]
pub(super) struct CookieAtlas {
    target: Option<([u32; 2], wgpu::TextureView, GpuAllocation)>,
    ready: HashSet<[u32; 4]>,
    converted: HashMap<[u32; 4], ImageAsset>,
}

impl CookieAtlas {
    pub(super) fn allocation_id(&self) -> Option<GpuAllocationId> {
        self.target
            .as_ref()
            .map(|(_, _, allocation)| allocation.id())
    }

    pub(super) fn view(&self) -> Option<&wgpu::TextureView> {
        self.target.as_ref().map(|(_, view, _)| view)
    }

    pub(super) fn invalidate(&mut self) {
        self.ready.clear();
        self.converted.clear();
    }

    pub(super) fn ready_region(&self, rect: [u32; 4]) -> [u32; 4] {
        if self.ready.contains(&rect) {
            rect
        } else {
            [0; 4]
        }
    }

    pub(super) fn complete(&self, plan: &CookiePlan) -> bool {
        self.ready.len() == plan.tiles.len()
    }

    pub(super) fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        plan: &CookiePlan,
        pipelines: &mut Option<CookiePipelines>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        if plan.tiles.is_empty() {
            self.target = None;
            self.invalidate();
            return Ok(());
        }
        if self.complete(plan) {
            return Ok(());
        }
        let Some(format) = atlas_format(ctx.gpu_context()) else {
            return Err(WgpuRenderError::InvalidTarget(
                "missing 2D cookie atlas format",
            ));
        };
        if self
            .target
            .as_ref()
            .is_none_or(|(size, ..)| *size != plan.size)
        {
            self.invalidate();
            let view = ctx
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(LABEL),
                    size: wgpu::Extent3d {
                        width: plan.size[0],
                        height: plan.size[1],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                })
                .create_view(&wgpu::TextureViewDescriptor {
                    label: Some(LABEL),
                    ..Default::default()
                });
            self.target = Some((plan.size, view, GpuAllocation::default()));
        }
        let pipelines =
            pipelines.get_or_insert_with(|| CookiePipelines::new(ctx.device, ctx.pipeline_cache()));
        let mut tiles = Vec::with_capacity(plan.tiles.len() - self.ready.len());
        for tile in plan
            .tiles
            .iter()
            .filter(|tile| !self.ready.contains(&tile.rect))
        {
            let upload = tile
                .upload_image(&mut self.converted)
                .and_then(|image| ctx.sampled_image_full_res(image));
            let Some(view) = completed_upload(upload)? else {
                continue;
            };
            self.converted.remove(&tile.rect);
            let premultiplied = tile.image.flags().contains(ImageFlags::PREMULTIPLIED_ALPHA);
            let (pipeline, layout) = pipelines.get(format, premultiplied, frame)?;
            let binding = nara_render_core::gpu::bind_group(
                ctx.device,
                LABEL,
                &layout,
                &[texture_binding(0, &view)],
            );
            tiles.push((tile.rect, pipeline, binding));
        }
        if !tiles.is_empty() {
            let mut pass = nara_render_core::gpu::begin_color_pass(
                ctx,
                self.view().expect("allocated cookie atlas"),
                LABEL,
                if self.ready.is_empty() {
                    wgpu::LoadOp::Clear(wgpu::Color::WHITE)
                } else {
                    wgpu::LoadOp::Load
                },
            );
            for &([x, y, width, height], ref pipeline, ref group) in &tiles {
                pass.set_viewport(
                    (x - 1) as f32,
                    (y - 1) as f32,
                    (width + 2) as f32,
                    (height + 2) as f32,
                    0.0,
                    1.0,
                );
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
            }
            drop(pass);
            ctx.record_draw_calls(tiles.len());
            self.ready
                .extend(tiles.into_iter().map(|(rect, _, _)| rect));
        }
        if !self.complete(plan)
            && let Some(waker) = ctx.gpu_context().callbacks().redraw_waker()
        {
            waker.wake_by_ref();
        }
        Ok(())
    }
}

fn completed_upload<T>(upload: Result<T, WgpuRenderError>) -> Result<Option<T>, WgpuRenderError> {
    match upload {
        Ok(value) => Ok(Some(value)),
        Err(WgpuRenderError::TargetsBusy | WgpuRenderError::Capacity(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn cookie_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    LayoutEntries(wgpu::ShaderStages::FRAGMENT).sequential([LayoutEntries::sampled(
        wgpu::TextureSampleType::Float { filterable: false },
        wgpu::TextureViewDimension::D2,
        false,
    )])
}

pub(super) fn atlas_format(gpu: &nara_render_core::gpu::GpuContext) -> Option<wgpu::TextureFormat> {
    use crate::gpu::admission::{formats, raster};
    [
        wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureFormat::Rgba8Unorm,
    ]
    .into_iter()
    .find(|&format| {
        formats(gpu, format)
            .allowed_usages
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            && raster(&[format], None, 1)
                .admit(gpu, LABEL, &[&cookie_entries()])
                .is_ok()
    })
}

pub(super) struct CookiePipelines {
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    cache: RenderPipelineCache<(wgpu::TextureFormat, bool), wgpu::BindGroupLayout>,
}

impl CookiePipelines {
    pub(super) fn new(device: &wgpu::Device, pipeline_cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(LIGHT_COOKIE_2D().into()),
        });
        Self {
            shader,
            pipeline_cache: pipeline_cache.cloned(),
            cache: RenderPipelineCache::new(device, 4),
        }
    }

    fn get(
        &mut self,
        format: wgpu::TextureFormat,
        premultiplied: bool,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroupLayout), WgpuRenderError> {
        let pipeline_cache = self.pipeline_cache.as_ref();
        self.cache
            .get_or_try_create((format, premultiplied), frame, |device| {
                let targets = [Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })];
                let entry = if premultiplied {
                    "fs_premultiplied"
                } else {
                    "fs_straight"
                };
                let mut raster = RasterPipeline::fullscreen(LABEL, &self.shader, entry, &targets);
                raster.vertex = (&self.shader, "vs_main");
                raster.cache = pipeline_cache;
                let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(LABEL),
                    entries: &cookie_entries(),
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some(LABEL),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
                raster.layout = Some(&pipeline_layout);
                let pipeline = raster.create(device);
                Ok((pipeline, layout))
            })
            .map(|(pipeline, layout)| (pipeline.clone(), layout.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(value: u8) -> ImageAsset {
        ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![value; 64],
        )
        .unwrap()
    }

    #[test]
    fn oversized_cookies_keep_aspect_and_leave_room_for_border_texels() {
        assert_eq!(
            fitted_extent([2048, 2048], MAX_ATLAS_AXIS),
            Some([2046, 2046])
        );
        assert_eq!(
            fitted_extent([8192, 4096], MAX_ATLAS_AXIS),
            Some([2046, 1023])
        );
        assert_eq!(fitted_extent([8192, 1], MAX_ATLAS_AXIS), Some([2046, 1]));
        assert_eq!(fitted_extent([1, 1], 2), None);
    }

    #[test]
    fn cookies_beyond_the_device_axis_use_a_fitting_mip_or_resample_rgba8() {
        let mut bytes = vec![255; 4 * 4 * 4];
        bytes.extend_from_slice(&[96; 2 * 2 * 4]);
        let mipped = ImageAsset::with_mips(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            2,
            bytes,
        )
        .unwrap();
        let mut pixels = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                pixels.extend_from_slice(if (x + y) % 2 == 0 {
                    &[0, 0, 0, 0]
                } else {
                    &[255, 255, 255, 255]
                });
            }
        }
        let raw = ImageAsset::new(
            ImageExtent::new(4, 4),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels,
        )
        .unwrap();
        for (source, extent, pixel) in [
            (&mipped, ImageExtent::new(2, 2), [96; 4]),
            (&raw, ImageExtent::new(1, 1), [188, 188, 188, 128]),
        ] {
            let plan = CookiePlan::pack(std::iter::once(source), 3);
            assert_eq!(plan.region(Some(source)), [1, 1, 1, 1]);
            let mut converted = HashMap::new();
            let image = plan.tiles[0].upload_image(&mut converted).unwrap();
            assert_eq!(image.extent(), extent);
            assert!(
                image
                    .pixels()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|&rgba| rgba == pixel)
            );
        }
    }

    #[test]
    fn cookie_budget_counts_unique_images_and_reports_atlas_overflow() {
        let [first, second] = [image(123), image(255)];
        let plan = CookiePlan::pack([&first, &first, &second].into_iter(), 6);
        assert_eq!(plan.size, [6, 6]);
        assert_eq!(plan.region(Some(&first)), [1, 1, 4, 4]);
        assert_eq!(plan.region(Some(&second)), [0; 4]);
        assert_eq!(
            plan.budget(),
            LightingBudgetCount2d {
                submitted: 2,
                applied: 1
            }
        );
    }

    #[test]
    fn a_pending_cookie_keeps_a_white_rect_until_its_own_upload_completes() {
        let [first, second] = [image(123), image(255)];
        let plan = CookiePlan::pack([&first, &second].into_iter(), 12);
        let first_rect = plan.region(Some(&first));
        let second_rect = plan.region(Some(&second));
        let mut atlas = CookieAtlas::default();
        atlas.ready.insert(first_rect);
        for error in [
            WgpuRenderError::TargetsBusy,
            WgpuRenderError::Capacity("cookie upload"),
        ] {
            assert_eq!(completed_upload::<()>(Err(error)).unwrap(), None);
            assert_eq!(atlas.ready_region(first_rect), first_rect);
            assert_eq!(atlas.ready_region(second_rect), [0; 4]);
            assert!(!atlas.complete(&plan));
        }
        assert_eq!(completed_upload(Ok(())).unwrap(), Some(()));
        atlas.ready.insert(second_rect);
        assert_eq!(atlas.ready_region(second_rect), second_rect);
        assert!(atlas.complete(&plan));
        atlas.invalidate();
        assert_eq!(atlas.ready_region(second_rect), [0; 4]);
    }

    #[test]
    fn streamable_cookies_never_mistake_tail_for_base_and_resample_from_resident_mip() {
        use nara_asset::image::{ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CookieMipProvider {
            levels: Vec<Vec<u8>>,
            calls: Arc<AtomicUsize>,
        }
        impl ImageMipProvider for CookieMipProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(self.levels[level as usize].clone())
            }
        }

        // 256x256 streamable cookie with 3 mips (256=Red, 128=Green, 64=Blue tail).
        let extent = ImageExtent::new(256, 256);
        let mip_count = 3u32;
        let tail_base = 2u32;
        let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let levels: Vec<Vec<u8>> = (0..mip_count)
            .map(|l| {
                let ext = extent.mip_extent(l).unwrap();
                colors[l as usize].repeat(ext.pixel_count() as usize)
            })
            .collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let stable_id = ImageContentHash::for_streamable(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            *blake3::hash(b"streamable-cookie-2d").as_bytes(),
            b"streamable-cookie-2d",
        );
        let streamable = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                mip_count,
                tail_base,
                stable_id,
                levels[2].clone(),
                Arc::new(CookieMipProvider {
                    levels,
                    calls: Arc::clone(&calls),
                }),
            )
            .unwrap(),
        );

        // 1. max_axis = 256: base (256) fits -> selects Base (NOT tail), so CookieAtlas::prepare
        // calls sampled_image_full_res to get full-res mip 0!
        let plan_base = CookiePlan::pack(std::iter::once(&streamable), 256);
        assert_eq!(plan_base.tiles[0].source, CookieSource::Base);

        // 2. max_axis = 128: base (256) exceeds limit, mip 1 (128, Green) fits -> selects Mip(1),
        // NEVER mistaking tail mip 2 (64) for Base!
        let plan_mid = CookiePlan::pack(std::iter::once(&streamable), 128);
        assert_eq!(plan_mid.tiles[0].source, CookieSource::Mip(1));
        let mut converted = HashMap::new();
        let mid_img = plan_mid.tiles[0].upload_image(&mut converted).unwrap();
        assert_eq!(mid_img.extent(), ImageExtent::new(128, 128));
        assert_eq!(&mid_img.pixels()[..4], &[0, 255, 0, 255]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // 3. max_axis = 64: mip 2 (64, Blue) is already resident -> 0 extra provider decodes!
        let plan_tail = CookiePlan::pack(std::iter::once(&streamable), 64);
        assert_eq!(plan_tail.tiles[0].source, CookieSource::Mip(2));
        let mut converted_tail = HashMap::new();
        let tail_img = plan_tail.tiles[0]
            .upload_image(&mut converted_tail)
            .unwrap();
        assert_eq!(tail_img.extent(), ImageExtent::new(64, 64));
        assert_eq!(&tail_img.pixels()[..4], &[0, 0, 255, 255]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // 4. max_axis = 32: even tail (64x64) exceeds max_axis -> ResampleRgba8 resamples cleanly
        // from the resident 64x64 tail without panicking on `image.pixels()` or decoding mip 0!
        let plan_small = CookiePlan::pack(std::iter::once(&streamable), 32);
        assert_eq!(plan_small.tiles[0].source, CookieSource::ResampleRgba8);
        let mut converted_small = HashMap::new();
        let small_img = plan_small.tiles[0]
            .upload_image(&mut converted_small)
            .unwrap();
        assert_eq!(small_img.extent(), ImageExtent::new(30, 30));
        assert_eq!(&small_img.pixels()[..4], &[0, 0, 255, 255]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
