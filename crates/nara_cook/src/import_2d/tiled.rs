use super::{
    Import2dError, Invalid, TilesetCompanionMapPaths, TilesetGrid, cells, dimensions, parse,
};
use nara_asset::tilemap::{
    TileAnimationFrame, TileAnimationSequence, TileDefinition, TileGridProjection2d, TileSetAsset,
    TileSetMaps, TileStaggerAxis, TileStaggerIndex, validate_tile_animations,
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
    /// Projection in Tiled's original Y-down coordinate system.
    pub projection: TileGridProjection2d,
    pub infinite: bool,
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
    pub wang_sets: Vec<TiledWangSet>,
    pub first_gid: u32,
    /// Anchor in normalized Tiled coordinates (top left is zero).
    pub object_alignment: [f32; 2],
    pub name: String,
    pub image: Option<String>,
    pub grid: TilesetGrid,
    /// Collision flags indexed by local tile ID.
    pub collisions: BTreeMap<u16, TileDefinition>,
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
        for (&id, &tile) in &self.collisions {
            *asset
                .tiles
                .get_mut(id as usize)
                .ok_or(Invalid("invalid collision tile ID"))? = tile;
        }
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
    #[serde(default, deserialize_with = "points")]
    pub polygon: Option<Vec<[f32; 2]>>,
    #[serde(default, deserialize_with = "points")]
    pub polyline: Option<Vec<[f32; 2]>>,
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
        chunks: Vec<TiledTileChunk>,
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
pub(super) struct Map {
    #[serde(default)]
    pub(super) orientation: serde_json::Value,
    pub(super) staggeraxis: Option<serde_json::Value>,
    pub(super) staggerindex: Option<serde_json::Value>,
    pub(super) hexsidelength: Option<serde_json::Value>,
    #[serde(default)]
    pub(super) infinite: bool,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) tilewidth: u32,
    pub(super) tileheight: u32,
    pub(super) tilesets: Vec<Tileset>,
    pub(super) layers: Vec<Layer>,
    #[serde(default, deserialize_with = "properties")]
    pub(super) properties: TiledProperties,
}

#[derive(Deserialize)]
pub(super) struct Tileset {
    pub(super) firstgid: u32,
    pub(super) objectalignment: Option<String>,
    pub(super) name: String,
    pub(super) image: Option<String>,
    pub(super) tilewidth: u32,
    pub(super) tileheight: u32,
    pub(super) columns: u32,
    pub(super) tilecount: u32,
    pub(super) imagewidth: Option<u32>,
    pub(super) imageheight: Option<u32>,
    #[serde(default)]
    pub(super) margin: u32,
    #[serde(default)]
    pub(super) spacing: u32,
    #[serde(default)]
    pub(super) tiles: Vec<TileMetadata>,
    #[serde(default)]
    pub(super) wangsets: Vec<TiledWangSet>,
    #[serde(default, deserialize_with = "properties")]
    pub(super) properties: TiledProperties,
}

#[derive(Deserialize)]
pub(super) struct TileMetadata {
    #[serde(default, deserialize_with = "properties")]
    pub(super) properties: TiledProperties,
    pub(super) probability: Option<f64>,
    pub(super) id: u16,
    pub(super) animation: Option<Vec<TiledFrame>>,
}

#[derive(Deserialize)]
pub(super) struct TiledFrame {
    pub(super) tileid: u16,
    pub(super) duration: u32,
}

#[derive(Deserialize)]
pub(super) struct Layer {
    #[serde(default)]
    pub(super) id: Option<u32>,
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) name: String,
    #[serde(default = "default_true")]
    pub(super) visible: bool,
    #[serde(default = "default_opacity")]
    pub(super) opacity: f32,
    #[serde(default)]
    pub(super) offsetx: f64,
    #[serde(default)]
    pub(super) offsety: f64,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
    pub(super) data: Option<Vec<TiledTile>>,
    pub(super) chunks: Option<Vec<TiledTileChunk>>,
    pub(super) objects: Option<Vec<TiledObject>>,
    pub(super) layers: Option<Vec<Layer>>,
    #[serde(default, deserialize_with = "properties")]
    pub(super) properties: TiledProperties,
}

struct TiledParseCtx<'a> {
    infinite: bool,
    remaining: usize,
    map_width: u32,
    map_height: u32,
    tilesets: &'a [TiledTilesetDef],
    seen_layer_ids: BTreeSet<u32>,
    seen_object_ids: BTreeSet<u32>,
}

impl TiledParseCtx<'_> {
    fn valid_tile(&self, tile: &TiledTile) -> bool {
        tile.gid == 0 || resolve_gid(self.tilesets, tile.gid).is_some()
    }

    fn validate_tiles(
        &mut self,
        width: u32,
        height: u32,
        tiles: &[TiledTile],
    ) -> Result<(), Import2dError> {
        let count = cells(width, height)?;
        self.remaining = self
            .remaining
            .checked_sub(count)
            .ok_or(Invalid("Tiled cell budget exceeded"))?;
        if tiles.len() != count || !tiles.iter().all(|t| self.valid_tile(t)) {
            return Err(Invalid("tile layer length or GID"));
        }
        Ok(())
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
                chunks,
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
                    let (tiles, chunks) = match (self.infinite, data, chunks) {
                        (false, Some(tiles), None) => {
                            self.validate_tiles(width, height, &tiles)?;
                            (tiles, vec![])
                        }
                        (true, None, Some(chunks)) => {
                            let mut origins = BTreeSet::new();
                            for chunk in &chunks {
                                self.validate_tiles(chunk.width, chunk.height, &chunk.tiles)?;
                                if chunk.x.checked_add(chunk.width as i32 - 1).is_none()
                                    || chunk.y.checked_add(chunk.height as i32 - 1).is_none()
                                    || !origins.insert((chunk.x, chunk.y))
                                {
                                    return Err(Invalid("duplicate or overflowing Tiled chunk"));
                                }
                            }
                            (vec![], chunks)
                        }
                        _ => return Err(Invalid("expected dense tile data or infinite chunks")),
                    };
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
                        chunks,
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
                        if obj.polygon.as_ref().is_some_and(|p| p.len() < 3)
                            || obj.polyline.as_ref().is_some_and(|p| p.len() < 2)
                            || (obj.polygon.is_some() && obj.polyline.is_some())
                            || obj
                                .polygon
                                .iter()
                                .chain(&obj.polyline)
                                .flatten()
                                .flatten()
                                .any(|x| !x.is_finite())
                        {
                            return Err(Invalid("invalid Tiled polygon or polyline"));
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

impl Map {
    fn projection(&self) -> Result<TileGridProjection2d, Import2dError> {
        use TileGridProjection2d::*;
        use TileStaggerAxis::{X, Y};
        let axis = match self.staggeraxis.as_ref().map(serde_json::Value::as_str) {
            None => None,
            Some(Some("x")) => Some(X),
            Some(Some("y")) => Some(Y),
            _ => return Err(Invalid("Tiled staggeraxis must be x or y")),
        };
        let index = match self.staggerindex.as_ref().map(serde_json::Value::as_str) {
            None => None,
            Some(Some("odd")) => Some(TileStaggerIndex::Odd),
            Some(Some("even")) => Some(TileStaggerIndex::Even),
            _ => return Err(Invalid("Tiled staggerindex must be odd or even")),
        };
        let side = match &self.hexsidelength {
            None => 0,
            Some(value) => value
                .as_u64()
                .ok_or(Invalid("Tiled hexsidelength must be a nonnegative integer"))?,
        };
        let hex = match self.orientation.as_str() {
            Some("orthogonal") => return Ok(Orthogonal),
            Some("isometric") => return Ok(IsometricDiamond),
            Some("staggered") => false,
            Some("hexagonal") => true,
            _ => return Err(Invalid("missing or unsupported Tiled orientation")),
        };
        let axis = axis.ok_or(Invalid("missing Tiled staggeraxis"))?;
        let index = index.ok_or(Invalid("missing Tiled staggerindex"))?;
        if !hex {
            return Ok(IsometricStaggered { axis, index });
        }
        let span = if axis == X {
            self.tilewidth
        } else {
            self.tileheight
        };
        if side > u64::from(span) {
            return Err(Invalid(
                "Tiled hexsidelength exceeds tile span on staggeraxis",
            ));
        }
        let hex_side_length = side as f32;
        Ok(match axis {
            X => HexFlat {
                stagger_index: index,
                hex_side_length,
            },
            Y => HexPointy {
                stagger_index: index,
                hex_side_length,
            },
        })
    }
}

/// Imports maps with embedded atlas tilesets and dense or chunked JSON arrays.
pub fn import_tiled_json(bytes: &[u8]) -> Result<ImportedTiledMap, Import2dError> {
    finish_map(parse(bytes)?)
}

pub(super) fn finish_map(map: Map) -> Result<ImportedTiledMap, Import2dError> {
    let projection = map.projection()?;
    if !map.infinite {
        cells(map.width, map.height)?;
    }
    dimensions(map.tilewidth, map.tileheight)?;
    let mut tilesets = Vec::new();
    let mut next_gid = 1;
    for mut t in map.tilesets {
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
        let mut collisions = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for tile in &t.tiles {
            if u32::from(tile.id) >= t.tilecount || !seen.insert(tile.id) {
                return Err(Invalid("duplicate or invalid Tiled tile ID"));
            }
            let flag = |name: &str| match tile.properties.get(name) {
                None => Ok(false),
                Some(TiledPropertyValue::Bool(value)) => Ok(*value),
                _ => Err(Invalid(
                    "Tiled solid and one_way properties must be booleans",
                )),
            };
            let definition = TileDefinition {
                solid: flag("solid")?,
                one_way: flag("one_way")?,
                ..Default::default()
            };
            if definition.solid || definition.one_way {
                collisions.insert(tile.id, definition);
            }
        }
        let weights: BTreeMap<_, _> = t
            .tiles
            .iter()
            .filter_map(|t| Some((u32::from(t.id), t.probability?)))
            .collect();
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
        for set in &mut t.wangsets {
            if set
                .colors
                .iter()
                .any(|c| c.probability.is_some_and(|p| !p.is_finite() || p < 0.0))
            {
                return Err(Invalid("invalid Wang color probability"));
            }
            for tile in &mut set.wang_tiles {
                tile.probability = weights.get(&tile.tile_id).copied();
            }
            let mut ids = BTreeSet::new();
            if set.wang_tiles.iter().any(|tile| {
                tile.tile_id >= t.tilecount
                    || !ids.insert(tile.tile_id)
                    || (!set.colors.is_empty()
                        && tile
                            .wang_id
                            .iter()
                            .any(|&id| id as usize > set.colors.len()))
            }) {
                return Err(Invalid("invalid Wang tile or color index"));
            }
        }
        tilesets.push(TiledTilesetDef {
            wang_sets: t.wangsets,
            collisions,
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
        infinite: map.infinite,
        remaining: super::MAX_ELEMENTS,
        map_width: map.width,
        map_height: map.height,
        tilesets: &tilesets,
        seen_layer_ids: BTreeSet::new(),
        seen_object_ids: BTreeSet::new(),
    };
    let layers = ctx.parse_layers(map.layers)?;
    Ok(ImportedTiledMap {
        projection,
        infinite: map.infinite,
        width: map.width,
        height: map.height,
        tile_width: map.tilewidth,
        tile_height: map.tileheight,
        tilesets,
        layers,
        properties: map.properties,
    })
}

impl ImportedTiledMap {
    /// Resolve a non-empty global ID to its atlas and zero-based local ID.
    pub fn tileset_for_gid(&self, gid: u32) -> Option<(&TiledTilesetDef, u32)> {
        resolve_gid(&self.tilesets, gid)
    }
}

fn resolve_gid(sets: &[TiledTilesetDef], gid: u32) -> Option<(&TiledTilesetDef, u32)> {
    let index = sets.partition_point(|set| set.first_gid <= gid);
    let set = sets.get(index.checked_sub(1)?)?;
    let local = gid.checked_sub(set.first_gid)?;
    (local < set.grid.tile_count).then_some((set, local))
}

#[derive(Debug, Deserialize)]
pub struct TiledTileChunk {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(rename = "data")]
    pub tiles: Vec<TiledTile>,
}

fn points<'de, D: de::Deserializer<'de>>(d: D) -> Result<Option<Vec<[f32; 2]>>, D::Error> {
    #[derive(Deserialize)]
    struct Point {
        x: f32,
        y: f32,
    }
    Ok(Option::<Vec<Point>>::deserialize(d)?
        .map(|points| points.into_iter().map(|p| [p.x, p.y]).collect()))
}

#[derive(Debug, Deserialize)]
pub struct TiledWangSet {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    pub tile: Option<i32>,
    #[serde(default)]
    pub colors: Vec<TiledWangColor>,
    #[serde(rename = "wangtiles", default)]
    pub wang_tiles: Vec<TiledWangTile>,
}
#[derive(Debug, Deserialize)]
pub struct TiledWangColor {
    pub name: String,
    pub color: String,
    pub tile: Option<i32>,
    pub probability: Option<f64>,
}
#[derive(Debug, Deserialize)]
pub struct TiledWangTile {
    /// Selection weight from the tileset's corresponding tile metadata.
    #[serde(skip)]
    pub probability: Option<f64>,
    #[serde(rename = "tileid")]
    pub tile_id: u32,
    /// Clockwise from the north edge, alternating edges and corners.
    #[serde(rename = "wangid")]
    pub wang_id: [u16; 8],
}

/// Map one-based colors to terrain indices. Corner rules require a dual grid.
/// Repeated masks are alternatives in source order. Only exactly representable
/// positive integer tile weights are accepted.
pub fn lower_wang_set_to_nara_rules(
    set: &TiledWangSet,
) -> Result<Vec<nara_asset::tilemap::TileAutotileRule>, Import2dError> {
    use nara_asset::tilemap::{
        MAX_TILE_RULE_CANDIDATES, MAX_TILESET_RULES, MAX_TILESET_TERRAINS, TILE_CHANCE_ALWAYS,
        TileAutotileRule, TileIndex, TileNeighborMatch as Match, TileRuleCandidate,
        TileRuleNeighbors, TileTerrainId,
    };
    let mut masks = BTreeMap::<(u16, [u16; 8]), Vec<TileRuleCandidate>>::new();
    let mut corner_set = match set.kind.as_str() {
        "edge" => Some(false),
        "corner" => Some(true),
        "" | "mixed" => None,
        _ => return Err(Invalid("unsupported Wang set type")),
    };
    for tile in &set.wang_tiles {
        let mut painted = tile.wang_id.iter().enumerate().filter(|(_, v)| **v != 0);
        let Some((first, &color)) = painted.next() else {
            return Err(Invalid("unpainted Wang tile has no terrain"));
        };
        let corners = first % 2 != 0;
        if corner_set
            .replace(corners)
            .is_some_and(|prev| prev != corners)
            || painted.any(|(i, &c)| c != color || i % 2 != first % 2)
        {
            return Err(Invalid(
                "unsupported multi-color or mixed Wang edges and corners",
            ));
        }
        if color as usize > MAX_TILESET_TERRAINS
            || tile.tile_id as usize >= nara_asset::tilemap::MAX_TILESET_TILES
        {
            return Err(Invalid("Wang color or tile out of range"));
        }
        let candidates = masks.entry((color, tile.wang_id)).or_default();
        if candidates.len() >= MAX_TILE_RULE_CANDIDATES {
            return Err(Invalid("too many Wang alternatives"));
        }
        let weight = tile.probability.unwrap_or(1.0);
        if weight < 1.0 || weight != f64::from(weight as u16) {
            return Err(Invalid(
                "Wang tile probability is not a positive u16 weight",
            ));
        }
        candidates.push(TileRuleCandidate {
            tile: TileIndex(tile.tile_id),
            weight: weight as u16,
            transform: Default::default(),
        });
        if masks.len() > MAX_TILESET_RULES {
            return Err(Invalid("too many Wang masks"));
        }
    }
    Ok(masks
        .into_iter()
        .map(|((color, mask), candidates)| {
            let m = mask.map(|v| {
                if v == 0 {
                    Match::DifferentTerrain
                } else {
                    Match::SameTerrain
                }
            });
            let corners = corner_set == Some(true);
            TileAutotileRule {
                terrain: TileTerrainId(color - 1),
                priority: 0,
                layer: 0,
                chance: TILE_CHANCE_ALWAYS,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: corners.then_some([m[5], m[3], m[7], m[1]]),
                neighbors: if corners {
                    TileRuleNeighbors::default()
                } else {
                    TileRuleNeighbors::cardinal(m[0], m[2], m[4], m[6])
                },
                candidates,
            }
        })
        .collect())
}
