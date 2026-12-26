//! Shared tile atlas geometry and authored tile set data.

use std::collections::TryReserveError;

use nara_core::{AssetId, UuidIdError, Vec2};

use crate::image::SamplerDescriptor;

#[cfg(feature = "runtime")]
mod sync;
#[cfg(feature = "runtime")]
pub use sync::*;
mod animation;
mod cooked;
pub use animation::{TileAnimationFrame, TileAnimationSequence, validate_tile_animations};
mod rules;
#[cfg(feature = "authoring")]
mod source;
#[cfg(feature = "authoring")]
pub use source::validate_source_len;

pub use rules::{
    MAX_TILE_RULE_CANDIDATES, MAX_TILE_TERRAIN_NAME_BYTES, MAX_TILESET_RULES, MAX_TILESET_TERRAINS,
    TILE_NEIGHBOR_OFFSETS, TileAutotileRule, TileNeighborMatch, TileRuleCandidate, TileRuleLookup,
    TileRuleNeighbors, TileTerrain, TileTerrainId, cardinal_autotile_mask, cardinal_block_edits,
    resolve_cardinal_block_cell, resolve_cardinal_block_grid,
};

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

#[derive(Debug, Clone, PartialEq)]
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
    pub fn with_margin(&self, margin: Vec2) -> Self {
        self.try_with_margin(margin)
            .expect("tile atlas margin must be valid")
    }

    /// Sets the outer margin if the resulting layout is valid.
    #[must_use]
    pub fn try_with_margin(&self, margin: Vec2) -> Option<Self> {
        let mut layout = self.clone();
        layout.margin = margin;
        layout.is_valid().then_some(layout)
    }

    /// Sets the spacing between tiles.
    ///
    /// # Panics
    ///
    /// Panics if the resulting layout is invalid. Use [`Self::try_with_spacing`] for fallible input.
    #[must_use]
    pub fn with_spacing(&self, spacing: Vec2) -> Self {
        self.try_with_spacing(spacing)
            .expect("tile atlas spacing must be valid")
    }

    /// Sets the spacing between tiles if the resulting layout is valid.
    #[must_use]
    pub fn try_with_spacing(&self, spacing: Vec2) -> Option<Self> {
        let mut layout = self.clone();
        layout.spacing = spacing;
        layout.is_valid().then_some(layout)
    }

    #[must_use]
    pub fn atlas_size(&self) -> Vec2 {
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
    pub fn normalized_region(&self, tile: TileIndex) -> Option<TileAtlasRegion> {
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
    pub fn is_valid(&self) -> bool {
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

/// Optional companion surface maps sharing the tile set's atlas layout and UVs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct TileSetMaps {
    pub normal_map: Option<AssetId>,
    pub specular_roughness_map: Option<AssetId>,
    pub mask_map: Option<AssetId>,
}

impl TileSetMaps {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.normal_map.is_none()
            && self.specular_roughness_map.is_none()
            && self.mask_map.is_none()
    }

    pub fn iter(&self) -> impl Iterator<Item = AssetId> {
        [self.normal_map, self.specular_roughness_map, self.mask_map]
            .into_iter()
            .flatten()
    }
}

/// An atlas and its tile definitions, with the image identified by its persistent UUID.
#[derive(Debug, Clone, PartialEq)]
pub struct TileSetAsset {
    pub image: AssetId,
    /// Optional companion normal, specular-roughness, and lighting mask atlases.
    pub maps: TileSetMaps,
    pub layout: TileAtlasLayout,
    pub animations: Vec<TileAnimationSequence>,
    pub sampler: SamplerDescriptor,
    /// Definitions occupy a row-major prefix of the atlas and are indexed by `TileIndex`.
    pub tiles: Vec<TileDefinition>,
    /// Declaration order assigns each terrain its ID.
    pub terrains: Vec<TileTerrain>,
    /// Higher priorities win. Rules of equal priority for a terrain keep declaration order.
    pub rules: Vec<TileAutotileRule>,
}

impl TileSetAsset {
    /// Returns every unique image dependency referenced by this tile set in deterministic order:
    /// albedo first, followed by present companion surface maps (normal, specular-roughness, mask).
    #[must_use]
    pub fn image_dependencies(&self) -> Vec<AssetId> {
        let mut deps = vec![self.image];
        for id in self.maps.iter() {
            if !deps.contains(&id) {
                deps.push(id);
            }
        }
        deps
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TileSetAssetError {
    #[error("tile atlas dimensions, margin, or spacing are invalid")]
    InvalidLayout,
    #[error("invalid tile animation: {0}")]
    InvalidAnimation(&'static str),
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
    layout: &TileAtlasLayout,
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
