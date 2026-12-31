use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use crate::{
    material::AlphaMode,
    sprite::{PainterOrder, SpriteMaterial},
};
use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, Local, Res, ResMut, SystemParam};
use nara_render_core::image::ImageAsset;
use nara_render_core::{ExtractedView, ExtractedViews, RenderViewId, ViewMapping2d};
use nara_render_data::RenderLayers;

use crate::camera::parallax::{ParallaxPlacement, ParallaxScene};

use super::capacity::Usage;
use super::tile_chunks::{ExtractedTilemap, TileChunk};

use crate::sprite_render::{
    ExtractedSprite, ExtractedSprites, NormalMapState, PreparedMaterial2d, PreparedTexture2d,
    QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatchKind, SpriteBatches,
    SpriteInstance, SpriteMaterialKey, SpriteRenderStats, SpriteTileChunk, TextureUvRect,
};

#[derive(SystemParam)]
pub(super) struct SpriteViews<'w, 's> {
    views: Res<'w, ExtractedViews>,
    scratch_usage: Local<'s, [Usage; 2]>,
    visible: Local<'s, Vec<SpriteView>>,
    parallax: ParallaxScene<'w, 's>,
    placements: Local<'s, HashMap<(RenderViewId, Entity), Option<ParallaxPlacement>>>,
    #[cfg(feature = "wgpu")]
    subtrees: Option<Res<'w, super::subtrees::ExtractedSubtrees>>,
    #[cfg(feature = "wgpu")]
    scene: Option<Res<'w, super::scene::ExtractedScene2d>>,
}

#[derive(Clone, Copy)]
struct CrispOrigin {
    entity: Entity,
    first_corner: Vec2,
    snapped_px: Vec2,
}
struct SpriteView {
    crisp: std::cell::Cell<Option<CrispOrigin>>,
    index: usize,
    view: ExtractedView,
    mapping: ViewMapping2d,
    layers: RenderLayers,
    parallax: bool,
}

impl SpriteView {
    fn new(index: usize, view: &ExtractedView, parallax: bool) -> Option<Self> {
        let mapping = view.mapping_2d()?;
        if !mapping.world_to_clip_matrix().is_finite()
            || !mapping.clip_to_world_matrix().is_finite()
        {
            return None;
        }
        Some(Self {
            crisp: Default::default(),
            index,
            view: *view,
            mapping,
            layers: view.view_layers.into(),
            parallax,
        })
    }
}

pub(super) fn queue_sprites(
    mut queued: ResMut<QueuedSpriteItems>,
    mut stats: ResMut<SpriteRenderStats>,
    mut cameras: SpriteViews,
    extracted: Res<ExtractedSprites>,
) {
    #[cfg(feature = "wgpu")]
    {
        queued.canvas_order.enabled = super::scene::has_canvas(cameras.subtrees.as_deref());
        queued.source_orders = cameras
            .scene
            .as_ref()
            .and_then(|scene| scene.source_orders.clone());
    }
    let SpriteViews {
        views,
        visible,
        scratch_usage,
        parallax,
        placements,
        #[cfg(feature = "wgpu")]
        scene,
        ..
    } = &mut cameras;
    visible.clear();
    placements.clear();
    visible.extend(
        views
            .as_slice()
            .iter()
            .enumerate()
            .filter_map(|(index, view)| SpriteView::new(index, view, parallax.enabled(view))),
    );
    let has_parallax = !parallax.is_empty();
    #[cfg(feature = "wgpu")]
    let has_parallax = scene
        .as_ref()
        .map_or(has_parallax, |scene| scene.has_parallax());
    queue_for_views(
        &mut queued,
        &mut stats,
        &extracted.snapshot,
        visible,
        placements,
        has_parallax,
        |entity, mapping| {
            #[cfg(feature = "wgpu")]
            if let Some(scene) = scene {
                return scene.placement(entity, mapping);
            }
            parallax.placement(entity, mapping)
        },
    );
    #[cfg(feature = "wgpu")]
    {
        queued.views = Some(Arc::from(views.as_slice()));
        queued.snapshot = Some(Arc::clone(&extracted.snapshot));
    }
    scratch_usage[0].trim_vec(visible);
    scratch_usage[1].trim_map(placements);
}

fn queue_for_views(
    queued: &mut QueuedSpriteItems,
    stats: &mut SpriteRenderStats,
    extracted: &super::types::SpriteSnapshot,
    views: &[SpriteView],
    placements: &mut HashMap<(RenderViewId, Entity), Option<ParallaxPlacement>>,
    has_parallax: bool,
    mut resolve: impl FnMut(Entity, ViewMapping2d) -> Option<ParallaxPlacement>,
) {
    let mut placement = |view, entity, mapping| {
        if !has_parallax {
            return None;
        }
        *placements
            .entry((view, entity))
            .or_insert_with(|| resolve(entity, mapping))
    };
    queued.clear();
    queued.surfaces = extracted.surfaces.clone();
    queued.tilemap_surfaces = extracted.tilemap_surfaces.clone();
    #[cfg(feature = "wgpu")]
    queued.canvas_order.first.clear();
    stats.invalid_texture_regions = 0;
    stats.tile_animation = Default::default();
    for sprite in extracted.sprites_for_queue(!views.is_empty()) {
        if !sprite.texture_region.is_valid() {
            stats.invalid_texture_regions = stats.invalid_texture_regions.saturating_add(1);
            continue;
        }
        // Explicit headless snapshots still report invalid UVs and missing textures.
        // No projected item needs a material key, normal map or extension in this case.
        if views.is_empty() {
            if let Some(texture) = &sprite.material.texture
                && !extracted.texture_ready(texture)
            {
                stats.unprepared_textures = stats.unprepared_textures.saturating_add(1);
            }
            continue;
        }
        let Some(mut material) = resolve_sprite_material(
            extracted,
            &sprite.material,
            sprite.normal_map,
            sprite.material_extension.as_ref(),
            1,
            stats,
        ) else {
            continue;
        };
        if let super::ExtractedSpriteKind::Glyph(draw) = sprite.kind {
            material.key.glyph = Some(draw);
        }
        if let Some(surface) = extracted.surfaces.get(&sprite.entity) {
            material.normal_map = surface.normal_state(material.normal_map);
        }
        for view in views
            .iter()
            .filter(|view| view.layers.intersects(sprite.layers))
        {
            let mut place = |entity| {
                view.parallax
                    .then(|| placement(view.view.id, entity, view.mapping))
                    .flatten()
            };
            let pose = place(sprite.entity);
            let world_sort_y = sprite
                .sort_y_from_entity
                .and_then(|(anchor, offset)| {
                    let pose = if anchor == sprite.entity {
                        pose
                    } else {
                        place(anchor)
                    }?;
                    Some(pose.presented.y + offset)
                })
                .unwrap_or(sprite.world_sort_y)
                + 0.0;
            if !sprite.world_z.is_finite() || !world_sort_y.is_finite() {
                continue;
            }
            #[cfg(feature = "wgpu")]
            queued.canvas_order.record(
                view.index,
                sprite.entity,
                PainterOrder {
                    layer: sprite.layer,
                    z: sprite.world_z,
                    sort_key: sprite.sort_key,
                    sort_y: world_sort_y,
                },
            );
            if let Some(item) = queue_item(view, sprite, &material, pose, world_sort_y) {
                queued.push(item);
            }
        }
    }

    for map in extracted.tilemaps() {
        let invalid = map.chunks.invalid_texture_regions;
        stats.invalid_texture_regions = stats
            .invalid_texture_regions
            .saturating_add(saturating_u32(invalid));
        let valid = map.chunks.cell_count - invalid;
        if valid == 0 {
            continue;
        }
        let Some(mut material) = resolve_sprite_material(
            extracted,
            &map.material,
            None,
            map.material_extension.as_ref(),
            valid,
            stats,
        ) else {
            continue;
        };
        if let Some(surface) = extracted
            .tilemap_surfaces
            .get(&map.entity)
            .or_else(|| extracted.surfaces.get(&map.entity))
        {
            material.normal_map = surface.normal_state(material.normal_map);
        }
        for view in views
            .iter()
            .filter(|view| view.layers.intersects(map.layers))
        {
            let pose = view
                .parallax
                .then(|| placement(view.view.id, map.entity, view.mapping))
                .flatten();
            for chunk in map.chunks.entries.values() {
                #[cfg(feature = "wgpu")]
                if queued.canvas_order.enabled
                    && let Some(sort_y) = map
                        .sort_offset
                        .map(|offset| {
                            pose.map_or(map.order.sort_y, |pose| pose.presented.y + offset)
                        })
                        .or_else(|| chunk.data.first_sort_y(pose))
                    && sort_y.is_finite()
                {
                    queued.canvas_order.record(
                        view.index,
                        map.entity,
                        PainterOrder {
                            layer: map.order.layer,
                            z: map.order.z,
                            sort_key: map.order.sort_key,
                            sort_y: sort_y + 0.0,
                        },
                    );
                }
                if !chunk
                    .data
                    .may_intersect(view.mapping, pose, material.extension.is_none())
                {
                    continue;
                }
                for index in chunk.data.drawable_indices() {
                    if let Some(item) = queue_tile_item(
                        view,
                        map,
                        chunk,
                        index,
                        &material,
                        pose,
                        &mut stats.tile_animation,
                    ) {
                        queued.push(item);
                    }
                }
            }
        }
    }

    stats.queued_items = saturating_u32(queued.len());
}

fn queue_item(
    view: &SpriteView,
    sprite: &ExtractedSprite,
    material: &ResolvedMaterial<'_>,
    placement: Option<ParallaxPlacement>,
    world_sort_y: f32,
) -> Option<QueuedSpriteItem> {
    let mapping = view.mapping;
    let mut instance = project_sprite(mapping, sprite, placement, view.parallax);
    if let super::ExtractedSpriteKind::Glyph(draw) = sprite.kind
        && draw.crisp
        && instance.x_axis.y == 0.
        && instance.y_axis.x == 0.
    {
        // Glyphs from one entity are contiguous. Anchor the run at its first top-left
        // corner. Differences between corners stay integral at supported pixel scales,
        // even when a centered line starts half a pixel from the entity origin.
        let viewport = view.view.viewport;
        let half = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ) * 0.5;
        let offset = sprite.center_from_entity.unwrap_or_default();
        let corner = offset - sprite.world_x_axis + sprite.world_y_axis;
        let run = view
            .crisp
            .get()
            .filter(|run| run.entity == sprite.entity)
            .unwrap_or_else(|| {
                let origin = placement.map_or(sprite.world_center - offset, |pose| pose.presented);
                let first_px = mapping.world_to_clip(origin + corner) * half + half;
                let run = CrispOrigin {
                    entity: sprite.entity,
                    first_corner: corner,
                    snapped_px: first_px.round(),
                };
                view.crisp.set(Some(run));
                run
            });
        let relative = mapping.world_vector_to_clip(corner - run.first_corner) * half;
        // Non-integer scales keep their fractional advances.
        let delta = if relative.abs_diff_eq(relative.round(), 0.001) {
            relative.round()
        } else {
            relative
        };
        instance.center =
            (run.snapped_px - half + delta) / half + instance.x_axis - instance.y_axis;
    }
    if !clip_quad_may_intersect(&instance, Vec2::ZERO) {
        return None;
    }

    Some(QueuedSpriteItem {
        entity: sprite.entity,
        view_index: view.index,
        view_order: view.view.order,
        target: view.view.target,
        kind: SpriteBatchKind::from_extracted(sprite.kind),
        unlit: sprite.unlit,
        layer: sprite.layer,
        world_z: sprite.world_z,
        sort_key: sprite.sort_key,
        world_sort_y,
        material: material.key,
        image: material.image.clone(),
        normal_map: material.normal_map.clone(),
        material_extension: material.extension.cloned(),
        source_order: sprite.source_order,
        instance,
        tile_chunk: None,
        pickable: sprite.pickable,
    })
}

fn queue_tile_item(
    view: &SpriteView,
    map: &ExtractedTilemap,
    chunk: &TileChunk,
    index: usize,
    material: &ResolvedMaterial<'_>,
    placement: Option<ParallaxPlacement>,
    stats: &mut crate::tilemap::TileAnimationStats,
) -> Option<QueuedSpriteItem> {
    let tile = map.tile_view(chunk, index);
    stats.frame_eval_count += usize::from(tile.animated);
    let mapping = view.mapping;
    let world_center = placement.map_or(tile.instance.center, |pose| {
        pose.presented + tile.center_from_entity
    });
    let mut instance = world_to_clip_instance_with_uv(
        mapping,
        world_center,
        tile.instance.x_axis,
        tile.instance.y_axis,
        tile.instance.color,
        tile.instance.uv,
    );
    instance.normal = tile.instance.normal;
    let translation = placement.map_or(Vec2::ZERO, |pose| pose.presented - pose.authored);
    let margin = tile_projection_margin_quad(
        mapping,
        tile.instance.center,
        tile.instance.x_axis,
        tile.instance.y_axis,
        translation,
    );
    // Large authored coordinates can lose the original tile offsets. Project on the CPU in
    // that case and for shifted custom tiles, whose fragments use the camera's own uniform.
    let viewport = view.view.viewport;
    let retain = placement.is_none()
        || (material.extension.is_none()
            && (margin
                * Vec2::new(
                    viewport.physical_width as f32,
                    viewport.physical_height as f32,
                ))
            .max_element()
                <= 0.125);
    if !clip_quad_may_intersect(&instance, Vec2::ZERO)
        && (!retain || !clip_quad_may_intersect(&instance, margin))
    {
        return None;
    }
    if tile.animated {
        stats.animated_tiles += 1;
        stats.dynamic_upload_bytes += crate::tilemap::TileAnimationStats::INSTANCE_BYTES;
    } else {
        stats.static_tiles += 1;
    }
    let world_sort_y = match (placement, tile.sort_y_from_entity) {
        (Some(pose), Some(offset)) => pose.presented.y + offset,
        _ => tile.world_sort_y,
    } + 0.0;
    if !map.order.z.is_finite() || !world_sort_y.is_finite() {
        return None;
    }

    Some(QueuedSpriteItem {
        entity: map.entity,
        view_index: view.index,
        view_order: view.view.order,
        target: view.view.target,
        kind: SpriteBatchKind::Tilemap,
        unlit: map.unlit,
        layer: map.order.layer,
        world_z: map.order.z,
        sort_key: map.order.sort_key,
        world_sort_y,
        material: material.key,
        image: material.image.clone(),
        normal_map: material.normal_map.clone(),
        material_extension: material.extension.cloned(),
        source_order: tile.source_order,
        instance,
        // Only animated cells stream through the reusable dynamic instance buffer.
        tile_chunk: (retain && !tile.animated).then(|| SpriteTileChunk {
            view: view.view.id,
            entity: map.entity,
            change: chunk.data.change,
            geometry: Arc::clone(&chunk.data.geometry),
            first_instance: index,
            world_translation: translation,
        }),
        pickable: false,
    })
}

#[cfg(feature = "wgpu")]
impl super::types::CanvasQueueOrder {
    fn record(&mut self, view: usize, entity: Entity, order: PainterOrder) {
        if self.enabled {
            self.first
                .entry((view, entity))
                .and_modify(|first| {
                    if order.compare(first).is_lt() {
                        *first = order;
                    }
                })
                .or_insert(order);
        }
    }
}

#[derive(Default)]
pub(super) struct BatchUsage {
    queue: Usage,
    batches: Usage,
    instances: Usage,
    #[cfg(feature = "wgpu")]
    canvas: Usage,
}

pub fn sort_and_batch_sprites(
    mut usage: Local<BatchUsage>,
    mut queued: ResMut<QueuedSpriteItems>,
    mut batches: ResMut<SpriteBatches>,
    mut stats: ResMut<SpriteRenderStats>,
) {
    finish_batches(&mut queued, &mut batches, &mut usage);
    stats.batches = saturating_u32(batches.len());
}

pub(super) fn finish_batches(
    queued: &mut QueuedSpriteItems,
    batches: &mut SpriteBatches,
    usage: &mut BatchUsage,
) {
    queued.trim(&mut usage.queue);
    #[cfg(feature = "wgpu")]
    {
        usage.canvas.trim_map(&mut queued.canvas_order.first);
        batches.snapshot = queued.snapshot.take();
    }
    queued.sort();
    #[cfg(feature = "wgpu")]
    {
        queued.source_orders = None;
    }
    let items = queued.as_slice();
    batches.surfaces = queued.surfaces.clone();
    batches.tilemap_surfaces = queued.tilemap_surfaces.clone();
    if Arc::get_mut(&mut batches.batches).is_none() {
        batches.batches = Arc::new(Vec::with_capacity(batches.len()));
    }
    let output = Arc::make_mut(&mut batches.batches);
    fill_batches_with_usage(items, output, &mut usage.instances);
    usage.batches.trim_vec(output);
    #[cfg(feature = "wgpu")]
    {
        batches.views = queued.views.clone();
        if !queued.canvas_order.enabled && !batches.canvas_orders.is_empty() {
            batches.canvas_orders = Arc::default();
        }
        // A retained packet owns its old entity stream. Reuse only an unshared,
        // exactly sized stream and check pickability during the same traversal.
        let mut has_picks = false;
        let mut has_order_coordinates = false;
        let owners = items.iter().map(|item| {
            has_picks |= item.pickable;
            has_order_coordinates |= item.world_z != 0.0 || item.world_sort_y != 0.0;
            item.entity
        });
        if let Some(previous) = batches.owners.as_mut().and_then(Arc::get_mut)
            && previous.len() == items.len()
        {
            for (slot, owner) in previous.iter_mut().zip(owners) {
                *slot = owner;
            }
        } else {
            batches.owners = Some(owners.collect());
        }
        if has_order_coordinates {
            if let Some(previous) = Arc::get_mut(&mut batches.painter_orders)
                .filter(|previous| previous.len() == items.len())
            {
                for (slot, item) in previous.iter_mut().zip(items) {
                    *slot = painter_order(item);
                }
            } else {
                batches.painter_orders = items.iter().map(painter_order).collect();
            }
        } else if !batches.painter_orders.is_empty() {
            batches.painter_orders = Arc::default();
        }
        if queued.canvas_order.enabled {
            batches.canvas_orders = queued
                .canvas_order
                .first
                .iter()
                .map(|(&(view, entity), &order)| (view, entity, order))
                .collect();
        }
        if !has_picks {
            if !batches.picks.is_empty() {
                batches.picks = Arc::default();
            }
            return;
        }
        use crate::sprite_render::presentation::{DrawPosition, PickQuad2d};
        let mut items = queued.as_slice();
        batches.picks = batches
            .as_slice()
            .iter()
            .enumerate()
            .flat_map(|(batch_index, batch)| {
                let (current, remaining) = items.split_at(batch.instances.len());
                items = remaining;
                current
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.pickable)
                    .map(move |(index, item)| {
                        PickQuad2d::from_item(item, DrawPosition(batch_index, index))
                    })
            })
            .collect();
    }
}

#[cfg(feature = "wgpu")]
impl SpriteBatches {
    pub(crate) fn has_frame_images(&self, frame: &nara_render_core::RenderFramePacket) -> bool {
        if self.matches_packet(frame) {
            return self
                .as_slice()
                .iter()
                .any(|batch| batch.frame_images(true).next().is_some());
        }
        // A retained camera can reveal previously culled sprites. Check the frozen
        // sources before paying to project the packet again.
        self.snapshot.as_deref().is_some_and(|snapshot| {
            snapshot
                .sprites_for_queue(true)
                .iter()
                .map(|item| (&item.material, &item.material_extension))
                .chain(
                    snapshot
                        .tilemaps()
                        .iter()
                        .map(|map| (&map.material, &map.material_extension)),
                )
                .any(|(material, extra)| {
                    matches!(
                        material.texture,
                        Some(nara_asset::TextureRef::RenderTarget(_))
                    ) || extra.as_ref().is_some_and(|extra| {
                        extra
                            .textures
                            .iter()
                            .any(|(_, texture)| texture.target().is_some())
                    })
                })
        })
    }

    fn matches_packet(&self, frame: &nara_render_core::RenderFramePacket) -> bool {
        self.views.as_deref().is_none_or(|queued| {
            frame.views().iter().enumerate().all(|(local, view)| {
                view.mapping_2d().is_none()
                    || frame
                        .extraction_view_index(local)
                        .and_then(|index| queued.get(index))
                        .is_some_and(|candidate| {
                            *view
                                == ExtractedView {
                                    load: view.load,
                                    ..*candidate
                                }
                        })
            })
        })
    }

    pub(crate) fn for_packet(
        &self,
        scene: &super::scene::ExtractedScene2d,
        effects: Option<&super::subtrees::ExtractedSubtrees>,
        frame: &nara_render_core::RenderFramePacket,
    ) -> Self {
        if self.matches_packet(frame) {
            return self.clone();
        }
        // Retained packets can outlive the queue's camera projection and visibility decisions.
        let Some(snapshot) = self.snapshot.as_deref() else {
            return Self::default();
        };
        let views: Vec<_> = frame
            .views()
            .iter()
            .enumerate()
            .filter_map(|(local, view)| {
                SpriteView::new(
                    frame.extraction_view_index(local)?,
                    view,
                    !scene.view(view).disable_parallax,
                )
            })
            .collect();
        let mut queued = QueuedSpriteItems::default();
        queued.canvas_order.enabled = super::scene::has_canvas(effects);
        queued.source_orders = scene.source_orders.clone();
        let mut placements = HashMap::new();
        queue_for_views(
            &mut queued,
            &mut SpriteRenderStats::default(),
            snapshot,
            &views,
            &mut placements,
            scene.has_parallax(),
            |entity, mapping| scene.placement(entity, mapping),
        );
        queued.snapshot = self.snapshot.clone();
        let mut batches = Self::default();
        finish_batches(&mut queued, &mut batches, &mut BatchUsage::default());
        batches
    }
}

pub(super) fn project_sprite(
    mapping: ViewMapping2d,
    sprite: &ExtractedSprite,
    placement: Option<ParallaxPlacement>,
    parallax: bool,
) -> SpriteInstance {
    if let Some([start, end]) = sprite.trail {
        let camera = parallax.then(|| mapping.clip_to_world(Vec2::ZERO));
        let (start_center, start_offset) = start.place(camera);
        let (end_center, end_offset) = end.place(camera);
        let mut instance = world_to_clip_instance_with_uv(
            mapping,
            start_center,
            start_offset,
            Vec2::ZERO,
            start.color,
            sprite.texture_region,
        );
        instance.trail_end = Some(crate::trail::ProjectedTrailEnd {
            center: mapping.world_to_clip(end_center),
            offset: mapping.world_vector_to_clip(end_offset),
            color: end.color,
        });
        return instance;
    }
    let center = if parallax && let Some(anchor) = sprite.parallax_anchor {
        anchor.place(sprite.world_center, mapping.clip_to_world(Vec2::ZERO))
    } else {
        placement.map_or(sprite.world_center, |pose| {
            sprite.center_from_entity.map_or_else(
                || pose.place(sprite.world_center),
                |offset| pose.presented + offset,
            )
        })
    };
    let mut instance = world_to_clip_instance_with_uv(
        mapping,
        center,
        sprite.world_x_axis,
        sprite.world_y_axis,
        sprite.color,
        sprite.texture_region,
    );
    instance.normal = sprite.normal;
    instance.slice_uv = sprite.slice_uv;
    instance
}

#[must_use]
#[cfg(test)]
pub fn world_to_clip_instance(
    view: &ExtractedView,
    world_center: Vec2,
    world_x_axis: Vec2,
    world_y_axis: Vec2,
    color: Color,
) -> Option<SpriteInstance> {
    Some(world_to_clip_instance_with_uv(
        view.mapping_2d()?,
        world_center,
        world_x_axis,
        world_y_axis,
        color,
        TextureUvRect::FULL,
    ))
}

fn world_to_clip_instance_with_uv(
    mapping: ViewMapping2d,
    world_center: Vec2,
    world_x_axis: Vec2,
    world_y_axis: Vec2,
    color: Color,
    uv: TextureUvRect,
) -> SpriteInstance {
    SpriteInstance {
        center: mapping.world_to_clip(world_center),
        x_axis: mapping.world_vector_to_clip(world_x_axis),
        y_axis: mapping.world_vector_to_clip(world_y_axis),
        color,
        uv,
        normal: SpriteInstance::DEFAULT_NORMAL,
        trail_end: None,
        slice_uv: None,
    }
}

fn tile_projection_margin_quad(
    mapping: ViewMapping2d,
    world_center: Vec2,
    world_x_axis: Vec2,
    world_y_axis: Vec2,
    translation: Vec2,
) -> Vec2 {
    // The GPU can contract affine operations. Bound error before cancellation of large world
    // coordinates against the camera translation, in addition to the clip-space corner error.
    let bounds = world_center.abs() + translation.abs() + world_x_axis.abs() + world_y_axis.abs();
    let matrix = mapping.world_to_clip_matrix();
    let magnitude = matrix.x_axis.truncate().abs() * bounds.x
        + matrix.y_axis.truncate().abs() * bounds.y
        + matrix.z_axis.truncate().abs();
    magnitude * (8.0 * f32::EPSILON)
}

fn clip_quad_may_intersect(instance: &SpriteInstance, projection_margin: Vec2) -> bool {
    // Reject invalid inputs, but keep finite geometry whose conservative bounds overflow.
    if !instance.center.is_finite() || !instance.x_axis.is_finite() || !instance.y_axis.is_finite()
    {
        return false;
    }
    if let Some(end) = instance.trail_end {
        if !end.center.is_finite() || !end.offset.is_finite() {
            return false;
        }
        let start_radius = instance.x_axis.abs();
        let end_radius = end.offset.abs();
        let magnitude = (instance.center.abs() + start_radius).max(end.center.abs() + end_radius);
        let min = (instance.center - start_radius).min(end.center - end_radius);
        let max = (instance.center + start_radius).max(end.center + end_radius);
        let margin = (magnitude + Vec2::ONE) * (8.0 * f32::EPSILON);
        return !magnitude.is_finite()
            || (min.cmple(Vec2::ONE + margin) & max.cmpge(-Vec2::ONE - margin)).all();
    }
    let magnitude = instance.center.abs() + instance.x_axis.abs() + instance.y_axis.abs();
    if !magnitude.is_finite() || !projection_margin.is_finite() {
        return true;
    }

    let axis_intersects = |center: f32, x_axis: f32, y_axis: f32, projection_margin: f32| {
        let center = f64::from(center);
        let radius = f64::from(x_axis).abs() + f64::from(y_axis).abs();
        // The vertex shader adds center + x_axis * sign + y_axis * sign in f32. Exact AABBs
        // alone can exclude vertices moved inward by cancellation. Cover both additions and
        // their rounding without assuming a viewport size or an unimplemented pixel-snap mode.
        let margin = 8.0 * f64::from(f32::EPSILON) * (center.abs() + radius + 1.0)
            + f64::from(projection_margin);
        center + radius + margin >= -1.0 && center - radius - margin <= 1.0
    };
    axis_intersects(
        instance.center.x,
        instance.x_axis.x,
        instance.y_axis.x,
        projection_margin.x,
    ) && axis_intersects(
        instance.center.y,
        instance.x_axis.y,
        instance.y_axis.y,
        projection_margin.y,
    )
}

#[cfg(test)]
#[must_use]
pub fn build_sprite_batches(items: &[QueuedSpriteItem]) -> Vec<SpriteBatch> {
    let mut batches = Vec::<SpriteBatch>::new();

    fill_batches(items, &mut batches);
    batches
}

#[cfg(test)]
pub(super) fn fill_batches(items: &[QueuedSpriteItem], batches: &mut Vec<SpriteBatch>) {
    fill_batches_with_usage(items, batches, &mut Usage::default());
}

fn fill_batches_with_usage(
    items: &[QueuedSpriteItem],
    batches: &mut Vec<SpriteBatch>,
    usage: &mut Usage,
) {
    // Drop the ranges before trying to reclaim the stream. An outstanding packet or a
    // separately retained batch keeps its data immutable until its last reader is gone.
    if items.is_empty() {
        batches.clear();
        return;
    }
    let mut stream = batches
        .pop()
        .map(|batch| batch.instances.data)
        .unwrap_or_else(|| Arc::new(Vec::with_capacity(items.len())));
    batches.clear();
    if Arc::get_mut(&mut stream).is_none() {
        stream = Arc::new(Vec::with_capacity(items.len()));
    }
    let data = Arc::get_mut(&mut stream).unwrap();
    data.clear();
    data.reserve(items.len());
    // Fuse copying and matching for the first run (often the entire stream).
    // Once we share the Arc, remaining runs only need to find their boundaries.
    let mut end = 1;
    data.push(items[0].instance);
    for item in &items[1..] {
        if !compatible(&items[0], item, end) {
            break;
        }
        data.push(item.instance);
        end += 1;
    }
    data.extend(items[end..].iter().map(|item| item.instance));
    usage.trim_vec(data);
    let mut index = 0;
    loop {
        let item = &items[index];
        batches.push(SpriteBatch {
            view_index: item.view_index,
            view_order: item.view_order,
            target: item.target,
            kind: item.kind,
            unlit: item.unlit,
            layer: item.layer,
            sort_key: item.sort_key,
            material: item.material,
            image: item.image.clone(),
            normal_map: item.normal_map.clone(),
            material_extension: item.material_extension.clone(),
            instances: super::types::SpriteInstances {
                data: stream.clone(),
                range: index..end,
            },
            tile_chunk: item.tile_chunk.clone(),
        });
        if end == items.len() {
            break;
        }
        index = end;
        end += 1;
        while end < items.len() && compatible(&items[index], &items[end], end - index) {
            end += 1;
        }
    }
}

fn compatible(first: &QueuedSpriteItem, item: &QueuedSpriteItem, count: usize) -> bool {
    first.view_index == item.view_index
        && first.view_order == item.view_order
        && first.target == item.target
        && first.kind == item.kind
        && first.unlit == item.unlit
        && first.layer == item.layer
        && first.sort_key == item.sort_key
        && first.material == item.material
        && first.image == item.image
        && first.normal_map == item.normal_map
        && first.material_extension == item.material_extension
        && match (&first.tile_chunk, &item.tile_chunk) {
            (None, None) => true,
            (Some(first), Some(next)) => first.is_followed_by(count, next),
            _ => false,
        }
}

pub fn compare_queued_sprite_items(left: &QueuedSpriteItem, right: &QueuedSpriteItem) -> Ordering {
    compare_painter_keys(left, right).then_with(|| left.source_order.cmp(&right.source_order))
}

pub(super) fn compare_painter_keys(left: &QueuedSpriteItem, right: &QueuedSpriteItem) -> Ordering {
    (left.view_order, left.view_index)
        .cmp(&(right.view_order, right.view_index))
        .then_with(|| painter_order(left).compare(&painter_order(right)))
}

pub(crate) fn painter_order(item: &QueuedSpriteItem) -> PainterOrder {
    PainterOrder {
        layer: item.layer,
        z: item.world_z,
        sort_key: item.sort_key,
        sort_y: item.world_sort_y,
    }
}

fn saturating_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}

struct ResolvedMaterial<'a> {
    key: SpriteMaterialKey,
    image: Option<PreparedTexture2d>,
    normal_map: NormalMapState,
    extension: Option<&'a Arc<PreparedMaterial2d>>,
}

fn resolve_sprite_material<'a>(
    extracted: &'a super::types::SpriteSnapshot,
    value: &SpriteMaterial,
    normal_map: Option<Handle<ImageAsset>>,
    extension: Option<&'a Arc<PreparedMaterial2d>>,
    draws: usize,
    stats: &mut SpriteRenderStats,
) -> Option<ResolvedMaterial<'a>> {
    let image = match &value.texture {
        None => None,
        Some(texture) => {
            let Some(snapshot) = extracted.texture(texture) else {
                stats.unprepared_textures = stats
                    .unprepared_textures
                    .saturating_add(saturating_u32(draws));
                return None;
            };
            Some(snapshot)
        }
    };
    let mut key = SpriteMaterialKey::from_material(value);
    // An explicit additive sprite uses the bound shader with its own blend policy.
    if let Some(extension) = extension
        && key.alpha_mode != AlphaMode::Blend(nara_asset::BlendMode::Additive)
    {
        key.alpha_mode = extension.binding.generation().declaration().alpha_mode();
    }
    Some(ResolvedMaterial {
        key,
        image,
        normal_map: match normal_map {
            None => NormalMapState::Absent,
            Some(handle) => extracted
                .image(handle)
                .map_or(NormalMapState::Pending, |snapshot| {
                    NormalMapState::Ready(snapshot.resource().clone())
                }),
        },
        extension,
    })
}
