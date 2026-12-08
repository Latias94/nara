use std::collections::{HashMap, hash_map::Entry};

use nara_core::Vec2;
use nara_ecs::World;
use nara_render_core::{RenderFramePacket, gpu::RenderPassContext};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{Camera3d, CameraShading3d, Lightmap3d, LightmapAtlas3d, LightmapUvSet};

use super::instances::{Draw, InstanceTable};

// Match pbr/gi.wesl. The fourth lane of lightmap_meta is reserved.
const HAS_LIGHTMAP: u32 = 1;
const USE_UV1: u32 = 1 << 1;
const REPLACES_DIFFUSE_IBL: u32 = 1 << 2;
const LABEL: &str = "nara_3d_lightmap_array";

#[derive(Default)]
pub(super) struct LightmapViews {
    known: bool,
    cameras: Vec<(RenderLayers, Frustum)>,
}

impl LightmapViews {
    pub(super) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.known = true;
        self.cameras.clear();
        if world.component_id::<Lightmap3d>().is_none() {
            return;
        }
        self.cameras.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    if world
                        .get::<Camera3d>(view.camera_entity)
                        .is_some_and(|camera| camera.shading != CameraShading3d::Lit)
                    {
                        return None;
                    }
                    let frustum =
                        Frustum::from_clip_matrix(view.mapping_3d()?.world_to_clip_matrix())?;
                    let layers = world
                        .get::<RenderLayers>(view.camera_entity)
                        .copied()
                        .unwrap_or_default();
                    Some((layers, frustum))
                }),
        );
    }

    pub(super) fn clear(&mut self) {
        self.known = false;
        self.cameras.clear();
    }

    fn sees(&self, draw: &Draw) -> bool {
        // Hosts that call prepare directly still share one atlas for their submission.
        !self.known
            || self.cameras.iter().any(|&(layers, frustum)| {
                layers.intersects(draw.layers)
                    && draw
                        .bounds
                        .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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
pub(super) struct LightmapCache {
    prepared: bool,
    resident: Option<LightmapArray>,
    fallback: Option<wgpu::TextureView>,
    atlas_draws: HashMap<u64, usize>,
    ordered: Vec<u64>,
    layers: HashMap<Page, u32>,
    scratch: Vec<[u16; 4]>,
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
        self.atlas_draws.clear();
        self.ordered.clear();
        self.layers.clear();
        for (index, draw) in instances.draws.iter().enumerate() {
            if let Some(map) = &draw.lightmap
                && let Entry::Vacant(slot) = self.atlas_draws.entry(map.atlas.generation())
                && views.sees(draw)
            {
                slot.insert(index);
                self.ordered.push(map.atlas.generation());
            }
        }
        let atlas_at = |draw: usize| {
            instances.draws[draw]
                .lightmap
                .as_ref()
                .expect("active lightmap draw")
                .atlas
                .as_ref()
        };
        let limits = context.device.limits();
        let mut size = array_size(1, 1, 0);
        // Admit whole atlases in immutable generation order. A rejected atlas leaves its
        // draws on the regular probe/sky path. Smaller atlases can still fill remaining slots.
        self.ordered.sort_unstable();
        self.ordered.retain(|generation| {
            let atlas = atlas_at(self.atlas_draws[generation]);
            let extent = atlas.extent();
            if extent.width.max(extent.height) > limits.max_texture_dimension_2d
                || atlas.layer_count()
                    > limits.max_texture_array_layers - size.depth_or_array_layers
            {
                self.atlas_draws.remove(generation);
                return false;
            }
            size.width = size.width.max(extent.width);
            size.height = size.height.max(extent.height);
            size.depth_or_array_layers += atlas.layer_count();
            true
        });

        if size.depth_or_array_layers != 0 {
            let replace = self.resident.as_ref().is_none_or(|array| {
                let current = array.texture.size();
                size.width > current.width
                    || size.height > current.height
                    || size.depth_or_array_layers > current.depth_or_array_layers
            });
            if replace {
                let (texture, view) = create_array(context, size);
                let mut pages = self
                    .resident
                    .take()
                    .map_or_else(Vec::new, |array| array.pages);
                pages.resize(size.depth_or_array_layers as usize, None);
                self.resident = Some(LightmapArray {
                    texture,
                    view,
                    pages,
                });
            }
            let array = self.resident.as_mut().expect("resident lightmap array");
            for (layer, slot) in array.pages.iter_mut().enumerate() {
                if let Some(page) = *slot
                    && self.atlas_draws.contains_key(&page.generation)
                {
                    self.layers.insert(page, layer as u32);
                } else {
                    *slot = None;
                }
            }
            let mut free = array
                .pages
                .iter_mut()
                .enumerate()
                .filter(|(_, page)| page.is_none());
            for &generation in &self.ordered {
                let atlas = atlas_at(self.atlas_draws[&generation]);
                for layer in 0..atlas.layer_count() {
                    let page = Page { generation, layer };
                    let (slice, upload) = match self.layers.entry(page) {
                        Entry::Occupied(entry) => (*entry.get(), replace),
                        Entry::Vacant(entry) => {
                            let (index, slot) =
                                free.next().expect("array capacity admits all pages");
                            *slot = Some(page);
                            (*entry.insert(index as u32), true)
                        }
                    };
                    if upload {
                        upload_page(
                            context,
                            &array.texture,
                            atlas,
                            layer,
                            slice,
                            &mut self.scratch,
                        );
                    }
                }
            }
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
        // Oversized conversion scratch is needed only while queuing new pages.
        self.scratch.clear();
    }

    pub(super) fn view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        lit: bool,
    ) -> &wgpu::TextureView {
        if lit
            && !self.layers.is_empty()
            && let Some(array) = &self.resident
        {
            return &array.view;
        }
        // WebGPU initializes this texture to black on its first read.
        self.fallback
            .get_or_insert_with(|| create_array(context, array_size(1, 1, 1)).1)
    }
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
    scratch: &mut Vec<[u16; 4]>,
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
        bytemuck::cast_slice(atlas.half_pixels(layer, scratch)),
        wgpu::TexelCopyBufferLayout {
            bytes_per_row: Some(extent.width * 8),
            ..Default::default()
        },
        array_size(extent.width, extent.height, 1),
    );
}
