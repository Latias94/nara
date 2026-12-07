//! Shared tile atlas geometry and authored tile set data.

use std::collections::TryReserveError;

use nara_core::{AssetId, UuidIdError, Vec2};

use crate::image::SamplerDescriptor;

mod cooked;
mod rules;
#[cfg(feature = "runtime")]
mod runtime_loader;
#[cfg(feature = "authoring")]
mod source;

pub use rules::{
    MAX_TILE_RULE_CANDIDATES, MAX_TILE_TERRAIN_NAME_BYTES, MAX_TILESET_RULES, MAX_TILESET_TERRAINS,
    TILE_NEIGHBOR_OFFSETS, TileAutotileRule, TileNeighborMatch, TileRuleCandidate, TileRuleLookup,
    TileRuleNeighbors, TileTerrain, TileTerrainId,
};
#[cfg(feature = "runtime")]
pub use runtime_loader::{TileSetLoader, TileSetLoaderError};

/// Maximum UTF-8 byte length of a `.tileset.ron` document.
pub const MAX_TILESET_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Packed cells reserve zero for empty and store `TileIndex + 1` in a `u16`.
pub const MAX_TILESET_TILES: usize = u16::MAX as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileIndex(pub u32);

impl TileIndex {
    #[must_use]
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileAtlasLayout {
    pub tile_size: Vec2,
    pub columns: u32,
    pub rows: u32,
    pub margin: Vec2,
    pub spacing: Vec2,
}

impl TileAtlasLayout {
    #[must_use]
    pub fn new(tile_size: Vec2, columns: u32, rows: u32) -> Option<Self> {
        let layout = Self {
            tile_size,
            columns,
            rows,
            margin: Vec2::ZERO,
            spacing: Vec2::ZERO,
        };
        layout.is_valid().then_some(layout)
    }

    /// Creates a grid with zero margin and spacing.
    ///
    /// # Panics
    ///
    /// Panics if the tile size, grid dimensions, or resulting atlas size are invalid. Use
    /// [`Self::new`] to validate untrusted input.
    #[must_use]
    pub fn grid(tile_size: Vec2, columns: u32, rows: u32) -> Self {
        Self::new(tile_size, columns, rows).expect("tile atlas layout must be valid")
    }

    /// Sets the outer margin.
    ///
    /// # Panics
    ///
    /// Panics if the resulting layout is invalid. Use [`Self::try_with_margin`] for fallible input.
    #[must_use]
    pub fn with_margin(self, margin: Vec2) -> Self {
        self.try_with_margin(margin)
            .expect("tile atlas margin must be valid")
    }

    /// Sets the outer margin if the resulting layout is valid.
    #[must_use]
    pub fn try_with_margin(mut self, margin: Vec2) -> Option<Self> {
        self.margin = margin;
        self.is_valid().then_some(self)
    }

    /// Sets the spacing between tiles.
    ///
    /// # Panics
    ///
    /// Panics if the resulting layout is invalid. Use [`Self::try_with_spacing`] for fallible input.
    #[must_use]
    pub fn with_spacing(self, spacing: Vec2) -> Self {
        self.try_with_spacing(spacing)
            .expect("tile atlas spacing must be valid")
    }

    /// Sets the spacing between tiles if the resulting layout is valid.
    #[must_use]
    pub fn try_with_spacing(mut self, spacing: Vec2) -> Option<Self> {
        self.spacing = spacing;
        self.is_valid().then_some(self)
    }

    #[must_use]
    pub fn atlas_size(self) -> Vec2 {
        Vec2::new(
            self.margin
                .x
                .mul_add(2.0, self.tile_size.x * self.columns as f32)
                + self.spacing.x * self.columns.saturating_sub(1) as f32,
            self.margin
                .y
                .mul_add(2.0, self.tile_size.y * self.rows as f32)
                + self.spacing.y * self.rows.saturating_sub(1) as f32,
        )
    }

    #[must_use]
    pub fn normalized_region(self, tile: TileIndex) -> Option<TileAtlasRegion> {
        if !self.is_valid() {
            return None;
        }
        let raw = tile.raw();
        let x = raw % self.columns;
        let y = raw / self.columns;
        if y >= self.rows {
            return None;
        }

        let atlas_size = self.atlas_size();
        let min_x = (f64::from(self.margin.x)
            + (f64::from(self.tile_size.x) + f64::from(self.spacing.x)) * f64::from(x))
            / f64::from(atlas_size.x);
        let min_y = (f64::from(self.margin.y)
            + (f64::from(self.tile_size.y) + f64::from(self.spacing.y)) * f64::from(y))
            / f64::from(atlas_size.y);
        let min = Vec2::new(min_x as f32, min_y as f32);
        let size = self.tile_size / atlas_size;
        (min.is_finite() && size.is_finite()).then_some(TileAtlasRegion { min, size })
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        let atlas_size = self.atlas_size();
        self.columns > 0
            && self.rows > 0
            && self.tile_size.is_finite()
            && self.margin.is_finite()
            && self.spacing.is_finite()
            && self.tile_size.x > 0.0
            && self.tile_size.y > 0.0
            && self.margin.x >= 0.0
            && self.margin.y >= 0.0
            && self.spacing.x >= 0.0
            && self.spacing.y >= 0.0
            && (self.tile_size + self.spacing).is_finite()
            && atlas_size.is_finite()
            && atlas_size.x > 0.0
            && atlas_size.y > 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileAtlasRegion {
    pub min: Vec2,
    pub size: Vec2,
}

/// Collision metadata for one atlas cell.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct TileDefinition {
    /// Enables ordinary solid collision when `one_way` is false.
    pub solid: bool,
    /// Selects one-way platform collision regardless of `solid`.
    pub one_way: bool,
    /// Membership bitmask. Zero selects the caller's default for the collision mode.
    /// Callers should use disjoint memberships for solids and one-way platforms.
    pub collision_group: u32,
}

/// An atlas and its tile definitions, with the image identified by its persistent UUID.
#[derive(Debug, Clone, PartialEq)]
pub struct TileSetAsset {
    pub image: AssetId,
    pub layout: TileAtlasLayout,
    pub sampler: SamplerDescriptor,
    /// Definitions occupy a row-major prefix of the atlas and are indexed by `TileIndex`.
    pub tiles: Vec<TileDefinition>,
    /// Declaration order assigns each terrain its ID.
    pub terrains: Vec<TileTerrain>,
    /// Higher priorities win. Rules of equal priority for a terrain keep declaration order.
    pub rules: Vec<TileAutotileRule>,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TileSetAssetError {
    #[error("tile atlas dimensions, margin, or spacing are invalid")]
    InvalidLayout,
    #[error("tile set has {count} definitions, exceeding the {MAX_TILESET_TILES}-tile limit")]
    TooManyTiles { count: usize },
    #[error("tile set has {count} definitions for an atlas with {capacity} cells")]
    TilesExceedAtlas { count: usize, capacity: u64 },
    #[error("invalid tile set terrain rules: {0}")]
    InvalidTerrainRules(&'static str),
    #[error("unknown tile terrain {0:?}")]
    UnknownTerrain(TileTerrainId),
    #[error("terrain tile {0:?} is outside the tile definitions")]
    InvalidTerrainTile(TileIndex),
    #[error("terrain grid dimensions do not match its cell count or exceed the coordinate range")]
    InvalidTerrainGrid,
    #[error("invalid tile set image ID: {0}")]
    InvalidImageId(#[from] UuidIdError),
    #[error("invalid cooked tile set: {0}")]
    InvalidCooked(&'static str),
    #[error("unsupported cooked tile set version {0}")]
    UnsupportedVersion(u16),
    #[error("could not allocate cooked tile set data: {0}")]
    Capacity(#[from] TryReserveError),
    #[cfg(feature = "authoring")]
    #[error("tile set source exceeds the {MAX_TILESET_SOURCE_BYTES}-byte limit")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("invalid tile set source: {0}")]
    Ron(#[from] ron::error::SpannedError),
}

fn validate_layout_and_count(
    layout: TileAtlasLayout,
    count: usize,
) -> Result<(), TileSetAssetError> {
    if !layout.is_valid() {
        return Err(TileSetAssetError::InvalidLayout);
    }
    if count > MAX_TILESET_TILES {
        return Err(TileSetAssetError::TooManyTiles { count });
    }
    let capacity = u64::from(layout.columns) * u64::from(layout.rows);
    if count as u64 > capacity {
        return Err(TileSetAssetError::TilesExceedAtlas { count, capacity });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_layout_builders_validate_margin_and_spacing() {
        let grid = TileAtlasLayout::new(Vec2::new(4.0, 8.0), 3, 2).unwrap();
        let margin = Vec2::new(1.0, 2.0);
        let spacing = Vec2::new(2.0, 1.0);
        let layout = grid
            .try_with_margin(margin)
            .unwrap()
            .try_with_spacing(spacing)
            .unwrap();
        assert_eq!(layout, grid.with_margin(margin).with_spacing(spacing));
        assert_eq!(layout.atlas_size(), Vec2::new(18.0, 21.0));

        for invalid in [-1.0, f32::NAN, f32::INFINITY, f32::MAX] {
            assert!(grid.try_with_margin(Vec2::new(0.0, invalid)).is_none());
            // Three columns overflow the atlas extent for MAX spacing.
            assert!(grid.try_with_spacing(Vec2::new(invalid, 0.0)).is_none());
        }
    }

    #[test]
    fn atlas_layout_rejects_stride_overflow_even_with_one_tile() {
        let grid = TileAtlasLayout::new(Vec2::splat(f32::MAX), 1, 1).unwrap();
        assert!(grid.try_with_spacing(Vec2::splat(f32::MAX)).is_none());
    }

    #[test]
    fn normalized_region_stays_finite_when_f32_offset_product_would_overflow() {
        let layout = TileAtlasLayout::new(Vec2::new(f32::from_bits(0x722aaaaa), 1.0), 21, 1)
            .unwrap()
            .try_with_spacing(Vec2::new(f32::from_bits(0x7d4cccca), 0.0))
            .unwrap();
        let region = layout.normalized_region(TileIndex(20)).unwrap();
        assert!(region.min.is_finite() && region.size.is_finite());
        assert!(region.min.x <= 1.0 && region.min.x >= 0.0);
    }
}
