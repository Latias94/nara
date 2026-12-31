//! Project Tiled layers, chunks and object geometry into Y-up scene space.
use super::{Flips, LoweredMapScene, MapScene, y_up_offset};
use crate::import_2d::{
    HiddenLayerPolicy, Import2dError, ImportedTiledMap, MapImportSemanticConfig,
    SemanticImportMode, SemanticRole, TiledLayer, TiledObject, TiledTile, UnmappedSemanticItem,
    UnmappedSemanticKind, UnmappedSemanticReason, cells, ids::TiledIds, tileset_key,
};
use nara_asset::{
    AssetId, ImportError,
    tilemap::{TileGridProjection2d, TileStaggerIndex},
};
use nara_core::Vec2;
use nara_scene::{
    Visibility,
    authoring::ColliderSource,
    components::{Spline2d, Transform},
};
use std::collections::BTreeMap;

/// Lowers a parsed Tiled map into a cooked scene using stable layer/object IDs, Y-up offsets,
/// visibility policy, and configurable semantic mapping.
pub fn lower_tiled_scene(
    id: AssetId,
    map: &ImportedTiledMap,
    config: &MapImportSemanticConfig,
) -> Result<LoweredMapScene, ImportError> {
    if map.tilesets.is_empty() {
        return Err(ImportError::adapter("missing Tiled tileset"));
    }
    let tile_size = Vec2::new(map.tile_width as f32, map.tile_height as f32);
    let (projection, grid_offset) = y_up_grid(map, tile_size);
    let mut lowerer = TiledLowerer {
        projection,
        grid_offset,
        scene: MapScene::new(id)?,
        config,
        map,
        tile_size,
        next_tile_layer: 0,
        ids: TiledIds::default(),
    };
    lowerer.visit_layers(&map.layers, [0.0, 0.0], true)?;
    lowerer.scene.finish(config.mode)
}

// Global row r becomes -1-r, even for chunks and odd-height layers. This
// reverses row parity. A shifted column moves down in Tiled, so complement
// its parity too and translate the whole grid down by half a tile.
fn y_up_grid(map: &ImportedTiledMap, size: Vec2) -> (TileGridProjection2d, Vec2) {
    use TileGridProjection2d::*;
    let flip = |index| match index {
        TileStaggerIndex::Even => TileStaggerIndex::Odd,
        TileStaggerIndex::Odd => TileStaggerIndex::Even,
    };
    let half = size.y * 0.5;
    match map.projection {
        Orthogonal => (Orthogonal, Vec2::ZERO),
        IsometricDiamond => (
            IsometricDiamond,
            Vec2::new(map.height as f32 * size.x * 0.5, -half),
        ),
        IsometricStaggered { axis, index } => (
            IsometricStaggered {
                axis,
                index: flip(index),
            },
            Vec2::new(0., -half),
        ),
        HexFlat {
            stagger_index,
            hex_side_length,
        } => (
            HexFlat {
                stagger_index: flip(stagger_index),
                hex_side_length,
            },
            Vec2::new(0., -half),
        ),
        HexPointy {
            stagger_index,
            hex_side_length,
        } => {
            let side = if hex_side_length > 0. {
                hex_side_length
            } else {
                half
            };
            (
                HexPointy {
                    stagger_index: flip(stagger_index),
                    hex_side_length,
                },
                Vec2::new(0., side * 0.5 - half),
            )
        }
    }
}

struct TiledLowerer<'a> {
    projection: TileGridProjection2d,
    grid_offset: Vec2,
    scene: MapScene,
    config: &'a MapImportSemanticConfig,
    map: &'a ImportedTiledMap,
    tile_size: Vec2,
    next_tile_layer: usize,
    ids: TiledIds,
}

struct TileLayerContext<'a> {
    name: &'a str,
    order: usize,
    world_offset: Vec2,
    visible: bool,
}

impl TiledLowerer<'_> {
    fn visit_layers(
        &mut self,
        layers: &[TiledLayer],
        parent_offset: [f64; 2],
        parent_visible: bool,
    ) -> Result<(), ImportError> {
        for layer in layers {
            let layer_id = layer.id().ok_or_else(|| {
                ImportError::adapter(Import2dError::MissingLayerId {
                    format: "Tiled",
                    layer: layer.name().to_owned(),
                })
            })?;
            self.ids
                .layer(layer_id, layer.name())
                .map_err(ImportError::adapter)?;
            let [lx, ly] = layer.offset();
            let offset = [parent_offset[0] + lx, parent_offset[1] + ly];
            if !offset[0].is_finite() || !offset[1].is_finite() {
                return Err(ImportError::adapter(Import2dError::Invalid(
                    "non-finite Tiled layer offset",
                )));
            }
            let visible = parent_visible && layer.visible();
            match layer {
                TiledLayer::Group {
                    layers: children, ..
                } => {
                    self.visit_layers(children, offset, visible)?;
                }
                TiledLayer::TileLayer {
                    name,
                    width,
                    height,
                    chunks,
                    tiles,
                    ..
                } => {
                    let layer_order = self.next_tile_layer;
                    self.next_tile_layer += 1;
                    if !visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
                        self.scene.report.skipped_hidden_layers += 1;
                        continue;
                    }
                    let base = format!("tilemap/tiled/layer/{layer_id}");
                    let world_offset = y_up_offset(offset[0], offset[1]) + self.grid_offset;
                    let context = TileLayerContext {
                        name,
                        order: layer_order,
                        world_offset,
                        visible,
                    };
                    if chunks.is_empty() {
                        if !self.map.infinite || !tiles.is_empty() {
                            self.lower_tiles(&context, &base, None, [*width, *height], tiles)?;
                        }
                    } else {
                        for chunk in chunks {
                            let y = i32::try_from(-i64::from(chunk.y) - i64::from(chunk.height))
                                .map_err(ImportError::adapter)?;
                            let key = format!("{base}/chunk/{}/{}", chunk.x, chunk.y);
                            self.lower_tiles(
                                &context,
                                &key,
                                Some([chunk.x, y]),
                                [chunk.width, chunk.height],
                                &chunk.tiles,
                            )?;
                        }
                    }
                }
                TiledLayer::ObjectGroup { name, objects, .. } => {
                    if !visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
                        for obj in objects {
                            self.ids
                                .object(obj.id, name)
                                .map_err(ImportError::adapter)?;
                        }
                        self.scene.report.skipped_hidden_layers += 1;
                        continue;
                    }
                    let layer_id_text = layer_id.to_string();
                    for obj in objects {
                        self.lower_object(name, &layer_id_text, obj, offset, visible)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn lower_tiles(
        &mut self,
        context: &TileLayerContext<'_>,
        key: &str,
        origin: Option<[i32; 2]>,
        [width, height]: [u32; 2],
        tiles: &[TiledTile],
    ) -> Result<(), ImportError> {
        let count = cells(width, height).map_err(ImportError::adapter)?;
        if tiles.len() != count {
            return Err(ImportError::adapter("tile layer length or GID"));
        }
        let mut planes = BTreeMap::new();
        for (i, tile) in tiles.iter().enumerate().filter(|(_, t)| t.gid != 0) {
            let (set, local) = self
                .map
                .tileset_for_gid(tile.gid)
                .ok_or_else(|| ImportError::adapter("tile layer length or GID"))?;
            let index = self
                .map
                .tilesets
                .partition_point(|s| s.first_gid < set.first_gid);
            planes
                .entry(index)
                .or_insert_with(Vec::new)
                .push((i, local, tile));
        }
        if planes.is_empty() {
            planes.insert(0, Vec::new());
        }
        for (index, tiles) in planes {
            let (product, name_suffix) = tileset_key(self.scene.id, index, None);
            let mut grid =
                self.scene
                    .new_layer(width, height, context.order, self.tile_size, product)?;
            if let Some(origin) = origin {
                grid.origin = origin;
            }
            grid.projection = self.projection;
            for (i, local, tile) in tiles {
                grid.tiles[i] = (
                    (local + 1) as u16,
                    Flips {
                        horizontal: tile.flip_h,
                        vertical: tile.flip_v,
                        diagonal: tile.flip_d,
                    },
                );
            }
            let key =
                name_suffix.map_or_else(|| key.to_owned(), |suffix| format!("{key}/{suffix}"));
            self.scene.push_tile_layer(
                context.name,
                &key,
                grid,
                context.world_offset,
                context.visible,
                None,
            )?;
        }
        Ok(())
    }

    fn lower_object(
        &mut self,
        layer_name: &str,
        layer_id: &str,
        obj: &TiledObject,
        layer_offset: [f64; 2],
        layer_visible: bool,
    ) -> Result<(), ImportError> {
        self.ids
            .object(obj.id, layer_name)
            .map_err(ImportError::adapter)?;
        let effective_visible = layer_visible && obj.visible;
        if !effective_visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
            self.scene.report.skipped_hidden_items += 1;
            return Ok(());
        }
        let item_type = obj.effective_type();
        let item_name = tiled_object_name(layer_name, obj);
        let item_id = obj.id.to_string();
        if let Some(points) = obj.polygon.as_ref().or(obj.polyline.as_ref()) {
            let rule = self.config.match_rule(layer_name, item_type);
            if rule.is_some_and(|r| r.role == SemanticRole::Ignore) {
                self.scene.report.ignored_items += 1;
                return Ok(());
            }
            // Coincident Bezier handles keep every edge exactly straight, including concave outlines.
            let knots: Vec<_> = points
                .iter()
                .map(|&[x, y]| {
                    let position = Vec2::new(x, -y);
                    nara_core::spline::BezierKnot2d {
                        position,
                        handle_in: position,
                        handle_out: position,
                    }
                })
                .collect();
            let spline =
                Spline2d::try_bezier(knots, obj.polygon.is_some()).map_err(ImportError::adapter)?;
            let key = format!("tilemap/tiled/object/{}", obj.id);
            let mut row = self.scene.new_entity(&key, &item_name)?;
            let pos = y_up_offset(layer_offset[0] + obj.x, layer_offset[1] + obj.y);
            row.set(
                &Transform::from_xy(pos.x, pos.y)
                    .with_rotation_z(-(obj.rotation as f32).to_radians()),
            )
            .map_err(ImportError::adapter)?;
            row.set(&spline).map_err(ImportError::adapter)?;
            if let Some(rule) = rule {
                row.set(&self.scene.semantic_tags(rule.role, &rule.tags, &[])?)
                    .map_err(ImportError::adapter)?;
                // The spline origin is a spawn marker. Trigger and blocker tags
                // describe visual paths only, so they never count as colliders.
                if rule.role == SemanticRole::Spawn {
                    self.scene.record_role(rule.role);
                }
            }
            if !effective_visible {
                row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
            }
            self.scene.document.entities.push(row);
            return Ok(());
        }
        let unmapped = |reason, item_name| UnmappedSemanticItem {
            kind: UnmappedSemanticKind::TiledObject,
            layer_name: layer_name.to_owned(),
            layer_id: layer_id.to_owned(),
            item_id: Some(item_id),
            item_name,
            item_type: item_type.to_owned(),
            reason,
        };
        if self.config.mode == SemanticImportMode::VisualOnly {
            return self
                .scene
                .unmapped(unmapped(UnmappedSemanticReason::VisualOnlyMode, item_name));
        }
        let Some(rule) = self.config.match_rule(layer_name, item_type) else {
            return self
                .scene
                .unmapped(unmapped(UnmappedSemanticReason::NoMatchingRule, item_name));
        };
        if rule.role == SemanticRole::Ignore {
            self.scene.report.ignored_items += 1;
            return Ok(());
        }
        let collider = match rule.role {
            SemanticRole::Spawn => None,
            SemanticRole::Trigger | SemanticRole::Blocker => {
                let Some(collider) = tiled_object_collider(obj) else {
                    return self.scene.unmapped(unmapped(
                        UnmappedSemanticReason::MissingColliderGeometry,
                        item_name,
                    ));
                };
                Some(collider)
            }
            SemanticRole::Ignore => unreachable!("handled above"),
        };
        let alignment = obj
            .tile
            .as_ref()
            .and_then(|tile| self.map.tileset_for_gid(tile.gid))
            .map_or([0.0, 1.0], |(set, _)| set.object_alignment);
        let transform = tiled_object_transform(obj, layer_offset, alignment);
        let tags = self.scene.semantic_tags(rule.role, &rule.tags, &[])?;
        let key = format!("tilemap/tiled/object/{}", obj.id);
        self.scene.push_semantic_entity(
            &key,
            &item_name,
            transform,
            collider,
            tags,
            effective_visible,
        )?;
        self.scene.record_role(rule.role);
        Ok(())
    }
}

fn tiled_object_name(layer_name: &str, obj: &TiledObject) -> String {
    if !obj.name.is_empty() {
        obj.name.clone()
    } else if !obj.effective_type().is_empty() {
        format!("{layer_name}/{}_{}", obj.effective_type(), obj.id)
    } else {
        format!("{layer_name}/object_{}", obj.id)
    }
}

fn tiled_object_collider(obj: &TiledObject) -> Option<ColliderSource> {
    if obj.point
        || !obj.width.is_finite()
        || !obj.height.is_finite()
        || obj.width <= 0.0
        || obj.height <= 0.0
    {
        return None;
    }
    let half_w = (obj.width * 0.5) as f32;
    let half_h = (obj.height * 0.5) as f32;
    if !half_w.is_finite() || !half_h.is_finite() || half_w <= 0.0 || half_h <= 0.0 {
        return None;
    }
    let radius = if obj.ellipse
        && (obj.width - obj.height).abs() <= 1e-3 * obj.width.max(obj.height).max(1.0)
    {
        Some(half_w)
    } else {
        None
    };
    Some(ColliderSource {
        half_extents: Vec2::new(half_w, half_h),
        radius,
    })
}

fn tiled_object_transform(
    obj: &TiledObject,
    layer_offset: [f64; 2],
    alignment: [f32; 2],
) -> Transform {
    let origin = y_up_offset(layer_offset[0] + obj.x, layer_offset[1] + obj.y);
    let rotation = if obj.rotation == 0.0 {
        0.0
    } else {
        -(obj.rotation as f32).to_radians()
    };
    let translation = if !obj.point && obj.width > 0.0 && obj.height > 0.0 {
        let half_w = (obj.width * 0.5) as f32;
        let half_h = (obj.height * 0.5) as f32;
        let local_center = if obj.tile.is_some() {
            let [x, y] = alignment;
            Vec2::new((1.0 - 2.0 * x) * half_w, (2.0 * y - 1.0) * half_h)
        } else {
            Vec2::new(half_w, -half_h)
        };
        let (sin, cos) = rotation.sin_cos();
        let rotated = Vec2::new(
            local_center.x * cos - local_center.y * sin,
            local_center.x * sin + local_center.y * cos,
        );
        origin + rotated
    } else {
        origin
    };
    Transform::from_xy(
        if translation.x == 0.0 {
            0.0
        } else {
            translation.x
        },
        if translation.y == 0.0 {
            0.0
        } else {
            translation.y
        },
    )
    .with_rotation_z(rotation)
}
