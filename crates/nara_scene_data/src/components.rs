//! Authored scene components with typed runtime codecs.

use nara_asset::{
    AssetProductRef,
    tilemap::{
        ResolvedRuleTile, TileGridProjection2d, TileSetAsset, TileSetAssetError, TileTerrainId,
        TileTransform,
    },
};
use nara_core::{AssetId, Color, Vec2, Vec4};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCapability, ComponentCodecError, ComponentFieldId, ComponentFieldPath,
    ComponentFieldSchema, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueRef, PackedU16, Schema, validate_component_value,
};
use thiserror::Error;

pub use crate::render_assets::{Mesh3d, StandardMaterial};
use crate::spatial::MorphWeights3d;
pub use crate::spatial::{
    AudioListener3d, AudioReverbZone3d, AudioVelocity3d, OriginExempt, RenderOrder2d,
    SpatialAudio3d, StaticTransform, Transform, Visibility,
};
mod asset_links;
mod camera;
mod physics3d;
mod render3d;
mod sprite3d;
mod vfx3d;

pub use crate::spline::{Spline2d, Spline3d};
pub use asset_links::{Links3d, SceneAssetLinkVisitor, SceneAssetLinks};
pub use camera::*;
pub use physics3d::*;
pub use render3d::*;
pub use sprite3d::*;
pub use vfx3d::*;

/// A source quad with linear tint and optional stable texture and material references.
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SpriteSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Sprite",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct SpriteSource {
    #[schema(alias = "Size")]
    pub size: Vec2,
    #[schema(alias = "Tint", color_srgb)]
    pub tint: Color,
    #[schema(alias = "Layer")]
    pub layer: i32,
    #[schema(alias = "PNG Image")]
    pub image: Option<AssetProductRef>,
    /// Sprite material for the 2D renderer. Animation sources carry no material binding.
    #[schema(alias = "Material")]
    pub material: Option<AssetId>,
    /// Linear tangent-space normal texture using the sprite's UVs, with green pointing up.
    #[schema(alias = "Normal Map")]
    pub normal_map: Option<AssetProductRef>,
    #[schema(alias = "Normal Scale")]
    pub normal_scale: f32,
    #[schema(alias = "Flip X")]
    pub flip_x: bool,
    #[schema(alias = "Flip Y")]
    pub flip_y: bool,
    /// Normalized from the quad center, with positive Y up.
    #[schema(default, alias = "Anchor")]
    pub anchor: Option<Vec2>,
    /// Local foot line in scene units, unaffected by UV mirroring.
    #[schema(default, alias = "Y Sort Offset")]
    pub y_sort_offset: Option<f32>,
    /// Normalized atlas (min U, min V, width, height).
    #[schema(default, alias = "Source Rect")]
    pub source_rect: Option<Vec4>,
    /// Children with the same explicit group and no offset share their parent's foot line.
    #[schema(default, alias = "Sort Group")]
    pub sort_group: Option<i32>,
    /// Nine-slice borders in left, right, top, bottom order.
    #[schema(alias = "Slice Borders")]
    pub slice: Option<Vec4>,
    #[schema(alias = "Additive Blend")]
    pub additive: bool,
}

fn valid_uv_rect(r: Vec4) -> bool {
    r.is_finite()
        && r.x >= 0.0
        && r.y >= 0.0
        && r.z > 0.0
        && r.w > 0.0
        && r.x + r.z <= 1.0
        && r.y + r.w <= 1.0
}

impl SpriteSource {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if self.anchor.is_some_and(|v| !v.is_finite())
            || self.y_sort_offset.is_some_and(|v| !v.is_finite())
        {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "anchor",
                "finite sprite anchors",
            ));
        }
        if self.source_rect.is_some_and(|r| !valid_uv_rect(r)) {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "source_rect",
                "a positive UV rectangle within the atlas",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn tint(&self) -> Color {
        self.tint
    }
}

impl Default for SpriteSource {
    fn default() -> Self {
        Self {
            size: Vec2::ONE,
            tint: Color::WHITE,
            layer: 0,
            image: None,
            material: None,
            normal_map: None,
            normal_scale: 1.0,
            flip_x: false,
            flip_y: false,
            anchor: None,
            y_sort_offset: None,
            source_rect: None,
            sort_group: None,
            slice: None,
            additive: false,
        }
    }
}

/// Starts property animation from a stable scene dependency.
#[derive(Component, Schema, Clone, Debug, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.AnimationSource",
    version = 1,
    alias = "Property Animation",
    component_capabilities(scene, inspect, edit)
)]
pub struct AnimationSource {
    #[schema(capabilities(scene, inspect, edit, asset_ref))]
    pub clip: AssetId,
}

/// Selects a named sprite clip from a stable scene dependency.
#[derive(Component, Schema, Clone, Debug, PartialEq, Eq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.SpriteAnimatorSource",
    version = 1,
    alias = "Sprite Animation",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct SpriteAnimatorSource {
    #[schema(capabilities(scene, inspect, edit, asset_ref))]
    pub set: AssetId,
    pub clip: String,
}

/// Optional orientation plane on the same entity as a tilemap. Each row-major nibble
/// stores pre-rotation X/Y flips and two bits of counterclockwise quarter turns.
/// A missing plane or trailing zero words select identity. Tile IDs remain full width.
#[derive(Component, Schema, Debug, Clone, Default, PartialEq)]
#[schema(crate = "nara_reflect", id = "nara.TileOrientations", version = 1)]
pub struct TileOrientations {
    #[schema(default)]
    pub words: PackedU16,
}

impl TileOrientations {
    pub fn set(&mut self, index: usize, flip_x: bool, flip_y: bool, turns: u8) {
        let word = index / 4;
        let shift = (index % 4) * 4;
        let bits = u16::from(TileTransform::from_turns(flip_x, flip_y, turns).nibble());
        if word >= self.words.0.len() {
            if bits == 0 {
                return;
            }
            self.words.0.resize(word + 1, 0);
        }
        let slot = &mut self.words.0[word];
        *slot = (*slot & !(15 << shift)) | (bits << shift);
    }

    #[must_use]
    pub fn get(&self, index: usize) -> (bool, bool, u8) {
        let bits = self.words.0.get(index / 4).copied().unwrap_or(0) >> ((index % 4) * 4);
        let t = TileTransform::from_nibble((bits & 15) as u8).unwrap_or_default();
        (t.flip_h, t.flip_v, t.rotation as u8)
    }

    pub fn validate_for(&self, map: &TilemapSource) -> Result<(), TilemapSourceError> {
        let count = map.cells.0.len();
        if self.words.0.len() > count.div_ceil(4)
            || (count..count.next_multiple_of(4)).any(|i| self.get(i) != (false, false, 0))
        {
            return Err(TilemapSourceError::OrientationBounds);
        }
        Ok(())
    }
}

/// Optional persisted autotile terrain intent on the same entity as a tilemap.
/// Cell zero means no terrain intent (empty or manually placed non-terrain tile);
/// a nonzero cell stores `TileTerrainId(cell - 1)` in the same row-major layout as
/// [`TilemapSource::cells`].
#[derive(Component, Schema, Debug, Clone, Default, PartialEq)]
#[schema(crate = "nara_reflect", id = "nara.TilemapTerrainIntent", version = 1)]
pub struct TilemapTerrainIntent {
    /// Deterministic seed forwarded to [`TileSetAsset::resolve_terrain_grid`].
    #[schema(default)]
    pub seed: u64,
    /// Packed row-major one-based terrain IDs (`0 = None`, `id + 1 = Some(TileTerrainId(id))`).
    #[schema(default)]
    pub cells: PackedU16,
}

impl Eq for TilemapTerrainIntent {}

impl TilemapTerrainIntent {
    /// Allocates an empty terrain intent plane matching `map`'s cell count with `seed`.
    #[must_use]
    pub fn for_map(map: &TilemapSource, seed: u64) -> Self {
        Self {
            seed,
            cells: PackedU16(vec![0; map.cells.0.len()]),
        }
    }

    /// Packs row-major optional terrain IDs into a persistent intent plane.
    ///
    /// # Panics
    ///
    /// Panics if any terrain ID equals `u16::MAX` (cannot be represented as one-based `u16`).
    #[must_use]
    pub fn from_terrains(seed: u64, terrains: &[Option<TileTerrainId>]) -> Self {
        let cells = terrains.iter().copied().map(Self::encode_terrain).collect();
        Self {
            seed,
            cells: PackedU16(cells),
        }
    }

    /// Returns the authored terrain ID at row-major `index`, or `None` if empty or out of bounds.
    #[must_use]
    pub fn terrain_at(&self, index: usize) -> Option<TileTerrainId> {
        self.cells
            .0
            .get(index)
            .copied()
            .and_then(|raw| raw.checked_sub(1))
            .map(TileTerrainId)
    }

    /// Updates the authored terrain ID at row-major `index`.
    ///
    /// # Panics
    ///
    /// Panics if `terrain` has raw ID `u16::MAX` (cannot be represented as one-based `u16`).
    pub fn set_terrain(&mut self, index: usize, terrain: Option<TileTerrainId>) {
        let encoded = Self::encode_terrain(terrain);
        if index >= self.cells.0.len() {
            if encoded == 0 {
                return;
            }
            self.cells.0.resize(index + 1, 0);
        }
        self.cells.0[index] = encoded;
    }

    fn encode_terrain(terrain: Option<TileTerrainId>) -> u16 {
        terrain.map_or(0, |TileTerrainId(id)| {
            id.checked_add(1)
                .expect("tile terrain ID must be less than u16::MAX")
        })
    }

    /// Unpacks all cells into row-major optional terrain IDs for rule solving.
    #[must_use]
    pub fn to_terrain_vec(&self) -> Vec<Option<TileTerrainId>> {
        self.cells
            .0
            .iter()
            .map(|&raw| raw.checked_sub(1).map(TileTerrainId))
            .collect()
    }

    /// Validates that the intent grid length matches `map`'s cell grid.
    pub fn validate_for(&self, map: &TilemapSource) -> Result<(), TilemapSourceError> {
        let expected = map.cells.0.len();
        if self.cells.0.len() != expected {
            return Err(TilemapSourceError::TerrainIntentCellCount {
                expected,
                actual: self.cells.0.len(),
            });
        }
        Ok(())
    }

    /// Validates that every nonzero terrain cell references a terrain defined by the tileset.
    pub fn validate_terrain_indices(&self, terrains: usize) -> Result<(), TilemapSourceError> {
        if let Some((cell, &value)) = self
            .cells
            .0
            .iter()
            .enumerate()
            .find(|(_, value)| usize::from(**value) > terrains)
        {
            return Err(TilemapSourceError::TerrainIndex {
                cell,
                value,
                terrains,
            });
        }
        Ok(())
    }

    /// Resolves all terrain cells against `tileset` using `map`'s dimensions, origin, and
    /// `self.seed`.
    pub fn resolve_grid(
        &self,
        map: &TilemapSource,
        tileset: &TileSetAsset,
    ) -> Result<Vec<Option<ResolvedRuleTile>>, TileSetAssetError> {
        let terrain = self.to_terrain_vec();
        tileset.resolve_terrain_grid(
            &terrain,
            map.width,
            map.height,
            (map.origin_x, map.origin_y),
            self.seed,
        )
    }

    /// Re-resolves packed one-based tile IDs for `map` from this persisted terrain intent,
    /// preserving manual non-terrain tiles where `terrain_at(i)` is `None`.
    pub fn resolve_tilemap(
        &self,
        map: &TilemapSource,
        tileset: &TileSetAsset,
    ) -> Result<Vec<u16>, TileSetAssetError> {
        let resolved = self.resolve_grid(map, tileset)?;
        if resolved.len() != map.cells.0.len() {
            return Err(TileSetAssetError::InvalidTerrainGrid);
        }
        let mut cells = Vec::with_capacity(resolved.len());
        for (tile, &existing) in resolved.into_iter().zip(&map.cells.0) {
            let value = match tile {
                Some(tile) => tile
                    .tile
                    .raw()
                    .checked_add(1)
                    .and_then(|v| u16::try_from(v).ok())
                    .ok_or(TileSetAssetError::InvalidTerrainTile(tile.tile))?,
                None => existing,
            };
            cells.push(value);
        }
        Ok(cells)
    }
}

/// An authored tile grid in row-major order, with rows increasing in local +Y.
/// Cell zero is empty. A nonzero cell selects tile `cell - 1` from the tileset.
#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.TilemapSource",
    validate = Self::validate_schema,
    version = 1,
    alias = "Tilemap"
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TilemapSource {
    #[schema(capabilities(scene, inspect, edit, asset_ref))]
    pub tileset: AssetProductRef,
    /// Size of one tile in scene units, independent of the atlas pixel dimensions.
    pub tile_size: Vec2,
    pub width: u32,
    pub height: u32,
    #[schema(default)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub origin_x: i32,
    #[schema(default)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub origin_y: i32,
    #[schema(default)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub layer: i32,
    #[cfg_attr(feature = "serde", serde(with = "TilemapCells"))]
    pub cells: PackedU16,
    #[schema(default)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub projection: TileGridProjection2d,
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "PackedU16")]
struct TilemapCells(Vec<u16>);

/// Borrowed view of the compact grid and optional per-cell orientation plane.
/// Occupancy, terrain edits and solid collision always use the same one-based IDs.
#[derive(Debug, Clone, Copy)]
pub enum TileGridData<'a> {
    PackedU16(&'a [u16]),
    Oriented {
        cells: &'a [u16],
        orientations: &'a TileOrientations,
    },
}

impl<'a> TileGridData<'a> {
    #[must_use]
    pub fn ids(self) -> &'a [u16] {
        match self {
            Self::PackedU16(cells) | Self::Oriented { cells, .. } => cells,
        }
    }

    #[must_use]
    pub fn orientation(self, index: usize) -> (bool, bool, u8) {
        match self {
            Self::PackedU16(_) => (false, false, 0),
            Self::Oriented { orientations, .. } => orientations.get(index),
        }
    }
}

impl TilemapSource {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.validate()
            .map_err(|error| ComponentCodecError::Message(error.to_string()))
    }

    #[must_use]
    pub fn grid<'a>(&'a self, plane: Option<&'a TileOrientations>) -> TileGridData<'a> {
        let cells = self.cells.0.as_slice();
        match plane {
            None => TileGridData::PackedU16(cells),
            Some(orientations) => TileGridData::Oriented {
                cells,
                orientations,
            },
        }
    }

    pub fn validate(&self) -> Result<(), TilemapSourceError> {
        if !self.tile_size.is_finite() || self.tile_size.min_element() <= 0.0 {
            return Err(TilemapSourceError::TileSize);
        }
        let hex = match self.projection {
            TileGridProjection2d::HexPointy {
                hex_side_length, ..
            } => Some((hex_side_length, self.tile_size.y)),
            TileGridProjection2d::HexFlat {
                hex_side_length, ..
            } => Some((hex_side_length, self.tile_size.x)),
            _ => None,
        };
        if hex.is_some_and(|(side, span)| !side.is_finite() || side > span) {
            return Err(TilemapSourceError::HexSideLength);
        }
        let expected = u64::from(self.width) * u64::from(self.height);
        if self.cells.0.len() as u64 != expected {
            return Err(TilemapSourceError::CellCount {
                expected,
                actual: self.cells.0.len(),
            });
        }
        for (origin, size, step) in [
            (self.origin_x, self.width, self.tile_size.x),
            (self.origin_y, self.height, self.tile_size.y),
        ] {
            let last = i64::from(origin) + i64::from(size.saturating_sub(1));
            if last > i64::from(i32::MAX)
                || !(origin as f32 * step).is_finite()
                || !((last + 1) as f32 * step).is_finite()
            {
                return Err(TilemapSourceError::Bounds);
            }
        }
        Ok(())
    }

    pub fn validate_tile_indices(&self, tiles: usize) -> Result<(), TilemapSourceError> {
        if let Some((cell, &value)) = self
            .cells
            .0
            .iter()
            .enumerate()
            .find(|(_, value)| usize::from(**value) > tiles)
        {
            return Err(TilemapSourceError::TileIndex { cell, value, tiles });
        }
        Ok(())
    }

    /// Converts an occupied or empty cell's row-major index to its local tile coordinates.
    #[must_use]
    pub fn cell_coordinates(&self, index: usize) -> Option<(i32, i32)> {
        let width = self.width as usize;
        if width == 0 || index >= self.cells.0.len() || index / width >= self.height as usize {
            return None;
        }
        let x = i64::from(self.origin_x) + (index % width) as i64;
        let y = i64::from(self.origin_y) + (index / width) as i64;
        Some((i32::try_from(x).ok()?, i32::try_from(y).ok()?))
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TilemapSourceError {
    #[error("tile orientations extend beyond the grid")]
    OrientationBounds,
    #[error("expected {expected} terrain intent cells, found {actual}")]
    TerrainIntentCellCount { expected: usize, actual: usize },
    #[error("cell {cell} selects terrain {value} from a tileset with {terrains} terrains")]
    TerrainIndex {
        cell: usize,
        value: u16,
        terrains: usize,
    },
    #[error("tile size must be finite and positive")]
    TileSize,
    #[error("hex side length must be finite and cannot exceed the tile span on the stagger axis")]
    HexSideLength,
    #[error("expected {expected} tile cells, found {actual}")]
    CellCount { expected: u64, actual: usize },
    #[error("the tile grid exceeds representable coordinates")]
    Bounds,
    #[error("cell {cell} selects tile {value} from a tileset with {tiles} tiles")]
    TileIndex {
        cell: usize,
        value: u16,
        tiles: usize,
    },
}

/// A centered 2D box or circle in local coordinates.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ColliderSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Collider 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct ColliderSource {
    /// Used for a box when `radius` is absent.
    #[schema(alias = "Box Half Extents")]
    pub half_extents: Vec2,
    /// Selects a circle when present.
    #[schema(alias = "Circle Radius")]
    pub radius: Option<f32>,
}

impl ColliderSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        ColliderShapeSource::from(*self).validate()
    }
}
impl ColliderGeometrySource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        self.shape.validate()
    }
}
impl Default for ColliderSource {
    fn default() -> Self {
        Self {
            half_extents: Vec2::splat(0.5),
            radius: None,
        }
    }
}

/// Explicit geometry takes precedence over the compact box/circle on the same entity.
#[derive(Component, Schema, Debug, Default, Clone, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ColliderGeometrySource",
    validate = Self::validate,
    version = 1,
    alias = "Collider Geometry 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct ColliderGeometrySource {
    #[schema(default)]
    pub shape: ColliderShapeSource,
}

#[derive(Debug, Clone, PartialEq, nara_reflect::SchemaValue)]
pub enum ColliderShapeSource {
    #[schema(discriminant = 0)]
    Rect {
        #[schema(default = Vec2::splat(0.5))]
        half_extents: Vec2,
    },
    #[schema(discriminant = 1)]
    Circle {
        #[schema(default = 0.5)]
        radius: f32,
    },
    #[schema(discriminant = 2)]
    Capsule {
        #[schema(default = 0.5)]
        half_height: f32,
        #[schema(default = 0.25)]
        radius: f32,
        #[schema(default)]
        horizontal: bool,
    },
    #[schema(discriminant = 3)]
    Segment {
        #[schema(default = Vec2::NEG_X)]
        a: Vec2,
        #[schema(default = Vec2::X)]
        b: Vec2,
    },
    #[schema(discriminant = 4)]
    Polyline {
        #[schema(default = vec![Vec2::NEG_X, Vec2::Y, Vec2::X])]
        vertices: Vec<Vec2>,
    },
    #[schema(discriminant = 5)]
    ConvexPolygon {
        #[schema(default = vec![Vec2::ZERO, Vec2::X, Vec2::Y])]
        vertices: Vec<Vec2>,
    },
}

impl Default for ColliderShapeSource {
    fn default() -> Self {
        Self::Capsule {
            half_height: 0.5,
            radius: 0.25,
            horizontal: false,
        }
    }
}

impl From<ColliderSource> for ColliderShapeSource {
    fn from(source: ColliderSource) -> Self {
        match source.radius {
            Some(radius) => Self::Circle { radius },
            None => Self::Rect {
                half_extents: source.half_extents,
            },
        }
    }
}

impl ColliderShapeSource {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let positive = |v: f32| v.is_finite() && v > 0.0;
        let edge = |a: Vec2, b: Vec2| positive((b - a).length_squared());
        let valid = match self {
            Self::Rect { half_extents } => {
                half_extents.is_finite() && half_extents.min_element() > 0.0
            }
            Self::Circle { radius } => positive(*radius),
            Self::Capsule {
                half_height,
                radius,
                ..
            } => positive(*half_height) && positive(*radius),
            Self::Segment { a, b } => edge(*a, *b),
            Self::Polyline { vertices } => {
                vertices.len() >= 2 && vertices.windows(2).all(|pair| edge(pair[0], pair[1]))
            }
            Self::ConvexPolygon { vertices } => {
                vertices.len() >= 3 && vertices.iter().all(|p| p.is_finite()) && {
                    let origin = vertices[0].as_dvec2();
                    let offsets = || vertices.iter().map(|p| p.as_dvec2() - origin);
                    offsets()
                        .find(|v| v.length_squared() > 0.0)
                        .is_some_and(|axis| {
                            offsets().any(|v| axis.perp_dot(v).abs() > axis.length() * 1e-9)
                        })
                }
            }
        };
        if !valid {
            return Err(ComponentCodecError::invalid_field(
                "shape",
                "positive finite dimensions, distinct edge endpoints or a non-collinear hull",
            ));
        }
        Ok(())
    }

    /// Scaled outline in local XY. Closed rings omit the repeated end point.
    pub fn outline(&self, scale: Vec2) -> Result<(Vec<Vec2>, bool), ComponentCodecError> {
        let ring = match self.scaled(scale)? {
            Self::Rect { half_extents: h } => {
                vec![-h, Vec2::new(h.x, -h.y), h, Vec2::new(-h.x, h.y)]
            }
            Self::Segment { a, b } => return Ok((vec![a, b], false)),
            Self::Polyline { vertices } => return Ok((vertices, false)),
            Self::ConvexPolygon { vertices } => vertices,
            Self::Circle { radius } => (0..32)
                .map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 32.0) * radius)
                .collect(),
            Self::Capsule {
                half_height,
                radius,
                horizontal,
            } => {
                let axis = if horizontal { Vec2::X } else { Vec2::Y };
                let mut points = Vec::with_capacity(34);
                for end in [axis, -axis] {
                    for i in 0..=16 {
                        let angle = (i as f32 / 16.0 - 0.5) * std::f32::consts::PI;
                        points
                            .push(end * half_height + end.rotate(Vec2::from_angle(angle)) * radius);
                    }
                }
                points
            }
        };
        Ok((ring, true))
    }

    /// Bake local scale once, including reflections of ramps and paths.
    pub fn scaled(&self, scale: Vec2) -> Result<Self, ComponentCodecError> {
        self.validate()?;
        let abs = scale.abs();
        if !abs.is_finite() || abs.min_element() == 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "scale",
                "nonzero finite scale",
            ));
        }
        let shape = match self {
            Self::Rect { half_extents } => Self::Rect {
                half_extents: *half_extents * abs,
            },
            Self::Circle { radius } => Self::Circle {
                radius: radius * abs.max_element(),
            },
            Self::Capsule {
                half_height,
                radius,
                horizontal,
            } => Self::Capsule {
                half_height: half_height * if *horizontal { abs.x } else { abs.y },
                radius: radius * abs.max_element(),
                horizontal: *horizontal,
            },
            Self::Segment { a, b } => Self::Segment {
                a: *a * scale,
                b: *b * scale,
            },
            Self::Polyline { vertices } => Self::Polyline {
                vertices: vertices.iter().map(|p| *p * scale).collect(),
            },
            Self::ConvexPolygon { vertices } => Self::ConvexPolygon {
                vertices: convex_outline(vertices.iter().map(|p| *p * scale).collect()),
            },
        };
        shape.validate()?;
        Ok(shape)
    }
}

fn convex_outline(mut points: Vec<Vec2>) -> Vec<Vec2> {
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    points.dedup();
    let mut hull: Vec<Vec2> = Vec::new();
    for _ in 0..2 {
        let start = hull.len();
        for &p in &points {
            while hull.len() >= start + 2 {
                let a = hull[hull.len() - 2].as_dvec2();
                let b = hull[hull.len() - 1].as_dvec2();
                if (b - a).perp_dot(p.as_dvec2() - a) > 0.0 {
                    break;
                }
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
        points.reverse();
    }
    hull
}

impl Schema for Visibility {
    const COMPONENT_ID: &'static str = "nara.Visibility";

    fn type_schema() -> Result<ComponentSchema, ComponentCodecError> {
        Ok(ComponentSchema::new(
            ComponentTypeId::new(Self::COMPONENT_ID),
            "Visibility",
            ComponentSchemaVersion::ONE,
        )
        .with_postcard_codec()
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::optional_with_default(
            ComponentFieldId::new("mode"),
            "Mode",
            ComponentFieldPath::from_fields(["mode"]),
            ComponentValueKind::String,
            ComponentValue::String("inherited".into()),
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_choices(["inherited", "visible", "hidden"])]))
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        validate_component_value(&Self::type_schema()?, value)?;
        match value.get("mode") {
            None => Ok(Self::Inherited),
            Some(mode) if mode.kind() == ComponentValueKind::Null => Ok(Self::Inherited),
            Some(mode) => {
                Self::from_schema_mode(mode.as_str().ok_or_else(Self::invalid_schema_mode)?)
            }
        }
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([(
            "mode",
            ComponentValue::String(self.schema_mode().into()),
        )]))
    }

    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            let mut bytes = Vec::new();
            nara_reflect::__macro_support::write_postcard_field(&mut bytes, &Some(self.schema_mode().to_owned()), "mode")?;
            Ok(bytes)
        }

        fn decode_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            let mode: Option<String> = nara_reflect::__macro_support::read_postcard_field(&mut bytes, "mode")?;
            nara_reflect::__macro_support::finish_postcard(bytes)?;
            match mode.as_deref() {
                Some(mode) => Self::from_schema_mode(mode),
                None => Ok(Self::Inherited),
            }
        }
    }
}

impl Visibility {
    const fn schema_mode(self) -> &'static str {
        match self {
            Self::Inherited => "inherited",
            Self::Visible => "visible",
            Self::Hidden => "hidden",
        }
    }

    fn from_schema_mode(mode: &str) -> Result<Self, ComponentCodecError> {
        match mode {
            "inherited" => Ok(Self::Inherited),
            "visible" => Ok(Self::Visible),
            "hidden" => Ok(Self::Hidden),
            _ => Err(Self::invalid_schema_mode()),
        }
    }

    fn invalid_schema_mode() -> ComponentCodecError {
        ComponentCodecError::invalid_field("mode", "inherited, visible, or hidden")
    }
}

macro_rules! builtin_components {
    ($visit:ident) => {
        $visit! {
            crate::Tags => native,
            Spline2d => native,
            Spline3d => native,
            Transform => native,
            StaticTransform => native,
            RenderOrder2d => native,
            OriginExempt => native,
            crate::spatial::FloatingOrigin3d => initial,
            crate::spatial::StreamingSource3d => initial,
            crate::spatial::StreamingVolume3d => initial,
            crate::spatial::WorldPartitionGridSource => initial,
            MorphWeights3d => initial,
            Visibility => initial,
            SpriteSource => initial,
            ColliderSource => initial,
            ColliderGeometrySource => initial,
            TilemapSource => native,
            TileOrientations => native,
            TilemapTerrainIntent => native,
            AnimationSource => native,
            SpriteAnimatorSource => native,
            CameraSource => initial,
            SkyboxSource => initial,
            EnvironmentMapSource => native,
            DirectionalLight => initial,
            PointLight => initial,
            SpotLight => initial,
            AmbientLight => initial,
            Fog3dSource => initial,
            ReflectionProbe3dSource => native,
            Mesh3d => native,
            StandardMaterial => native,
            ModelScene3dSource => native,
            Sprite3dSource => initial,
            Billboard3dSource => initial,
            Decal3dSource => initial,
            BladeTrail3dSource => native,
            VfxEffect3dSource => native,
            ParticleEmitter3dSource => initial,
            Trail3dSource => initial,
            RigidBody3d => initial,
            Collider3dSource => initial,
            Sensor3d => initial,
            AudioListener3d => initial,
            AudioReverbZone3d => initial,
            AudioVelocity3d => initial,
            SpatialAudio3d => initial,
            crate::spatial::wind3d::WorldWind3d => initial,
        }
    };
}

/// Runs the owning schema validator for built-ins. Project components use their own catalog.
#[cfg(feature = "cook")]
pub fn validate_builtin_component(
    id: &str,
    value: ComponentValueRef<'_>,
) -> Result<(), ComponentCodecError> {
    macro_rules! validate {
        ($($component:ty => $kind:ident),* $(,)?) => {
            match id {
                $(<$component>::COMPONENT_ID => validate_component_value(<$component>::cached_type_schema()?.as_ref(), value),)*
                _ => Ok(()),
            }
        };
    }
    builtin_components!(validate)
}

/// Built-in metadata with complete creation values for a source document inspector.
pub fn builtin_component_schemas() -> Result<Vec<ComponentSchema>, ComponentCodecError> {
    macro_rules! schemas {
        (@schema $component:ty, native) => { <$component>::type_schema()? };
        (@schema $component:ty, initial) => { schema_with_initial::<$component>()? };
        ($($component:ty => $kind:ident),* $(,)?) => {
            Ok(vec![$(schemas!(@schema $component, $kind)),*])
        };
    }
    builtin_components!(schemas)
}

/// Receives the native component types in the built-in scene schema catalog.
#[cfg(feature = "cooked")]
pub trait BuiltinComponentVisitor {
    type Error;

    fn visit<T: Component + Schema>(&mut self) -> Result<(), Self::Error>;
}

/// Visits the native types used by the built-in scene codecs.
#[cfg(feature = "cooked")]
pub fn visit_builtin_components<V: BuiltinComponentVisitor>(
    visitor: &mut V,
) -> Result<(), V::Error> {
    macro_rules! visit {
        ($($component:ty => $kind:ident),* $(,)?) => {
            $(visitor.visit::<$component>()?;)*
        };
    }
    visitor.visit::<crate::Name>()?;
    builtin_components!(visit);
    Ok(())
}

fn schema_with_initial<T: Schema + Default>() -> Result<ComponentSchema, ComponentCodecError> {
    Ok(T::type_schema()?.with_authoring_initial_value(T::default().encode_component()?))
}
