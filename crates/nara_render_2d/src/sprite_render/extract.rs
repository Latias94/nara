use std::{cmp::Reverse, sync::Arc};

use crate::lighting::Unlit2d;
use crate::material::Material2dBinding;
use crate::particles::{ParticleEmitter2d, ParticleEmitterState2d};
use crate::sprite::{
    NineSlice, SliceAxis, Sprite, SpriteMaterial, SpriteScaleMode, sanitize_normal_scale,
};
use crate::tilemap::{TileSet, Tilemap};
use crate::trail::{Trail2d, Trail2dRamps, Trail2dState};
use nara_asset::{AssetServer, AssetStates, Assets, Handle, TextureRef};
use nara_core::Vec2;
use nara_ecs::{
    Entity, Has, Or, Query, Res, ResMut, Resource, SystemParam, With,
    bevy_ecs::{
        self,
        entity::EntityHashSet,
        entity_disabling::Disabled,
        error::BevyError,
        query::{Allow, QueryData},
    },
};
use nara_render_core::image::{ImageAsset, ImageExtent, PreparedImageSnapshot};
use nara_render_data::{
    FontAtlas2d, LightSurface2d, LocalLightOptics2d, Pickable2d, PointLight2d, RenderLayers,
    SpotLight2d, Text2d, TextLayout2d,
};
use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};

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
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Text2dLayoutStats {
    pub cache_hits: usize,
    pub cache_misses: usize,
}

#[derive(Debug, Default)]
pub struct Text2dLayoutCache {
    entries: bevy_ecs::entity::EntityHashMap<CachedText>,
}

#[derive(Debug)]
struct CachedText {
    key: u64,
    revisions: Vec<Option<nara_asset::AssetSlotRevision>>,
    layout: TextLayout2d,
}

impl Text2dLayoutCache {
    fn resolve(
        &mut self,
        entity: Entity,
        text: &Text2d,
        font: &FontAtlas2d,
        assets: Option<&Assets<FontAtlas2d>>,
        stats: &mut Text2dLayoutStats,
    ) -> &TextLayout2d {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        (
            &text.text,
            text.font,
            font.image,
            &text.fallback_fonts,
            text.font_size.to_bits(),
            text.align,
            text.anchor,
            text.line_spacing.to_bits(),
            text.max_width.map(f32::to_bits),
            text.direction,
        )
            .hash(&mut hash);
        let key = hash.finish();
        let revisions = text
            .font
            .into_iter()
            .chain(text.fallback_fonts.iter().copied())
            .map(|h| assets.map(|a| a.slot_revision(h)));
        let cached = self.entries.entry(entity).or_insert_with(|| CachedText {
            key: !key,
            revisions: Vec::new(),
            layout: TextLayout2d::default(),
        });
        if cached.key == key && cached.revisions.iter().copied().eq(revisions.clone()) {
            stats.cache_hits += 1;
        } else {
            stats.cache_misses += 1;
            let fallbacks: Vec<_> = text
                .fallback_fonts
                .iter()
                .filter_map(|&h| assets?.get(h))
                .collect();
            cached.layout.layout_with_fallbacks(text, font, &fallbacks);
            cached.key = key;
            cached.revisions.clear();
            cached.revisions.extend(revisions);
        }
        &cached.layout
    }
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
    binding: Option<&'static Material2dBinding>,
    overrides: Option<&'static nara_render_data::MaterialParameterOverrides>,
    global: Option<&'static GlobalTransform2d>,
    visibility: Option<&'static InheritedVisibility>,
    layers: Option<&'static RenderLayers>,
    unlit: Has<Unlit2d>,
    receiver: Option<&'static nara_render_data::LightReceiver2d>,
    surface: Option<&'static nara_render_data::LightSurface2d>,
    emissive: Option<&'static nara_render_data::Emissive2d>,
    pickable: Has<Pickable2d>,
}

type SpriteFilter = Or<(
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
}

type SourceHierarchy<'w, 's> =
    Query<'w, 's, (Option<&'static ChildOf>, Option<&'static Children>), Allow<Disabled>>;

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

pub(super) fn request_textures(
    world: &mut nara_ecs::World,
    mut pending: nara_ecs::Local<Vec<nara_asset::AssetProductRef>>,
    texts: &mut nara_ecs::QueryState<&Text2d>,
    sprites: &mut nara_ecs::QueryState<&Sprite>,
    bindings: &mut nara_ecs::QueryState<&Material2dBinding>,
    tilemaps: &mut nara_ecs::QueryState<&Tilemap>,
    lighting_images: &mut nara_ecs::QueryState<LightingImageSources, LightingImageFilter>,
) -> Result<(), BevyError> {
    if !needs_sprites(
        world.get_resource(),
        world.contains_resource::<ExtractSpritesWithoutViews>(),
    ) {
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
        let tileset = map
            .tileset
            .and_then(|handle| tilesets?.get(handle))
            .or_else(|| map.authored_tileset());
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
    Ok(())
}

#[derive(SystemParam)]
pub(crate) struct SpriteAssets<'w> {
    views: Option<Res<'w, nara_render_core::ExtractedViews>>,
    headless: Option<Res<'w, ExtractSpritesWithoutViews>>,
    server: Option<Res<'w, AssetServer>>,
    fonts: Option<Res<'w, Assets<FontAtlas2d>>>,
    bitmap: Option<Res<'w, BitmapFont>>,
    clock: Option<Res<'w, crate::tilemap::TileAnimationClock>>,
    tilesets: Option<Res<'w, Assets<TileSet>>>,
    states: Option<Res<'w, AssetStates>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
}

#[derive(Debug, thiserror::Error)]
#[error("2D draw entity {0:?} has no GlobalTransform2d")]
struct MissingGlobalTransform(Entity);

pub(crate) fn extract_sprites(
    mut extracted: ResMut<ExtractedSprites>,
    mut stats: ResMut<SpriteRenderStats>,
    mut scratch: ResMut<ExtractedSpriteScratch>,
    sources: Query<SpriteSource, SpriteFilter>,
    parented: Query<(), (With<ChildOf>, SpriteFilter)>,
    hierarchy: SourceHierarchy,
    assets: SpriteAssets,
) -> Result<(), BevyError> {
    let capture_image = |handle| {
        PreparedImageSnapshot::capture(handle, assets.images.as_deref()?, assets.states.as_deref()?)
    };
    let scratch = &mut *scratch;
    scratch.sprites.clear();
    scratch.stats = SpriteRenderStats::default();
    scratch.branches.clear();
    scratch.pending.clear();

    if !needs_sprites(assets.views.as_deref(), assets.headless.is_some()) {
        extracted.publish(&mut scratch.sprites);
        *stats = SpriteRenderStats::default();
        scratch.tile_chunks = TileChunkCache::default();
        scratch.layouts.entries.clear();
        return Ok(());
    }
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
        let style = SourceStyle {
            layers: layers.copied().unwrap_or_default(),
            unlit,
        };
        if receiver.is_some() || surface.is_some() || emissive.is_some() {
            let captured =
                super::surface::CapturedSurface2d::capture(receiver, surface, emissive, |slot| {
                    scratch
                        .sprites
                        .pin_texture(
                            &TextureRef::Image(slot.clone()),
                            assets.server.as_deref(),
                            capture_image,
                        )
                        .map_or(super::NormalMapState::Pending, |texture| match texture {
                            PreparedTexture2d::Image(image)
                            | PreparedTexture2d::Product(_, image) => {
                                super::NormalMapState::Ready(image.resource().clone())
                            }
                            PreparedTexture2d::Inline(image) => super::NormalMapState::Ready(image),
                            PreparedTexture2d::RenderTarget(_) => super::NormalMapState::Absent,
                        })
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
            extract_trail(scratch, entity, trail, state, ramps, global, style);
        }
        if let Some(text) = text {
            let font = match text.font {
                Some(handle) => assets.fonts.as_ref().and_then(|fonts| {
                    fonts
                        .get(handle)
                        .or_else(|| text.fallback_fonts.iter().find_map(|&h| fonts.get(h)))
                }),
                None => assets.bitmap.as_ref().map(|f| &f.0),
            };
            if let Some(font) = font {
                let layout = scratch.layouts.resolve(
                    entity,
                    text,
                    font,
                    assets.fonts.as_deref(),
                    &mut scratch.stats.text_layout,
                );
                for glyph in &layout.glyphs {
                    scratch.sprites.pin_image(glyph.image, capture_image);
                    let mut sprite = Sprite::from_image(glyph.image, glyph.size);
                    sprite.material.tint = text.color;
                    sprite.material.sampler = glyph.sampler;
                    sprite.layer = text.layer;
                    sprite.sort_key = text.sort_key;
                    sprite.texture_region = Some(glyph.region);
                    let mut quad = extract_sprite(
                        entity,
                        &sprite,
                        glyph.center,
                        global,
                        style,
                        scratch.sprites.len() as u64,
                    );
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
        let has_normal_map = surface.is_some_and(|surface| surface.normal_map.is_some());
        if let Some(sprite) = sprite {
            let source_order = scratch.sprites.len() as u64;
            let mut extracted = extract_sprite(
                entity,
                sprite,
                sprite.local_center(),
                global,
                style,
                source_order,
            );
            if has_normal_map {
                extracted.normal = super::surface::normal_basis(
                    extracted.world_x_axis,
                    extracted.world_y_axis,
                    extracted.texture_region,
                );
            }
            if let Some(tint) = overrides.and_then(|o| o.base_color()) {
                extracted.color = tint;
            }
            // Hierarchy traversal emits the parent first. Share its painter keys so
            // the weapon cannot cross another actor independently.
            if sprite.inherit_sort
                && sprite.y_sort_anchor.is_none()
                && let Ok((Some(parent), _)) = hierarchy.get(entity)
                && let Ok(parent) = sources.get(parent.parent())
                && let (Some(body), Some(pose)) = (parent.sprite, parent.global)
                && body.sort_key == sprite.sort_key
            {
                extracted.layer = body.layer;
                extracted.world_z = pose.z();
                extracted.world_sort_y = body.world_sort_y(pose);
                extracted.tracks_world_sort_y = body.y_sort_anchor.is_some();
                extracted.sort_y_from_entity = body
                    .y_sort_anchor
                    .map(|_| extracted.world_sort_y - global.affine().translation.y);
            }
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
            if let SpriteScaleMode::Sliced(borders) = sprite.scale_mode
                && let Some(extent) = extent
                && sprite.size.is_finite()
                && sprite.size.cmpne(Vec2::ZERO).all()
                && extracted.texture_region.is_valid()
            {
                extract_slices(
                    &mut scratch.sprites,
                    extracted,
                    sprite.visible_size(),
                    extent,
                    borders,
                );
            } else {
                scratch.sprites.push(extracted);
            }
            scratch.stats.extracted_sprites = scratch.stats.extracted_sprites.saturating_add(1);
        }

        let Some(tilemap) = tilemap else {
            continue;
        };
        let tileset = match tilemap.tileset {
            Some(handle) => assets
                .tilesets
                .as_deref()
                .and_then(|assets| assets.get(handle)),
            None => tilemap.authored_tileset(),
        };
        if tilemap.tileset.is_some() && tileset.is_none() {
            scratch.stats.missing_tilesets = scratch.stats.missing_tilesets.saturating_add(1);
            continue;
        }
        let chunks =
            scratch
                .tile_chunks
                .capture(entity, tilemap, global.affine(), tileset, has_normal_map);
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
            layer: tilemap.layer.index,
            world_z: global.z(),
            sort_key: tilemap.sort_key,
            chunks,
        });
    }

    scratch.layouts.entries.retain(|&entity, _| {
        sources
            .get(entity)
            .is_ok_and(|source| source.text.is_some())
    });
    scratch.tile_chunks.retain(|entity, instance, revision| {
        sources.get(entity).is_ok_and(|source| {
            source.tilemap.is_some_and(|map| {
                Arc::ptr_eq(map.instance(), instance) && map.cell_revision() == revision
            })
        })
    });
    extracted.publish(&mut scratch.sprites);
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
    binding: Material2dBinding,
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

fn extract_particles(
    scratch: &mut ExtractedSpriteScratch,
    entity: Entity,
    emitter: &ParticleEmitter2d,
    state: &ParticleEmitterState2d,
    global: &GlobalTransform2d,
    style: SourceStyle,
    capture_image: impl Fn(Handle<ImageAsset>) -> Option<PreparedImageSnapshot>,
) {
    let mut instances = state.render_instances(emitter, global).peekable();
    if let Some(handle) = instances.peek().and_then(|particle| particle.texture) {
        scratch.sprites.pin_image(handle, capture_image);
    }
    scratch.stats.extracted_sprites = scratch
        .stats
        .extracted_sprites
        .saturating_add(u32::try_from(instances.len()).unwrap_or(u32::MAX));
    for particle in instances {
        scratch.sprites.push(ExtractedSprite {
            entity,
            layers: style.layers,
            unlit: style.unlit,
            source_order: scratch.sprites.len() as u64,
            kind: ExtractedSpriteKind::Sprite,
            material: SpriteMaterial {
                texture: particle.texture.map(TextureRef::handle),
                alpha_mode: particle.alpha_mode,
                ..SpriteMaterial::from_color(particle.color)
            },
            normal_map: None,
            material_extension: None,
            texture_region: particle
                .texture_region
                .map_or(TextureUvRect::FULL, TextureUvRect::from_texture_region),
            world_center: particle.world_center,
            world_x_axis: particle.world_x_axis,
            world_y_axis: particle.world_y_axis,
            color: particle.color,
            layer: particle.layer,
            world_z: particle.world_z,
            sort_key: particle.sort_key,
            world_sort_y: 0.0,
            tracks_world_sort_y: false,
            center_from_entity: None,
            parallax_anchor: particle.parallax_anchor(),
            sort_y_from_entity: None,
            pickable: false,
            trail: None,
            normal: SpriteInstance::DEFAULT_NORMAL,
            slice_uv: None,
        });
    }
}

fn extract_trail(
    scratch: &mut ExtractedSpriteScratch,
    entity: Entity,
    trail: &Trail2d,
    state: &Trail2dState,
    ramps: Option<&Trail2dRamps>,
    global: &GlobalTransform2d,
    style: SourceStyle,
) {
    for [start, end] in state.segments(trail, ramps) {
        scratch.sprites.push(ExtractedSprite {
            entity,
            layers: style.layers,
            unlit: style.unlit,
            source_order: scratch.sprites.len() as u64,
            kind: ExtractedSpriteKind::Trail,
            material: SpriteMaterial {
                alpha_mode: trail.alpha_mode,
                ..SpriteMaterial::from_color(start.color)
            },
            normal_map: None,
            material_extension: None,
            texture_region: TextureUvRect::FULL,
            world_center: start.center,
            world_x_axis: Vec2::ZERO,
            world_y_axis: Vec2::ZERO,
            color: start.color,
            layer: trail.layer,
            world_z: global.z(),
            sort_key: 0,
            world_sort_y: 0.0,
            tracks_world_sort_y: false,
            center_from_entity: None,
            parallax_anchor: None,
            sort_y_from_entity: None,
            pickable: false,
            trail: Some([start, end]),
            normal: SpriteInstance::DEFAULT_NORMAL,
            slice_uv: None,
        });
        scratch.stats.extracted_sprites = scratch.stats.extracted_sprites.saturating_add(1);
    }
}

#[must_use]
fn extract_sprite(
    entity: Entity,
    sprite: &Sprite,
    local_center: Vec2,
    global: &GlobalTransform2d,
    style: SourceStyle,
    source_order: u64,
) -> ExtractedSprite {
    let affine = global.affine();
    let center_offset = affine.transform_vector2(local_center);
    let size = sprite.visible_size();
    let local_x_axis = Vec2::new(size.x * 0.5, 0.0);
    let local_y_axis = Vec2::new(0.0, size.y * 0.5);
    let world_x_axis = affine.transform_vector2(local_x_axis);
    let world_y_axis = affine.transform_vector2(local_y_axis);
    let normal_map = sprite.normal_map.filter(|_| !style.unlit);
    let normal = normal_map.map_or(SpriteInstance::DEFAULT_NORMAL, |_| {
        // Use the whole quad's axes so collapsed UV spans in nine-slices keep the same basis.
        let x = world_x_axis.as_dvec2();
        let y = world_y_axis.as_dvec2();
        let tangent = x.try_normalize().map_or(Vec2::X, |axis| axis.as_vec2());
        let tangent = if sprite.flip_x { -tangent } else { tangent };
        let reflected = (x.perp_dot(y) < 0.0) ^ sprite.flip_x ^ sprite.flip_y;
        let handedness = if reflected { -1.0 } else { 1.0 };
        [
            tangent.x,
            tangent.y,
            handedness,
            sanitize_normal_scale(sprite.normal_scale),
        ]
    });

    ExtractedSprite {
        entity,
        layers: style.layers,
        unlit: style.unlit,
        source_order,
        kind: ExtractedSpriteKind::Sprite,
        material: sprite.material.clone(),
        normal_map,
        material_extension: None,
        texture_region: sprite
            .texture_region
            .map_or(TextureUvRect::FULL, TextureUvRect::from_texture_region)
            .flipped(sprite.flip_x, sprite.flip_y),
        world_center: center_offset + affine.translation,
        world_x_axis,
        world_y_axis,
        color: sprite.material.tint,
        layer: sprite.layer,
        world_z: global.z(),
        sort_key: sprite.sort_key,
        world_sort_y: sprite.world_sort_y(global),
        tracks_world_sort_y: sprite.y_sort_anchor.is_some(),
        center_from_entity: Some(center_offset),
        parallax_anchor: None,
        sort_y_from_entity: sprite
            .y_sort_anchor
            .map(|anchor| affine.transform_vector2(anchor).y),
        pickable: false,
        trail: None,
        normal,
        slice_uv: None,
    }
}

fn extract_slices(
    extracted: &mut super::types::SpriteSnapshot,
    sprite: ExtractedSprite,
    size: Vec2,
    extent: ImageExtent,
    borders: NineSlice,
) {
    let borders = borders.nonnegative();
    if borders == NineSlice::default() {
        extracted.push(sprite);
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
            if sprite.material_extension.is_some() || sprite.normal_map.is_some() {
                quad.slice_uv = Some(SliceUv {
                    uv,
                    borders,
                    size,
                    column,
                    row,
                });
            }
            quad.source_order = extracted.len() as u64;
            quad.texture_region = TextureUvRect::new(start, end - start);
            let column_offset = sprite.world_x_axis * ((left + right) * 0.5);
            quad.world_center = row_center + column_offset;
            quad.center_from_entity = sprite.center_from_entity.map(|center| {
                center - sprite.world_y_axis * ((top + bottom) * 0.5) + column_offset
            });
            quad.world_x_axis *= (right - left) * 0.5;
            quad.world_y_axis = world_y_axis;
            extracted.push(quad);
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
