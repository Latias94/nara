use super::saturating_u32;
use crate::sprite::PainterOrder;
use crate::sprite_render::capacity::Usage;
use crate::sprite_render::{
    QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatches, SpriteRenderStats,
};
use nara_ecs::{Local, ResMut};
use std::cmp::Ordering;
use std::sync::Arc;

#[derive(Default)]
pub(in crate::sprite_render) struct BatchUsage {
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

pub(in crate::sprite_render) fn finish_batches(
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

#[cfg(test)]
#[must_use]
pub fn build_sprite_batches(items: &[QueuedSpriteItem]) -> Vec<SpriteBatch> {
    let mut batches = Vec::<SpriteBatch>::new();

    fill_batches(items, &mut batches);
    batches
}

#[cfg(test)]
pub(in crate::sprite_render) fn fill_batches(
    items: &[QueuedSpriteItem],
    batches: &mut Vec<SpriteBatch>,
) {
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
            instances: crate::sprite_render::types::SpriteInstances {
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

pub(in crate::sprite_render) fn compare_painter_keys(
    left: &QueuedSpriteItem,
    right: &QueuedSpriteItem,
) -> Ordering {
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
