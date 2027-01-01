use super::*;
use nara_editor_core::viewport::{
    LocalBounds2D, PickAlphaMask2D, PickCandidate2D, PickClipMask2D, PickOrder2D, PickTileGrid2D,
};
use nara_render_2d::sprite::{PainterOrder, painter_hierarchy_root};
use nara_scene::spatial::{GlobalRenderOrder2d, effective_sub_order_2d};

impl PreviewScene {
    #[cfg(test)]
    pub(crate) fn collect_picks(&self, output: &mut Vec<PickCandidate2D>) {
        let mut entries = Vec::new();
        self.collect_pick_entries(|_| false, &mut entries);
        output.clear();
        output.extend(entries.into_iter().map(|entry| entry.quad));
    }

    /// Collects unified 2D pick entries across sprites and tilemap layers in exact back-to-front
    /// renderer draw order (`layer`, `z`, `sort_key`, descending `sort_y`, hierarchy tie-break).
    pub fn collect_pick_entries(
        &self,
        is_locked: impl Fn(EntityUuid) -> bool,
        output: &mut Vec<PickEntry2D>,
    ) {
        struct StagedPick2D {
            painter: PainterOrder,
            hierarchy: (u32, Vec<usize>),
            entity_index: u32,
            id: EntityUuid,
            entry: PickEntry2D,
        }

        let world = self.runtime.world();
        let max_depth = self.entities.len();
        let mut clip_memo = ClipMaskMemo::default();
        let mut staged: Vec<StagedPick2D> = Vec::new();
        for (&id, &entity) in &self.entities {
            let sprite = world.get::<Sprite>(entity);
            let tilemap = world
                .get::<TilemapSource>(entity)
                .zip(world.get::<Tilemap>(entity));
            if sprite.is_none() && tilemap.is_none() {
                continue;
            }
            let Some(affine) = visible_affine(world, entity) else {
                continue;
            };
            let locked = is_locked(id);
            let mut clip_masks = clip_memo.resolve(world, entity, max_depth);
            let mut path = Vec::new();
            let root = painter_hierarchy_root(world, entity, &mut path);
            let mut hierarchy = (root, path);

            if let Some(sprite) = sprite {
                let center = sprite.local_center();
                let half_size = sprite.visible_size().abs() * 0.5;
                if let Some(bounds) = LocalBounds2D::new(center - half_size, center + half_size)
                    && let Some(painter) = sprite_painter_order(world, entity, sprite, affine)
                    && let Some(mut entry) =
                        PickEntry2D::new(id, bounds, affine, PickOrder2D::default())
                {
                    entry.alpha_mask =
                        sprite_alpha_mask(world, sprite, &self.image_alpha_by_handle);
                    entry.clip_masks = if tilemap.is_some() {
                        clip_masks.clone()
                    } else {
                        std::mem::take(&mut clip_masks)
                    };
                    entry.locked = locked;
                    let entry_hierarchy = if tilemap.is_some() {
                        hierarchy.clone()
                    } else {
                        std::mem::take(&mut hierarchy)
                    };
                    staged.push(StagedPick2D {
                        painter,
                        hierarchy: entry_hierarchy,
                        entity_index: entity.index_u32(),
                        id,
                        entry,
                    });
                }
            }

            if let Some((map, tilemap)) = tilemap {
                let min = Vec2::new(map.origin_x as f32, map.origin_y as f32) * map.tile_size;
                let max = min + Vec2::new(map.width as f32, map.height as f32) * map.tile_size;
                if let Some(bounds) = LocalBounds2D::new(min, max)
                    && let Some(painter) = painter_order(
                        world,
                        entity,
                        affine,
                        tilemap.layer.index,
                        tilemap.sort_key,
                        None,
                    )
                    && let Some(mut entry) =
                        PickEntry2D::new(id, bounds, affine, PickOrder2D::default())
                {
                    let cells = world.get::<CachedTileCells>(entity).map_or_else(
                        || Arc::from(map.cells.0.as_slice()),
                        |cached| Arc::clone(&cached.0),
                    );
                    entry.tile_grid = Some(PickTileGrid2D {
                        tile_size: map.tile_size,
                        origin_x: map.origin_x,
                        origin_y: map.origin_y,
                        width: map.width,
                        height: map.height,
                        cells,
                    });
                    entry.clip_masks = clip_masks;
                    entry.locked = locked;
                    staged.push(StagedPick2D {
                        painter,
                        hierarchy,
                        entity_index: entity.index_u32(),
                        id,
                        entry,
                    });
                }
            }
        }
        staged.sort_unstable_by(|left, right| {
            left.painter
                .compare(&right.painter)
                .then_with(|| left.hierarchy.cmp(&right.hierarchy))
                .then_with(|| left.entity_index.cmp(&right.entity_index))
                .then_with(|| left.id.cmp(&right.id))
        });
        output.clear();
        output.reserve(staged.len());
        for (index, item) in staged.into_iter().enumerate() {
            let mut entry = item.entry;
            entry.order = PickOrder2D {
                layer: item.painter.layer,
                z: item.painter.z,
                sort_key: item.painter.sort_key,
                sort_y: item.painter.sort_y,
                tie_break: index as u64,
            };
            output.push(entry);
        }
    }

    pub(crate) fn selection_quad(&self, entity: EntityUuid) -> Option<PickCandidate2D> {
        let id = *self.entities.get(&entity)?;
        sprite_quad(self.world(), id).or_else(|| tile_quad(self.world(), id))
    }

    pub fn scene_bounds(&self, selection: &[EntityUuid]) -> Option<[Vec2; 2]> {
        let world = self.runtime.world();
        let mut corners = self
            .entities
            .iter()
            .filter(|(id, _)| selection.is_empty() || selection.contains(id))
            .filter_map(|(_, &entity)| {
                sprite_quad(world, entity).or_else(|| tile_quad(world, entity))
            })
            .flat_map(|quad| quad.world_corners().map(|corner| corner.0));
        let first = corners.next()?;
        Some(corners.fold([first, first], |[min, max], corner| {
            [min.min(corner), max.max(corner)]
        }))
    }

    pub fn tile_source(&self, entity: EntityUuid) -> Option<&TilemapSource> {
        self.world()
            .get::<TilemapSource>(*self.entities.get(&entity)?)
    }

    pub fn world_affine(&self, entity: EntityUuid) -> Option<Affine2> {
        self.runtime
            .world()
            .get::<GlobalTransform>(*self.entities.get(&entity)?)
            .and_then(projected_affine)
    }
}

fn tile_quad(world: &World, entity: Entity) -> Option<PickCandidate2D> {
    let map = world.get::<TilemapSource>(entity)?;
    let id = world.get::<PreviewEntity>(entity)?.id;
    let min = Vec2::new(map.origin_x as f32, map.origin_y as f32) * map.tile_size;
    let max = min + Vec2::new(map.width as f32, map.height as f32) * map.tile_size;
    PickCandidate2D::new(
        id,
        LocalBounds2D::new(min, max)?,
        visible_affine(world, entity)?,
    )
}

fn sprite_quad(world: &World, entity: Entity) -> Option<PickCandidate2D> {
    let id = world.get::<PreviewEntity>(entity)?.id;
    let sprite = world.get::<Sprite>(entity)?;
    let center = sprite.local_center();
    let half_size = sprite.visible_size().abs() * 0.5;
    let bounds = LocalBounds2D::new(center - half_size, center + half_size)?;
    PickCandidate2D::new(id, bounds, visible_affine(world, entity)?)
}

pub(super) fn rgba8_alpha_pixels(image: &ImageAsset) -> Option<AlphaPixels> {
    if image.format() != ImageFormat::Rgba8 {
        return None;
    }
    let extent = image.extent();
    if extent.width == 0 || extent.height == 0 {
        return None;
    }
    if let Some(pixels) = image.try_resident_base_pixels() {
        return Some((extent.width, extent.height, Arc::from(pixels)));
    }
    let base = image.materialize_base_rgba8().ok()?;
    let pixels = base.try_resident_base_pixels()?;
    Some((extent.width, extent.height, Arc::from(pixels)))
}

fn sprite_painter_order<'a>(
    world: &'a World,
    mut entity: Entity,
    mut sprite: &'a Sprite,
    affine: Affine2,
) -> Option<PainterOrder> {
    let mut painter = painter_order(
        world,
        entity,
        affine,
        sprite.layer,
        sprite.sort_key,
        sprite.y_sort_anchor,
    )?;
    for _ in 0..world.entities().len() {
        let order = render_order_2d(world, entity);
        if !sprite.inherit_sort
            || sprite.layer != 0
            || order.layer != 0
            || order.sort_group.is_some()
            || order.y_sort_offset.is_some()
            || sprite.y_sort_anchor.is_some()
        {
            break;
        }
        let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) else {
            break;
        };
        let Some(parent_sprite) = world.get::<Sprite>(parent) else {
            break;
        };
        let Some(affine) = world
            .get::<GlobalTransform>(parent)
            .and_then(projected_affine)
        else {
            break;
        };
        let Some(order) = painter_order(
            world,
            parent,
            affine,
            parent_sprite.layer,
            parent_sprite.sort_key,
            parent_sprite.y_sort_anchor,
        ) else {
            break;
        };
        if sprite.sort_key != 0 && sprite.sort_key != order.sort_key {
            break;
        }
        painter.layer = order.layer;
        painter.sort_key = order.sort_key;
        painter.sort_y = order.sort_y;
        entity = parent;
        sprite = parent_sprite;
    }
    Some(painter)
}

fn render_order_2d(world: &World, entity: Entity) -> GlobalRenderOrder2d {
    world
        .get::<RenderOrder2d>(entity)
        .and_then(|_| world.get::<GlobalRenderOrder2d>(entity).copied())
        .unwrap_or_else(|| GlobalRenderOrder2d {
            sub_order: effective_sub_order_2d(world, entity),
            ..Default::default()
        })
}

fn painter_order(
    world: &World,
    entity: Entity,
    affine: Affine2,
    layer: i32,
    sort_key: i32,
    anchor: Option<Vec2>,
) -> Option<PainterOrder> {
    let order = render_order_2d(world, entity);
    let z = order.sub_order + 0.0;
    let sort_y = order.y_sort_offset.map_or_else(
        || anchor.map_or(0.0, |anchor| affine.transform_point2(anchor).y),
        |offset| affine.translation.y + affine.matrix2.y_axis.y * offset,
    ) + 0.0;
    (z.is_finite() && sort_y.is_finite()).then_some(PainterOrder {
        layer: layer.saturating_add(order.layer),
        z,
        sort_key: order.sort_group.unwrap_or(sort_key),
        sort_y,
    })
}

fn sprite_alpha_mask(
    world: &World,
    sprite: &Sprite,
    alpha_by_handle: &HashMap<Handle<ImageAsset>, AlphaPixels>,
) -> Option<PickAlphaMask2D> {
    let TextureRef::Image(slot) = sprite.material.texture.as_ref()? else {
        return None;
    };
    let (width, height, rgba8) = match slot {
        AssetSlot::Handle(handle) => alpha_by_handle.get(handle).cloned().or_else(|| {
            world
                .get_resource::<Assets<ImageAsset>>()
                .and_then(|assets| assets.get(*handle))
                .and_then(rgba8_alpha_pixels)
        })?,
        AssetSlot::Inline(image) => rgba8_alpha_pixels(image)?,
        AssetSlot::Product(product) => world
            .get_resource::<AssetServer>()
            .and_then(|server| server.get_product_handle::<ImageAsset>(*product))
            .and_then(|handle| {
                alpha_by_handle.get(&handle).cloned().or_else(|| {
                    world
                        .get_resource::<Assets<ImageAsset>>()
                        .and_then(|assets| assets.get(handle))
                        .and_then(rgba8_alpha_pixels)
                })
            })?,
    };
    let region = sprite.texture_region.unwrap_or(TextureRegion::FULL);
    Some(PickAlphaMask2D {
        width,
        height,
        rgba8,
        uv_min: region.min,
        uv_max: region.min + region.size,
        flip_x: sprite.flip_x,
        flip_y: sprite.flip_y,
        tint_alpha: sprite.material.tint.a,
    })
}

fn entity_own_clip_masks(world: &World, entity: Entity, masks: &mut Vec<PickClipMask2D>) {
    let Some(global) = world.get::<GlobalTransform>(entity) else {
        return;
    };
    let Some(affine) = projected_affine(global) else {
        return;
    };
    if let Some(&clip) = world.get::<ClipMask2d>(entity) {
        masks.push(PickClipMask2D {
            world_from_local: affine,
            size: clip.size,
            corner_radius: clip.corner_radius,
            inverted: clip.inverted,
        });
    }
    if let Some(size) = world
        .get::<CanvasGroup2d>(entity)
        .and_then(|group| group.clip_rect)
    {
        masks.push(PickClipMask2D {
            world_from_local: affine,
            size,
            corner_radius: 0.0,
            inverted: false,
        });
    }
}

#[derive(Default)]
struct ClipMaskMemo {
    cache: HashMap<Entity, Vec<PickClipMask2D>>,
    chain: Vec<Entity>,
    visiting: HashSet<Entity>,
}

impl ClipMaskMemo {
    fn resolve(&mut self, world: &World, entity: Entity, max_depth: usize) -> Vec<PickClipMask2D> {
        if let Some(cached) = self.cache.get(&entity) {
            return cached.clone();
        }
        self.chain.clear();
        self.visiting.clear();
        let mut cursor = Some(entity);
        let mut hit_cycle = false;
        let mut base = None;
        while let Some(current) = cursor {
            if self.cache.contains_key(&current) {
                base = Some(current);
                break;
            }
            if !self.visiting.insert(current) || self.chain.len() > max_depth {
                hit_cycle = true;
                break;
            }
            self.chain.push(current);
            cursor = world.get::<ChildOf>(current).map(ChildOf::parent);
        }
        if hit_cycle {
            return collect_clip_masks(world, entity, max_depth);
        }
        let mut parent_masks = base
            .and_then(|id| self.cache.get(&id))
            .cloned()
            .unwrap_or_default();
        for current in self.chain.drain(..).rev() {
            let mut masks = Vec::new();
            entity_own_clip_masks(world, current, &mut masks);
            masks.extend_from_slice(&parent_masks);
            self.cache.insert(current, masks.clone());
            parent_masks = masks;
        }
        parent_masks
    }
}

fn collect_clip_masks(world: &World, entity: Entity, max_depth: usize) -> Vec<PickClipMask2D> {
    let mut masks = Vec::new();
    let mut cursor = Some(entity);
    let mut depth = 0;
    while let Some(current) = cursor {
        entity_own_clip_masks(world, current, &mut masks);
        depth += 1;
        if depth > max_depth {
            break;
        }
        cursor = world.get::<ChildOf>(current).map(ChildOf::parent);
    }
    masks
}
