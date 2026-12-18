use super::{Import2dError, Invalid, TilesetGrid, cells, dimensions, parse};
use nara_asset::tilemap::TileSetAsset;
use nara_core::AssetId;
use serde::{Deserialize, de};
use std::collections::BTreeMap;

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
    pub name: String,
    pub image: Option<String>,
    pub grid: TilesetGrid,
}

impl TiledTilesetDef {
    pub fn to_tileset_asset(&self, image_id: AssetId) -> Result<TileSetAsset, Import2dError> {
        self.grid.asset(image_id)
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
    #[serde(rename = "gid")]
    pub tile: Option<TiledTile>,
    #[serde(default, deserialize_with = "properties")]
    pub properties: TiledProperties,
}

#[derive(Debug)]
pub enum TiledLayer {
    TileLayer {
        name: String,
        width: u32,
        height: u32,
        tiles: Vec<TiledTile>,
        properties: TiledProperties,
    },
    ObjectGroup {
        name: String,
        objects: Vec<TiledObject>,
        properties: TiledProperties,
    },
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
}

#[derive(Deserialize)]
struct Layer {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    width: Option<u32>,
    height: Option<u32>,
    data: Option<Vec<TiledTile>>,
    objects: Option<Vec<TiledObject>>,
    #[serde(default, deserialize_with = "properties")]
    properties: TiledProperties,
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
        tilesets.push(TiledTilesetDef {
            first_gid: t.firstgid,
            name: t.name,
            image: t.image,
            grid,
        });
    }
    let valid = |tile: &TiledTile| {
        let i = tilesets.partition_point(|t| t.first_gid <= tile.gid);
        tile.gid == 0
            || (i > 0 && tile.gid - tilesets[i - 1].first_gid < tilesets[i - 1].grid.tile_count)
    };
    let mut layers = Vec::new();
    for layer in map.layers {
        let Layer {
            kind,
            name,
            width,
            height,
            data,
            objects,
            properties,
        } = layer;
        layers.push(match kind.as_str() {
            "tilelayer" => {
                let (width, height) = (width.unwrap_or(map.width), height.unwrap_or(map.height));
                let count = cells(width, height)?;
                let tiles = data.ok_or(Invalid("missing tile data"))?;
                if tiles.len() != count || !tiles.iter().all(valid) {
                    return Err(Invalid("tile layer length or GID"));
                }
                TiledLayer::TileLayer {
                    name,
                    width,
                    height,
                    tiles,
                    properties,
                }
            }
            "objectgroup" => {
                let objects = objects.ok_or(Invalid("missing objects"))?;
                for obj in &objects {
                    if !(0.0..=super::MAX_SIDE as f64).contains(&obj.width)
                        || !(0.0..=super::MAX_SIDE as f64).contains(&obj.height)
                        || obj.tile.is_some_and(|t| !valid(&t))
                    {
                        return Err(Invalid("object dimensions or GID"));
                    }
                }
                TiledLayer::ObjectGroup {
                    name,
                    objects,
                    properties,
                }
            }
            _ => return Err(Invalid("unsupported Tiled layer")),
        });
    }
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
