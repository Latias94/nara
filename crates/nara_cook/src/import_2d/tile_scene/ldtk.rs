//! Resolve LDtk levels, tile stacks, terrain intent and IntGrid collision spans.
use super::{Flips, Layer, LoweredMapScene, MapScene, y_up_offset};
use crate::import_2d::{
    HiddenLayerPolicy, Import2dError, ImportedLdtkProject, LdtkEntity, LdtkLayer, LdtkLayerKind,
    LdtkLevel, LdtkTile, MAX_ELEMENTS, MapImportSemanticConfig, SemanticImportMode, SemanticRole,
    UnmappedSemanticItem, UnmappedSemanticKind, UnmappedSemanticReason, cells, ids::LdtkIds,
    lower_ldtk_rules_to_nara, tileset_key,
};
use nara_asset::{AssetId, AssetProductRef, ImportError, tilemap::TileSetAsset};
use nara_core::Vec2;
use nara_scene::{
    Tags,
    authoring::ColliderSource,
    components::{TilemapTerrainIntent, Transform},
};
use std::collections::{BTreeMap, BTreeSet};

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
        def.grid.charge_definitions(&mut remaining)?;
        // Image identity is irrelevant to pure terrain evaluation.
        let set = def.to_tileset_asset(id).map_err(ImportError::adapter)?;
        sets.push((tileset_key(id, i, Some(def.uid)).0, set));
    }
    attach_rules(project, &mut sets)?;
    lower_ldtk_with_sets(id, project, config, &sets)
}

pub(in crate::import_2d) fn lower_ldtk_with_sets(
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
        ids: LdtkIds::default(),
    };
    for level in &project.levels {
        lowerer.lower_level(level)?;
    }
    lowerer.scene.finish(config.mode)
}

struct LdtkLowerer<'a> {
    scene: MapScene,
    config: &'a MapImportSemanticConfig,
    project: &'a ImportedLdtkProject,
    sets: &'a [(AssetProductRef, TileSetAsset)],
    ids: LdtkIds<'a>,
}

impl<'a> LdtkLowerer<'a> {
    fn lower_level(&mut self, level: &'a LdtkLevel) -> Result<(), ImportError> {
        self.ids.level(level).map_err(ImportError::adapter)?;
        // LDtk lists the frontmost layer first. Nara draws lower layers first.
        let mut next_tile_layer = 0usize;
        for layer in level.layers.iter().rev() {
            let full_name = format!("{}/{}", level.identifier, layer.identifier);
            let layer_iid = layer.iid.as_deref().ok_or_else(|| {
                ImportError::adapter(Import2dError::MissingLayerId {
                    format: "LDtk",
                    layer: full_name.clone(),
                })
            })?;
            self.ids
                .layer(layer_iid, level, layer)
                .map_err(ImportError::adapter)?;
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
                    self.ids
                        .entity(entity, level, layer)
                        .map_err(ImportError::adapter)?;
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
        &mut self,
        level: &LdtkLevel,
        layer: &LdtkLayer,
        full_name: &str,
        layer_order: usize,
        tiles: Vec<&LdtkTile>,
    ) -> Result<(Layer, &'a TileSetAsset), ImportError> {
        let side = layer.grid_size;
        let (width, height) = layer.grid_dimensions(level).map_err(ImportError::adapter)?;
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
        let mut grid = self.scene.new_layer(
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
        let (width, height) = layer.grid_dimensions(level).map_err(ImportError::adapter)?;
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
        let visual_only = self.config.mode == SemanticImportMode::VisualOnly;
        for value in distinct_values {
            let reason = if visual_only {
                UnmappedSemanticReason::VisualOnlyMode
            } else if self.config.intgrid_solid_values.contains(&value) {
                continue;
            } else if self.config.intgrid_ignored_values.contains(&value) {
                self.scene.report.ignored_items += 1;
                continue;
            } else {
                UnmappedSemanticReason::NoMatchingRule
            };
            self.scene.unmapped(UnmappedSemanticItem {
                kind: UnmappedSemanticKind::LdtkIntGridValue,
                layer_name: full_name.to_owned(),
                layer_id: layer_iid.to_owned(),
                item_id: None,
                item_name: format!("intgrid:{value}"),
                item_type: value.to_string(),
                reason,
            })?;
        }
        if visual_only || self.config.intgrid_solid_values.is_empty() {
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
        entity: &'a LdtkEntity,
        offset: Vec2,
    ) -> Result<(), ImportError> {
        self.ids
            .entity(entity, level, layer)
            .map_err(ImportError::adapter)?;
        let item_name = format!("{}/{}", level.identifier, entity.identifier);
        let unmapped = |reason, item_name| UnmappedSemanticItem {
            kind: UnmappedSemanticKind::LdtkEntity,
            layer_name: full_name.to_owned(),
            layer_id: layer_iid.to_owned(),
            item_id: entity.iid.clone(),
            item_name,
            item_type: entity.identifier.clone(),
            reason,
        };
        if self.config.mode == SemanticImportMode::VisualOnly {
            return self
                .scene
                .unmapped(unmapped(UnmappedSemanticReason::VisualOnlyMode, item_name));
        }
        let rule = self
            .config
            .match_rule(full_name, &entity.identifier)
            .or_else(|| {
                self.config
                    .match_rule(&layer.identifier, &entity.identifier)
            });
        let Some(rule) = rule else {
            return self
                .scene
                .unmapped(unmapped(UnmappedSemanticReason::NoMatchingRule, item_name));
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
                    return self.scene.unmapped(unmapped(
                        UnmappedSemanticReason::MissingColliderGeometry,
                        item_name,
                    ));
                }
                Some(ColliderSource {
                    half_extents: Vec2::new(entity.width as f32 * 0.5, entity.height as f32 * 0.5),
                    radius: None,
                })
            }
            SemanticRole::Ignore => unreachable!("handled above"),
        };
        let transform = ldtk_entity_transform(entity, offset);
        let tags = self
            .scene
            .semantic_tags(rule.role, &rule.tags, &entity.tags)?;
        let key = format!("tilemap/ldtk/entity/{entity_iid}");
        self.scene.push_semantic_entity(
            &key,
            &item_name,
            transform,
            collider,
            tags,
            layer.visible,
        )?;
        self.scene.record_role(rule.role);
        Ok(())
    }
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

/// LDtk uses positive IntGrid values, which match the persisted one-based intent encoding.
pub(in crate::import_2d) fn attach_rules(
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
            let rules =
                lower_ldtk_rules_to_nara(&def.auto_rule_groups).map_err(ImportError::adapter)?;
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
