use super::{Import2dError, Invalid, TilesetCompanionMapPaths, TilesetGrid, cells, dimensions};
use nara_asset::tilemap::{TileDefinition, TileSetAsset, TileSetMaps};
use nara_core::AssetId;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

const fn default_true() -> bool {
    true
}

const fn default_opacity() -> f32 {
    1.0
}

#[derive(Debug)]
pub struct ImportedLdtkProject {
    pub tilesets: Vec<LdtkTilesetDef>,
    pub levels: Vec<LdtkLevel>,
    pub layer_defs: Vec<LdtkLayerDef>,
}

#[derive(Debug)]
pub struct LdtkTilesetDef {
    pub identifier: String,
    pub uid: u32,
    pub rel_path: Option<String>,
    pub grid: TilesetGrid,
    /// Collision flags indexed by local tile ID.
    pub collisions: BTreeMap<u32, TileDefinition>,
    pub tags: Vec<String>,
}

impl LdtkTilesetDef {
    /// Extracts optional `normal_map=<path>`, `specular_roughness_map=<path>`, and
    /// `mask_map=<path>` companion map declarations from LDtk tileset tags.
    pub fn companion_map_paths(&self) -> Result<TilesetCompanionMapPaths, Import2dError> {
        let mut paths = TilesetCompanionMapPaths::default();
        for tag in &self.tags {
            let Some((key, value)) = tag.split_once('=') else {
                continue;
            };
            let target = match key {
                "normal_map" => &mut paths.normal_map,
                "specular_roughness_map" => &mut paths.specular_roughness_map,
                "mask_map" => &mut paths.mask_map,
                _ => continue,
            };
            if value.trim().is_empty() {
                return Err(Invalid("LDtk tileset companion map path must be non-empty"));
            }
            if target.replace(value.to_owned()).is_some() {
                return Err(Invalid("duplicate LDtk tileset companion map tag"));
            }
        }
        Ok(paths)
    }

    pub fn to_tileset_asset(&self, image_id: AssetId) -> Result<TileSetAsset, Import2dError> {
        self.to_tileset_asset_with_maps(image_id, TileSetMaps::default())
    }

    pub fn to_tileset_asset_with_maps(
        &self,
        image_id: AssetId,
        maps: TileSetMaps,
    ) -> Result<TileSetAsset, Import2dError> {
        let mut asset = self.grid.asset_with_maps(image_id, maps)?;
        for (&id, &tile) in &self.collisions {
            *asset
                .tiles
                .get_mut(id as usize)
                .ok_or(Invalid("invalid collision tile ID"))? = tile;
        }
        Ok(asset)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LdtkLevel {
    pub identifier: String,
    #[serde(default)]
    pub iid: Option<String>,
    pub px_wid: u32,
    pub px_hei: u32,
    #[serde(default)]
    pub world_x: i32,
    #[serde(default)]
    pub world_y: i32,
    #[serde(default)]
    pub world_depth: i32,
    #[serde(default, rename = "__neighbours")]
    pub neighbours: Vec<LdtkLevelNeighbour>,
    pub external_rel_path: Option<String>,
    #[serde(rename = "layerInstances")]
    pub layers: Vec<LdtkLayer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum LdtkLayerKind {
    Tiles,
    AutoLayer,
    IntGrid,
    Entities,
}

#[derive(Debug, Deserialize)]
pub struct LdtkLayer {
    #[serde(rename = "__identifier", alias = "identifier")]
    pub identifier: String,
    #[serde(default)]
    pub iid: Option<String>,
    #[serde(rename = "__type")]
    pub kind: LdtkLayerKind,
    #[serde(rename = "__gridSize")]
    pub grid_size: u32,
    #[serde(rename = "__cWid")]
    pub columns: Option<u32>,
    #[serde(rename = "__cHei")]
    pub rows: Option<u32>,
    #[serde(rename = "layerDefUid")]
    pub layer_def_uid: Option<u32>,
    #[serde(rename = "__tilesetDefUid")]
    pub tileset_uid: Option<u32>,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default = "default_opacity", rename = "__opacity", alias = "opacity")]
    pub opacity: f32,
    #[serde(default, rename = "pxOffsetX")]
    pub px_offset_x: i32,
    #[serde(default, rename = "pxOffsetY")]
    pub px_offset_y: i32,
    #[serde(default, rename = "__pxTotalOffsetX", alias = "pxTotalOffsetX")]
    pub px_total_offset_x: Option<i32>,
    #[serde(default, rename = "__pxTotalOffsetY", alias = "pxTotalOffsetY")]
    pub px_total_offset_y: Option<i32>,
    #[serde(default, rename = "gridTiles")]
    pub grid_tiles: Vec<LdtkTile>,
    #[serde(default, rename = "autoLayerTiles")]
    pub auto_layer_tiles: Vec<LdtkTile>,
    #[serde(default, rename = "intGridCsv")]
    pub int_grid: Vec<i32>,
    #[serde(default, rename = "entityInstances")]
    pub entities: Vec<LdtkEntity>,
}

impl LdtkLayer {
    /// Preserve the same auto-before-grid order used by scene lowering.
    pub fn split_stacked_tiles(&self) -> Result<Vec<Vec<&LdtkTile>>, Import2dError> {
        split_stacked_tiles(
            self.auto_layer_tiles.iter().chain(&self.grid_tiles),
            self.grid_size,
        )
    }

    /// Returns LDtk's total pixel offset (`__pxTotalOffsetX/Y`, or `pxOffsetX/Y` when absent).
    #[must_use]
    pub const fn total_px_offset(&self) -> [i32; 2] {
        [
            match self.px_total_offset_x {
                Some(total) => total,
                None => self.px_offset_x,
            },
            match self.px_total_offset_y {
                Some(total) => total,
                None => self.px_offset_y,
            },
        ]
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "RawTile")]
pub struct LdtkTile {
    pub px: [i32; 2],
    pub src: Option<[u32; 2]>,
    pub tile_id: u32,
    pub flip_h: bool,
    pub flip_v: bool,
}

#[derive(Deserialize)]
struct RawTile {
    px: [i32; 2],
    src: Option<[u32; 2]>,
    t: u32,
    #[serde(default)]
    f: u8,
}

impl TryFrom<RawTile> for LdtkTile {
    type Error = Import2dError;
    fn try_from(tile: RawTile) -> Result<Self, Self::Error> {
        if tile.f > 3 {
            return Err(Invalid("LDtk flip mask"));
        }
        Ok(Self {
            px: tile.px,
            src: tile.src,
            tile_id: tile.t,
            flip_h: tile.f & 1 != 0,
            flip_v: tile.f & 2 != 0,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct LdtkEntity {
    #[serde(rename = "__identifier", alias = "identifier")]
    pub identifier: String,
    #[serde(default)]
    pub iid: Option<String>,
    pub px: [i32; 2],
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default, rename = "__pivot", alias = "pivot")]
    pub pivot: Option<[f32; 2]>,
    #[serde(default, rename = "__tags", alias = "tags")]
    pub tags: Vec<String>,
    #[serde(default, rename = "fieldInstances")]
    pub fields: Vec<LdtkField>,
}

#[derive(Debug, Deserialize)]
pub struct LdtkField {
    #[serde(rename = "__identifier", alias = "identifier")]
    pub identifier: String,
    #[serde(rename = "__type")]
    pub field_type: Option<String>,
    #[serde(rename = "__value")]
    pub value: serde_json::Value,
}

#[derive(Deserialize)]
pub(super) struct Project {
    pub(super) defs: Definitions,
    pub(super) levels: Vec<super::ldtk_external::LevelSource>,
}

#[derive(Deserialize)]
pub(super) struct Definitions {
    tilesets: Vec<Tileset>,
    #[serde(default)]
    layers: Vec<LdtkLayerDef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tileset {
    uid: u32,
    identifier: String,
    rel_path: Option<String>,
    tile_grid_size: u32,
    px_wid: u32,
    px_hei: u32,
    #[serde(default)]
    padding: u32,
    #[serde(default)]
    spacing: u32,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    enum_tags: Vec<EnumTag>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnumTag {
    enum_value_id: String,
    tile_ids: Vec<u32>,
}

impl Tileset {
    fn grid(&self) -> Result<TilesetGrid, Import2dError> {
        dimensions(self.px_wid, self.px_hei)?;
        let side = self.tile_grid_size;
        dimensions(side, side)?;
        if self.padding > super::MAX_SIDE || self.spacing > super::MAX_SIDE {
            return Err(Invalid("LDtk tileset border"));
        }
        let axis = |size: u32| {
            size.saturating_sub(2 * self.padding)
                .saturating_add(self.spacing)
                / (side + self.spacing)
        };
        let columns = axis(self.px_wid);
        let rows = axis(self.px_hei);
        let grid = TilesetGrid {
            tile_size: [side; 2],
            columns,
            rows,
            tile_count: columns * rows,
            margin: self.padding,
            spacing: self.spacing,
        };
        let size = grid.layout()?.atlas_size();
        if size.x as u32 != self.px_wid || size.y as u32 != self.px_hei {
            return Err(Invalid("LDtk image does not match tileset grid"));
        }
        Ok(grid)
    }
}

/// Imports a project with embedded levels. Tile and entity positions remain layer-local.
pub fn import_ldtk_json(bytes: &[u8]) -> Result<ImportedLdtkProject, Import2dError> {
    super::import_ldtk_project_with_externals(bytes, &mut |_| {
        Err(Invalid("external LDtk level needs a resolver"))
    })
}

pub(super) fn finish_project(
    defs: Definitions,
    levels: Vec<LdtkLevel>,
) -> Result<ImportedLdtkProject, Import2dError> {
    let mut tilesets = Vec::new();
    let mut grids = BTreeMap::new();
    for t in defs.tilesets {
        let grid = t.grid()?;
        if grids.insert(t.uid, grid).is_some() {
            return Err(Invalid("duplicate LDtk tileset UID"));
        }
        let mut collisions = BTreeMap::<u32, TileDefinition>::new();
        for tag in t.enum_tags {
            let solid = tag.enum_value_id.eq_ignore_ascii_case("solid");
            if !solid && !tag.enum_value_id.eq_ignore_ascii_case("one_way") {
                continue;
            }
            for id in tag.tile_ids {
                if id >= grid.tile_count {
                    return Err(Invalid("invalid LDtk collision tile ID"));
                }
                let tile = collisions.entry(id).or_default();
                tile.solid |= solid;
                tile.one_way |= !solid;
            }
        }
        tilesets.push(LdtkTilesetDef {
            collisions,
            uid: t.uid,
            identifier: t.identifier,
            rel_path: t.rel_path,
            grid,
            tags: t.tags,
        });
    }
    {
        let mut seen_level_iids = BTreeSet::new();
        let mut seen_layer_iids = BTreeSet::new();
        let mut seen_entity_iids = BTreeSet::new();
        for level in &levels {
            dimensions(level.px_wid, level.px_hei)?;
            if let Some(iid) = level.iid.as_deref() {
                if iid.trim().is_empty() {
                    return Err(Import2dError::InvalidLayerId {
                        format: "LDtk",
                        layer: level.identifier.clone(),
                        reason: "level iid must be non-empty",
                    });
                }
                if !seen_level_iids.insert(iid) {
                    return Err(Import2dError::DuplicateLayerId {
                        format: "LDtk",
                        id: iid.to_owned(),
                        layer: level.identifier.clone(),
                    });
                }
            }
            for layer in &level.layers {
                let layer_name = || format!("{}/{}", level.identifier, layer.identifier);
                if let Some(iid) = layer.iid.as_deref() {
                    if iid.trim().is_empty() {
                        return Err(Import2dError::InvalidLayerId {
                            format: "LDtk",
                            layer: layer_name(),
                            reason: "layer iid must be non-empty",
                        });
                    }
                    if !seen_layer_iids.insert(iid) {
                        return Err(Import2dError::DuplicateLayerId {
                            format: "LDtk",
                            id: iid.to_owned(),
                            layer: layer_name(),
                        });
                    }
                }
                if !layer.opacity.is_finite() || !(0.0..=1.0).contains(&layer.opacity) {
                    return Err(Invalid("LDtk layer opacity outside 0..=1"));
                }
                let side = layer.grid_size;
                dimensions(side, side)?;
                let width = layer.columns.unwrap_or_else(|| level.px_wid.div_ceil(side));
                let height = layer.rows.unwrap_or_else(|| level.px_hei.div_ceil(side));
                let count = cells(width, height)?;
                if !layer.int_grid.is_empty() && layer.int_grid.len() != count {
                    return Err(Invalid("LDtk IntGrid length"));
                }
                let grid = layer
                    .tileset_uid
                    .map(|id| grids.get(&id).ok_or(Invalid("unknown LDtk tileset")))
                    .transpose()?;
                for tile in layer.grid_tiles.iter().chain(&layer.auto_layer_tiles) {
                    if grid.is_none_or(|grid| tile.tile_id >= grid.tile_count) {
                        return Err(Invalid("missing tileset or invalid LDtk tile index"));
                    }
                }
                for entity in &layer.entities {
                    if let Some(iid) = entity.iid.as_deref() {
                        if iid.trim().is_empty() {
                            return Err(Import2dError::InvalidObjectId {
                                format: "LDtk",
                                layer: layer_name(),
                                reason: "entity iid must be non-empty",
                            });
                        }
                        if !seen_entity_iids.insert(iid) {
                            return Err(Import2dError::DuplicateObjectId {
                                format: "LDtk",
                                id: iid.to_owned(),
                                layer: layer_name(),
                            });
                        }
                    }
                    if entity.width > super::MAX_SIDE || entity.height > super::MAX_SIDE {
                        return Err(Invalid("LDtk entity dimensions outside 0..=16384"));
                    }
                    if let Some(pivot) = entity.pivot
                        && (!pivot[0].is_finite() || !pivot[1].is_finite())
                    {
                        return Err(Invalid("non-finite LDtk entity pivot"));
                    }
                }
            }
        }
    }
    Ok(ImportedLdtkProject {
        tilesets,
        levels,
        layer_defs: defs.layers,
    })
}

impl ImportedLdtkProject {
    pub fn tileset_by_uid(&self, uid: u32) -> Option<&LdtkTilesetDef> {
        self.tilesets.iter().find(|t| t.uid == uid)
    }
    pub fn tilesets(&self) -> impl ExactSizeIterator<Item = &LdtkTilesetDef> {
        self.tilesets.iter()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LdtkLevelNeighbour {
    pub level_iid: String,
    pub dir: String,
    pub level_uid: Option<u32>,
}

/// Partition in drawing order. The nth tile in each cell goes to plane n.
pub fn split_stacked_tiles<'a>(
    tiles: impl IntoIterator<Item = &'a LdtkTile>,
    grid_size: u32,
) -> Result<Vec<Vec<&'a LdtkTile>>, Import2dError> {
    dimensions(grid_size, grid_size)?;
    let mut counts = BTreeMap::<_, usize>::new();
    let mut planes = Vec::new();
    for tile in tiles {
        let cell = tile.px.map(|p| p.div_euclid(grid_size as i32));
        let depth = counts.entry(cell).or_default();
        if *depth == planes.len() {
            planes.push(Vec::new());
        }
        planes[*depth].push(tile);
        *depth += 1;
    }
    Ok(planes)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LdtkLayerDef {
    pub uid: u32,
    #[serde(default)]
    pub identifier: String,
    pub tileset_def_uid: Option<u32>,
    pub auto_source_layer_def_uid: Option<u32>,
    #[serde(default)]
    pub auto_rule_groups: Vec<LdtkAutoRuleGroup>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LdtkAutoRuleGroup {
    #[serde(default)]
    pub required_biome_values: Vec<String>,
    pub uid: Option<u32>,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub active: bool,
    #[serde(default)]
    pub rules: Vec<LdtkAutoRule>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LdtkAutoRule {
    pub uid: u32,
    #[serde(default = "default_true")]
    pub active: bool,
    pub pattern: Vec<i32>,
    pub size: u32,
    #[serde(default = "default_opacity")]
    pub chance: f32,
    #[serde(default)]
    pub perlin_active: bool,
    #[serde(default = "default_opacity")]
    pub alpha: f32,
    #[serde(default)]
    pub flip_x: bool,
    #[serde(default)]
    pub flip_y: bool,
    pub tile_ids: Option<Vec<u32>>,
    pub tile_rects_ids: Option<Vec<Vec<u32>>>,
    #[serde(default = "default_true")]
    pub break_on_match: bool,
    pub checker: Option<String>,
    #[serde(default)]
    pub tile_x_offset: i32,
    #[serde(default)]
    pub tile_y_offset: i32,
    #[serde(default)]
    pub x_offset: i32,
    #[serde(default)]
    pub y_offset: i32,
    pub x_modulo: Option<i32>,
    pub y_modulo: Option<i32>,
    pub pivot_x: Option<f32>,
    pub pivot_y: Option<f32>,
    pub out_of_bounds_value: Option<i32>,
    pub tile_mode: Option<String>,
    #[serde(default)]
    pub tile_random_x_min: i32,
    #[serde(default)]
    pub tile_random_x_max: i32,
    #[serde(default)]
    pub tile_random_y_min: i32,
    #[serde(default)]
    pub tile_random_y_max: i32,
}

use nara_asset::tilemap::{
    MAX_TILE_EXTRA_NEIGHBORS, MAX_TILE_RULE_CANDIDATES, MAX_TILESET_RULES, MAX_TILESET_TERRAINS,
    TILE_CHANCE_ALWAYS, TILE_NEIGHBOR_OFFSETS, TileAutotileRule, TileIndex, TileNeighborMatch,
    TileRuleCandidate, TileRuleNeighbors, TileRuleSymmetry, TileTerrainId,
};

/// IntGrid value 1 maps to terrain 0. Rules retain group and declaration order.
/// Reject unsupported semantics atomically instead of returning an incomplete set.
pub fn lower_ldtk_rules_to_nara(
    groups: &[LdtkAutoRuleGroup],
) -> Result<Vec<TileAutotileRule>, Import2dError> {
    let mut rules = Vec::new();
    for group in groups.iter().filter(|g| g.active) {
        if !group.required_biome_values.is_empty() {
            return Err(Invalid("unsupported LDtk biome requirements"));
        }
        for rule in group.rules.iter().filter(|r| r.active) {
            if rules.len() >= MAX_TILESET_RULES {
                return Err(Invalid("too many LDtk rules"));
            }
            rules.push(rule.lower(-(rules.len() as i16))?);
        }
    }
    Ok(rules)
}

fn terrain(value: i32) -> Result<TileTerrainId, Import2dError> {
    if !(1..=MAX_TILESET_TERRAINS as i32).contains(&value) {
        return Err(Invalid("LDtk rule needs a concrete positive terrain"));
    }
    Ok(TileTerrainId((value - 1) as u16))
}

impl LdtkAutoRule {
    fn lower(&self, priority: i16) -> Result<TileAutotileRule, Import2dError> {
        if !matches!(self.size, 3 | 5 | 7) || self.pattern.len() != (self.size * self.size) as usize
        {
            return Err(Invalid("LDtk rule pattern must be a 3, 5 or 7 square"));
        }
        if self
            .checker
            .as_deref()
            .is_some_and(|s| !s.eq_ignore_ascii_case("None"))
        {
            return Err(Invalid("unsupported LDtk checker"));
        }
        if self.perlin_active || self.alpha != 1.0 {
            return Err(Invalid("unsupported LDtk Perlin filter or tile alpha"));
        }
        if !self.break_on_match {
            return Err(Invalid(
                "LDtk breakOnMatch=false requires stacked rule output",
            ));
        }
        if [
            self.tile_x_offset,
            self.tile_y_offset,
            self.x_offset,
            self.y_offset,
            self.tile_random_x_min,
            self.tile_random_x_max,
            self.tile_random_y_min,
            self.tile_random_y_max,
        ]
        .iter()
        .any(|&x| x != 0)
            || self.pivot_x.unwrap_or(0.5) != 0.5
            || self.pivot_y.unwrap_or(0.5) != 0.5
        {
            return Err(Invalid("unsupported LDtk pixel offsets or pivot"));
        }
        if self.x_modulo.unwrap_or(1) != 1
            || self.y_modulo.unwrap_or(1) != 1
            || self.out_of_bounds_value.is_some_and(|v| v != 0)
        {
            return Err(Invalid("unsupported LDtk modulo or out-of-bounds rule"));
        }
        let chance = (self.chance * f32::from(TILE_CHANCE_ALWAYS)).round() as u16;
        if chance > TILE_CHANCE_ALWAYS
            || self.chance != f32::from(chance) / f32::from(TILE_CHANCE_ALWAYS)
        {
            return Err(Invalid("LDtk chance must fit basis points"));
        }
        let center = self.pattern[self.pattern.len() / 2];
        let id = terrain(center)?;
        let mut neighbors = [TileNeighborMatch::Any; 8];
        let mut extra_neighbors = Vec::new();
        let side = self.size as i32;
        for (i, &value) in self.pattern.iter().enumerate() {
            if i == self.pattern.len() / 2 || value == 0 {
                continue;
            }
            let condition = match value {
                1_000_000 => TileNeighborMatch::NotEmpty,
                -1_000_000 => TileNeighborMatch::Empty,
                v if v == center => TileNeighborMatch::SameTerrain,
                v if v == -center => TileNeighborMatch::DifferentTerrain,
                v if v > 0 => TileNeighborMatch::Terrain(terrain(v)?),
                _ => return Err(Invalid("unsupported negated LDtk neighbor terrain")),
            };
            let offset = (i as i32 % side - side / 2, side / 2 - i as i32 / side);
            if let Some(slot) = TILE_NEIGHBOR_OFFSETS.iter().position(|&p| p == offset) {
                neighbors[slot] = condition;
            } else {
                if extra_neighbors.len() >= MAX_TILE_EXTRA_NEIGHBORS {
                    return Err(Invalid("too many LDtk extra neighbors"));
                }
                extra_neighbors.push(([offset.0 as i8, offset.1 as i8], condition));
            }
        }
        let ids = match (self.tile_ids.as_deref(), self.tile_rects_ids.as_deref()) {
            (None | Some([]), Some(rects)) if rects.iter().all(|r| r.len() == 1) => {
                rects.iter().map(|r| r[0]).collect::<Vec<_>>()
            }
            (Some(ids), None | Some([])) => ids.to_vec(),
            _ => {
                return Err(Invalid(
                    "unsupported LDtk tile rectangles or ambiguous candidates",
                ));
            }
        };
        if ids.is_empty()
            || ids.len() > MAX_TILE_RULE_CANDIDATES
            || ids
                .iter()
                .any(|&id| id as usize >= nara_asset::tilemap::MAX_TILESET_TILES)
            || (ids.len() > 1 && self.tile_mode.as_deref().is_some_and(|m| m != "Single"))
        {
            return Err(Invalid("unsupported LDtk tile candidates or stamp"));
        }
        Ok(TileAutotileRule {
            terrain: id,
            priority,
            layer: 0,
            chance,
            symmetry: match (self.flip_x, self.flip_y) {
                (true, true) => TileRuleSymmetry::MirrorXY,
                (true, false) => TileRuleSymmetry::MirrorX,
                (false, true) => TileRuleSymmetry::MirrorY,
                _ => TileRuleSymmetry::None,
            },
            extra_neighbors,
            dual_corners: None,
            neighbors: TileRuleNeighbors::new(neighbors),
            candidates: ids
                .into_iter()
                .map(|v| TileRuleCandidate {
                    tile: TileIndex(v),
                    weight: 1,
                    transform: Default::default(),
                })
                .collect(),
        })
    }
}
