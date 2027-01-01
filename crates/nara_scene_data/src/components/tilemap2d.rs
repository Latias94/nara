use crate::spatial::Transform;
use nara_asset::{
    AssetProductRef,
    tilemap::{
        ResolvedRuleTile, TileGridProjection2d, TileSetAsset, TileSetAssetError, TileTerrainId,
        TileTransform,
    },
};
use nara_core::Vec2;
use nara_ecs::Component;
use nara_reflect::PackedU16;
use nara_reflect::{ComponentCodecError, Schema};
use thiserror::Error;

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

/// A single empty cell. Replace the example tileset reference before cooking.
impl Default for TilemapSource {
    fn default() -> Self {
        Self {
            tileset: AssetProductRef::primary(
                "00000000-0000-4000-8000-000000000003"
                    .parse()
                    .expect("valid example tileset UUID"),
            ),
            tile_size: Vec2::ONE,
            width: 1,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: PackedU16(vec![0]),
            projection: TileGridProjection2d::default(),
        }
    }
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

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.validate()
            .map_err(|err| ComponentCodecError::Message(err.to_string()))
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
        if hex.is_some_and(|(side, span)| !side.is_finite() || side < 0.0 || side > span) {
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
    #[error(
        "hex side length must be finite, non-negative and cannot exceed the tile span on the stagger axis"
    )]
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
