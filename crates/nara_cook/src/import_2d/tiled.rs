use super::{
    Import2dError, Invalid, TilesetCompanionMapPaths, TilesetGrid, cells, dimensions, parse,
};
use nara_asset::tilemap::{
    TileAnimationFrame, TileAnimationSequence, TileSetAsset, TileSetMaps, validate_tile_animations,
};
use nara_core::AssetId;
use serde::{Deserialize, de};
use std::collections::{BTreeMap, BTreeSet};

const fn default_true() -> bool {
    true
}

const fn default_opacity() -> f32 {
    1.0
}

#[derive(Debug)]
pub struct ImportedTiledMap {
    pub width: u32,
    pub height: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub tilesets: Vec<TiledTilesetDef>,
    pub layers: Vec<TiledLayer>,
    pub properties: TiledProperties,
}

#[derive(Debug)]
pub struct TiledTilesetDef {
    pub first_gid: u32,
    /// Anchor in normalized Tiled coordinates (top left is zero).
    pub object_alignment: [f32; 2],
    pub name: String,
    pub image: Option<String>,
    pub grid: TilesetGrid,
    pub animations: Vec<TileAnimationSequence>,
    pub properties: TiledProperties,
}

impl TiledTilesetDef {
    /// Extracts optional `normal_map`, `specular_roughness_map`, and `mask_map` relative paths
    /// authored as `file` or `string` custom properties on the Tiled tileset.
    pub fn companion_map_paths(&self) -> Result<TilesetCompanionMapPaths, Import2dError> {
        let read = |key: &str| -> Result<Option<String>, Import2dError> {
            let Some(value) = self.properties.get(key) else {
                return Ok(None);
            };
            let path = match value {
                TiledPropertyValue::File(path) | TiledPropertyValue::String(path) => path,
                _ => {
                    return Err(Invalid(
                        "Tiled tileset companion map property must be a file or string",
                    ));
                }
            };
            if path.trim().is_empty() {
                return Err(Invalid(
                    "Tiled tileset companion map path must be non-empty",
                ));
            }
            Ok(Some(path.clone()))
        };
        Ok(TilesetCompanionMapPaths {
            normal_map: read("normal_map")?,
            specular_roughness_map: read("specular_roughness_map")?,
            mask_map: read("mask_map")?,
        })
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
        asset.animations.clone_from(&self.animations);
        Ok(asset)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "u32")]
pub struct TiledTile {
    /// Zero indicates an empty cell.
    pub gid: u32,
    pub flip_h: bool,
    pub flip_v: bool,
    pub flip_d: bool,
}

impl From<u32> for TiledTile {
    fn from(raw: u32) -> Self {
        Self {
            gid: raw & 0x0fff_ffff,
            flip_h: raw & 0x8000_0000 != 0,
            flip_v: raw & 0x4000_0000 != 0,
            flip_d: raw & 0x2000_0000 != 0,
        }
    }
}

pub type TiledProperties = BTreeMap<String, TiledPropertyValue>;
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum TiledPropertyValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Color(String),
    File(String),
    Object(u32),
    Class(serde_json::Value),
}

fn properties<'de, D: de::Deserializer<'de>>(d: D) -> Result<TiledProperties, D::Error> {
    #[derive(Deserialize)]
    struct Property {
        name: String,
        #[serde(flatten)]
        value: TiledPropertyValue,
    }
    let mut result = TiledProperties::new();
    for prop in Vec::<Property>::deserialize(d)? {
        if prop.name.is_empty() || result.insert(prop.name, prop.value).is_some() {
            return Err(de::Error::custom("empty or duplicate Tiled property"));
        }
    }
    Ok(result)
}

#[derive(Debug, Deserialize)]
pub struct TiledObject {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "type")]
    pub object_type: String,
    #[serde(default)]
    pub class: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
    #[serde(default)]
    pub rotation: f64,
    #[serde(default)]
    pub point: bool,
    #[serde(default)]
    pub ellipse: bool,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(rename = "gid")]
    pub tile: Option<TiledTile>,
    #[serde(default, deserialize_with = "properties")]
    pub properties: TiledProperties,
}

impl TiledObject {
    /// Returns Tiled 1.9+ `class` when non-empty, falling back to legacy `type`.
    #[must_use]
    pub fn effective_type(&self) -> &str {
        if !self.class.is_empty() {
            &self.class
        } else {
            &self.object_type
        }
    }
}

#[derive(Debug)]
pub enum TiledLayer {
    TileLayer {
        id: Option<u32>,
        name: String,
        visible: bool,
        opacity: f32,
        offset_x: f64,
        offset_y: f64,
        width: u32,
        height: u32,
        tiles: Vec<TiledTile>,
        properties: TiledProperties,
    },
    ObjectGroup {
        id: Option<u32>,
        name: String,
        visible: bool,
        opacity: f32,
        offset_x: f64,
        offset_y: f64,
        objects: Vec<TiledObject>,
        properties: TiledProperties,
    },
    Group {
        id: Option<u32>,
        name: String,
        visible: bool,
        opacity: f32,
        offset_x: f64,
        offset_y: f64,
        layers: Vec<TiledLayer>,
        properties: TiledProperties,
    },
}

impl TiledLayer {
    #[must_use]
    pub const fn id(&self) -> Option<u32> {
        match self {
            Self::TileLayer { id, .. } | Self::ObjectGroup { id, .. } | Self::Group { id, .. } => {
                *id
            }
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::TileLayer { name, .. }
            | Self::ObjectGroup { name, .. }
            | Self::Group { name, .. } => name,
        }
    }

    #[must_use]
    pub const fn visible(&self) -> bool {
        match self {
            Self::TileLayer { visible, .. }
            | Self::ObjectGroup { visible, .. }
            | Self::Group { visible, .. } => *visible,
        }
    }

    #[must_use]
    pub const fn offset(&self) -> [f64; 2] {
        match self {
            Self::TileLayer {
                offset_x, offset_y, ..
            }
            | Self::ObjectGroup {
                offset_x, offset_y, ..
            }
            | Self::Group {
                offset_x, offset_y, ..
            } => [*offset_x, *offset_y],
        }
    }
}

#[derive(Deserialize)]
struct Map {
    orientation: String,
    #[serde(default)]
    infinite: bool,
    width: u32,
    height: u32,
    tilewidth: u32,
    tileheight: u32,
    tilesets: Vec<Tileset>,
    layers: Vec<Layer>,
    #[serde(default, deserialize_with = "properties")]
    properties: TiledProperties,
}

#[derive(Deserialize)]
struct Tileset {
    firstgid: u32,
    objectalignment: Option<String>,
    name: String,
    image: Option<String>,
    tilewidth: u32,
    tileheight: u32,
    columns: u32,
    tilecount: u32,
    imagewidth: Option<u32>,
    imageheight: Option<u32>,
    #[serde(default)]
    margin: u32,
    #[serde(default)]
    spacing: u32,
    #[serde(default)]
    tiles: Vec<TileMetadata>,
    #[serde(default, deserialize_with = "properties")]
    properties: TiledProperties,
}

#[derive(Deserialize)]
struct TileMetadata {
    id: u16,
    animation: Option<Vec<TiledFrame>>,
}

#[derive(Deserialize)]
struct TiledFrame {
    tileid: u16,
    duration: u32,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(default)]
    id: Option<u32>,
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(default = "default_true")]
    visible: bool,
    #[serde(default = "default_opacity")]
    opacity: f32,
    #[serde(default)]
    offsetx: f64,
    #[serde(default)]
    offsety: f64,
    width: Option<u32>,
    height: Option<u32>,
    data: Option<Vec<TiledTile>>,
    objects: Option<Vec<TiledObject>>,
    layers: Option<Vec<Layer>>,
    #[serde(default, deserialize_with = "properties")]
    properties: TiledProperties,
}

struct TiledParseCtx<'a> {
    map_width: u32,
    map_height: u32,
    tilesets: &'a [TiledTilesetDef],
    seen_layer_ids: BTreeSet<u32>,
    seen_object_ids: BTreeSet<u32>,
}

impl TiledParseCtx<'_> {
    fn valid_tile(&self, tile: &TiledTile) -> bool {
        let i = self.tilesets.partition_point(|t| t.first_gid <= tile.gid);
        tile.gid == 0
            || (i > 0
                && tile.gid - self.tilesets[i - 1].first_gid < self.tilesets[i - 1].grid.tile_count)
    }

    fn parse_layers(&mut self, raw_layers: Vec<Layer>) -> Result<Vec<TiledLayer>, Import2dError> {
        let mut layers = Vec::with_capacity(raw_layers.len());
        for layer in raw_layers {
            let Layer {
                id,
                kind,
                name,
                visible,
                opacity,
                offsetx,
                offsety,
                width,
                height,
                data,
                objects,
                layers: nested,
                properties,
            } = layer;
            if let Some(layer_id) = id {
                if layer_id == 0 {
                    return Err(Import2dError::InvalidLayerId {
                        format: "Tiled",
                        layer: name,
                        reason: "layer id must be non-zero",
                    });
                }
                if !self.seen_layer_ids.insert(layer_id) {
                    return Err(Import2dError::DuplicateLayerId {
                        format: "Tiled",
                        id: layer_id.to_string(),
                        layer: name,
                    });
                }
            }
            if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
                return Err(Invalid("Tiled layer opacity outside 0..=1"));
            }
            if !offsetx.is_finite() || !offsety.is_finite() {
                return Err(Invalid("non-finite Tiled layer offset"));
            }
            layers.push(match kind.as_str() {
                "tilelayer" => {
                    let (width, height) = (
                        width.unwrap_or(self.map_width),
                        height.unwrap_or(self.map_height),
                    );
                    let count = cells(width, height)?;
                    let tiles = data.ok_or(Invalid("missing tile data"))?;
                    if tiles.len() != count || !tiles.iter().all(|tile| self.valid_tile(tile)) {
                        return Err(Invalid("tile layer length or GID"));
                    }
                    TiledLayer::TileLayer {
                        id,
                        name,
                        visible,
                        opacity,
                        offset_x: offsetx,
                        offset_y: offsety,
                        width,
                        height,
                        tiles,
                        properties,
                    }
                }
                "objectgroup" => {
                    let objects = objects.ok_or(Invalid("missing objects"))?;
                    for obj in &objects {
                        if obj.id == 0 {
                            return Err(Import2dError::InvalidObjectId {
                                format: "Tiled",
                                layer: name.clone(),
                                reason: "object id must be non-zero",
                            });
                        }
                        if !self.seen_object_ids.insert(obj.id) {
                            return Err(Import2dError::DuplicateObjectId {
                                format: "Tiled",
                                id: obj.id.to_string(),
                                layer: name.clone(),
                            });
                        }
                        if !obj.x.is_finite()
                            || !obj.y.is_finite()
                            || !obj.rotation.is_finite()
                            || !(0.0..=super::MAX_SIDE as f64).contains(&obj.width)
                            || !(0.0..=super::MAX_SIDE as f64).contains(&obj.height)
                            || obj.tile.is_some_and(|t| !self.valid_tile(&t))
                        {
                            return Err(Invalid("object dimensions or GID"));
                        }
                    }
                    TiledLayer::ObjectGroup {
                        id,
                        name,
                        visible,
                        opacity,
                        offset_x: offsetx,
                        offset_y: offsety,
                        objects,
                        properties,
                    }
                }
                "group" => {
                    let child_layers = nested.ok_or(Invalid("missing group layers"))?;
                    let parsed_children = self.parse_layers(child_layers)?;
                    TiledLayer::Group {
                        id,
                        name,
                        visible,
                        opacity,
                        offset_x: offsetx,
                        offset_y: offsety,
                        layers: parsed_children,
                        properties,
                    }
                }
                _ => return Err(Invalid("unsupported Tiled layer")),
            });
        }
        Ok(layers)
    }
}

/// Imports finite orthogonal maps with embedded atlas tilesets and JSON tile arrays.
pub fn import_tiled_json(bytes: &[u8]) -> Result<ImportedTiledMap, Import2dError> {
    let map: Map = parse(bytes)?;
    if map.orientation != "orthogonal" || map.infinite {
        return Err(Invalid("expected a finite orthogonal map"));
    }
    cells(map.width, map.height)?;
    dimensions(map.tilewidth, map.tileheight)?;
    let mut tilesets = Vec::new();
    let mut next_gid = 1;
    for t in map.tilesets {
        if t.columns == 0 || t.firstgid < next_gid || t.firstgid > 0x0fff_ffff {
            return Err(Invalid("tileset columns or firstgid"));
        }
        let grid = TilesetGrid {
            tile_size: [t.tilewidth, t.tileheight],
            columns: t.columns,
            rows: t.tilecount.div_ceil(t.columns),
            tile_count: t.tilecount,
            margin: t.margin,
            spacing: t.spacing,
        };
        let size = grid.layout()?.atlas_size();
        if t.imagewidth.is_some_and(|w| w != size.x as u32)
            || t.imageheight.is_some_and(|h| h != size.y as u32)
        {
            return Err(Invalid("image dimensions do not match tileset grid"));
        }
        next_gid = t.firstgid + t.tilecount;
        if next_gid > 0x1000_0000 {
            return Err(Invalid("tileset GID range"));
        }
        let animations: Vec<_> = t
            .tiles
            .into_iter()
            .filter_map(|tile| {
                Some(TileAnimationSequence {
                    tile_id: tile.id,
                    frames: tile
                        .animation?
                        .into_iter()
                        .map(|frame| TileAnimationFrame {
                            tile_id: frame.tileid,
                            duration_ms: frame.duration,
                        })
                        .collect(),
                })
            })
            .collect();
        validate_tile_animations(&animations, t.tilecount as usize)
            .map_err(|_| Invalid("invalid Tiled tile animation"))?;
        tilesets.push(TiledTilesetDef {
            animations,
            first_gid: t.firstgid,
            object_alignment: match t.objectalignment.as_deref().unwrap_or("unspecified") {
                "topleft" => [0.0, 0.0],
                "top" => [0.5, 0.0],
                "topright" => [1.0, 0.0],
                "left" => [0.0, 0.5],
                "center" => [0.5, 0.5],
                "right" => [1.0, 0.5],
                "bottomleft" | "unspecified" => [0.0, 1.0],
                "bottom" => [0.5, 1.0],
                "bottomright" => [1.0, 1.0],
                _ => return Err(Invalid("invalid Tiled tileset objectalignment")),
            },
            name: t.name,
            image: t.image,
            grid,
            properties: t.properties,
        });
    }
    let mut ctx = TiledParseCtx {
        map_width: map.width,
        map_height: map.height,
        tilesets: &tilesets,
        seen_layer_ids: BTreeSet::new(),
        seen_object_ids: BTreeSet::new(),
    };
    let layers = ctx.parse_layers(map.layers)?;
    Ok(ImportedTiledMap {
        width: map.width,
        height: map.height,
        tile_width: map.tilewidth,
        tile_height: map.tileheight,
        tilesets,
        layers,
        properties: map.properties,
    })
}
