use std::collections::{HashMap, hash_map::Entry};

use nara_asset::image::{ImageAsset, ImageContentHash, ImageExtent};
use nara_core::Vec2;
use nara_ecs::{EntityRef, World};
use nara_render_core::{RenderFramePacket, gpu::RenderPassContext};
use nara_render_data::{
    CookieAtlasLayout, CookieAtlasLimits, CookieAtlasRegion, CookiePixels, ReflectionCapture3d,
    ReflectionCaptureMode, RenderLayers,
};
use nara_scene::{
    components::ReflectionProbe3dSource,
    spatial::{Frustum, GlobalTransform3d},
};

use crate::{
    Camera3d, CameraShading3d, DirectionalLight, LightCookie3d, LightmapAtlas3d, LightmapUvSet,
    PointLight, ReflectionProbe3d, SpotLight,
};

use super::{
    CachedQuery,
    instances::{Draw, InstanceTable, has_lightmaps},
    lighting::{layers, visible},
};

// Match pbr/gi.wesl. The fourth lane of lightmap_meta is reserved.
const HAS_LIGHTMAP: u32 = 1;
const USE_UV1: u32 = 1 << 1;
const REPLACES_DIFFUSE_IBL: u32 = 1 << 2;
const LABEL: &str = "nara_3d_lightmap_array";
// Cap the resident Rgba16Float lightmap array to 256 MiB (8 bytes per texel) so mixed-size
// atlases cannot trigger multi-gigabyte allocations on ordinary GPUs.
const MAX_LIGHTMAP_ARRAY_BYTES: u64 = 256 * 1024 * 1024;
const BYTES_PER_TEXEL: u64 = 8;
const IDLE_EVICT_FRAMES: u32 = 8;
const SHRINK_HYSTERESIS_FRAMES: u32 = 60;

#[derive(Default)]
pub(super) struct LightmapViews {
    known: bool,
    cameras: Vec<(RenderLayers, Frustum)>,
    capture_layers: RenderLayers,
    cookie_query: CachedQuery<(
        EntityRef<'static>,
        &'static LightCookie3d,
        &'static GlobalTransform3d,
    )>,
    capture_query: CachedQuery<(
        EntityRef<'static>,
        &'static ReflectionCapture3d,
        &'static GlobalTransform3d,
    )>,
    cookie_images: HashMap<ImageContentHash, (u64, ImageAsset)>,
    cookie_order: Vec<ImageContentHash>,
}

impl LightmapViews {
    pub(super) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.known = true;
        self.cameras.clear();
        self.capture_layers = RenderLayers::NONE;
        let maps = has_lightmaps(world);
        let mut has_3d = false;
        let mut lit_layers = RenderLayers::NONE;
        for view in frames.iter().flat_map(|frame| frame.views()) {
            let Some(mapping) = view.mapping_3d() else {
                continue;
            };
            has_3d = true;
            if world
                .get::<Camera3d>(view.camera_entity)
                .is_some_and(|camera| camera.shading != CameraShading3d::Lit)
            {
                continue;
            }
            let layers = world
                .get::<RenderLayers>(view.camera_entity)
                .copied()
                .unwrap_or_default();
            lit_layers = lit_layers.union(layers);
            if maps && let Some(frustum) = Frustum::from_clip_matrix(mapping.world_to_clip_matrix())
            {
                self.cameras.push((layers, frustum));
            }
        }
        // Probe faces share this submission's array and may illuminate independent layers.
        if has_3d {
            for (entity, capture, transform) in self.capture_query.iter(world) {
                if capture.mode != ReflectionCaptureMode::Static
                    && capture.validate().is_ok()
                    && visible(&entity)
                    && transform.translation().is_finite()
                    && (entity.contains::<ReflectionProbe3d>()
                        || entity.contains::<ReflectionProbe3dSource>())
                {
                    self.capture_layers = self.capture_layers.union(capture.capture_layers);
                }
            }
        }
        self.capture_cookies(world, lit_layers.union(self.capture_layers));
    }

    pub(super) fn capture_unknown_cookies(&mut self, world: &World) {
        if !self.known {
            self.capture_cookies(world, RenderLayers::ALL);
        }
    }

    fn capture_cookies(&mut self, world: &World, lit_layers: RenderLayers) {
        self.cookie_images.clear();
        self.cookie_order.clear();
        if lit_layers == RenderLayers::NONE {
            return;
        }
        for (entity, cookie, transform) in self.cookie_query.iter(world) {
            if !visible(&entity) || !lit_layers.intersects(layers(&entity)) {
                continue;
            }
            let projector = entity.contains::<PointLight>()
                || entity.contains::<SpotLight>()
                || (entity.contains::<DirectionalLight>()
                    && cookie.directional_tile_inverse().is_some());
            if projector
                && transform.translation().is_finite()
                && LightCookie3d::projector_axes(transform).is_some()
                && let Some(image) = cookie.resolve(world)
            {
                let id = entity.id().to_bits();
                let (first, _) = self
                    .cookie_images
                    .entry(image.content_hash())
                    .or_insert_with(|| (id, image.clone()));
                *first = (*first).min(id);
            }
        }
        self.cookie_order.extend(self.cookie_images.keys().copied());
        self.cookie_order
            .sort_unstable_by_key(|hash| self.cookie_images[hash].0);
    }

    pub(super) fn clear(&mut self) {
        self.known = false;
        self.cameras.clear();
        self.capture_layers = RenderLayers::NONE;
        self.cookie_images.clear();
        self.cookie_order.clear();
    }

    fn sees(&self, draw: &Draw) -> bool {
        // Hosts that call prepare directly still share one atlas for their submission.
        !self.known
            || self.capture_layers.intersects(draw.layers)
            || self.cameras.iter().any(|&(layers, frustum)| {
                layers.intersects(draw.layers)
                    && draw
                        .bounds
                        .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Page {
    generation: u64,
    layer: u32,
}

struct LightmapArray {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    pages: Vec<Option<Page>>,
}

#[derive(Default)]
struct CookieCache {
    layout: CookieAtlasLayout,
    regions: HashMap<ImageContentHash, CookieAtlasRegion>,
    previous: HashMap<ImageContentHash, CookieAtlasRegion>,
    pixels: Vec<[u16; 4]>,
}

impl CookieCache {
    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        texture: &wgpu::Texture,
        views: &LightmapViews,
        first_layer: u32,
        replaced: bool,
    ) {
        std::mem::swap(&mut self.regions, &mut self.previous);
        self.regions.clear();
        for &(key, mut region) in &self.layout.regions {
            region.layer += first_layer;
            if replaced || self.previous.get(&key) != Some(&region) {
                let image = &views.cookie_images[&key].1;
                if let Some(source) = CookiePixels::new(image) {
                    upload_cookie(context, texture, region, &source, &mut self.pixels);
                } else {
                    continue;
                }
            }
            self.regions.insert(key, region);
        }
    }
}

#[derive(Default)]
pub(super) struct LightmapCache {
    prepared: bool,
    resident: Option<LightmapArray>,
    fallback: Option<wgpu::TextureView>,
    page_draws: HashMap<Page, usize>,
    ordered: Vec<Page>,
    layers: HashMap<Page, u32>,
    cookies: CookieCache,
    idle_frames: u32,
    underused_frames: u32,
}

impl LightmapCache {
    pub(super) fn begin_frame(&mut self) {
        self.prepared = false;
    }

    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        instances: &mut InstanceTable,
        views: &LightmapViews,
    ) {
        if std::mem::replace(&mut self.prepared, true) {
            return;
        }
        self.page_draws.clear();
        self.ordered.clear();
        self.layers.clear();
        for (index, draw) in instances.draws.iter().enumerate() {
            if let Some(map) = &draw.lightmap
                && views.sees(draw)
            {
                let layer = map.layer.min(map.atlas.layer_count() - 1);
                let page = Page {
                    generation: map.atlas.generation(),
                    layer,
                };
                if let Entry::Vacant(slot) = self.page_draws.entry(page) {
                    slot.insert(index);
                    self.ordered.push(page);
                }
            }
        }
        let atlas_at = |draw: usize| {
            &instances.draws[draw]
                .lightmap
                .as_ref()
                .expect("active lightmap draw")
                .atlas
        };
        let limits = context.device.limits();
        let mut size = array_size(1, 1, 0);
        // Admit only actually-referenced pages in deterministic (generation, layer) order while
        // enforcing both hardware limits and the array byte budget.
        self.ordered.sort_unstable();
        self.ordered.retain(|&page| {
            let atlas = atlas_at(self.page_draws[&page]);
            let extent = atlas.extent();
            let next_width = size.width.max(extent.width);
            let next_height = size.height.max(extent.height);
            let next_layers = size.depth_or_array_layers + 1;
            let next_bytes = array_bytes(array_size(next_width, next_height, next_layers));
            if extent.width.max(extent.height) > limits.max_texture_dimension_2d
                || next_layers > limits.max_texture_array_layers
                || next_bytes.is_none_or(|bytes| bytes > MAX_LIGHTMAP_ARRAY_BYTES)
            {
                self.page_draws.remove(&page);
                return false;
            }
            size.width = next_width;
            size.height = next_height;
            size.depth_or_array_layers = next_layers;
            true
        });

        let images = views
            .cookie_order
            .iter()
            .map(|&key| (key, views.cookie_images[&key].1.extent()));
        self.cookies.layout.pack(
            images,
            ImageExtent::new(size.width, size.height),
            size.depth_or_array_layers,
            CookieAtlasLimits {
                max_dimension: limits.max_texture_dimension_2d,
                max_layers: limits.max_texture_array_layers,
                max_texels: MAX_LIGHTMAP_ARRAY_BYTES / BYTES_PER_TEXEL,
            },
        );
        size = array_size(
            self.cookies.layout.extent.width,
            self.cookies.layout.extent.height,
            size.depth_or_array_layers + self.cookies.layout.layers,
        );
        if size.depth_or_array_layers == 0 {
            self.underused_frames = 0;
            self.idle_frames = self.idle_frames.saturating_add(1);
            if self.idle_frames >= IDLE_EVICT_FRAMES {
                self.resident = None;
                self.cookies.regions.clear();
            }
        } else {
            self.idle_frames = 0;
            let needed_bytes = array_bytes(size).unwrap_or(u64::MAX);
            let must_grow = self.resident.as_ref().is_none_or(|array| {
                let current = array.texture.size();
                size.width > current.width
                    || size.height > current.height
                    || size.depth_or_array_layers > current.depth_or_array_layers
            });
            let should_shrink = if must_grow {
                self.underused_frames = 0;
                false
            } else if let Some(array) = &self.resident {
                let current_bytes = array_bytes(array.texture.size()).unwrap_or(0);
                if needed_bytes.saturating_mul(4) <= current_bytes {
                    self.underused_frames = self.underused_frames.saturating_add(1);
                    self.underused_frames >= SHRINK_HYSTERESIS_FRAMES
                } else {
                    self.underused_frames = 0;
                    false
                }
            } else {
                false
            };
            let replace = must_grow || should_shrink;
            if replace {
                self.underused_frames = 0;
                let (texture, view) = create_array(context, size);
                let mut pages = if should_shrink {
                    vec![None; size.depth_or_array_layers as usize]
                } else {
                    let mut prior = self
                        .resident
                        .take()
                        .map_or_else(Vec::new, |array| array.pages);
                    prior.resize(size.depth_or_array_layers as usize, None);
                    prior
                };
                if !should_shrink {
                    pages.truncate(size.depth_or_array_layers as usize);
                }
                self.resident = Some(LightmapArray {
                    texture,
                    view,
                    pages,
                });
            }
            let array = self.resident.as_mut().expect("resident lightmap array");
            let first_cookie_layer =
                array.texture.depth_or_array_layers() - self.cookies.layout.layers;
            let (pages, cookie_slots) = array.pages.split_at_mut(first_cookie_layer as usize);
            cookie_slots.fill(None);
            for (layer, slot) in pages.iter_mut().enumerate() {
                if let Some(page) = *slot
                    && self.page_draws.contains_key(&page)
                {
                    self.layers.insert(page, layer as u32);
                } else {
                    *slot = None;
                }
            }
            let mut free = pages
                .iter_mut()
                .enumerate()
                .filter(|(_, page)| page.is_none());
            for &page in &self.ordered {
                let atlas = atlas_at(self.page_draws[&page]);
                let (slice, upload) = match self.layers.entry(page) {
                    Entry::Occupied(entry) => (*entry.get(), replace),
                    Entry::Vacant(entry) => {
                        let (index, slot) = free.next().expect("array capacity admits all pages");
                        *slot = Some(page);
                        (*entry.insert(index as u32), true)
                    }
                };
                if upload {
                    upload_page(context, &array.texture, atlas, page.layer, slice);
                }
            }
            self.cookies
                .upload(context, &array.texture, views, first_cookie_layer, replace);
        }
        let array_size = self
            .resident
            .as_ref()
            .map_or(size, |array| array.texture.size());
        let texel = Vec2::new(array_size.width as f32, array_size.height as f32).recip();
        for (slot, (draw, data)) in instances.draws.iter().zip(&mut instances.data).enumerate() {
            let (uv, meta) = draw
                .lightmap
                .as_ref()
                .and_then(|map| {
                    let layer = map.layer.min(map.atlas.layer_count() - 1);
                    let &slice = self.layers.get(&Page {
                        generation: map.atlas.generation(),
                        layer,
                    })?;
                    // Each page starts at (0, 0) on its slice. Scale the chart into padded array UVs.
                    let extent = map.atlas.extent();
                    let page = Vec2::new(extent.width as f32, extent.height as f32) * texel;
                    let scale = map.uv_rect.scale * page;
                    let offset = map.uv_rect.offset * page;
                    let flags = HAS_LIGHTMAP
                        | (u32::from(map.uv_set == LightmapUvSet::Uv1) * USE_UV1)
                        | (u32::from(map.replaces_diffuse_ibl) * REPLACES_DIFFUSE_IBL);
                    Some((
                        [scale.x, scale.y, offset.x, offset.y],
                        [slice, flags, map.intensity.to_bits(), 0],
                    ))
                })
                .unwrap_or_default();
            if data.lightmap_uv_rect != uv || data.lightmap_meta != meta {
                data.lightmap_uv_rect = uv;
                data.lightmap_meta = meta;
                instances.dirty.insert(slot);
            }
        }
    }

    pub(super) fn cookie_region(&self, key: ImageContentHash) -> Option<CookieAtlasRegion> {
        if self.cookies.layout.layers == 0 {
            return None;
        }
        self.cookies.regions.get(&key).copied()
    }

    pub(super) fn view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        lit: bool,
    ) -> &wgpu::TextureView {
        if lit
            && (!self.layers.is_empty() || self.cookies.layout.layers != 0)
            && let Some(array) = &self.resident
        {
            return &array.view;
        }
        // WebGPU initializes this texture to black on its first read.
        self.fallback
            .get_or_insert_with(|| create_array(context, array_size(1, 1, 1)).1)
    }
}

fn upload_cookie(
    context: &mut RenderPassContext<'_>,
    texture: &wgpu::Texture,
    region: CookieAtlasRegion,
    source: &CookiePixels<'_>,
    scratch: &mut Vec<[u16; 4]>,
) {
    let [x, y, width, height] = region.rect;
    let rows_per_upload = (128 * 1024 / width).max(1);
    for row in (0..height).step_by(rows_per_upload as usize) {
        let rows = (height - row).min(rows_per_upload);
        scratch.clear();
        scratch.extend(source.rows(row..row + rows));
        context.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                origin: wgpu::Origin3d {
                    x,
                    y: y + row,
                    z: region.layer,
                },
                ..texture.as_image_copy()
            },
            bytemuck::cast_slice(scratch),
            wgpu::TexelCopyBufferLayout {
                bytes_per_row: Some(width * BYTES_PER_TEXEL as u32),
                ..Default::default()
            },
            array_size(width, rows, 1),
        );
    }
}

fn array_bytes(size: wgpu::Extent3d) -> Option<u64> {
    u64::from(size.width)
        .checked_mul(u64::from(size.height))?
        .checked_mul(u64::from(size.depth_or_array_layers))?
        .checked_mul(BYTES_PER_TEXEL)
}

fn array_size(width: u32, height: u32, depth_or_array_layers: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers,
    }
}

fn create_array(
    context: &mut RenderPassContext<'_>,
    size: wgpu::Extent3d,
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some(LABEL),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    (texture, view)
}

fn upload_page(
    context: &mut RenderPassContext<'_>,
    texture: &wgpu::Texture,
    atlas: &LightmapAtlas3d,
    layer: u32,
    slice: u32,
) {
    let extent = atlas.extent();
    context.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            origin: wgpu::Origin3d {
                x: 0,
                y: 0,
                z: slice,
            },
            ..texture.as_image_copy()
        },
        bytemuck::cast_slice(atlas.half_pixels(layer)),
        wgpu::TexelCopyBufferLayout {
            bytes_per_row: Some(extent.width * 8),
            ..Default::default()
        },
        array_size(extent.width, extent.height, 1),
    );
}
