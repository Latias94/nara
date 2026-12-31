use std::{cmp::Reverse, sync::Arc};

mod effects;
mod text;
use effects::{extract_particles, extract_trail};
pub use text::{Text2dLayoutCache, Text2dLayoutStats};

use crate::inclusive_query::InclusiveQuery;
use crate::lighting::Unlit2d;
use crate::material::ShaderMaterial2d;
use crate::particles::{ParticleEmitter2d, ParticleEmitterState2d};
use crate::sprite::{
    NineSlice, PainterOrder, RenderOrderScene, SliceAxis, Sprite, SpriteMaterial, SpriteScaleMode,
    projected_sort_offset, sanitize_normal_scale,
};
use crate::tilemap::{TileSet, Tilemap};
use crate::trail::{Trail2d, Trail2dRamps, Trail2dState};
use nara_asset::{AssetServer, AssetStates, Assets, Handle, TextureRef};
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Entity, Has, Or, Query, Res, ResMut, Resource, SystemParam, With,
    bevy_ecs::{self, entity::EntityHashSet, error::BevyError, query::QueryData},
};
use nara_render_core::image::{ImageAsset, ImageExtent, PreparedImageSnapshot};
use nara_render_data::{
    FontAtlas2d, LightSurface2d, LocalLightOptics2d, Pickable2d, PointLight2d, RenderLayers,
    SpotLight2d, Text2d,
};
use nara_scene::spatial::{
    ChildOf, Children, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility,
};

use super::tile_chunks::{ExtractedTilemap, TileChunkCache};
use crate::sprite_render::{
    ExtractedSprite, ExtractedSpriteKind, ExtractedSprites, PreparedMaterial2d, PreparedTexture2d,
    SpriteInstance, SpriteRenderStats, TextureUvRect,
};

#[derive(Resource)]
struct BitmapFont(FontAtlas2d);

#[derive(Debug, Default, Resource)]
pub(crate) struct ExtractedSpriteScratch {
    sprites: super::types::SpriteSnapshot,
    stats: SpriteRenderStats,
    branches: EntityHashSet,
    pending: Vec<Entity>,
    tile_chunks: TileChunkCache,
    layouts: Text2dLayoutCache,
    coverage: text::CoveragePages,
}

#[derive(QueryData)]
pub(crate) struct SpriteSource {
    entity: Entity,
    text: Option<&'static Text2d>,
    sprite: Option<&'static Sprite>,
    tilemap: Option<&'static Tilemap>,
    emitter: Option<(&'static ParticleEmitter2d, &'static ParticleEmitterState2d)>,
    trail: Option<(&'static Trail2d, &'static Trail2dState)>,
    ramps: Option<&'static Trail2dRamps>,
    binding: Option<&'static ShaderMaterial2d>,
    overrides: Option<&'static nara_render_data::MaterialParameterOverrides>,
    global: Option<&'static GlobalTransform>,
    visibility: Option<&'static InheritedVisibility>,
    layers: Option<&'static RenderLayers>,
    unlit: Has<Unlit2d>,
    receiver: Option<&'static nara_render_data::LightReceiver2d>,
    surface: Option<&'static nara_render_data::LightSurface2d>,
    emissive: Option<&'static nara_render_data::Emissive2d>,
    pickable: Has<Pickable2d>,
}

pub(super) type SpriteFilter = Or<(
    With<Sprite>,
    With<Text2d>,
    With<Tilemap>,
    With<ParticleEmitter2d>,
    With<Trail2d>,
)>;

type LightingImageSources = (
    Option<&'static LightSurface2d>,
    Option<&'static LocalLightOptics2d>,
);
type LightingImageFilter = Or<(
    (With<LightSurface2d>, SpriteFilter),
    (
        With<LocalLightOptics2d>,
        Or<(With<PointLight2d>, With<SpotLight2d>)>,
    ),
)>;

#[derive(Clone, Copy)]
struct SourceStyle {
    layers: RenderLayers,
    unlit: bool,
    has_normal_map: bool,
    order: GlobalRenderOrder2d,
    affine: Affine2,
}

impl SourceStyle {
    fn painter(self, layer: i32, sort_key: i32, anchor: Option<Vec2>) -> Option<PainterOrder> {
        let sort_y = anchor.map_or(0.0, |anchor| self.affine.transform_point2(anchor).y);
        PainterOrder {
            layer,
            z: 0.0,
            sort_key,
            sort_y,
        }
        .resolve(self.order, self.affine)
    }

    fn sort_offset(self, anchor: Option<Vec2>) -> Option<f32> {
        projected_sort_offset(self.order, self.affine)
            .or_else(|| anchor.map(|anchor| self.affine.transform_vector2(anchor).y))
    }
}

type SourceHierarchy<'w, 's> =
    InclusiveQuery<'w, 's, (Option<&'static ChildOf>, Option<&'static Children>)>;

#[derive(SystemParam)]
pub(crate) struct SpriteSources<'w, 's> {
    sources: Query<'w, 's, SpriteSource, SpriteFilter>,
    parented: Query<'w, 's, (), (With<ChildOf>, SpriteFilter)>,
    hierarchy: SourceHierarchy<'w, 's>,
    orders: RenderOrderScene<'w, 's>,
}

/// Insert this resource before extraction to refresh the world-space sprite snapshot even
/// when no 2D camera is active. Headless consumers and editors that retain packets should
/// opt in to keep sprite data and texture requests current across camera-free frames.
/// A retained packet describes its capture time. This does not create views or draw batches
/// for a missing camera. Remove the resource to skip this work when views are absent.
#[derive(Resource, Default)]
pub struct ExtractSpritesWithoutViews;

fn needs_sprites(views: Option<&nara_render_core::ExtractedViews>, headless: bool) -> bool {
    headless
        || views.is_none_or(|views| {
            views
                .as_slice()
                .iter()
                .any(|view| view.mapping_2d().is_some())
        })
}

pub(crate) fn request_textures(
    world: &mut nara_ecs::World,
    mut pending: nara_ecs::Local<Vec<nara_asset::AssetProductRef>>,
    texts: &mut nara_ecs::QueryState<&Text2d>,
    (sprites, bindings): (
        &mut nara_ecs::QueryState<&Sprite>,
        &mut nara_ecs::QueryState<&ShaderMaterial2d>,
    ),
    tilemaps: &mut nara_ecs::QueryState<&Tilemap>,
    lighting_images: &mut nara_ecs::QueryState<LightingImageSources, LightingImageFilter>,
    #[cfg(feature = "wgpu")] mut scene: nara_ecs::Local<super::scene::SceneCapture>,
) -> Result<(), BevyError> {
    if !needs_sprites(
        world.get_resource(),
        world.contains_resource::<ExtractSpritesWithoutViews>(),
    ) {
        #[cfg(feature = "wgpu")]
        scene.capture(world);
        return Ok(());
    }
    if !world.contains_resource::<BitmapFont>() && texts.iter(world).any(|t| t.font.is_none()) {
        let (font, image) = FontAtlas2d::bitmap_ascii().map_err(BevyError::error)?;
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(font.image, image);
        world.insert_resource(BitmapFont(font));
    }
    pending.clear();
    let mut note = |texture: &TextureRef| {
        pending.extend(texture.product_ref());
    };
    for sprite in sprites.iter(world) {
        sprite.material.texture.iter().for_each(&mut note);
    }
    for binding in bindings.iter(world) {
        binding.textures().values().for_each(&mut note);
    }
    let tilesets = world.get_resource::<Assets<TileSet>>();
    for map in tilemaps.iter(world) {
        let tileset = map.published_tileset(tilesets, world.get_resource());
        tileset
            .and_then(|tileset| tileset.material().texture.as_ref())
            .into_iter()
            .for_each(&mut note);
    }
    for (surface, optics) in lighting_images.iter(world) {
        pending.extend(
            surface
                .into_iter()
                .flat_map(super::surface::image_slots)
                .chain(optics.and_then(|optics| optics.cookie.as_ref()))
                .filter_map(nara_asset::AssetSlot::product_ref),
        );
    }
    pending.sort_unstable();
    pending.dedup();
    for &product in pending.iter() {
        let _ = nara_asset::AssetResolver::<ImageAsset>::request(
            world,
            &nara_asset::AssetSlot::product(product),
        );
    }
    #[cfg(feature = "wgpu")]
    scene.capture(world);
    Ok(())
}

#[derive(SystemParam)]
pub(crate) struct SpriteAssets<'w> {
    views: Option<Res<'w, nara_render_core::ExtractedViews>>,
    headless: Option<Res<'w, ExtractSpritesWithoutViews>>,
    server: Option<Res<'w, AssetServer>>,
    fonts: Option<Res<'w, Assets<FontAtlas2d>>>,
    bitmap: Option<Res<'w, BitmapFont>>,
    residency: Option<Res<'w, nara_render_data::GlyphResidencyCache>>,
    ledger: Option<Res<'w, nara_asset::MemoryLedgerResource>>,
    #[cfg(feature = "wgpu")]
    pressure: Option<Res<'w, nara_render_core::gpu::RenderMemoryPressure>>,
    clock: Option<Res<'w, crate::tilemap::TileAnimationClock>>,
    tilesets: Option<Res<'w, Assets<TileSet>>>,
    states: Option<Res<'w, AssetStates>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
}

impl SpriteAssets<'_> {
    fn font(&self, handle: Handle<FontAtlas2d>) -> Option<&FontAtlas2d> {
        crate::published_asset(self.fonts.as_deref()?, self.states.as_deref(), handle)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("2D draw entity {0:?} has no GlobalTransform")]
struct MissingGlobalTransform(Entity);

pub(crate) fn extract_sprites(
    mut extracted: ResMut<ExtractedSprites>,
    mut stats: ResMut<SpriteRenderStats>,
    mut scratch: ResMut<ExtractedSpriteScratch>,
    sources: SpriteSources,
    assets: SpriteAssets,
    #[cfg(feature = "wgpu")] batches: Option<ResMut<super::SpriteBatches>>,
) -> Result<(), BevyError> {
    let publish = |extracted: &mut ExtractedSprites, next: &mut super::types::SpriteSnapshot| {
        #[cfg(feature = "wgpu")]
        if let Some(mut batches) = batches {
            batches.snapshot = None;
        }
        extracted.publish(next);
    };
    let SpriteSources {
        sources,
        parented,
        hierarchy: InclusiveQuery(hierarchy),
        orders,
    } = sources;
    let capture_image = |handle| {
        PreparedImageSnapshot::capture(handle, assets.images.as_deref()?, assets.states.as_deref()?)
    };
    let capture_map = |scratch: &mut super::types::SpriteSnapshot,
                       slot: &nara_asset::AssetSlot<ImageAsset>| {
        scratch
            .pin_texture(
                &TextureRef::Image(slot.clone()),
                assets.server.as_deref(),
                capture_image,
            )
            .map_or(super::NormalMapState::Pending, |texture| match texture {
                PreparedTexture2d::Image(image) | PreparedTexture2d::Product(_, image) => {
                    super::NormalMapState::Ready(image.resource().clone())
                }
                PreparedTexture2d::Inline(image) => super::NormalMapState::Ready(image),
                PreparedTexture2d::RenderTarget(_) => super::NormalMapState::Absent,
            })
    };
    let scratch = &mut *scratch;
    scratch.sprites.clear();
    scratch.stats = SpriteRenderStats::default();
    scratch.branches.clear();
    scratch.pending.clear();

    if !needs_sprites(assets.views.as_deref(), assets.headless.is_some()) {
        publish(&mut extracted, &mut scratch.sprites);
        *stats = SpriteRenderStats::default();
        scratch.tile_chunks = TileChunkCache::default();
        scratch.layouts.clear();
        scratch.coverage = Default::default();
        return Ok(());
    }
    let pressure = assets
        .ledger
        .as_ref()
        .map_or(nara_core::MemoryPressureLevel::Nominal, |ledger| {
            ledger.0.pressure(nara_core::MemoryDomainClass::CpuLinear)
        });
    #[cfg(feature = "wgpu")]
    let pressure = pressure.max(
        assets
            .pressure
            .as_ref()
            .map_or(nara_core::MemoryPressureLevel::Nominal, |p| p.0),
    );
    // With only roots, entity index alone defines extraction order. Avoid building
    // a branch set and looking up parents and children for every independent quad.
    let roots_only = parented.is_empty();
    for source in &sources {
        if source
            .visibility
            .is_some_and(|visibility| !visibility.get())
        {
            continue;
        }
        let mut entity = source.entity;
        if source.global.is_none() {
            return Err(BevyError::error(MissingGlobalTransform(entity)));
        }
        if roots_only {
            scratch.pending.push(entity);
            continue;
        }
        while scratch.branches.insert(entity) {
            let parent = hierarchy
                .get(entity)
                .ok()
                .and_then(|(parent, _)| parent)
                .map(ChildOf::parent)
                .filter(|parent| hierarchy.contains(*parent));
            let Some(parent) = parent else {
                scratch.pending.push(entity);
                break;
            };
            entity = parent;
        }
    }
    scratch
        .pending
        .sort_unstable_by_key(|entity| Reverse(entity.index_u32()));

    while !scratch.pending.is_empty() || !scratch.branches.is_empty() {
        if scratch.pending.is_empty() {
            scratch.pending.extend(scratch.branches.iter().copied());
            scratch
                .pending
                .sort_unstable_by_key(|entity| Reverse(entity.index_u32()));
        }
        let Some(entity) = scratch.pending.pop() else {
            break;
        };
        if !roots_only && !scratch.branches.remove(&entity) {
            continue;
        }
        if !roots_only && let Ok((_, Some(children))) = hierarchy.get(entity) {
            scratch.pending.extend(
                children
                    .iter()
                    .rev()
                    .copied()
                    .filter(|child| scratch.branches.contains(child)),
            );
        }
        let Ok(SpriteSourceItem {
            sprite,
            text,
            tilemap,
            trail,
            ramps,
            emitter,
            binding,
            overrides,
            global: Some(global),
            visibility,
            layers,
            unlit,
            receiver,
            surface,
            emissive,
            pickable,
            ..
        }) = sources.get(entity)
        else {
            continue;
        };
        if !roots_only && visibility.is_some_and(|visibility| !visibility.get()) {
            continue;
        }
        let Some(affine) = crate::finite_xy_affine(global) else {
            continue;
        };
        let style = SourceStyle {
            layers: layers.copied().unwrap_or_default(),
            unlit,
            has_normal_map: surface.is_some_and(|surface| surface.normal_map.is_some()),
            order: orders.get(entity),
            affine,
        };
        if receiver.is_some() || surface.is_some() || emissive.is_some() {
            let captured =
                super::surface::CapturedSurface2d::capture(receiver, surface, emissive, |slot| {
                    capture_map(&mut scratch.sprites, slot)
                });
            Arc::make_mut(&mut scratch.sprites.surfaces).insert(entity, captured);
        }
        if let Some((emitter, state)) = emitter {
            extract_particles(
                scratch,
                entity,
                emitter,
                state,
                global,
                style,
                capture_image,
            );
        }
        if let Some((trail, state)) = trail {
            extract_trail(scratch, entity, trail, state, ramps, style);
        }
        if !crate::xy_has_area(affine) {
            continue;
        }
        if let Some(text) = text {
            let font = match text.font {
                Some(handle) => assets
                    .font(handle)
                    .or_else(|| text.fallback_fonts.iter().find_map(|&h| assets.font(h))),
                None => assets.bitmap.as_ref().map(|f| &f.0),
            };
            if let Some(font) = font {
                let layout = scratch.layouts.resolve(
                    entity,
                    text,
                    font,
                    &assets,
                    &mut scratch.stats.text_layout,
                );
                for glyph in &layout.glyphs {
                    let page = scratch.sprites.pin_image(glyph.image, capture_image);
                    let mut sprite = Sprite::from_image(glyph.image, glyph.size);
                    if let Some(page) = page
                        && let Some(coverage) = scratch.coverage.resolve(page, glyph)?
                    {
                        sprite.material.texture = Some(TextureRef::inline(coverage));
                    }
                    sprite.material.tint = text.color;
                    sprite.material.sampler = glyph.sampler;
                    sprite.layer = text.layer;
                    sprite.sort_key = text.sort_key;
                    sprite.texture_region = Some(glyph.region);
                    let Some(mut quad) = extract_sprite(
                        entity,
                        &sprite,
                        glyph.center,
                        style,
                        scratch.sprites.len() as u64,
                    ) else {
                        continue;
                    };
                    if glyph.lane == nara_render_data::GlyphRasterLane::PixelCrisp {
                        quad.kind = ExtractedSpriteKind::PixelCrispGlyph;
                    }
                    quad.pickable = pickable;
                    scratch.sprites.push(quad);
                    scratch.stats.extracted_sprites =
                        scratch.stats.extracted_sprites.saturating_add(1);
                }
            }
        }
        let mut material = None;
        if let Some(binding) = binding.filter(|_| sprite.is_some() || tilemap.is_some()) {
            let binding =
                overrides.map_or_else(|| binding.clone(), |o| binding.capture_overrides(o));
            let Ok(captured) = capture_material(binding, |handle| {
                scratch
                    .sprites
                    .pin_texture(handle, assets.server.as_deref(), capture_image)
            }) else {
                scratch.stats.unprepared_textures =
                    scratch.stats.unprepared_textures.saturating_add(1);
                continue;
            };
            material = Some(captured);
        }
        if let Some(sprite) = sprite
            && let Some(mut extracted) = extract_sprite(
                entity,
                sprite,
                sprite.local_center(),
                style,
                scratch.sprites.len() as u64,
            )
        {
            if let Some(tint) = overrides.and_then(|o| o.base_color()) {
                extracted.color = tint;
            }
            inherit_sort(&mut extracted, sprite, style, &sources, &hierarchy, &orders);
            extracted.pickable = pickable;
            extracted.material_extension = if tilemap.is_some() {
                material.clone()
            } else {
                material.take()
            };
            if let Some(handle) = extracted.normal_map {
                scratch.sprites.pin_image(handle, capture_image);
            }
            let extent = sprite.material.texture.as_ref().and_then(|texture| {
                scratch
                    .sprites
                    .pin_texture_extent(texture, assets.server.as_deref(), capture_image)
            });
            visit_sprite_quads(sprite, extracted, extent, |mut quad| {
                quad.source_order = scratch.sprites.len() as u64;
                scratch.sprites.push(quad);
            });
            scratch.stats.extracted_sprites = scratch.stats.extracted_sprites.saturating_add(1);
        }

        let Some(tilemap) = tilemap else { continue };
        let Some(order) = style.painter(tilemap.layer.index, tilemap.sort_key, None) else {
            continue;
        };
        let tileset =
            tilemap.published_tileset(assets.tilesets.as_deref(), assets.states.as_deref());
        if tilemap.tileset.is_some() && tileset.is_none() {
            scratch.stats.missing_tilesets = scratch.stats.missing_tilesets.saturating_add(1);
            continue;
        }
        let tilemap_defaults =
            tileset.map_or_else(super::surface::TileSetSurfaceDefaults::default, |set| {
                super::surface::TileSetSurfaceDefaults {
                    normal_map: set.normal_map(),
                    specular_roughness_map: set.specular_roughness_map(),
                    mask_map: set.mask_map(),
                }
            });
        if !tilemap_defaults.is_empty() {
            let captured = super::surface::CapturedSurface2d::capture_for_tilemap(
                receiver,
                surface,
                emissive,
                tilemap_defaults,
                |slot| capture_map(&mut scratch.sprites, slot),
            );
            Arc::make_mut(&mut scratch.sprites.tilemap_surfaces).insert(entity, captured);
        }
        let tilemap_has_normal_map = style.has_normal_map || tilemap_defaults.normal_map.is_some();
        let chunks =
            scratch
                .tile_chunks
                .capture(entity, tilemap, affine, tileset, tilemap_has_normal_map);
        let value = tileset.map_or_else(SpriteMaterial::default, |tileset| {
            tileset.material().clone()
        });
        if chunks.cell_count > chunks.invalid_texture_regions
            && let Some(texture) = &value.texture
        {
            scratch
                .sprites
                .pin_texture_extent(texture, assets.server.as_deref(), capture_image);
        }
        let first_sprite = scratch.sprites.len() as u64;
        scratch.stats.invalid_tile_regions = scratch
            .stats
            .invalid_tile_regions
            .saturating_add(u32::try_from(chunks.invalid_tile_regions).unwrap_or(u32::MAX));
        scratch.stats.extracted_tile_cells = scratch
            .stats
            .extracted_tile_cells
            .saturating_add(u32::try_from(chunks.cell_count).unwrap_or(u32::MAX));
        scratch.sprites.push_tilemap(ExtractedTilemap {
            entity,
            layers: style.layers,
            unlit: style.unlit,
            first_sprite,
            playback: tileset
                .filter(|set| !set.animations.is_empty())
                .and_then(|set| {
                    Some(super::tile_chunks::TilePlayback {
                        atlas: set.atlas()?,
                        animations: Arc::clone(&set.animations),
                        elapsed_ms: assets.clock.as_ref().map_or(0, |c| c.elapsed_ms),
                    })
                }),
            material: value,
            material_extension: material,
            order,
            sort_offset: style.sort_offset(None),
            chunks,
        });
    }

    scratch.layouts.retain(|entity| {
        sources
            .get(entity)
            .is_ok_and(|source| source.text.is_some())
    });
    scratch.layouts.apply_memory_pressure(pressure);
    scratch.coverage.finish_frame(pressure);
    scratch.tile_chunks.retain(|entity, instance, revision| {
        sources.get(entity).is_ok_and(|source| {
            source.tilemap.is_some_and(|map| {
                Arc::ptr_eq(map.instance(), instance) && map.cell_revision() == revision
            })
        })
    });
    publish(&mut extracted, &mut scratch.sprites);
    *stats = scratch.stats;
    Ok(())
}

#[cfg(feature = "wgpu")]
pub(crate) fn retains_tile_geometry(
    world: &nara_ecs::World,
    entity: Entity,
    coord: crate::tilemap::TileChunkCoord,
    geometry: &std::sync::Weak<[super::SpriteInstance]>,
) -> Option<bool> {
    let scratch = world.get_resource::<ExtractedSpriteScratch>()?;
    Some(
        scratch
            .tile_chunks
            .retains_geometry(entity, coord, geometry),
    )
}

pub(crate) fn capture_material(
    binding: ShaderMaterial2d,
    mut capture: impl FnMut(&TextureRef) -> Option<PreparedTexture2d>,
) -> Result<Arc<PreparedMaterial2d>, ()> {
    let declaration = binding.generation().declaration();
    let mut textures = Vec::with_capacity(declaration.textures().len());
    for field in declaration.textures() {
        let handle = binding.textures().get(field.id()).ok_or(())?;
        textures.push((field.binding(), capture(handle).ok_or(())?));
    }
    textures.sort_unstable_by_key(|(binding, _)| *binding);
    Ok(Arc::new(PreparedMaterial2d { binding, textures }))
}

fn inherit_sort<'a>(
    draw: &mut ExtractedSprite,
    sprite: &'a Sprite,
    style: SourceStyle,
    sources: &'a Query<SpriteSource, SpriteFilter>,
    hierarchy: &Query<(Option<&ChildOf>, Option<&Children>)>,
    orders: &RenderOrderScene,
) {
    if !sprite.inherit_sort {
        return;
    }
    inherit_from(draw, sprite, style, sources.iter().len(), |entity| {
        let parent = sources.get(hierarchy.get(entity).ok()?.0?.parent()).ok()?;
        Some((
            parent.entity,
            parent.sprite?,
            crate::finite_xy_affine(parent.global?)?,
            orders.get(parent.entity),
        ))
    });
}

fn inherit_from<'a>(
    draw: &mut ExtractedSprite,
    mut sprite: &'a Sprite,
    mut style: SourceStyle,
    limit: usize,
    parent: impl Fn(Entity) -> Option<(Entity, &'a Sprite, Affine2, GlobalRenderOrder2d)>,
) {
    let mut entity = draw.entity;
    for _ in 0..limit {
        if !sprite.inherit_sort
            || sprite.layer != 0
            || style.order.layer != 0
            || style.order.sort_group.is_some()
            || style.sort_offset(sprite.y_sort_anchor).is_some()
        {
            break;
        }
        let Some((parent, parent_sprite, affine, order)) = parent(entity) else {
            break;
        };
        style = SourceStyle {
            order,
            affine,
            ..style
        };
        let Some(order) = style.painter(
            parent_sprite.layer,
            parent_sprite.sort_key,
            parent_sprite.y_sort_anchor,
        ) else {
            break;
        };
        if sprite.sort_key != 0 && sprite.sort_key != order.sort_key {
            break;
        }
        entity = parent;
        sprite = parent_sprite;
        draw.layer = order.layer;
        draw.sort_key = order.sort_key;
        draw.world_sort_y = order.sort_y;
        draw.sort_y_from_entity = style
            .sort_offset(sprite.y_sort_anchor)
            .map(|offset| (entity, offset));
    }
}

/// Read the published painter order, including inherited sub-order for unstyled descendants.
pub fn scene_order(world: &nara_ecs::World, entity: Entity) -> GlobalRenderOrder2d {
    if let Some(order) = world.get::<GlobalRenderOrder2d>(entity) {
        return *order;
    }
    let mut current = entity;
    for _ in 0..world.entities().len() {
        let Some(parent) = world.get::<ChildOf>(current) else {
            break;
        };
        current = parent.parent();
        if let Some(order) = world.get::<GlobalRenderOrder2d>(current) {
            return GlobalRenderOrder2d {
                sub_order: order.sub_order,
                ..Default::default()
            };
        }
    }
    GlobalRenderOrder2d::default()
}

/// Resolve sprite sorting and atlas slices without running extraction systems.
pub fn sprite_quads(
    world: &nara_ecs::World,
    entity: Entity,
    affine: Affine2,
    extent: Option<ImageExtent>,
    mut emit: impl FnMut(Vec2, Vec2, Vec2, Vec2, Vec2),
) -> Option<PainterOrder> {
    let sprite = world.get::<Sprite>(entity)?;
    let style = SourceStyle {
        layers: Default::default(),
        unlit: true,
        has_normal_map: false,
        order: scene_order(world, entity),
        affine,
    };
    let mut draw = extract_sprite(entity, sprite, sprite.local_center(), style, 0)?;
    inherit_from(
        &mut draw,
        sprite,
        style,
        world.entities().len() as usize,
        |e| {
            let parent = world.get::<ChildOf>(e)?.parent();
            Some((
                parent,
                world.get::<Sprite>(parent)?,
                crate::finite_xy_affine(world.get(parent)?)?,
                scene_order(world, parent),
            ))
        },
    );
    let order = PainterOrder {
        layer: draw.layer,
        z: draw.world_z,
        sort_key: draw.sort_key,
        sort_y: draw.world_sort_y,
    };
    let push = |q: ExtractedSprite| {
        emit(
            q.world_center,
            q.world_x_axis,
            q.world_y_axis,
            q.texture_region.min,
            q.texture_region.size,
        )
    };
    visit_sprite_quads(sprite, draw, extent, push);
    Some(order)
}

#[must_use]
fn extract_sprite(
    entity: Entity,
    sprite: &Sprite,
    local_center: Vec2,
    style: SourceStyle,
    source_order: u64,
) -> Option<ExtractedSprite> {
    let affine = style.affine;
    let order = style.painter(sprite.layer, sprite.sort_key, sprite.y_sort_anchor)?;
    let center_offset = affine.transform_vector2(local_center);
    let size = sprite.visible_size();
    let local_x_axis = Vec2::new(size.x * 0.5, 0.0);
    let local_y_axis = Vec2::new(0.0, size.y * 0.5);
    let world_x_axis = affine.transform_vector2(local_x_axis);
    let world_y_axis = affine.transform_vector2(local_y_axis);
    let world_center = center_offset + affine.translation;
    if !world_center.is_finite() || !world_x_axis.is_finite() || !world_y_axis.is_finite() {
        return None;
    }
    let normal_map = sprite
        .inherited_normal_map(style.has_normal_map)
        .filter(|_| !style.unlit);
    let region = sprite
        .texture_region
        .map_or(TextureUvRect::FULL, TextureUvRect::from_texture_region)
        .flipped(sprite.flip_x, sprite.flip_y);
    let mut normal = SpriteInstance::DEFAULT_NORMAL;
    if style.has_normal_map || normal_map.is_some() {
        normal = super::surface::normal_basis(world_x_axis, world_y_axis, region);
        if !style.has_normal_map {
            normal[3] = sanitize_normal_scale(sprite.normal_scale);
        }
    }

    Some(ExtractedSprite {
        entity,
        layers: style.layers,
        unlit: style.unlit,
        source_order,
        kind: ExtractedSpriteKind::Sprite,
        material: sprite.material.clone(),
        normal_map,
        material_extension: None,
        texture_region: region,
        world_center,
        world_x_axis,
        world_y_axis,
        color: sprite.material.tint,
        layer: order.layer,
        world_z: order.z,
        sort_key: order.sort_key,
        world_sort_y: order.sort_y,
        center_from_entity: Some(center_offset),
        parallax_anchor: None,
        sort_y_from_entity: style
            .sort_offset(sprite.y_sort_anchor)
            .map(|offset| (entity, offset)),
        pickable: false,
        trail: None,
        normal,
        slice_uv: None,
    })
}

fn visit_sprite_quads(
    sprite: &Sprite,
    draw: ExtractedSprite,
    extent: Option<ImageExtent>,
    mut push: impl FnMut(ExtractedSprite),
) {
    if let SpriteScaleMode::Sliced(borders) = sprite.scale_mode
        && let Some(extent) = extent
        && sprite.size.is_finite()
        && sprite.size.cmpne(Vec2::ZERO).all()
        && draw.texture_region.is_valid()
    {
        visit_slices(draw, sprite.visible_size(), extent, borders, push);
    } else {
        push(draw);
    }
}

fn visit_slices(
    sprite: ExtractedSprite,
    size: Vec2,
    extent: ImageExtent,
    borders: NineSlice,
    mut emit: impl FnMut(ExtractedSprite),
) {
    let borders = borders.nonnegative();
    if borders == NineSlice::default() {
        emit(sprite);
        return;
    }

    let uv = sprite.texture_region;
    let x = SliceAxis::new(
        [borders.left, borders.right],
        extent.width,
        size.x,
        [uv.min.x, uv.size.x],
    );
    let y = SliceAxis::new(
        [borders.top, borders.bottom],
        extent.height,
        size.y,
        [uv.min.y, uv.size.y],
    );
    for row in 0..3 {
        let top = y.positions[row];
        let bottom = y.positions[row + 1];
        if top == bottom {
            continue;
        }
        let row_center = sprite.world_center - sprite.world_y_axis * ((top + bottom) * 0.5);
        let world_y_axis = sprite.world_y_axis * ((bottom - top) * 0.5);
        for column in 0..3 {
            let left = x.positions[column];
            let right = x.positions[column + 1];
            if left == right {
                continue;
            }

            let start = Vec2::new(x.uvs[column], y.uvs[row]);
            let end = Vec2::new(x.uvs[column + 1], y.uvs[row + 1]);
            let mut quad = sprite.clone();
            // A surface normal map may be resolved separately from the sprite material.
            quad.slice_uv = Some(SliceUv {
                uv,
                borders,
                size,
                column,
                row,
            });
            quad.texture_region = TextureUvRect::new(start, end - start);
            let column_offset = sprite.world_x_axis * ((left + right) * 0.5);
            quad.world_center = row_center + column_offset;
            quad.center_from_entity = sprite.center_from_entity.map(|center| {
                center - sprite.world_y_axis * ((top + bottom) * 0.5) + column_offset
            });
            quad.world_x_axis *= (right - left) * 0.5;
            quad.world_y_axis = world_y_axis;
            emit(quad);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SliceUv {
    pub(super) uv: TextureUvRect,
    borders: NineSlice,
    size: Vec2,
    column: usize,
    row: usize,
}

#[cfg(feature = "wgpu")]
impl SliceUv {
    pub(super) fn region(self, extent: ImageExtent) -> TextureUvRect {
        let x = SliceAxis::new(
            [self.borders.left, self.borders.right],
            extent.width,
            self.size.x,
            [self.uv.min.x, self.uv.size.x],
        );
        let y = SliceAxis::new(
            [self.borders.top, self.borders.bottom],
            extent.height,
            self.size.y,
            [self.uv.min.y, self.uv.size.y],
        );
        let start = Vec2::new(x.uvs[self.column], y.uvs[self.row]);
        let end = Vec2::new(x.uvs[self.column + 1], y.uvs[self.row + 1]);
        TextureUvRect::new(start, end - start)
    }
}

#[cfg(all(test, feature = "wgpu"))]
#[path = "../../tests/unit/sprite_render/extract/slice_tests.rs"]
mod slice_tests;
