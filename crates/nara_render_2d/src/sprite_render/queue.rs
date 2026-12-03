use std::{cmp::Ordering, sync::Arc};

use crate::material::AlphaMode2d;
use nara_core::{Color, Vec2};
use nara_ecs::{Res, ResMut};
#[cfg(test)]
use nara_render_core::ExtractedView;
use nara_render_core::image::{
    ImageAsset, PreparedImageSnapshot, PreparedImages, image_resource_key,
};
use nara_render_core::{ExtractedViews, ViewMapping2d};

use crate::sprite_render::{
    ExtractedSprite, PreparedMaterial2d, QueuedSpriteItem, QueuedSpriteItems, SpriteBatch,
    SpriteBatchKind, SpriteBatches, SpriteInstance, SpriteMaterialKey, SpriteRenderStats,
    SpriteTileChunk, TextureUvRect,
};

pub fn queue_sprites(
    mut queued: ResMut<QueuedSpriteItems>,
    mut stats: ResMut<SpriteRenderStats>,
    views: Res<ExtractedViews>,
    extracted: Res<crate::sprite_render::ExtractedSprites>,
    prepared_images: Option<Res<PreparedImages>>,
) {
    queued.clear();
    stats.invalid_texture_regions = 0;

    for (index, sprite) in extracted.as_slice().iter().enumerate() {
        let Some((material, image, material_extension)) =
            resolve_sprite_material(sprite, prepared_images.as_deref(), &mut stats)
        else {
            continue;
        };
        let chunk = extracted.tile_chunk(index, sprite);
        for (view_index, view) in views.as_slice().iter().enumerate() {
            let Some(mapping) = view.mapping_2d() else {
                continue;
            };
            let instance = project_sprite(mapping, sprite);
            if !clip_quad_may_intersect(&instance, Vec2::ZERO)
                && (chunk.is_none()
                    || !clip_quad_may_intersect(&instance, tile_projection_margin(mapping, sprite)))
            {
                continue;
            }

            queued.push(QueuedSpriteItem {
                entity: sprite.entity,
                view_index,
                view_order: view.order,
                target: view.target,
                kind: SpriteBatchKind::from_extracted(sprite.kind),
                layer: sprite.layer,
                world_z: sprite.world_z,
                sort_key: sprite.sort_key,
                world_sort_y: sprite.world_sort_y,
                material,
                image: image.clone(),
                material_extension: material_extension.clone(),
                source_order: sprite.source_order,
                instance,
                tile_chunk: chunk.map(|(&change, geometry, first_instance)| SpriteTileChunk {
                    view: view.id,
                    entity: sprite.entity,
                    change,
                    geometry: Arc::clone(geometry),
                    first_instance,
                }),
            });
        }
    }

    stats.queued_items = saturating_u32(queued.len());
}

pub fn sort_and_batch_sprites(
    mut queued: ResMut<QueuedSpriteItems>,
    mut batches: ResMut<SpriteBatches>,
    mut stats: ResMut<SpriteRenderStats>,
) {
    queued.sort();
    let built_batches = build_sprite_batches(queued.as_slice());
    stats.batches = saturating_u32(built_batches.len());
    batches.replace(built_batches);
}

pub(super) fn project_sprite(mapping: ViewMapping2d, sprite: &ExtractedSprite) -> SpriteInstance {
    world_to_clip_instance_with_uv(
        mapping,
        sprite.world_center,
        sprite.world_x_axis,
        sprite.world_y_axis,
        sprite.color,
        sprite.texture_region,
    )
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
    }
}

fn tile_projection_margin(mapping: ViewMapping2d, sprite: &ExtractedSprite) -> Vec2 {
    // The GPU can contract affine operations. Bound error before cancellation of large world
    // coordinates against the camera translation, in addition to the clip-space corner error.
    let bounds = sprite.world_center.abs() + sprite.world_x_axis.abs() + sprite.world_y_axis.abs();
    let matrix = mapping.world_to_clip_matrix();
    let magnitude = matrix.x_axis.truncate().abs() * bounds.x
        + matrix.y_axis.truncate().abs() * bounds.y
        + matrix.z_axis.truncate().abs();
    magnitude * (8.0 * f32::EPSILON)
}

fn clip_quad_may_intersect(instance: &SpriteInstance, projection_margin: Vec2) -> bool {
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

#[must_use]
pub fn build_sprite_batches(items: &[QueuedSpriteItem]) -> Vec<SpriteBatch> {
    let mut batches = Vec::<SpriteBatch>::new();

    for item in items {
        if let Some(batch) = batches.last_mut()
            && batch.view_index == item.view_index
            && batch.view_order == item.view_order
            && batch.target == item.target
            && batch.kind == item.kind
            && batch.layer == item.layer
            && batch.sort_key == item.sort_key
            && batch.material == item.material
            && batch.image == item.image
            && batch.material_extension == item.material_extension
            && match (&batch.tile_chunk, &item.tile_chunk) {
                (None, None) => true,
                (Some(first), Some(next)) => first.is_followed_by(batch.instances.len(), next),
                _ => false,
            }
        {
            batch.instances.push(item.instance);
            continue;
        }

        batches.push(SpriteBatch {
            view_index: item.view_index,
            view_order: item.view_order,
            target: item.target,
            kind: item.kind,
            layer: item.layer,
            sort_key: item.sort_key,
            material: item.material,
            image: item.image.clone(),
            material_extension: item.material_extension.clone(),
            instances: vec![item.instance],
            tile_chunk: item.tile_chunk.clone(),
        });
    }

    batches
}

pub fn compare_queued_sprite_items(left: &QueuedSpriteItem, right: &QueuedSpriteItem) -> Ordering {
    (left.view_order, left.view_index)
        .cmp(&(right.view_order, right.view_index))
        .then_with(|| {
            let left_depth = f64::from(left.layer) + f64::from(left.world_z);
            let right_depth = f64::from(right.layer) + f64::from(right.world_z);
            left_depth.total_cmp(&right_depth)
        })
        .then_with(|| left.sort_key.cmp(&right.sort_key))
        .then_with(|| compare_world_sort_y(left.world_sort_y, right.world_sort_y))
        .then_with(|| left.source_order.cmp(&right.source_order))
}

pub(super) fn compare_world_sort_y(left: f32, right: f32) -> Ordering {
    let left = if left == 0.0 { 0.0 } else { left };
    let right = if right == 0.0 { 0.0 } else { right };
    right.total_cmp(&left)
}

fn saturating_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}

fn resolve_sprite_material(
    sprite: &ExtractedSprite,
    prepared_images: Option<&PreparedImages>,
    stats: &mut SpriteRenderStats,
) -> Option<(
    SpriteMaterialKey,
    Option<PreparedImageSnapshot>,
    Option<Arc<PreparedMaterial2d>>,
)> {
    if !sprite.texture_region.is_valid() {
        stats.invalid_texture_regions = stats.invalid_texture_regions.saturating_add(1);
        return None;
    }

    let image = match sprite.material.image {
        Some(texture) => Some(resolve_image(texture, prepared_images, stats)?),
        None => None,
    };
    let material_extension = sprite.material_extension.clone();
    let mut material = SpriteMaterialKey::from_material(sprite.material);
    // An explicit additive sprite uses the bound shader with its own blend policy.
    if let Some(extension) = &material_extension
        && material.alpha_mode != AlphaMode2d::Additive
    {
        material.alpha_mode = extension.binding.generation().declaration().alpha_mode();
    }
    Some((material, image, material_extension))
}

fn resolve_image(
    texture: nara_asset::Handle<ImageAsset>,
    prepared_images: Option<&PreparedImages>,
    stats: &mut SpriteRenderStats,
) -> Option<PreparedImageSnapshot> {
    let key = image_resource_key(texture);
    let Some(prepared_images) = prepared_images else {
        stats.unprepared_textures = stats.unprepared_textures.saturating_add(1);
        return None;
    };
    let Some(snapshot) = prepared_images.get(key) else {
        stats.unprepared_textures = stats.unprepared_textures.saturating_add(1);
        return None;
    };
    Some(snapshot.clone())
}
