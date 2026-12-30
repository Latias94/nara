//! Lower Tiled and LDtk maps to a runtime scene with stable source-derived entity UUIDs,
//! Y-up layer offsets, visibility handling, and configurable semantic lowering.
//! Each plane selects one exact tileset product. No scene RON or JSON is shipped.

use nara_asset::tilemap::{TileGridProjection2d, TileSetAsset, TileStaggerIndex};
use nara_scene::components::{Spline2d, TilemapTerrainIntent};
use std::collections::{BTreeMap, BTreeSet};

use nara_asset::{AssetId, AssetProductRef, ImportError};
use nara_core::{DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentCodecError, ComponentSchema, ComponentSchemaCatalog, Schema};
use nara_scene::{
    Name, Tags, Visibility,
    authoring::{ColliderSource, SceneDocument, SceneEntity, TilemapSource},
    components::{TileOrientations, Transform},
    cook::{CookedSceneOutput, cook_flattened_scene},
};

// The column set is shared by both lowerers. The scene encoder supplies Name.
pub(super) fn scene_column_schemas() -> Result<[ComponentSchema; 9], ComponentCodecError> {
    Ok([
        Name::type_schema()?,
        Spline2d::type_schema()?,
        TilemapTerrainIntent::type_schema()?,
        Transform::type_schema()?,
        TilemapSource::type_schema()?,
        TileOrientations::type_schema()?,
        ColliderSource::type_schema()?,
        Tags::type_schema()?,
        Visibility::type_schema()?,
    ])
}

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
    let mut sets = Vec::new();
    let mut remaining = MAX_ELEMENTS;
    for (i, def) in project.tilesets.iter().enumerate() {
        remaining = remaining
            .checked_sub(def.grid.tile_count as usize)
            .ok_or_else(|| ImportError::adapter("map exceeds tile definition budget"))?;
        // Image identity is irrelevant to pure terrain evaluation.
        let set = def.to_tileset_asset(id).map_err(ImportError::adapter)?;
        sets.push((super::tileset_key(id, i, Some(def.uid)).0, set));
    }
    attach_rules(project, &mut sets)?;
    lower_ldtk_with_sets(id, project, config, &sets)
}

pub(super) fn lower_ldtk_with_sets(
    id: AssetId,
    project: &ImportedLdtkProject,
    config: &MapImportSemanticConfig,
    sets: &[(AssetProductRef, TileSetAsset)],
) -> Result<LoweredMapScene, ImportError> {
    if sets.is_empty() {
        return Err(ImportError::adapter("missing LDtk tileset"));
    }
    let mut lowerer = LdtkLowerer {
        scene: MapScene::new(id)?,
        config,
        project,
        sets,
        seen_level_iids: BTreeSet::new(),
        seen_layer_iids: BTreeSet::new(),
        seen_entity_iids: BTreeSet::new(),
    };
    for level in &project.levels {
        lowerer.lower_level(level)?;
    }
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
                    let mut lower =
                        |key: &str,
                         origin: [i32; 2],
                         width: u32,
                         height: u32,
                         tiles: &[super::TiledTile]| {
                            let count = cells(width, height).map_err(ImportError::adapter)?;
                            if tiles.len() != count {
                                return Err(ImportError::adapter("tile layer length or GID"));
                            }
                            let mut planes = BTreeMap::new();
                            for (i, tile) in tiles.iter().enumerate().filter(|(_, t)| t.gid != 0) {
                                let (set, local) =
                                    self.map.tileset_for_gid(tile.gid).ok_or_else(|| {
                                        ImportError::adapter("tile layer length or GID")
                                    })?;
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
                                let (product, name_suffix) =
                                    super::tileset_key(self.scene.id, index, None);
                                let mut grid = Layer::new(
                                    width,
                                    height,
                                    layer_order,
                                    self.tile_size,
                                    product,
                                )?;
                                grid.origin = origin;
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
                                let key = name_suffix.map_or_else(
                                    || key.to_owned(),
                                    |suffix| format!("{key}/{suffix}"),
                                );
                                self.scene.push_tile_layer(
                                    name,
                                    &key,
                                    grid,
                                    world_offset,
                                    visible,
                                    None,
                                )?;
                            }
                            Ok(())
                        };
                    if chunks.is_empty() {
                        if !self.map.infinite || !tiles.is_empty() {
                            lower(&base, [0, -(*height as i32)], *width, *height, tiles)?;
                        }
                    } else {
                        for chunk in chunks {
                            let y = i32::try_from(-i64::from(chunk.y) - i64::from(chunk.height))
                                .map_err(ImportError::adapter)?;
                            let key = format!("{base}/chunk/{}/{}", chunk.x, chunk.y);
                            lower(&key, [chunk.x, y], chunk.width, chunk.height, &chunk.tiles)?;
                        }
                    }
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
            let mut row = SceneEntity::new(self.scene.derive_uuid(&key)?, item_name);
            let pos = y_up_offset(layer_offset[0] + obj.x, layer_offset[1] + obj.y);
            row.set(
                &Transform::from_xy(pos.x, pos.y)
                    .with_rotation_z(-(obj.rotation as f32).to_radians()),
            )
            .map_err(ImportError::adapter)?;
            row.set(&spline).map_err(ImportError::adapter)?;
            if let Some(rule) = rule {
                row.set(&build_semantic_tags(rule.role, &rule.tags, &[]))
                    .map_err(ImportError::adapter)?;
            }
            if !effective_visible {
                row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
            }
            self.scene.document.entities.push(row);
            return Ok(());
        }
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
        let alignment = obj
            .tile
            .as_ref()
            .and_then(|tile| self.map.tileset_for_gid(tile.gid))
            .map_or([0.0, 1.0], |(set, _)| set.object_alignment);
        let transform = tiled_object_transform(obj, layer_offset, alignment);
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
    project: &'a ImportedLdtkProject,
    sets: &'a [(AssetProductRef, TileSetAsset)],
    seen_level_iids: BTreeSet<String>,
    seen_layer_iids: BTreeSet<String>,
    seen_entity_iids: BTreeSet<String>,
}

impl<'a> LdtkLowerer<'a> {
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
            let def = self
                .project
                .layer_defs
                .iter()
                .find(|def| Some(def.uid) == layer.layer_def_uid);
            let has_rules = def.is_some_and(|def| {
                def.auto_rule_groups
                    .iter()
                    .any(|group| group.active && group.rules.iter().any(|r| r.active))
            });
            let has_visual_tiles = has_rules
                || layer.kind == LdtkLayerKind::Tiles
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
                let mut planes = layer.split_stacked_tiles().map_err(ImportError::adapter)?;
                if planes.is_empty() {
                    planes.push(Vec::new());
                }
                for (depth, tiles) in planes.into_iter().enumerate() {
                    let key = if depth == 0 {
                        format!("tilemap/ldtk/layer/{layer_iid}")
                    } else {
                        format!("tilemap/ldtk/layer/{layer_iid}/stack/{depth}")
                    };
                    let (mut grid, set) =
                        self.tile_layer(level, layer, &full_name, next_tile_layer, tiles)?;
                    if depth == 0 && has_rules {
                        let source = match def.and_then(|d| d.auto_source_layer_def_uid) {
                            Some(uid) => level
                                .layers
                                .iter()
                                .find(|l| l.layer_def_uid == Some(uid))
                                .ok_or_else(|| {
                                    ImportError::adapter("missing LDtk IntGrid source")
                                })?,
                            None => layer,
                        };
                        if source.grid_size != layer.grid_size
                            || source.int_grid.len() != grid.tiles.len()
                            || source.columns.is_some_and(|w| w != grid.width)
                        {
                            return Err(ImportError::adapter("incompatible LDtk IntGrid source"));
                        }
                        let mut intent = Vec::with_capacity(grid.tiles.len());
                        for row in source.int_grid.chunks_exact(grid.width as usize).rev() {
                            for &value in row {
                                intent.push(u16::try_from(value).map_err(ImportError::adapter)?);
                            }
                        }
                        grid.intent = Some(TilemapTerrainIntent {
                            seed: 0,
                            cells: intent.into(),
                        });
                    }
                    self.scene.push_tile_layer(
                        &full_name,
                        &key,
                        grid,
                        offset,
                        layer.visible,
                        Some(set),
                    )?;
                    next_tile_layer += 1;
                }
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

    fn tile_layer(
        &self,
        level: &LdtkLevel,
        layer: &LdtkLayer,
        full_name: &str,
        layer_order: usize,
        tiles: Vec<&super::LdtkTile>,
    ) -> Result<(Layer, &'a TileSetAsset), ImportError> {
        let side = layer.grid_size;
        super::dimensions(side, side).map_err(ImportError::adapter)?;
        let width = layer.columns.unwrap_or_else(|| level.px_wid.div_ceil(side));
        let height = layer.rows.unwrap_or_else(|| level.px_hei.div_ceil(side));
        let uid = layer.tileset_uid.or_else(|| {
            self.project
                .layer_defs
                .iter()
                .find(|def| Some(def.uid) == layer.layer_def_uid)?
                .tileset_def_uid
        });
        let set_index = match uid {
            Some(uid) => self
                .project
                .tilesets
                .iter()
                .position(|s| s.uid == uid)
                .ok_or_else(|| ImportError::adapter("unknown LDtk tileset"))?,
            None if self.sets.len() == 1 => 0,
            None => return Err(ImportError::adapter("ambiguous LDtk tileset")),
        };
        let (product, set) = &self.sets[set_index];
        let mut grid = Layer::new(
            width,
            height,
            layer_order,
            Vec2::splat(side as f32),
            *product,
        )?;
        for tile in tiles {
            if tile.tile_id as usize >= set.tiles.len() {
                return Err(ImportError::adapter("invalid LDtk tile index"));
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
        Ok((grid, set))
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
                let transform =
                    Transform::from_xy(center_x, if center_y == 0.0 { 0.0 } else { center_y });
                let collider = ColliderSource {
                    half_extents: Vec2::new(span * tile_side * 0.5, tile_side * 0.5),
                    radius: None,
                };
                let key =
                    format!("tilemap/ldtk/intgrid/{layer_iid}/r{row_y}_c{col_start}_{col_end}");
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
            .or_else(|| {
                self.config
                    .match_rule(&layer.identifier, &entity.identifier)
            });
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
                    half_extents: Vec2::new(entity.width as f32 * 0.5, entity.height as f32 * 0.5),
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

fn ldtk_entity_transform(entity: &LdtkEntity, layer_offset: Vec2) -> Transform {
    let [px_x, px_y] = entity.px;
    let [pivot_x, pivot_y] = entity.pivot.unwrap_or([0.5, 0.5]);
    let w = entity.width as f32;
    let h = entity.height as f32;
    let local_x = px_x as f32 + (0.5 - pivot_x) * w;
    let local_y = px_y as f32 + (0.5 - pivot_y) * h;
    let world_x = layer_offset.x + local_x;
    let world_y = layer_offset.y - local_y;
    Transform::from_xy(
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

struct Layer {
    projection: TileGridProjection2d,
    product: AssetProductRef,
    origin: [i32; 2],
    intent: Option<TilemapTerrainIntent>,
    width: u32,
    height: u32,
    index: i32,
    tile_size: Vec2,
    tiles: Vec<(u16, Flips)>,
}

impl Layer {
    fn new(
        width: u32,
        height: u32,
        index: usize,
        tile_size: Vec2,
        product: AssetProductRef,
    ) -> Result<Self, ImportError> {
        let count = cells(width, height).map_err(ImportError::adapter)?;
        Ok(Self {
            width,
            height,
            product,
            origin: [0, -(height as i32)],
            projection: TileGridProjection2d::Orthogonal,
            intent: None,
            index: index as i32,
            tile_size,
            tiles: vec![(0, Flips::default()); count],
        })
    }

    fn into_grid(self) -> (TilemapSource, TileOrientations) {
        let mut cells = vec![0; self.tiles.len()];
        let mut orientations = TileOrientations::default();
        let width = self.width as usize;
        for (i, (tile, flips)) in self.tiles.into_iter().enumerate() {
            let row = self.height as usize - 1 - i / width;
            let index = row * width + i % width;
            cells[index] = tile;
            // Tiled swaps screen axes before H/V. In Y-up coordinates the swap is
            // (-y, -x), i.e. mirror X then turn CCW. Move H/V before the turn.
            if flips.diagonal {
                orientations.set(index, !flips.vertical, flips.horizontal, 1);
            } else {
                orientations.set(index, flips.horizontal, flips.vertical, 0);
            }
        }
        (
            TilemapSource {
                projection: self.projection,
                tileset: self.product,
                tile_size: self.tile_size,
                width: self.width,
                height: self.height,
                origin_x: self.origin[0],
                origin_y: self.origin[1],
                layer: self.index,
                cells: cells.into(),
            },
            orientations,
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
        set: Option<&TileSetAsset>,
    ) -> Result<(), ImportError> {
        self.remaining = self
            .remaining
            .checked_sub(layer.tiles.len())
            .ok_or_else(|| ImportError::adapter("tilemap exceeds expanded cell budget"))?;
        self.report.visual_layers += 1;
        if !visible {
            self.report.hidden_visual_layers += 1;
        }
        let mut layer = layer;
        let intent = layer.intent.take();
        let (mut grid, orientations) = layer.into_grid();
        if let (Some(intent), Some(set)) = (&intent, set) {
            grid.cells = intent
                .resolve_tilemap(&grid, set)
                .map_err(ImportError::adapter)?
                .into();
        }
        let mut row = SceneEntity::new(self.derive_uuid(base_key)?, name);
        row.set(&Transform::from_xy(offset.x, offset.y))
            .map_err(ImportError::adapter)?;
        row.set(&grid).map_err(ImportError::adapter)?;
        if let Some(intent) = intent {
            row.set(&intent).map_err(ImportError::adapter)?;
        }
        if !orientations.words.0.is_empty() {
            row.set(&orientations).map_err(ImportError::adapter)?;
        }
        if !visible {
            row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
        }
        self.document.entities.push(row);
        Ok(())
    }

    fn push_semantic_entity(
        &mut self,
        key: &str,
        name: &str,
        transform: Transform,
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

/// LDtk uses positive IntGrid values, which match the persisted one-based intent encoding.
pub(super) fn attach_rules(
    project: &ImportedLdtkProject,
    sets: &mut [(AssetProductRef, TileSetAsset)],
) -> Result<(), ImportError> {
    // Index instance overrides and source grids once. An AutoLayer may read a separate,
    // invisible IntGrid which has no tileset of its own.
    let mut overrides = BTreeSet::new();
    let mut maxima = BTreeMap::new();
    for layer in project.levels.iter().flat_map(|level| &level.layers) {
        let Some(def) = layer.layer_def_uid else {
            continue;
        };
        if let Some(uid) = layer.tileset_uid {
            overrides.insert((def, uid));
        }
        if let Some(&value) = layer.int_grid.iter().max() {
            let max = maxima.entry(def).or_insert(0);
            *max = value.max(*max);
        }
    }
    let mut remaining = MAX_ELEMENTS;
    for (tileset, (_, set)) in project.tilesets.iter().zip(sets) {
        let mut count = 0;
        for def in project
            .layer_defs
            .iter()
            .filter(|def| !def.auto_rule_groups.is_empty())
        {
            let applies = def.tileset_def_uid == Some(tileset.uid)
                || overrides.contains(&(def.uid, tileset.uid))
                || (def.tileset_def_uid.is_none() && project.tilesets.len() == 1);
            if !applies {
                continue;
            }
            let rules = super::lower_ldtk_rules_to_nara(&def.auto_rule_groups)
                .map_err(ImportError::adapter)?;
            if let Some(&max) = maxima.get(&def.auto_source_layer_def_uid.unwrap_or(def.uid)) {
                count = count.max(usize::try_from(max).map_err(ImportError::adapter)?);
            }
            remaining = remaining
                .checked_sub(rules.len())
                .ok_or_else(|| ImportError::adapter("LDtk expanded rule limit exceeded"))?;
            set.rules.extend(rules);
        }
        if !set.rules.is_empty() {
            populate_terrains(set, count)?;
        }
    }
    Ok(())
}

fn populate_terrains(set: &mut TileSetAsset, mut count: usize) -> Result<(), ImportError> {
    use nara_asset::tilemap::{MAX_TILESET_TERRAINS, TileIndex, TileNeighborMatch, TileTerrain};
    for rule in &set.rules {
        count = count.max(usize::from(rule.terrain.0) + 1);
        for neighbor in rule
            .neighbors
            .as_array()
            .into_iter()
            .chain(rule.extra_neighbors.iter().map(|n| n.1))
        {
            if let TileNeighborMatch::Terrain(id) = neighbor {
                count = count.max(usize::from(id.0) + 1);
            }
        }
    }
    if count > MAX_TILESET_TERRAINS {
        return Err(ImportError::adapter("LDtk terrain limit exceeded"));
    }
    set.terrains = (0..count)
        .map(|i| TileTerrain {
            name: format!("IntGrid_{}", i + 1),
            default_tile: TileIndex(0),
            group_mask: Default::default(),
            collision: Default::default(),
        })
        .collect();
    for rule in set.rules.iter().rev() {
        set.terrains[usize::from(rule.terrain.0)].default_tile = rule.candidates[0].tile;
    }
    Ok(())
}
