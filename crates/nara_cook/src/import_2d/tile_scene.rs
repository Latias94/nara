//! Lower Tiled and LDtk maps to a runtime scene with stable source-derived entity UUIDs,
//! Y-up layer offsets, visibility handling, and configurable semantic lowering.
//! The primary product of the same source supplies the tileset. No scene RON or JSON is shipped.

use std::collections::BTreeSet;

use nara_asset::{AssetId, AssetProductRef, ImportError};
use nara_core::{DocumentId, EntityUuid, Vec2};
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::{
    Tags, Visibility,
    authoring::{ColliderSource, SceneDocument, SceneEntity, TilemapSource},
    components::Transform2d,
    cook::{CookedSceneOutput, cook_flattened_scene},
};

use super::{
    HiddenLayerPolicy, Import2dError, ImportedLdtkProject, ImportedTiledMap, LdtkEntity, LdtkLayer,
    LdtkLayerKind, LdtkLevel, MAX_ELEMENTS, MapImportSemanticConfig, MapImportSemanticReport,
    SemanticImportMode, SemanticRole, TiledLayer, TiledObject, UnmappedSemanticItem,
    UnmappedSemanticKind, UnmappedSemanticReason, cells,
};

/// Cooked tilemap scene paired with its structured semantic lowering and unmapped report.
#[derive(Debug)]
pub struct LoweredMapScene {
    pub scene: CookedSceneOutput,
    pub report: MapImportSemanticReport,
}

/// Lowers a parsed Tiled map into a cooked scene using stable layer/object IDs, Y-up offsets,
/// visibility policy, and configurable semantic mapping.
pub fn lower_tiled_scene(
    id: AssetId,
    map: &ImportedTiledMap,
    config: &MapImportSemanticConfig,
) -> Result<LoweredMapScene, ImportError> {
    let [tileset] = map.tilesets.as_slice() else {
        return Err(ImportError::adapter(
            "Tiled scene lowering requires one embedded atlas tileset",
        ));
    };
    let mut lowerer = TiledLowerer {
        scene: MapScene::new(id)?,
        config,
        first_gid: tileset.first_gid,
        tile_count: tileset.grid.tile_count,
        tile_size: Vec2::new(map.tile_width as f32, map.tile_height as f32),
        next_tile_layer: 0,
        seen_layer_ids: BTreeSet::new(),
        seen_object_ids: BTreeSet::new(),
    };
    lowerer.visit_layers(&map.layers, [0.0, 0.0], true)?;
    lowerer.scene.finish(config.mode)
}

/// Lowers a parsed LDtk project into a cooked scene using stable layer/entity `iid`s, Y-up
/// offsets, visibility policy, and configurable semantic mapping (including IntGrid collision).
pub fn lower_ldtk_scene(
    id: AssetId,
    project: &ImportedLdtkProject,
    config: &MapImportSemanticConfig,
) -> Result<LoweredMapScene, ImportError> {
    let [tileset] = project.tilesets.as_slice() else {
        return Err(ImportError::adapter(
            "LDtk scene lowering requires one atlas tileset",
        ));
    };
    let mut lowerer = LdtkLowerer {
        scene: MapScene::new(id)?,
        config,
        tile_count: tileset.grid.tile_count,
        seen_level_iids: BTreeSet::new(),
        seen_layer_iids: BTreeSet::new(),
        seen_entity_iids: BTreeSet::new(),
    };
    for level in &project.levels {
        lowerer.lower_level(level)?;
    }
    lowerer.scene.finish(config.mode)
}

struct TiledLowerer<'a> {
    scene: MapScene,
    config: &'a MapImportSemanticConfig,
    first_gid: u32,
    tile_count: u32,
    tile_size: Vec2,
    next_tile_layer: usize,
    seen_layer_ids: BTreeSet<u32>,
    seen_object_ids: BTreeSet<u32>,
}

impl TiledLowerer<'_> {
    fn visit_layers(
        &mut self,
        layers: &[TiledLayer],
        parent_offset: [f64; 2],
        parent_visible: bool,
    ) -> Result<(), ImportError> {
        for layer in layers {
            let layer_id =
                require_tiled_layer_id(layer.id(), layer.name(), &mut self.seen_layer_ids)?;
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
                    tiles,
                    ..
                } => {
                    let layer_order = self.next_tile_layer;
                    self.next_tile_layer += 1;
                    if !visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
                        self.scene.report.skipped_hidden_layers += 1;
                        continue;
                    }
                    let mut grid = Layer::new(*width, *height, layer_order, self.tile_size)?;
                    if tiles.len() != grid.tiles.len() {
                        return Err(ImportError::adapter(Import2dError::Invalid(
                            "tile layer length or GID",
                        )));
                    }
                    for (i, tile) in tiles.iter().enumerate() {
                        if tile.gid != 0 {
                            let Some(local) = tile.gid.checked_sub(self.first_gid) else {
                                return Err(ImportError::adapter(Import2dError::Invalid(
                                    "tile layer length or GID",
                                )));
                            };
                            if local >= self.tile_count {
                                return Err(ImportError::adapter(Import2dError::Invalid(
                                    "tile layer length or GID",
                                )));
                            }
                            grid.tiles[i] = (
                                (local + 1) as u16,
                                Flips {
                                    horizontal: tile.flip_h,
                                    vertical: tile.flip_v,
                                    diagonal: tile.flip_d,
                                },
                            );
                        }
                    }
                    let world_offset = y_up_offset(offset[0], offset[1]);
                    let base_key = format!("tilemap/tiled/layer/{layer_id}");
                    self.scene
                        .push_tile_layer(name, &base_key, grid, world_offset, visible)?;
                }
                TiledLayer::ObjectGroup { name, objects, .. } => {
                    if !visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
                        for obj in objects {
                            validate_tiled_object_id(obj.id, name, &mut self.seen_object_ids)?;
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

    fn lower_object(
        &mut self,
        layer_name: &str,
        layer_id: &str,
        obj: &TiledObject,
        layer_offset: [f64; 2],
        layer_visible: bool,
    ) -> Result<(), ImportError> {
        validate_tiled_object_id(obj.id, layer_name, &mut self.seen_object_ids)?;
        let effective_visible = layer_visible && obj.visible;
        if !effective_visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
            self.scene.report.skipped_hidden_items += 1;
            return Ok(());
        }
        let item_type = obj.effective_type();
        let item_name = tiled_object_name(layer_name, obj);
        let item_id = obj.id.to_string();
        if self.config.mode == SemanticImportMode::VisualOnly {
            self.scene.report.unmapped.push(UnmappedSemanticItem {
                kind: UnmappedSemanticKind::TiledObject,
                layer_name: layer_name.to_owned(),
                layer_id: layer_id.to_owned(),
                item_id: Some(item_id),
                item_name,
                item_type: item_type.to_owned(),
                reason: UnmappedSemanticReason::VisualOnlyMode,
            });
            return Ok(());
        }
        let Some(rule) = self.config.match_rule(layer_name, item_type) else {
            self.scene.report.unmapped.push(UnmappedSemanticItem {
                kind: UnmappedSemanticKind::TiledObject,
                layer_name: layer_name.to_owned(),
                layer_id: layer_id.to_owned(),
                item_id: Some(item_id),
                item_name,
                item_type: item_type.to_owned(),
                reason: UnmappedSemanticReason::NoMatchingRule,
            });
            return Ok(());
        };
        if rule.role == SemanticRole::Ignore {
            self.scene.report.ignored_items += 1;
            return Ok(());
        }
        let collider = match rule.role {
            SemanticRole::Spawn => None,
            SemanticRole::Trigger | SemanticRole::Blocker => {
                let Some(collider) = tiled_object_collider(obj) else {
                    self.scene.report.unmapped.push(UnmappedSemanticItem {
                        kind: UnmappedSemanticKind::TiledObject,
                        layer_name: layer_name.to_owned(),
                        layer_id: layer_id.to_owned(),
                        item_id: Some(item_id),
                        item_name,
                        item_type: item_type.to_owned(),
                        reason: UnmappedSemanticReason::MissingColliderGeometry,
                    });
                    return Ok(());
                };
                Some(collider)
            }
            SemanticRole::Ignore => unreachable!("handled above"),
        };
        let transform = tiled_object_transform(obj, layer_offset);
        let tags = build_semantic_tags(rule.role, &rule.tags, &[]);
        let key = format!("tilemap/tiled/object/{}", obj.id);
        self.scene.push_semantic_entity(
            &key,
            &item_name,
            transform,
            collider,
            tags,
            effective_visible,
        )?;
        match rule.role {
            SemanticRole::Spawn => self.scene.report.spawns += 1,
            SemanticRole::Trigger => self.scene.report.triggers += 1,
            SemanticRole::Blocker => self.scene.report.blockers += 1,
            SemanticRole::Ignore => unreachable!("handled above"),
        }
        Ok(())
    }
}

struct LdtkLowerer<'a> {
    scene: MapScene,
    config: &'a MapImportSemanticConfig,
    tile_count: u32,
    seen_level_iids: BTreeSet<String>,
    seen_layer_iids: BTreeSet<String>,
    seen_entity_iids: BTreeSet<String>,
}

impl LdtkLowerer<'_> {
    fn lower_level(&mut self, level: &LdtkLevel) -> Result<(), ImportError> {
        if let Some(iid) = level.iid.as_deref() {
            if iid.trim().is_empty() {
                return Err(ImportError::adapter(Import2dError::InvalidLayerId {
                    format: "LDtk",
                    layer: level.identifier.clone(),
                    reason: "level iid must be non-empty",
                }));
            }
            if !self.seen_level_iids.insert(iid.to_owned()) {
                return Err(ImportError::adapter(Import2dError::DuplicateLayerId {
                    format: "LDtk",
                    id: iid.to_owned(),
                    layer: level.identifier.clone(),
                }));
            }
        }
        // LDtk lists the frontmost layer first. Nara draws lower layers first.
        let mut next_tile_layer = 0usize;
        for layer in level.layers.iter().rev() {
            let full_name = format!("{}/{}", level.identifier, layer.identifier);
            let layer_iid = require_ldtk_layer_iid(
                layer.iid.as_deref(),
                &full_name,
                &mut self.seen_layer_iids,
            )?;
            let [px_ox, px_oy] = layer.total_px_offset();
            let offset = y_up_offset(
                (i64::from(level.world_x) + i64::from(px_ox)) as f64,
                (i64::from(level.world_y) + i64::from(px_oy)) as f64,
            );
            let has_visual_tiles = layer.kind == LdtkLayerKind::Tiles
                || layer.kind == LdtkLayerKind::AutoLayer
                || (layer.kind == LdtkLayerKind::IntGrid
                    && (!layer.auto_layer_tiles.is_empty() || !layer.grid_tiles.is_empty()));
            if !layer.visible && self.config.hidden_layers == HiddenLayerPolicy::Skip {
                if has_visual_tiles {
                    next_tile_layer += 1;
                }
                for entity in &layer.entities {
                    validate_optional_ldtk_entity_iid(
                        entity.iid.as_deref(),
                        &full_name,
                        &mut self.seen_entity_iids,
                    )?;
                }
                self.scene.report.skipped_hidden_layers += 1;
                continue;
            }
            if has_visual_tiles {
                let layer_order = next_tile_layer;
                next_tile_layer += 1;
                self.lower_tile_layer(level, layer, &full_name, layer_iid, layer_order, offset)?;
            }
            if !layer.int_grid.is_empty() {
                self.lower_intgrid(level, layer, &full_name, layer_iid, offset)?;
            }
            if layer.kind == LdtkLayerKind::Entities || !layer.entities.is_empty() {
                for entity in &layer.entities {
                    self.lower_entity(level, layer, &full_name, layer_iid, entity, offset)?;
                }
            }
        }
        Ok(())
    }

    fn lower_tile_layer(
        &mut self,
        level: &LdtkLevel,
        layer: &LdtkLayer,
        full_name: &str,
        layer_iid: &str,
        layer_order: usize,
        offset: Vec2,
    ) -> Result<(), ImportError> {
        let side = layer.grid_size;
        super::dimensions(side, side).map_err(ImportError::adapter)?;
        let width = layer.columns.unwrap_or_else(|| level.px_wid.div_ceil(side));
        let height = layer.rows.unwrap_or_else(|| level.px_hei.div_ceil(side));
        let mut grid = Layer::new(width, height, layer_order, Vec2::splat(side as f32))?;
        for tile in layer.auto_layer_tiles.iter().chain(&layer.grid_tiles) {
            if tile.tile_id >= self.tile_count {
                return Err(ImportError::adapter(Import2dError::Invalid(
                    "missing tileset or invalid LDtk tile index",
                )));
            }
            let [x, y] = tile.px;
            if x < 0
                || y < 0
                || !(x as u32).is_multiple_of(side)
                || !(y as u32).is_multiple_of(side)
                || x as u32 / side >= width
                || y as u32 / side >= height
            {
                return Err(ImportError::adapter(format!(
                    "LDtk layer '{full_name}' has an off-grid tile at ({x}, {y})"
                )));
            }
            let cell = &mut grid.tiles[((y as u32 / side) * width + x as u32 / side) as usize];
            if cell.0 != 0 {
                return Err(ImportError::adapter(format!(
                    "LDtk layer '{full_name}' contains stacked tiles at ({x}, {y})"
                )));
            }
            *cell = (
                (tile.tile_id + 1) as u16,
                Flips {
                    horizontal: tile.flip_h,
                    vertical: tile.flip_v,
                    diagonal: false,
                },
            );
        }
        let base_key = format!("tilemap/ldtk/layer/{layer_iid}");
        self.scene
            .push_tile_layer(full_name, &base_key, grid, offset, layer.visible)
    }

    fn lower_intgrid(
        &mut self,
        level: &LdtkLevel,
        layer: &LdtkLayer,
        full_name: &str,
        layer_iid: &str,
        offset: Vec2,
    ) -> Result<(), ImportError> {
        let side = layer.grid_size;
        super::dimensions(side, side).map_err(ImportError::adapter)?;
        let width = layer.columns.unwrap_or_else(|| level.px_wid.div_ceil(side));
        let height = layer.rows.unwrap_or_else(|| level.px_hei.div_ceil(side));
        let count = cells(width, height).map_err(ImportError::adapter)?;
        if layer.int_grid.len() != count {
            return Err(ImportError::adapter(Import2dError::Invalid(
                "LDtk IntGrid length",
            )));
        }
        let distinct_values: BTreeSet<i32> =
            layer.int_grid.iter().copied().filter(|&v| v != 0).collect();
        if distinct_values.is_empty() {
            return Ok(());
        }
        if self.config.mode == SemanticImportMode::VisualOnly {
            for value in distinct_values {
                self.scene.report.unmapped.push(UnmappedSemanticItem {
                    kind: UnmappedSemanticKind::LdtkIntGridValue,
                    layer_name: full_name.to_owned(),
                    layer_id: layer_iid.to_owned(),
                    item_id: None,
                    item_name: format!("intgrid:{value}"),
                    item_type: value.to_string(),
                    reason: UnmappedSemanticReason::VisualOnlyMode,
                });
            }
            return Ok(());
        }
        for &value in &distinct_values {
            if self.config.intgrid_solid_values.contains(&value) {
                continue;
            }
            if self.config.intgrid_ignored_values.contains(&value) {
                self.scene.report.ignored_items += 1;
            } else {
                self.scene.report.unmapped.push(UnmappedSemanticItem {
                    kind: UnmappedSemanticKind::LdtkIntGridValue,
                    layer_name: full_name.to_owned(),
                    layer_id: layer_iid.to_owned(),
                    item_id: None,
                    item_name: format!("intgrid:{value}"),
                    item_type: value.to_string(),
                    reason: UnmappedSemanticReason::NoMatchingRule,
                });
            }
        }
        if self.config.intgrid_solid_values.is_empty() {
            return Ok(());
        }
        let tile_side = side as f32;
        for row_y in 0..height {
            let mut col = 0u32;
            while col < width {
                let value = layer.int_grid[(row_y * width + col) as usize];
                if value == 0 || !self.config.intgrid_solid_values.contains(&value) {
                    col += 1;
                    continue;
                }
                let col_start = col;
                while col + 1 < width {
                    let next = layer.int_grid[(row_y * width + col + 1) as usize];
                    if next != 0 && self.config.intgrid_solid_values.contains(&next) {
                        col += 1;
                    } else {
                        break;
                    }
                }
                let col_end = col;
                col += 1;
                let span = (col_end - col_start + 1) as f32;
                let center_x = offset.x + ((col_start + col_end + 1) as f32 * 0.5) * tile_side;
                let center_y = offset.y - (row_y as f32 + 0.5) * tile_side;
                let transform = Transform2d::from_xy(
                    center_x,
                    if center_y == 0.0 { 0.0 } else { center_y },
                );
                let collider = ColliderSource {
                    half_extents: Vec2::new(span * tile_side * 0.5, tile_side * 0.5),
                    radius: None,
                };
                let key = format!(
                    "tilemap/ldtk/intgrid/{layer_iid}/r{row_y}_c{col_start}_{col_end}"
                );
                let name = format!("{full_name}/intgrid_r{row_y}_c{col_start}_{col_end}");
                let tags = Tags::from(["blocker", "solid", "intgrid"].as_slice());
                self.scene.push_semantic_entity(
                    &key,
                    &name,
                    transform,
                    Some(collider),
                    tags,
                    layer.visible,
                )?;
                self.scene.report.blockers += 1;
                self.scene.report.intgrid_blockers += 1;
            }
        }
        Ok(())
    }

    fn lower_entity(
        &mut self,
        level: &LdtkLevel,
        layer: &LdtkLayer,
        full_name: &str,
        layer_iid: &str,
        entity: &LdtkEntity,
        offset: Vec2,
    ) -> Result<(), ImportError> {
        validate_optional_ldtk_entity_iid(
            entity.iid.as_deref(),
            full_name,
            &mut self.seen_entity_iids,
        )?;
        let item_name = format!("{}/{}", level.identifier, entity.identifier);
        if self.config.mode == SemanticImportMode::VisualOnly {
            self.scene.report.unmapped.push(UnmappedSemanticItem {
                kind: UnmappedSemanticKind::LdtkEntity,
                layer_name: full_name.to_owned(),
                layer_id: layer_iid.to_owned(),
                item_id: entity.iid.clone(),
                item_name,
                item_type: entity.identifier.clone(),
                reason: UnmappedSemanticReason::VisualOnlyMode,
            });
            return Ok(());
        }
        let rule = self
            .config
            .match_rule(full_name, &entity.identifier)
            .or_else(|| self.config.match_rule(&layer.identifier, &entity.identifier));
        let Some(rule) = rule else {
            self.scene.report.unmapped.push(UnmappedSemanticItem {
                kind: UnmappedSemanticKind::LdtkEntity,
                layer_name: full_name.to_owned(),
                layer_id: layer_iid.to_owned(),
                item_id: entity.iid.clone(),
                item_name,
                item_type: entity.identifier.clone(),
                reason: UnmappedSemanticReason::NoMatchingRule,
            });
            return Ok(());
        };
        if rule.role == SemanticRole::Ignore {
            self.scene.report.ignored_items += 1;
            return Ok(());
        }
        let Some(entity_iid) = entity.iid.as_deref() else {
            return Err(ImportError::adapter(Import2dError::MissingObjectId {
                format: "LDtk",
                layer: full_name.to_owned(),
                item: item_name,
            }));
        };
        let collider = match rule.role {
            SemanticRole::Spawn => None,
            SemanticRole::Trigger | SemanticRole::Blocker => {
                if entity.width == 0 || entity.height == 0 {
                    self.scene.report.unmapped.push(UnmappedSemanticItem {
                        kind: UnmappedSemanticKind::LdtkEntity,
                        layer_name: full_name.to_owned(),
                        layer_id: layer_iid.to_owned(),
                        item_id: Some(entity_iid.to_owned()),
                        item_name,
                        item_type: entity.identifier.clone(),
                        reason: UnmappedSemanticReason::MissingColliderGeometry,
                    });
                    return Ok(());
                }
                Some(ColliderSource {
                    half_extents: Vec2::new(
                        entity.width as f32 * 0.5,
                        entity.height as f32 * 0.5,
                    ),
                    radius: None,
                })
            }
            SemanticRole::Ignore => unreachable!("handled above"),
        };
        let transform = ldtk_entity_transform(entity, offset);
        let tags = build_semantic_tags(rule.role, &rule.tags, &entity.tags);
        let key = format!("tilemap/ldtk/entity/{entity_iid}");
        self.scene.push_semantic_entity(
            &key,
            &item_name,
            transform,
            collider,
            tags,
            layer.visible,
        )?;
        match rule.role {
            SemanticRole::Spawn => self.scene.report.spawns += 1,
            SemanticRole::Trigger => self.scene.report.triggers += 1,
            SemanticRole::Blocker => self.scene.report.blockers += 1,
            SemanticRole::Ignore => unreachable!("handled above"),
        }
        Ok(())
    }
}

fn require_tiled_layer_id(
    id: Option<u32>,
    layer_name: &str,
    seen: &mut BTreeSet<u32>,
) -> Result<u32, ImportError> {
    let Some(layer_id) = id else {
        return Err(ImportError::adapter(Import2dError::MissingLayerId {
            format: "Tiled",
            layer: layer_name.to_owned(),
        }));
    };
    if layer_id == 0 {
        return Err(ImportError::adapter(Import2dError::InvalidLayerId {
            format: "Tiled",
            layer: layer_name.to_owned(),
            reason: "layer id must be non-zero",
        }));
    }
    if !seen.insert(layer_id) {
        return Err(ImportError::adapter(Import2dError::DuplicateLayerId {
            format: "Tiled",
            id: layer_id.to_string(),
            layer: layer_name.to_owned(),
        }));
    }
    Ok(layer_id)
}

fn validate_tiled_object_id(
    id: u32,
    layer_name: &str,
    seen: &mut BTreeSet<u32>,
) -> Result<(), ImportError> {
    if id == 0 {
        return Err(ImportError::adapter(Import2dError::InvalidObjectId {
            format: "Tiled",
            layer: layer_name.to_owned(),
            reason: "object id must be non-zero",
        }));
    }
    if !seen.insert(id) {
        return Err(ImportError::adapter(Import2dError::DuplicateObjectId {
            format: "Tiled",
            id: id.to_string(),
            layer: layer_name.to_owned(),
        }));
    }
    Ok(())
}

fn require_ldtk_layer_iid<'a>(
    iid: Option<&'a str>,
    layer_name: &str,
    seen: &mut BTreeSet<String>,
) -> Result<&'a str, ImportError> {
    let Some(iid) = iid else {
        return Err(ImportError::adapter(Import2dError::MissingLayerId {
            format: "LDtk",
            layer: layer_name.to_owned(),
        }));
    };
    if iid.trim().is_empty() {
        return Err(ImportError::adapter(Import2dError::InvalidLayerId {
            format: "LDtk",
            layer: layer_name.to_owned(),
            reason: "layer iid must be non-empty",
        }));
    }
    if !seen.insert(iid.to_owned()) {
        return Err(ImportError::adapter(Import2dError::DuplicateLayerId {
            format: "LDtk",
            id: iid.to_owned(),
            layer: layer_name.to_owned(),
        }));
    }
    Ok(iid)
}

fn validate_optional_ldtk_entity_iid(
    iid: Option<&str>,
    layer_name: &str,
    seen: &mut BTreeSet<String>,
) -> Result<(), ImportError> {
    let Some(iid) = iid else {
        return Ok(());
    };
    if iid.trim().is_empty() {
        return Err(ImportError::adapter(Import2dError::InvalidObjectId {
            format: "LDtk",
            layer: layer_name.to_owned(),
            reason: "entity iid must be non-empty",
        }));
    }
    if !seen.insert(iid.to_owned()) {
        return Err(ImportError::adapter(Import2dError::DuplicateObjectId {
            format: "LDtk",
            id: iid.to_owned(),
            layer: layer_name.to_owned(),
        }));
    }
    Ok(())
}

fn y_up_offset(x: f64, y: f64) -> Vec2 {
    let wx = x as f32;
    let wy = -(y as f32);
    Vec2::new(
        if wx == 0.0 { 0.0 } else { wx },
        if wy == 0.0 { 0.0 } else { wy },
    )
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

fn tiled_object_transform(obj: &TiledObject, layer_offset: [f64; 2]) -> Transform2d {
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
            Vec2::new(half_w, half_h)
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
    Transform2d::from_translation(Vec2::new(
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
    ))
    .with_rotation(rotation)
}

fn ldtk_entity_transform(entity: &LdtkEntity, layer_offset: Vec2) -> Transform2d {
    let [px_x, px_y] = entity.px;
    let [pivot_x, pivot_y] = entity.pivot.unwrap_or([0.5, 0.5]);
    let w = entity.width as f32;
    let h = entity.height as f32;
    let local_x = px_x as f32 + (0.5 - pivot_x) * w;
    let local_y = px_y as f32 + (0.5 - pivot_y) * h;
    let world_x = layer_offset.x + local_x;
    let world_y = layer_offset.y - local_y;
    Transform2d::from_xy(
        if world_x == 0.0 { 0.0 } else { world_x },
        if world_y == 0.0 { 0.0 } else { world_y },
    )
}

fn build_semantic_tags(role: SemanticRole, rule_tags: &[String], source_tags: &[String]) -> Tags {
    let mut tags = match role {
        SemanticRole::Spawn => Tags::single("spawn"),
        SemanticRole::Trigger => Tags::from(["trigger", "sensor"].as_slice()),
        SemanticRole::Blocker => Tags::from(["blocker", "solid"].as_slice()),
        SemanticRole::Ignore => Tags::new(),
    };
    for tag in rule_tags.iter().chain(source_tags) {
        if !tag.is_empty() {
            tags.insert(tag.clone());
        }
    }
    tags
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Flips {
    horizontal: bool,
    vertical: bool,
    diagonal: bool,
}

impl Flips {
    const fn orient_tag(self) -> Option<&'static str> {
        match (self.horizontal, self.vertical, self.diagonal) {
            (false, false, false) => None,
            (true, false, false) => Some("h"),
            (false, true, false) => Some("v"),
            (true, true, false) => Some("hv"),
            (false, false, true) => Some("d"),
            (true, false, true) => Some("hd"),
            (false, true, true) => Some("vd"),
            (true, true, true) => Some("hvd"),
        }
    }
}

struct Layer {
    width: u32,
    height: u32,
    index: i32,
    tile_size: Vec2,
    tiles: Vec<(u16, Flips)>,
}

impl Layer {
    fn new(width: u32, height: u32, index: usize, tile_size: Vec2) -> Result<Self, ImportError> {
        let count = cells(width, height).map_err(ImportError::adapter)?;
        Ok(Self {
            width,
            height,
            index: index as i32,
            tile_size,
            tiles: vec![(0, Flips::default()); count],
        })
    }

    // TilemapSource stores indices only. Group cells with the same orientation
    // and apply one transform per group, reversing the permutation of positions.
    fn oriented(&self, id: AssetId, flips: Flips, offset: Vec2) -> (TilemapSource, Transform2d) {
        let size = self.tile_size * Vec2::new(self.width as f32, self.height as f32);
        let mut transform = Transform2d::from_translation(offset);
        if flips.horizontal {
            transform.scale.x = -1.0;
            transform.translation.x += size.x;
        }
        if flips.vertical {
            transform.scale.y = -1.0;
            transform.translation.y -= size.y;
        }
        // Tiled swaps screen axes before horizontal and vertical reflections.
        let (width, height, tile_size) = if flips.diagonal {
            transform.rotation = std::f32::consts::FRAC_PI_2;
            transform.scale = Vec2::new(-transform.scale.y, transform.scale.x);
            (
                self.height,
                self.width,
                Vec2::new(self.tile_size.y, self.tile_size.x),
            )
        } else {
            (self.width, self.height, self.tile_size)
        };
        let mut cells = vec![0; self.tiles.len()];
        for (i, &(tile, orientation)) in self.tiles.iter().enumerate() {
            if tile == 0 || orientation != flips {
                continue;
            }
            let mut x = i as u32 % self.width;
            let mut y = i as u32 / self.width;
            if flips.horizontal {
                x = self.width - 1 - x;
            }
            if flips.vertical {
                y = self.height - 1 - y;
            }
            if flips.diagonal {
                std::mem::swap(&mut x, &mut y);
            }
            // Exported rows count down from the top left. Scene rows grow in +Y.
            cells[((height - 1 - y) * width + x) as usize] = tile;
        }
        (
            TilemapSource {
                tileset: id,
                tile_size,
                width,
                height,
                origin_x: 0,
                origin_y: -(height as i32),
                layer: self.index,
                cells: cells.into(),
            },
            transform,
        )
    }
}

struct MapScene {
    id: AssetId,
    document: SceneDocument,
    remaining: usize,
    seen_uuids: BTreeSet<EntityUuid>,
    report: MapImportSemanticReport,
}

impl MapScene {
    fn new(id: AssetId) -> Result<Self, ImportError> {
        let document = DocumentId::try_from_uuid(id.as_uuid()).map_err(ImportError::adapter)?;
        Ok(Self {
            id,
            document: SceneDocument::new(document),
            remaining: MAX_ELEMENTS,
            seen_uuids: BTreeSet::new(),
            report: MapImportSemanticReport::default(),
        })
    }

    fn derive_uuid(&mut self, key: &str) -> Result<EntityUuid, ImportError> {
        let uuid = AssetProductRef::named(self.id, key)
            .and_then(|r| r.product().as_subproduct())
            .ok_or(ImportError::EmptyProductName)?;
        let entity_id = EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)?;
        if !self.seen_uuids.insert(entity_id) {
            return Err(ImportError::adapter(format!(
                "derived duplicate tilemap entity UUID {entity_id} for key '{key}'"
            )));
        }
        Ok(entity_id)
    }

    fn push_tile_layer(
        &mut self,
        name: &str,
        base_key: &str,
        layer: Layer,
        offset: Vec2,
        visible: bool,
    ) -> Result<(), ImportError> {
        let mut orientations: BTreeSet<_> = layer
            .tiles
            .iter()
            .filter_map(|&(tile, flips)| (tile != 0).then_some(flips))
            .collect();
        if orientations.is_empty() {
            orientations.insert(Flips::default());
        }
        // Bound sparse LDtk layers and transformed grids in aggregate.
        self.remaining = self
            .remaining
            .checked_sub(layer.tiles.len() * orientations.len())
            .ok_or_else(|| ImportError::adapter("tilemap exceeds expanded cell budget"))?;
        self.report.visual_layers += 1;
        if !visible {
            self.report.hidden_visual_layers += 1;
        }
        for flips in orientations {
            let (grid, transform) = layer.oriented(self.id, flips, offset);
            let key = match flips.orient_tag() {
                None => base_key.to_owned(),
                Some(tag) => format!("{base_key}/orient/{tag}"),
            };
            let entity_id = self.derive_uuid(&key)?;
            let mut row = SceneEntity::new(entity_id, name);
            row.set(&transform).map_err(ImportError::adapter)?;
            row.set(&grid).map_err(ImportError::adapter)?;
            if !visible {
                row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
            }
            self.document.entities.push(row);
        }
        Ok(())
    }

    fn push_semantic_entity(
        &mut self,
        key: &str,
        name: &str,
        transform: Transform2d,
        collider: Option<ColliderSource>,
        tags: Tags,
        visible: bool,
    ) -> Result<(), ImportError> {
        let entity_id = self.derive_uuid(key)?;
        let mut row = SceneEntity::new(entity_id, name);
        row.set(&transform).map_err(ImportError::adapter)?;
        if let Some(collider) = collider {
            row.set(&collider).map_err(ImportError::adapter)?;
        }
        if !tags.is_empty() {
            row.set(&tags).map_err(ImportError::adapter)?;
        }
        if !visible {
            row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
        }
        self.document.entities.push(row);
        Ok(())
    }

    fn finish(self, mode: SemanticImportMode) -> Result<LoweredMapScene, ImportError> {
        if mode == SemanticImportMode::Strict && self.report.has_unmapped() {
            return Err(ImportError::adapter(Import2dError::UnmappedSemantics {
                report: Box::new(self.report),
            }));
        }
        let scene = cook_flattened_scene(&self.document, &ComponentSchemaCatalog::default())
            .map_err(ImportError::adapter)?;
        Ok(LoweredMapScene {
            scene,
            report: self.report,
        })
    }
}
