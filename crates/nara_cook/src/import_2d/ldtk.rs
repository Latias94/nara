use super::{
    Import2dError, Invalid, TilesetCompanionMapPaths, TilesetGrid, cells, dimensions, parse,
};
use nara_asset::tilemap::{TileSetAsset, TileSetMaps};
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
}

#[derive(Debug)]
pub struct LdtkTilesetDef {
    pub identifier: String,
    pub uid: u32,
    pub rel_path: Option<String>,
    pub grid: TilesetGrid,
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
        self.grid.asset_with_maps(image_id, maps)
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
struct Project {
    defs: Definitions,
    levels: Vec<LdtkLevel>,
}

#[derive(Deserialize)]
struct Definitions {
    tilesets: Vec<Tileset>,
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
    let Project { defs, levels } = parse(bytes)?;
    let mut tilesets = Vec::new();
    let mut grids = BTreeMap::new();
    for t in defs.tilesets {
        let grid = t.grid()?;
        if grids.insert(t.uid, grid).is_some() {
            return Err(Invalid("duplicate LDtk tileset UID"));
        }
        tilesets.push(LdtkTilesetDef {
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
                let layer_name = format!("{}/{}", level.identifier, layer.identifier);
                if let Some(iid) = layer.iid.as_deref() {
                    if iid.trim().is_empty() {
                        return Err(Import2dError::InvalidLayerId {
                            format: "LDtk",
                            layer: layer_name.clone(),
                            reason: "layer iid must be non-empty",
                        });
                    }
                    if !seen_layer_iids.insert(iid) {
                        return Err(Import2dError::DuplicateLayerId {
                            format: "LDtk",
                            id: iid.to_owned(),
                            layer: layer_name.clone(),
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
                                layer: layer_name.clone(),
                                reason: "entity iid must be non-empty",
                            });
                        }
                        if !seen_entity_iids.insert(iid) {
                            return Err(Import2dError::DuplicateObjectId {
                                format: "LDtk",
                                id: iid.to_owned(),
                                layer: layer_name.clone(),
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
    Ok(ImportedLdtkProject { tilesets, levels })
}
