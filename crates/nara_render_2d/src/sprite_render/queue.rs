use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use crate::{camera::CameraLayers2d, material::AlphaMode2d, sprite::PainterOrder};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, Local, Query, Res, ResMut, SystemParam};
use nara_render_core::image::{
    ImageAsset, PreparedImageSnapshot, PreparedImages, image_resource_key,
};
use nara_render_core::{ExtractedView, ExtractedViews, RenderViewId, ViewMapping2d};
use nara_render_data::RenderLayers;

use crate::camera::parallax::{ParallaxPlacement, ParallaxScene};

use crate::sprite_render::{
    ExtractedSprite, ExtractedSprites, PreparedMaterial2d, QueuedSpriteItem, QueuedSpriteItems,
    SpriteBatch, SpriteBatchKind, SpriteBatches, SpriteInstance, SpriteMaterialKey,
    SpriteRenderStats, SpriteTileChunk, TextureUvRect,
};

#[derive(SystemParam)]
pub(super) struct SpriteViews<'w, 's> {
    views: Res<'w, ExtractedViews>,
    layers: Option<Res<'w, CameraLayers2d>>,
    authored_layers: Query<'w, 's, &'static RenderLayers>,
    visible: Local<'s, Vec<SpriteView>>,
    parallax: ParallaxScene<'w, 's>,
    placements: Local<'s, HashMap<(RenderViewId, Entity), Option<ParallaxPlacement>>>,
}

struct SpriteView {
    index: usize,
    view: ExtractedView,
    mapping: ViewMapping2d,
    layers: RenderLayers,
}

impl SpriteView {
    fn new(
        index: usize,
        view: &ExtractedView,
        layers: impl FnOnce() -> RenderLayers,
    ) -> Option<Self> {
        Some(Self {
            index,
            view: *view,
            mapping: view.mapping_2d()?,
            layers: layers(),
        })
    }
}

pub(super) fn queue_sprites(
    mut queued: ResMut<QueuedSpriteItems>,
    mut stats: ResMut<SpriteRenderStats>,
    mut cameras: SpriteViews,
    extracted: Res<ExtractedSprites>,
    prepared_images: Option<Res<PreparedImages>>,
) {
    let SpriteViews {
        views,
        layers,
        authored_layers,
        visible,
        parallax,
        placements,
    } = &mut cameras;
    visible.clear();
    placements.clear();
    visible.extend(
        views
            .as_slice()
            .iter()
            .enumerate()
            .filter_map(|(index, view)| {
                SpriteView::new(index, view, || {
                    CameraLayers2d::for_view(layers.as_deref(), view, |entity| {
                        authored_layers.get(entity).copied().ok()
                    })
                })
            }),
    );
    let has_parallax = !parallax.is_empty();
    queue_for_views(
        &mut queued,
        &mut stats,
        &extracted,
        prepared_images.as_deref(),
        visible,
        |view, entity, mapping| {
            if has_parallax {
                *placements
                    .entry((view, entity))
                    .or_insert_with(|| parallax.placement(entity, mapping))
            } else {
                None
            }
        },
    );
    #[cfg(feature = "wgpu")]
    {
        queued.views = Some(Arc::from(views.as_slice()));
    }
}

fn queue_for_views(
    queued: &mut QueuedSpriteItems,
    stats: &mut SpriteRenderStats,
    extracted: &ExtractedSprites,
    prepared_images: Option<&PreparedImages>,
    views: &[SpriteView],
    mut placement: impl FnMut(RenderViewId, Entity, ViewMapping2d) -> Option<ParallaxPlacement>,
) {
    queued.clear();
    stats.invalid_texture_regions = 0;
    for (index, sprite) in extracted.as_slice().iter().enumerate() {
        let Some((material, image, material_extension)) =
            resolve_sprite_material(sprite, prepared_images, stats)
        else {
            continue;
        };
        let chunk = extracted.tile_chunk(index, sprite);
        for &SpriteView {
            index: view_index,
            view,
            mapping,
            layers,
        } in views
        {
            if !layers.intersects(sprite.layers) {
                continue;
            }
            let placement = placement(view.id, sprite.entity, mapping);
            let instance = project_sprite(mapping, sprite, placement);
            let translation = placement.map_or(Vec2::ZERO, |pose| pose.presented - pose.authored);
            let margin = if chunk.is_some() {
                tile_projection_margin(mapping, sprite, translation)
            } else {
                Vec2::ZERO
            };
            // If the retained tile centers lost their offsets at the authored coordinates,
            // use the CPU-projected stream to keep rasterization and picking in agreement.
            let retain_tile = placement.is_none()
                || (sprite.material_extension.is_none()
                    && (margin
                        * Vec2::new(
                            view.viewport.physical_width as f32,
                            view.viewport.physical_height as f32,
                        ))
                    .max_element()
                        <= 0.125);
            if !clip_quad_may_intersect(&instance, Vec2::ZERO)
                && (chunk.is_none() || !retain_tile || !clip_quad_may_intersect(&instance, margin))
            {
                continue;
            }

            queued.push(QueuedSpriteItem {
                entity: sprite.entity,
                view_index,
                view_order: view.order,
                target: view.target,
                kind: SpriteBatchKind::from_extracted(sprite.kind),
                unlit: sprite.unlit,
                layer: sprite.layer,
                world_z: sprite.world_z,
                sort_key: sprite.sort_key,
                world_sort_y: if sprite.tracks_world_sort_y
                    && let Some(pose) = placement
                {
                    sprite.sort_y_from_entity.map_or_else(
                        || {
                            pose.place(Vec2::new(pose.authored.x, sprite.world_sort_y))
                                .y
                        },
                        |offset| pose.presented.y + offset,
                    )
                } else {
                    sprite.world_sort_y
                },
                material,
                image: image.clone(),
                material_extension: material_extension.clone(),
                source_order: sprite.source_order,
                instance,
                // Custom fragments read the unshifted camera uniform. A shifted custom tile
                // uses the clip-space stream so that uniform remains the camera's own mapping.
                tile_chunk: chunk.filter(|_| retain_tile).map(
                    |(&change, geometry, first_instance)| SpriteTileChunk {
                        view: view.id,
                        entity: sprite.entity,
                        change,
                        geometry: Arc::clone(geometry),
                        first_instance,
                        world_translation: translation,
                    },
                ),
                pickable: sprite.pickable,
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
    finish_batches(&mut queued, &mut batches);
    stats.batches = saturating_u32(batches.len());
}

fn finish_batches(queued: &mut QueuedSpriteItems, batches: &mut SpriteBatches) {
    queued.sort();
    batches.replace(build_sprite_batches(queued.as_slice()));
    #[cfg(feature = "wgpu")]
    {
        batches.views = queued.views.clone();
        batches.picks = queued
            .as_slice()
            .iter()
            .filter(|item| item.pickable)
            .map(crate::sprite_render::presentation::PickQuad2d::from_item)
            .collect();
    }
}

#[cfg(feature = "wgpu")]
impl SpriteBatches {
    pub(crate) fn for_packet(
        &self,
        world: &nara_ecs::World,
        frame: &nara_render_core::RenderFramePacket,
    ) -> Self {
        if self.views.as_deref().is_none_or(|queued| {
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
        }) {
            return self.clone();
        }
        // Retained packets can outlive the queue's camera projection and visibility decisions.
        let Some(extracted) = world.get_resource::<ExtractedSprites>() else {
            return Self::default();
        };
        let layers = world.get_resource::<CameraLayers2d>();
        let views: Vec<_> = frame
            .views()
            .iter()
            .enumerate()
            .filter_map(|(local, view)| {
                SpriteView::new(frame.extraction_view_index(local)?, view, || {
                    CameraLayers2d::for_view(layers, view, |entity| {
                        world.get::<RenderLayers>(entity).copied()
                    })
                })
            })
            .collect();
        let mut queued = QueuedSpriteItems::default();
        let mut placements = HashMap::new();
        queue_for_views(
            &mut queued,
            &mut SpriteRenderStats::default(),
            extracted,
            world.get_resource::<PreparedImages>(),
            &views,
            |view, entity, mapping| {
                *placements.entry((view, entity)).or_insert_with(|| {
                    crate::camera::parallax::world_placement(world, entity, mapping)
                })
            },
        );
        let mut batches = Self::default();
        finish_batches(&mut queued, &mut batches);
        batches
    }
}

pub(super) fn project_sprite(
    mapping: ViewMapping2d,
    sprite: &ExtractedSprite,
    placement: Option<ParallaxPlacement>,
) -> SpriteInstance {
    let center = placement.map_or(sprite.world_center, |pose| {
        sprite.center_from_entity.map_or_else(
            || pose.place(sprite.world_center),
            |offset| pose.presented + offset,
        )
    });
    let mut instance = world_to_clip_instance_with_uv(
        mapping,
        center,
        sprite.world_x_axis,
        sprite.world_y_axis,
        sprite.color,
        sprite.texture_region,
    );
    instance.trail_end = sprite.trail_end.map(|mut end| {
        end.center =
            mapping.world_to_clip(placement.map_or(end.center, |pose| pose.place(end.center)));
        end.offset = mapping.world_vector_to_clip(end.offset);
        end
    });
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
        trail_end: None,
    }
}

fn tile_projection_margin(
    mapping: ViewMapping2d,
    sprite: &ExtractedSprite,
    translation: Vec2,
) -> Vec2 {
    // The GPU can contract affine operations. Bound error before cancellation of large world
    // coordinates against the camera translation, in addition to the clip-space corner error.
    let bounds = sprite.world_center.abs()
        + translation.abs()
        + sprite.world_x_axis.abs()
        + sprite.world_y_axis.abs();
    let matrix = mapping.world_to_clip_matrix();
    let magnitude = matrix.x_axis.truncate().abs() * bounds.x
        + matrix.y_axis.truncate().abs() * bounds.y
        + matrix.z_axis.truncate().abs();
    magnitude * (8.0 * f32::EPSILON)
}

fn clip_quad_may_intersect(instance: &SpriteInstance, projection_margin: Vec2) -> bool {
    if let Some(end) = instance.trail_end {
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

#[must_use]
pub fn build_sprite_batches(items: &[QueuedSpriteItem]) -> Vec<SpriteBatch> {
    let mut batches = Vec::<SpriteBatch>::new();

    for item in items {
        if let Some(batch) = batches.last_mut()
            && batch.view_index == item.view_index
            && batch.view_order == item.view_order
            && batch.target == item.target
            && batch.kind == item.kind
            && batch.unlit == item.unlit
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
            unlit: item.unlit,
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
    let order = |item: &QueuedSpriteItem| PainterOrder {
        layer: item.layer,
        z: item.world_z,
        sort_key: item.sort_key,
        sort_y: item.world_sort_y,
    };
    (left.view_order, left.view_index)
        .cmp(&(right.view_order, right.view_index))
        .then_with(|| order(left).cmp(&order(right)))
        .then_with(|| left.source_order.cmp(&right.source_order))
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
