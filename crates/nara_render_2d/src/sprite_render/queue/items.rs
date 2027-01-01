use super::{CrispOrigin, SpriteView, saturating_u32};
use crate::camera::parallax::ParallaxPlacement;
use crate::material::AlphaMode;
#[cfg(feature = "wgpu")]
use crate::sprite::PainterOrder;
use crate::sprite::SpriteMaterial;
use crate::sprite_render::tile_chunks::{ExtractedTilemap, TileChunk};
use crate::sprite_render::{
    ExtractedSprite, NormalMapState, PreparedMaterial2d, PreparedTexture2d, QueuedSpriteItem,
    QueuedSpriteItems, SpriteBatchKind, SpriteInstance, SpriteMaterialKey, SpriteRenderStats,
    SpriteTileChunk, TextureUvRect,
};
use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_ecs::Entity;
#[cfg(test)]
use nara_render_core::ExtractedView;
use nara_render_core::image::ImageAsset;
use nara_render_core::{RenderViewId, ViewMapping2d};
use std::collections::HashMap;
use std::sync::Arc;

pub(super) fn queue_for_views(
    queued: &mut QueuedSpriteItems,
    stats: &mut SpriteRenderStats,
    extracted: &crate::sprite_render::types::SpriteSnapshot,
    views: &[SpriteView],
    placements: &mut HashMap<(RenderViewId, Entity), Option<ParallaxPlacement>>,
    has_parallax: bool,
    mut resolve: impl FnMut(Entity, ViewMapping2d) -> Option<ParallaxPlacement>,
) {
    let mut placement = |view: &SpriteView, entity| {
        if !has_parallax || !view.parallax {
            return None;
        }
        *placements
            .entry((view.view.id, entity))
            .or_insert_with(|| resolve(entity, view.mapping))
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
        if let crate::sprite_render::ExtractedSpriteKind::Glyph(draw) = sprite.kind {
            material.key.glyph = Some(draw);
        }
        if let Some(surface) = extracted.surfaces.get(&sprite.entity) {
            material.normal_map = surface.normal_state(material.normal_map);
        }
        for view in views
            .iter()
            .filter(|view| view.layers.intersects(sprite.layers))
        {
            let pose = placement(view, sprite.entity);
            let world_sort_y = sprite
                .sort_y_from_entity
                .and_then(|(anchor, offset)| {
                    let pose = if anchor == sprite.entity {
                        pose
                    } else {
                        placement(view, anchor)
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
            let pose = placement(view, map.entity);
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
    if let crate::sprite_render::ExtractedSpriteKind::Glyph(draw) = sprite.kind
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
impl crate::sprite_render::types::CanvasQueueOrder {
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

pub(in crate::sprite_render) fn project_sprite(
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

struct ResolvedMaterial<'a> {
    key: SpriteMaterialKey,
    image: Option<PreparedTexture2d>,
    normal_map: NormalMapState,
    extension: Option<&'a Arc<PreparedMaterial2d>>,
}

fn resolve_sprite_material<'a>(
    extracted: &'a crate::sprite_render::types::SpriteSnapshot,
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
