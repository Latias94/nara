use std::collections::{HashMap, HashSet};

use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_asset::image::{ImageAsset, ImageContentHash};
use nara_core::{Diagnostic, DiagnosticSeverity, EntityUuid, Vec2};
use nara_ecs::Entity;
use nara_render_core::gpu::{GpuAllocation, GpuAllocationId, RenderPassContext};
use nara_render_data_3d::{CookieAtlasRegion, CookiePixels, LightmapUvSet};
use nara_scene::SceneInstanceId;

use super::instances::{DrawLightmap, InstanceTable};
use nara_render_data_3d::{DecalPixels, DecalTextureRole3d, LitDecalItem3d};

use nara_render_data_3d::lightmap_packing as packing;

// Match pbr/gi.wesl.
const HAS_LIGHTMAP: u32 = 1;
const USE_UV1: u32 = 1 << 1;
const REPLACES_DIFFUSE_IBL: u32 = 1 << 2;
const DIRECTIONAL: u32 = 1 << 3;
const SHADOWMASK: u32 = 1 << 4;
const LABEL: &str = "nara_3d_lightmap_array";
const MAX_LIGHTMAP_ARRAY_BYTES: u64 = 256 * 1024 * 1024;
const BYTES_PER_TEXEL: u64 = 8;
const IDLE_EVICT_FRAMES: u32 = 8;
const SHRINK_HYSTERESIS_FRAMES: u32 = 60;

/// A baked page, cookie or decal texture competing for the shared light atlas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LightAtlasSource {
    Lightmap {
        generation: u64,
        layer: u32,
    },
    Cookie(ImageContentHash),
    Decal {
        hash: ImageContentHash,
        role: DecalTextureRole3d,
    },
}

impl LightAtlasSource {
    fn page(map: &DrawLightmap) -> Self {
        Self::Lightmap {
            generation: map.atlas.generation(),
            layer: map.atlas.first_page(map.layer),
        }
    }

    fn order(self) -> (u64, u32, [u8; 32]) {
        match self {
            Self::Lightmap { generation, layer } => (generation, layer, [0; 32]),
            Self::Decal { hash, role } => (0, 1 + role as u32, hash.as_bytes()),
            Self::Cookie(hash) => (0, 0, hash.as_bytes()),
        }
    }
}

pub(super) fn shadowmask_key(instance: Option<SceneInstanceId>, uuid: EntityUuid) -> [u32; 4] {
    // Standalone receivers match standalone lights with an explicit EntityIdentity.
    let mut identity = [0; 25];
    identity[..16].copy_from_slice(uuid.as_uuid().as_bytes());
    if let Some(instance) = instance {
        identity[16] = 1;
        identity[17..].copy_from_slice(&instance.raw().to_le_bytes());
    }
    let digest = blake3::hash(&identity);
    let words = digest.as_bytes().as_chunks::<4>().0;
    std::array::from_fn(|i| u32::from_le_bytes(words[i]))
}

/// Lighting used when the atlas cannot admit a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LightAtlasFallback {
    /// The missing baked term contributes zero. Environment and probe diffuse remain disabled.
    MissingBakedIrradiance,
    /// The baked term is omitted. The view's ordinary diffuse lighting still applies.
    OmitBakedContribution,
    /// The light retains its authored color and intensity without cookie modulation.
    UnmodulatedLight,
    OmitDecalTexture,
}

/// A requested source and the fallback used by one affected mesh or light.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LightAtlasDrop {
    pub source: LightAtlasSource,
    pub entity: Entity,
    pub fallback: LightAtlasFallback,
}

/// Admission across the latest prepared submission, including probe capture views.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LightAtlasAdmission {
    pub admitted_sources: usize,
    pub admitted_lightmaps: usize,
    pub admitted_cookies: usize,
    pub admitted_decals: usize,
    pub resident_bytes: u64,
    pub dropped: Vec<LightAtlasDrop>,
    /// Visible mesh entities whose explicit atlas reference failed to resolve.
    pub unresolved_lightmaps: usize,
}

#[derive(Default)]
pub(super) struct LightmapViews {
    draws: HashMap<usize, bool>,
    decal_entities: Vec<Vec<Entity>>,
    decals: HashMap<LightAtlasSource, (ImageAsset, DecalTextureRole3d, Vec<Entity>)>,
    cookies: HashMap<ImageContentHash, CookieRequest>,
}

struct CookieRequest {
    priority: (bool, Entity),
    image: ImageAsset,
    entities: Vec<Entity>,
}

pub(super) fn decal_images(
    item: &LitDecalItem3d,
) -> [Option<(LightAtlasSource, &ImageAsset, DecalTextureRole3d)>; 3] {
    use DecalTextureRole3d::*;
    [
        (item.albedo_texture.as_ref(), Albedo),
        (
            item.normal_texture.as_ref(),
            if item.normal_rg { NormalRg } else { Normal },
        ),
        (item.orm_texture.as_ref(), Orm),
    ]
    .map(|(image, role)| {
        image.map(|image| {
            (
                LightAtlasSource::Decal {
                    hash: image.content_hash(),
                    role,
                },
                image,
                role,
            )
        })
    })
}
impl LightmapViews {
    pub(super) fn add_decal(&mut self, item: &LitDecalItem3d) {
        for (source, image, role) in decal_images(item).into_iter().flatten() {
            self.decals
                .entry(source)
                .or_insert_with(|| {
                    (
                        image.clone(),
                        role,
                        self.decal_entities.pop().unwrap_or_default(),
                    )
                })
                .2
                .push(item.entity);
        }
    }

    pub(super) fn add_draw(&mut self, index: usize, camera: bool) {
        *self.draws.entry(index).or_default() |= camera;
    }

    pub(super) fn add_cookies<'a>(
        &mut self,
        cookies: impl Iterator<Item = (Entity, &'a ImageAsset)>,
        camera: bool,
    ) {
        for (entity, image) in cookies {
            let request =
                self.cookies
                    .entry(image.content_hash())
                    .or_insert_with(|| CookieRequest {
                        priority: (!camera, entity),
                        image: image.clone(),
                        entities: Vec::new(),
                    });
            request.priority = request.priority.min((!camera, entity));
            request.entities.push(entity);
        }
    }

    pub(super) fn clear(&mut self) {
        self.draws.clear();
        self.cookies.clear();
        for (_, (_, _, mut entities)) in self.decals.drain() {
            entities.clear();
            self.decal_entities.push(entities);
        }
    }
}

struct LightmapArray {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    allocation: GpuAllocation,
    regions: HashMap<LightAtlasSource, CookieAtlasRegion>,
}

type AtlasPackRequest = (
    (bool, u8, Option<Entity>),
    LightAtlasSource,
    nara_asset::image::ImageExtent,
    packing::Footprint,
);

#[derive(Default)]
pub(super) struct LightmapCache {
    prepared: bool,
    resident: Option<LightmapArray>,
    fallback: Option<LightmapArray>,
    regions: HashMap<LightAtlasSource, CookieAtlasRegion>,
    prev_regions: HashMap<LightAtlasSource, CookieAtlasRegion>,
    pages: HashMap<LightAtlasSource, ((bool, bool, Entity), usize)>,
    unresolved: HashSet<Entity>,
    requests: Vec<AtlasPackRequest>,
    footprints: Vec<packing::Footprint>,
    failed: Vec<LightAtlasSource>,
    dropped: Vec<LightAtlasDrop>,
    regions_revision: u64,
    applied_size: wgpu::Extent3d,
    applied_table_epoch: u64,
    report: LightAtlasAdmission,
    cookie_pixels: Vec<[u16; 4]>,
    idle_frames: u32,
    underused_frames: u32,
    #[cfg(test)]
    pub(super) last_draw_updates: usize,
    #[cfg(test)]
    pub(super) last_fast_path: bool,
}

fn apply_lightmap_slot(
    slot: usize,
    instances: &mut InstanceTable,
    regions: &HashMap<LightAtlasSource, CookieAtlasRegion>,
    inv_extent: Vec2,
) {
    let draw = &instances.draws[slot];
    let data = &mut instances.data[slot];
    let (uv, meta, lights) = draw.lightmap.as_ref().map_or_else(Default::default, |map| {
        let source = LightAtlasSource::page(map);
        let replaces = u32::from(map.replaces_diffuse_ibl) * REPLACES_DIFFUSE_IBL;
        if let Some(region) = regions.get(&source) {
            let [x, y, w, h] = region.rect;
            let page = Vec2::new(w as f32, h as f32) * inv_extent;
            let scale = map.uv_rect.scale * page;
            let offset = map.uv_rect.offset * page + Vec2::new(x as f32, y as f32) * inv_extent;
            let layout = map.atlas.page_layout();
            let flags = HAS_LIGHTMAP
                | (u32::from(map.uv_set == LightmapUvSet::Uv1) * USE_UV1)
                | (u32::from(layout.directional) * DIRECTIONAL)
                | (u32::from(!layout.shadowmask_lights.is_empty()) * SHADOWMASK)
                | replaces;
            (
                [scale.x, scale.y, offset.x, offset.y],
                [region.layer, flags, map.intensity.to_bits()],
                map.shadowmask_lights,
            )
        } else {
            ([0.0; 4], [0, replaces, 0], [[0; 4]; 4])
        }
    });
    if data.lightmap_uv_rect != uv || data.lightmap_meta != meta || data.shadowmask_lights != lights
    {
        data.lightmap_uv_rect = uv;
        data.lightmap_meta = meta;
        data.shadowmask_lights = lights;
        instances.dirty.insert(slot);
    }
}

impl LightmapCache {
    pub(super) fn begin_frame(&mut self) {
        self.prepared = false;
    }

    pub(super) fn admission(&self) -> &LightAtlasAdmission {
        &self.report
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
        #[cfg(test)]
        {
            self.last_draw_updates = 0;
            self.last_fast_path = false;
        }
        if views.draws.is_empty()
            && views.cookies.is_empty()
            && views.decals.is_empty()
            && self.regions.is_empty()
            && instances.dirty_lightmaps.is_empty()
            && (self.applied_table_epoch == instances.lightmap_epoch.0
                || instances.lightmap_slots.is_empty())
            && self.report.admitted_sources == 0
            && self.report.dropped.is_empty()
            && self.report.unresolved_lightmaps == 0
        {
            self.applied_table_epoch = instances.lightmap_epoch.0;
            self.prepare_array(
                context,
                wgpu::Extent3d {
                    width: 0,
                    height: 0,
                    depth_or_array_layers: 0,
                },
            );
            self.report.resident_bytes = self
                .resident
                .as_ref()
                .map_or(0, |array| array_bytes(array.texture.size()));
            #[cfg(test)]
            {
                self.last_fast_path = true;
            }
            return;
        }

        self.pages.clear();
        self.unresolved.clear();
        for (&index, &camera) in &views.draws {
            let draw = &instances.draws[index];
            if draw.unresolved_lightmap {
                self.unresolved.insert(draw.entity);
            }
            let Some(map) = &draw.lightmap else {
                continue;
            };
            let priority = (!camera, !map.replaces_diffuse_ibl, draw.entity);
            let page = LightAtlasSource::page(map);
            let entry = self.pages.entry(page).or_insert((priority, index));
            if priority < entry.0 {
                *entry = (priority, index);
            }
        }
        self.requests.clear();
        for (&page, &((probe, additive, _), index)) in &self.pages {
            let atlas = &instances.draws[index]
                .lightmap
                .as_ref()
                .expect("indexed lightmap page")
                .atlas;
            let extent = atlas.extent();
            self.requests.push((
                (probe, u8::from(additive), None),
                page,
                extent,
                packing::Footprint {
                    extent,
                    layers: atlas.page_layout().pages_per_set(),
                },
            ));
        }
        for (&hash, cookie) in &views.cookies {
            let image = cookie.image.extent();
            self.requests.push((
                (cookie.priority.0, 2, Some(cookie.priority.1)),
                LightAtlasSource::Cookie(hash),
                image,
                packing::Footprint {
                    extent: packing::cookie_footprint(image),
                    layers: 1,
                },
            ));
        }
        let primary = self.requests.len();
        for (&source, (image, _, _)) in &views.decals {
            let extent = image.extent();
            self.requests.push((
                (false, 3, None),
                source,
                extent,
                packing::Footprint { extent, layers: 1 },
            ));
        }
        self.requests
            .sort_unstable_by_key(|&(priority, source, _, size)| {
                (
                    matches!(source, LightAtlasSource::Decal { .. }),
                    priority,
                    std::cmp::Reverse(size.extent.pixel_count() * u64::from(size.layers)),
                    source.order(),
                )
            });
        self.footprints.clear();
        self.footprints
            .extend(self.requests.iter().map(|&(_, _, _, size)| size));
        let limits = context.device.limits();
        let (size, placements) = pack_array(
            &self.footprints,
            primary,
            &limits,
            context.adapter.get_info().backend,
        );
        std::mem::swap(&mut self.prev_regions, &mut self.regions);
        self.regions.clear();
        for (&(_, source, image, _), placement) in self.requests.iter().zip(placements) {
            if let Some((layer, [x, y])) = placement {
                self.regions.insert(
                    source,
                    CookieAtlasRegion {
                        layer,
                        rect: [x, y, image.width, image.height],
                    },
                );
            }
        }
        self.prepare_array(context, size);
        self.failed.clear();
        if let Some(array) = &mut self.resident {
            for (&source, &region) in &self.regions {
                if array.regions.get(&source) == Some(&region) {
                    continue;
                }
                match source {
                    LightAtlasSource::Lightmap { layer, .. } => {
                        let atlas = &instances.draws[self.pages[&source].1]
                            .lightmap
                            .as_ref()
                            .expect("indexed lightmap page")
                            .atlas;
                        for relative in 0..atlas.page_layout().pages_per_set() {
                            super::bindings::write_layer(
                                context,
                                &array.texture,
                                region.layer + relative,
                                region.rect,
                                bytemuck::cast_slice(atlas.half_pixels(layer + relative)),
                            );
                        }
                    }
                    LightAtlasSource::Decal { .. } => {
                        let (image, role, _) = &views.decals[&source];
                        let Ok(pixels) = DecalPixels::new(image, *role) else {
                            self.failed.push(source);
                            continue;
                        };
                        super::bindings::write_layer(
                            context,
                            &array.texture,
                            region.layer,
                            region.rect,
                            bytemuck::cast_slice(&pixels.pixels),
                        );
                    }
                    LightAtlasSource::Cookie(hash) => {
                        let pixels = CookiePixels::new(&views.cookies[&hash].image)
                            .expect("validated light cookie");
                        upload_cookie(
                            context,
                            &array.texture,
                            region,
                            &pixels,
                            &mut self.cookie_pixels,
                        );
                    }
                }
            }
            for source in self.failed.drain(..) {
                self.regions.remove(&source);
            }
            array.regions.clone_from(&self.regions);
        }
        let size = self
            .resident
            .as_ref()
            .map_or(size, |array| array.texture.size());
        let inv_extent = Vec2::new(size.width as f32, size.height as f32).recip();
        let regions_changed = self.regions != self.prev_regions
            || size != self.applied_size
            || self.applied_table_epoch != instances.lightmap_epoch.0;
        if regions_changed {
            self.regions_revision = self.regions_revision.saturating_add(1);
            self.applied_size = size;
            self.applied_table_epoch = instances.lightmap_epoch.0;
            let lightmap_slots = std::mem::take(&mut instances.lightmap_slots);
            let mut dirty_lightmaps = std::mem::take(&mut instances.dirty_lightmaps);
            for &slot in &lightmap_slots {
                apply_lightmap_slot(slot, instances, &self.regions, inv_extent);
                #[cfg(test)]
                {
                    self.last_draw_updates += 1;
                }
            }
            for slot in dirty_lightmaps.iter().copied() {
                if !lightmap_slots.contains(&slot) && slot < instances.draws.len() {
                    apply_lightmap_slot(slot, instances, &self.regions, inv_extent);
                    #[cfg(test)]
                    {
                        self.last_draw_updates += 1;
                    }
                }
            }
            dirty_lightmaps.clear();
            instances.lightmap_slots = lightmap_slots;
            instances.dirty_lightmaps = dirty_lightmaps;
        } else if !instances.dirty_lightmaps.is_empty() {
            let mut dirty_lightmaps = std::mem::take(&mut instances.dirty_lightmaps);
            for slot in dirty_lightmaps.iter().copied() {
                if slot < instances.draws.len() {
                    apply_lightmap_slot(slot, instances, &self.regions, inv_extent);
                    #[cfg(test)]
                    {
                        self.last_draw_updates += 1;
                    }
                }
            }
            dirty_lightmaps.clear();
            instances.dirty_lightmaps = dirty_lightmaps;
        }

        let (mut admitted_lightmaps, mut admitted_cookies, mut admitted_decals) = (0, 0, 0);
        for source in self.regions.keys() {
            match source {
                LightAtlasSource::Lightmap { .. } => admitted_lightmaps += 1,
                LightAtlasSource::Cookie(_) => admitted_cookies += 1,
                LightAtlasSource::Decal { .. } => admitted_decals += 1,
            }
        }
        self.dropped.clear();
        if admitted_lightmaps < self.pages.len() {
            for &slot in views.draws.keys() {
                let draw = &instances.draws[slot];
                let Some(map) = &draw.lightmap else {
                    continue;
                };
                let source = LightAtlasSource::page(map);
                if !self.regions.contains_key(&source) {
                    self.dropped.push(LightAtlasDrop {
                        source,
                        entity: draw.entity,
                        fallback: if map.replaces_diffuse_ibl {
                            LightAtlasFallback::MissingBakedIrradiance
                        } else {
                            LightAtlasFallback::OmitBakedContribution
                        },
                    });
                }
            }
        }
        if admitted_cookies < views.cookies.len() {
            for (&hash, cookie) in &views.cookies {
                let source = LightAtlasSource::Cookie(hash);
                if !self.regions.contains_key(&source) {
                    self.dropped
                        .extend(cookie.entities.iter().map(|&entity| LightAtlasDrop {
                            source,
                            entity,
                            fallback: LightAtlasFallback::UnmodulatedLight,
                        }));
                }
            }
        }
        if admitted_decals < views.decals.len() {
            for (&source, (_, _, entities)) in &views.decals {
                if !self.regions.contains_key(&source) {
                    self.dropped
                        .extend(entities.iter().map(|&entity| LightAtlasDrop {
                            source,
                            entity,
                            fallback: LightAtlasFallback::OmitDecalTexture,
                        }));
                }
            }
        }
        self.dropped
            .sort_unstable_by_key(|item| (item.fallback, item.source.order(), item.entity));
        self.dropped.dedup();
        if !self.dropped.is_empty() && self.dropped != self.report.dropped {
            emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("render3d.light_atlas.admission".into()),
                message: format!(
                    "Shared light atlas omitted {} mesh, light or decal bindings. Missing decal textures are omitted. Missing IBL-replacing pages contribute zero diffuse irradiance, additive pages omit their baked term, and lights with missing cookies are unmodulated.",
                    self.dropped.len()
                ),
                location: None,
            });
        }
        let unresolved_lightmaps = self.unresolved.len();
        if unresolved_lightmaps > 0 && unresolved_lightmaps != self.report.unresolved_lightmaps {
            emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("render3d.light_atlas.unresolved_lightmaps".into()),
                message: format!(
                    "{unresolved_lightmaps} visible meshes reference an unresolved lightmap atlas."
                ),
                location: None,
            });
        }
        self.report.admitted_sources = self.regions.len();
        self.report.admitted_lightmaps = admitted_lightmaps;
        self.report.admitted_cookies = admitted_cookies;
        self.report.admitted_decals = admitted_decals;
        self.report.resident_bytes = array_bytes(size);
        self.report.dropped.clear();
        self.report.dropped.extend_from_slice(&self.dropped);
        self.report.unresolved_lightmaps = unresolved_lightmaps;
    }

    fn prepare_array(&mut self, context: &mut RenderPassContext<'_>, size: wgpu::Extent3d) {
        if size.depth_or_array_layers == 0 {
            self.underused_frames = 0;
            self.idle_frames = self.idle_frames.saturating_add(1);
            if self.idle_frames >= IDLE_EVICT_FRAMES {
                self.resident = None;
            }
            return;
        }
        self.idle_frames = 0;
        let grow = self.resident.as_ref().is_none_or(|array| {
            let current = array.texture.size();
            size.width > current.width
                || size.height > current.height
                || size.depth_or_array_layers > current.depth_or_array_layers
        });
        let underused = self.resident.as_ref().is_some_and(|array| {
            array_bytes(size).saturating_mul(4) <= array_bytes(array.texture.size())
        });
        self.underused_frames = if !grow && underused {
            self.underused_frames + 1
        } else {
            0
        };
        if grow || self.underused_frames >= SHRINK_HYSTERESIS_FRAMES {
            self.resident = Some(create_array(context, size));
            self.underused_frames = 0;
        }
    }

    pub(super) fn decal_region(&self, source: LightAtlasSource) -> Option<([f32; 4], u32)> {
        let region = self.regions.get(&source)?;
        let size = self.resident.as_ref()?.texture.size();
        let [x, y, w, h] = region.rect.map(|v| v as f32);
        Some((
            [
                x / size.width as f32,
                y / size.height as f32,
                w / size.width as f32,
                h / size.height as f32,
            ],
            region.layer,
        ))
    }
    pub(super) fn cookie_region(&self, key: ImageContentHash) -> Option<CookieAtlasRegion> {
        self.regions.get(&LightAtlasSource::Cookie(key)).copied()
    }

    pub(super) fn view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        lit: bool,
    ) -> (&wgpu::TextureView, GpuAllocationId) {
        let array = if lit
            && !self.regions.is_empty()
            && let Some(array) = &self.resident
        {
            array
        } else {
            self.fallback.get_or_insert_with(|| {
                create_array(
                    context,
                    array_size(context.adapter.get_info().backend, 1, 1, 1),
                )
            })
        };
        (&array.view, array.allocation.id())
    }
}

fn upload_cookie(
    context: &mut RenderPassContext<'_>,
    texture: &wgpu::Texture,
    region: CookieAtlasRegion,
    source: &CookiePixels<'_>,
    scratch: &mut Vec<[u16; 4]>,
) {
    source.visit_mips(|level, pixels| {
        let [x, y, width, height] = region.mip_rect(level).expect("admitted cookie mip");
        let rows_per_upload = (128 * 1024 / width).max(1);
        for row in (0..height).step_by(rows_per_upload as usize) {
            let rows = (height - row).min(rows_per_upload);
            scratch.clear();
            scratch.extend(pixels.take((width * rows) as usize));
            super::bindings::write_layer(
                context,
                texture,
                region.layer,
                [x, y + row, width, rows],
                bytemuck::cast_slice(scratch),
            );
        }
    });
}

fn array_bytes(size: wgpu::Extent3d) -> u64 {
    u64::from(size.width)
        * u64::from(size.height)
        * u64::from(size.depth_or_array_layers)
        * BYTES_PER_TEXEL
}

fn pack_array(
    requests: &[packing::Footprint],
    primary: usize,
    limits: &wgpu::Limits,
    backend: wgpu::Backend,
) -> (wgpu::Extent3d, Vec<packing::Placement>) {
    let budget = MAX_LIGHTMAP_ARRAY_BYTES / BYTES_PER_TEXEL;
    let ([width, height, layers], placements) = packing::pack_prioritized(
        requests,
        primary,
        limits.max_texture_dimension_2d,
        limits.max_texture_array_layers,
        budget,
        |w, h, n| array_size(backend, w, h, n).depth_or_array_layers,
    );
    (array_size(backend, width, height, layers), placements)
}

fn array_size(backend: wgpu::Backend, width: u32, height: u32, layers: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: if layers == 0 {
            0
        } else {
            nara_render_core::gpu::gl_safe_d2_array_layers(backend, width, height, layers)
        },
    }
}

fn create_array(context: &mut RenderPassContext<'_>, size: wgpu::Extent3d) -> LightmapArray {
    let texture = context.create_texture(&crate::gpu::bindings::texture(
        LABEL,
        size,
        wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
    ));
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    LightmapArray {
        texture,
        view,
        allocation: GpuAllocation::default(),
        regions: HashMap::new(),
    }
}

#[test]
fn lightmap_gl_arrays_preserve_idle_state_and_logical_placements() {
    use wgpu::Backend::Gl;
    assert_eq!(array_size(Gl, 1, 1, 0).depth_or_array_layers, 0);
    assert_eq!(array_size(Gl, 1, 1, 1).depth_or_array_layers, 2);
    let footprint = packing::Footprint {
        extent: nara_asset::image::ImageExtent::new(4, 4),
        layers: 6,
    };
    let (size, placements) = pack_array(&[footprint], 1, &wgpu::Limits::default(), Gl);
    assert_eq!(size.depth_or_array_layers, 7);
    assert_eq!(placements, [Some((0, [0; 2]))]);
    let limits = wgpu::Limits {
        max_texture_array_layers: 6,
        ..Default::default()
    };
    // A rectangular layer avoids GL cube-map padding when there is room.
    let (extent, placements) = pack_array(&[footprint], 1, &limits, Gl);
    assert_ne!(extent.width, extent.height);
    assert_eq!(extent.depth_or_array_layers, 6);
    assert_eq!(placements, [Some((0, [0; 2]))]);
    let square_only = wgpu::Limits {
        max_texture_dimension_2d: 4,
        ..limits
    };
    assert_eq!(pack_array(&[footprint], 1, &square_only, Gl).1, [None]);
}

#[test]
fn stale_draw_indices_never_survive_abort_or_uninspected_begin() {
    use nara_render_core::gpu::RenderViewPass;
    let mut pass = super::Gpu3dPass::default();
    pass.lightmap_views.get_mut().add_draw(usize::MAX, true);
    pass.abort_frame();
    assert!(pass.lightmap_views.borrow().draws.is_empty());
    pass.lightmap_views.get_mut().add_draw(usize::MAX, true);
    pass.begin_frame(&nara_ecs::World::new(), &[]);
    assert!(pass.lightmap_views.borrow().draws.is_empty());
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn lightmap_cache_fast_path_steady_state_and_dirty_invalidation() {
    use nara_asset::{AssetSlot, image::ImageExtent};
    use nara_core::Vec2;
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        gpu::{GpuFrameResources, RenderTargetView, WgpuNativeWorkStats},
    };
    use nara_render_data_3d::{Lightmap3d, LightmapAtlas3d, LightmapPageLayout, Mesh3d};
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    let gpu = crate::gpu::gpu_driven::noop_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    let extent = Extent2d::new(8, 8).unwrap();
    let tex = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("lm_test_target"),
        size: wgpu::Extent3d {
            width: 8,
            height: 8,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&Default::default());
    let empty_views = ExtractedViews::default();
    let mut builder = nara_render_core::RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &empty_views,
    );
    builder.add_image(
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
    );
    let packet = builder.build().unwrap().packets()[0].clone();
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let mut ctx = RenderPassContext::new(
        &gpu,
        &mut encoder,
        RenderTargetView {
            view: &view,
            extent,
            format: wgpu::TextureFormat::Rgba8Unorm,
        },
        &packet,
        &mut work,
        &mut resources,
    );

    let mut world = World::new();
    let mesh = crate::geometry::quad(Vec2::ONE).unwrap();
    for _ in 0..16 {
        world.spawn((
            Mesh3d(AssetSlot::inline(mesh.clone())),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
    }
    let lod_views = super::lod::LodViews::default();
    let mut instances = InstanceTable::default();
    instances.sync(&world, &lod_views);

    let mut cache = LightmapCache::default();
    let mut views = LightmapViews::default();

    // (a) Zero lightmaps/cookies/decals takes the O(1) fast path without scanning draws.
    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert!(cache.last_fast_path);
    assert_eq!(cache.last_draw_updates, 0);

    // (b) Add one lightmapped draw with a shadowmask light alongside 16 plain draws.
    let light_uuid = EntityUuid::try_random().unwrap();
    let atlas = LightmapAtlas3d::from_gi_pages(
        ImageExtent::new(4, 4),
        LightmapPageLayout {
            directional: false,
            shadowmask_lights: vec![light_uuid],
        },
        vec![
            vec![[1.0, 1.0, 1.0, 1.0]; 16],
            vec![[1.0, 1.0, 1.0, 1.0]; 16],
        ],
    )
    .unwrap();
    let lm_entity = world
        .spawn((
            Mesh3d(AssetSlot::inline(mesh.clone())),
            Lightmap3d::new(atlas, 0),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    world.increment_change_tick();
    instances.begin_extraction();
    instances.sync(&world, &lod_views);
    let lm_slot = instances
        .draws
        .iter()
        .position(|d| d.entity == lm_entity)
        .unwrap();
    assert_eq!(instances.lightmap_slots.len(), 1);
    views.add_draw(lm_slot, true);

    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert!(!cache.last_fast_path);
    assert_eq!(cache.last_draw_updates, 1);
    assert_ne!(instances.data[lm_slot].lightmap_meta[1] & HAS_LIGHTMAP, 0);
    assert_ne!(instances.data[lm_slot].lightmap_meta[1] & SHADOWMASK, 0);
    assert_eq!(
        instances.data[lm_slot].shadowmask_lights[0],
        shadowmask_key(None, light_uuid)
    );

    // (c) Steady-state frame: zero draw updates, zero dirty slots.
    instances.dirty.clear();
    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert!(!cache.last_fast_path);
    assert_eq!(cache.last_draw_updates, 0);
    assert!(instances.dirty.is_empty());

    // (d) Dirty invalidation: editing Lightmap3d updates ONLY the dirty slot.
    world.get_mut::<Lightmap3d>(lm_entity).unwrap().intensity = 2.5;
    world.increment_change_tick();
    instances.begin_extraction();
    instances.sync(&world, &lod_views);
    assert!(instances.dirty_lightmaps.contains(&lm_slot));
    instances.dirty.clear();
    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert_eq!(cache.last_draw_updates, 1);
    assert_eq!(instances.data[lm_slot].lightmap_meta[2], 2.5f32.to_bits());
    assert!(instances.dirty.contains(&lm_slot));

    // (e) Removing the lightmap clears slot metadata and returns to O(1) fast path next frame.
    world.entity_mut(lm_entity).remove::<Lightmap3d>();
    world.increment_change_tick();
    instances.begin_extraction();
    instances.sync(&world, &lod_views);
    views.clear();
    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert_eq!(instances.data[lm_slot].lightmap_meta, [0; 3]);
    assert!(instances.lightmap_slots.is_empty());

    cache.begin_frame();
    cache.prepare(&mut ctx, &mut instances, &views);
    assert!(cache.last_fast_path);
    assert_eq!(cache.last_draw_updates, 0);
}
