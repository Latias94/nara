use std::collections::{HashMap, HashSet};

use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_asset::image::{ImageAsset, ImageContentHash};
use nara_core::{Diagnostic, DiagnosticSeverity, EntityUuid, Vec2};
use nara_ecs::Entity;
use nara_render_core::gpu::{GpuAllocation, GpuAllocationId, RenderPassContext};
use nara_render_data_3d::{CookieAtlasRegion, CookiePixels, LightmapAtlas3d, LightmapUvSet};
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

#[derive(Default)]
pub(super) struct LightmapCache {
    prepared: bool,
    resident: Option<LightmapArray>,
    fallback: Option<LightmapArray>,
    regions: HashMap<LightAtlasSource, CookieAtlasRegion>,
    report: LightAtlasAdmission,
    cookie_pixels: Vec<[u16; 4]>,
    idle_frames: u32,
    underused_frames: u32,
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
        let mut pages = HashMap::new();
        let mut unresolved = HashSet::new();
        for (&index, &camera) in &views.draws {
            let draw = &instances.draws[index];
            if draw.unresolved_lightmap {
                unresolved.insert(draw.entity);
            }
            let Some(map) = &draw.lightmap else {
                continue;
            };
            let priority = (!camera, !map.replaces_diffuse_ibl, draw.entity);
            let page = LightAtlasSource::page(map);
            let entry = pages.entry(page).or_insert((priority, &map.atlas));
            if priority < entry.0 {
                *entry = (priority, &map.atlas);
            }
        }
        let mut requests = Vec::new();
        for (&page, &((probe, additive, _), atlas)) in &pages {
            let extent = atlas.extent();
            requests.push((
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
            requests.push((
                (cookie.priority.0, 2, Some(cookie.priority.1)),
                LightAtlasSource::Cookie(hash),
                image,
                packing::Footprint {
                    extent: packing::cookie_footprint(image),
                    layers: 1,
                },
            ));
        }
        let primary = requests.len();
        for (&source, (image, _, _)) in &views.decals {
            let extent = image.extent();
            requests.push((
                (false, 3, None),
                source,
                extent,
                packing::Footprint { extent, layers: 1 },
            ));
        }
        requests.sort_unstable_by_key(|&(priority, source, _, size)| {
            (
                matches!(source, LightAtlasSource::Decal { .. }),
                priority,
                std::cmp::Reverse(size.extent.pixel_count() * u64::from(size.layers)),
                source.order(),
            )
        });
        let limits = context.device.limits();
        let (size, placements) = pack_array(
            &requests
                .iter()
                .map(|&(_, _, _, size)| size)
                .collect::<Vec<_>>(),
            primary,
            &limits,
            context.adapter.get_info().backend,
        );
        self.regions.clear();
        for ((_, source, image, _), placement) in requests.into_iter().zip(placements) {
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
        let mut failed = Vec::new();
        if let Some(array) = &mut self.resident {
            for (&source, &region) in &self.regions {
                if array.regions.get(&source) == Some(&region) {
                    continue;
                }
                match source {
                    LightAtlasSource::Lightmap { layer, .. } => {
                        let atlas = pages[&source].1;
                        for relative in 0..atlas.page_layout().pages_per_set() {
                            upload_page(
                                context,
                                &array.texture,
                                atlas,
                                layer + relative,
                                CookieAtlasRegion {
                                    layer: region.layer + relative,
                                    ..region
                                },
                            );
                        }
                    }
                    LightAtlasSource::Decal { .. } => {
                        let (image, role, _) = &views.decals[&source];
                        let Ok(pixels) = DecalPixels::new(image, *role) else {
                            failed.push(source);
                            continue;
                        };
                        let [x, y, width, height] = region.rect;
                        context.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                origin: wgpu::Origin3d {
                                    x,
                                    y,
                                    z: region.layer,
                                },
                                ..array.texture.as_image_copy()
                            },
                            bytemuck::cast_slice(&pixels.pixels),
                            wgpu::TexelCopyBufferLayout {
                                bytes_per_row: Some(width * 8),
                                ..Default::default()
                            },
                            wgpu::Extent3d {
                                width,
                                height,
                                depth_or_array_layers: 1,
                            },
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
            for source in failed {
                self.regions.remove(&source);
            }
            array.regions.clone_from(&self.regions);
        }
        let mut dropped = Vec::new();
        let size = self
            .resident
            .as_ref()
            .map_or(size, |array| array.texture.size());
        let inv_extent = Vec2::new(size.width as f32, size.height as f32).recip();
        for (slot, (draw, data)) in instances.draws.iter().zip(&mut instances.data).enumerate() {
            let (uv, meta, lights) = draw.lightmap.as_ref().map_or_else(Default::default, |map| {
                let source = LightAtlasSource::page(map);
                let replaces = u32::from(map.replaces_diffuse_ibl) * REPLACES_DIFFUSE_IBL;
                if let Some(region) = self.regions.get(&source) {
                    let [x, y, w, h] = region.rect;
                    let page = Vec2::new(w as f32, h as f32) * inv_extent;
                    let scale = map.uv_rect.scale * page;
                    let offset =
                        map.uv_rect.offset * page + Vec2::new(x as f32, y as f32) * inv_extent;
                    let layout = map.atlas.page_layout();
                    let flags = HAS_LIGHTMAP
                        | (u32::from(map.uv_set == LightmapUvSet::Uv1) * USE_UV1)
                        | (u32::from(layout.directional) * DIRECTIONAL)
                        | (u32::from(!layout.shadowmask_lights.is_empty()) * SHADOWMASK)
                        | replaces;
                    let mut lights = [[0; 4]; 4];
                    for (channel, &uuid) in lights.iter_mut().zip(&layout.shadowmask_lights) {
                        *channel = shadowmask_key(map.instance, uuid);
                    }
                    (
                        [scale.x, scale.y, offset.x, offset.y],
                        [region.layer, flags, map.intensity.to_bits()],
                        lights,
                    )
                } else {
                    if views.draws.contains_key(&slot) {
                        dropped.push(LightAtlasDrop {
                            source,
                            entity: draw.entity,
                            fallback: if map.replaces_diffuse_ibl {
                                LightAtlasFallback::MissingBakedIrradiance
                            } else {
                                LightAtlasFallback::OmitBakedContribution
                            },
                        });
                    }
                    ([0.0; 4], [0, replaces, 0], [[0; 4]; 4])
                }
            });
            if data.lightmap_uv_rect != uv
                || data.lightmap_meta != meta
                || data.shadowmask_lights != lights
            {
                data.lightmap_uv_rect = uv;
                data.lightmap_meta = meta;
                data.shadowmask_lights = lights;
                instances.dirty.insert(slot);
            }
        }
        for (&hash, cookie) in &views.cookies {
            let source = LightAtlasSource::Cookie(hash);
            if !self.regions.contains_key(&source) {
                dropped.extend(cookie.entities.iter().map(|&entity| LightAtlasDrop {
                    source,
                    entity,
                    fallback: LightAtlasFallback::UnmodulatedLight,
                }));
            }
        }
        for (&source, (_, _, entities)) in &views.decals {
            if !self.regions.contains_key(&source) {
                dropped.extend(entities.iter().map(|&entity| LightAtlasDrop {
                    source,
                    entity,
                    fallback: LightAtlasFallback::OmitDecalTexture,
                }));
            }
        }
        dropped.sort_unstable_by_key(|item| (item.fallback, item.source.order(), item.entity));
        dropped.dedup();
        if !dropped.is_empty() && dropped != self.report.dropped {
            emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("render3d.light_atlas.admission".into()),
                message: format!(
                    "Shared light atlas omitted {} mesh, light or decal bindings. Missing decal textures are omitted. Missing IBL-replacing pages contribute zero diffuse irradiance, additive pages omit their baked term, and lights with missing cookies are unmodulated.",
                    dropped.len()
                ),
                location: None,
            });
        }
        let unresolved_lightmaps = unresolved.len();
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
        let (mut admitted_lightmaps, mut admitted_cookies, mut admitted_decals) = (0, 0, 0);
        for source in self.regions.keys() {
            match source {
                LightAtlasSource::Lightmap { .. } => admitted_lightmaps += 1,
                LightAtlasSource::Cookie(_) => admitted_cookies += 1,
                LightAtlasSource::Decal { .. } => admitted_decals += 1,
            }
        }
        self.report = LightAtlasAdmission {
            admitted_sources: self.regions.len(),
            admitted_lightmaps,
            admitted_cookies,
            admitted_decals,
            resident_bytes: array_bytes(size),
            dropped,
            unresolved_lightmaps,
        };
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
                wgpu::Extent3d {
                    width,
                    height: rows,
                    depth_or_array_layers: 1,
                },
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
    LightmapArray {
        texture,
        view,
        allocation: GpuAllocation::default(),
        regions: HashMap::new(),
    }
}

fn upload_page(
    context: &mut RenderPassContext<'_>,
    texture: &wgpu::Texture,
    atlas: &LightmapAtlas3d,
    layer: u32,
    region: CookieAtlasRegion,
) {
    let [x, y, width, height] = region.rect;
    context.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            origin: wgpu::Origin3d {
                x,
                y,
                z: region.layer,
            },
            ..texture.as_image_copy()
        },
        bytemuck::cast_slice(atlas.half_pixels(layer)),
        wgpu::TexelCopyBufferLayout {
            bytes_per_row: Some(width * 8),
            ..Default::default()
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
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
