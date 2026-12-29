use std::cmp::Reverse;

mod grid;
mod lookup;
mod transform;

pub use grid::ResolvedAutoLayer;
pub use lookup::TileRuleLookup;

use nara_core::DeterministicRng;

use super::{TileDefinition, TileIndex, TileSetAsset, TileSetAssetError};
use TileSetAssetError::InvalidTerrainRules;

pub const MAX_TILESET_TERRAINS: usize = 4096;
pub const MAX_TILE_TERRAIN_NAME_BYTES: usize = 128;
pub const MAX_TILESET_RULES: usize = 16_384;
/// Maximum number of distinct oriented masks across all declarations.
pub const MAX_EXPANDED_TILESET_RULES: usize = 65_536;
pub const MAX_TILE_RULE_CANDIDATES: usize = 64;

pub const MAX_TILE_AUTO_LAYERS: usize = 256;
pub const MAX_TILE_EXTRA_NEIGHBORS: usize = 16;
pub const MAX_TILE_RULE_RADIUS: i8 = 3;
pub const TILE_CHANCE_ALWAYS: u16 = 10_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum TileRotation {
    #[default]
    None = 0,
    Ccw90 = 1,
    Ccw180 = 2,
    Ccw270 = 3,
}

/// Local horizontal/vertical flips precede counterclockwise quarter turns.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct TileTransform {
    pub flip_h: bool,
    pub flip_v: bool,
    pub rotation: TileRotation,
}
impl TileTransform {
    pub const IDENTITY: Self = Self {
        flip_h: false,
        flip_v: false,
        rotation: TileRotation::None,
    };
    #[must_use]
    pub const fn from_turns(flip_h: bool, flip_v: bool, turns: u8) -> Self {
        Self {
            flip_h,
            flip_v,
            rotation: match turns & 3 {
                1 => TileRotation::Ccw90,
                2 => TileRotation::Ccw180,
                3 => TileRotation::Ccw270,
                _ => TileRotation::None,
            },
        }
    }
    #[must_use]
    pub const fn nibble(self) -> u8 {
        self.flip_h as u8 | ((self.flip_v as u8) << 1) | ((self.rotation as u8) << 2)
    }
    #[must_use]
    pub const fn from_nibble(bits: u8) -> Option<Self> {
        if bits > 15 {
            return None;
        }
        Some(Self::from_turns(bits & 1 != 0, bits & 2 != 0, bits >> 2))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum TileGridTopology {
    #[default]
    Standard = 0,
    DualGrid = 1,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum TileRuleSymmetry {
    #[default]
    None = 0,
    MirrorX = 1,
    MirrorY = 2,
    MirrorXY = 3,
    Rotate4 = 4,
    All8 = 5,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TerrainGroupMask(pub u32);

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TileAutoLayerDef {
    pub id: u16,
    pub name: String,
    #[cfg_attr(feature = "serde", serde(default))]
    pub topology: TileGridTopology,
    #[cfg_attr(feature = "serde", serde(default))]
    pub z_order_offset: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedRuleTile {
    pub tile: TileIndex,
    pub transform: TileTransform,
}
impl From<TileIndex> for ResolvedRuleTile {
    fn from(tile: TileIndex) -> Self {
        Self {
            tile,
            transform: TileTransform::IDENTITY,
        }
    }
}

/// Grid offsets in N, NE, E, SE, S, SW, W, NW order. North is positive Y.
pub const TILE_NEIGHBOR_OFFSETS: [(i32, i32); 8] = [
    (0, 1),
    (1, 1),
    (1, 0),
    (1, -1),
    (0, -1),
    (-1, -1),
    (-1, 0),
    (-1, 1),
];

/// Index into the tileset's terrain list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileTerrainId(pub u16);

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TileTerrain {
    pub name: String,
    pub default_tile: TileIndex,
    #[cfg_attr(feature = "serde", serde(default))]
    pub group_mask: TerrainGroupMask,
    /// Authoritative logical collision, independent of visual candidates.
    #[cfg_attr(feature = "serde", serde(default))]
    pub collision: TileDefinition,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TileNeighborMatch {
    #[default]
    Any,
    SameTerrain,
    /// An empty cell or a cell of another terrain.
    DifferentTerrain,
    Empty,
    Terrain(TileTerrainId),
    NotEmpty,
    Group(TerrainGroupMask),
    NotGroup(TerrainGroupMask),
}

impl TileNeighborMatch {
    fn matches(
        self,
        terrain: TileTerrainId,
        cell: Option<TileTerrainId>,
        terrains: &[TileTerrain],
    ) -> bool {
        match self {
            Self::Any => true,
            Self::SameTerrain => cell == Some(terrain),
            Self::DifferentTerrain => cell != Some(terrain),
            Self::Empty => cell.is_none(),
            Self::Terrain(id) => cell == Some(id),
            Self::NotEmpty => cell.is_some(),
            Self::Group(mask) => cell
                .and_then(|id| terrains.get(usize::from(id.0)))
                .is_some_and(|t| t.group_mask.0 & mask.0 != 0),
            Self::NotGroup(mask) => !Self::Group(mask).matches(terrain, cell, terrains),
        }
    }
}

/// An eight-neighbor rule mask. Omitted directions in RON match any cell.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct TileRuleNeighbors {
    pub n: TileNeighborMatch,
    pub ne: TileNeighborMatch,
    pub e: TileNeighborMatch,
    pub se: TileNeighborMatch,
    pub s: TileNeighborMatch,
    pub sw: TileNeighborMatch,
    pub w: TileNeighborMatch,
    pub nw: TileNeighborMatch,
}

impl TileRuleNeighbors {
    #[must_use]
    pub const fn new([n, ne, e, se, s, sw, w, nw]: [TileNeighborMatch; 8]) -> Self {
        Self {
            n,
            ne,
            e,
            se,
            s,
            sw,
            w,
            nw,
        }
    }

    #[must_use]
    pub const fn as_array(self) -> [TileNeighborMatch; 8] {
        [
            self.n, self.ne, self.e, self.se, self.s, self.sw, self.w, self.nw,
        ]
    }

    /// Matches the four cardinal directions and ignores diagonals.
    #[must_use]
    pub const fn cardinal(
        n: TileNeighborMatch,
        e: TileNeighborMatch,
        s: TileNeighborMatch,
        w: TileNeighborMatch,
    ) -> Self {
        use TileNeighborMatch::Any;
        Self::new([n, Any, e, Any, s, Any, w, Any])
    }

    /// Builds a blob rule from same-terrain bits, with North at bit zero. A diagonal
    /// constrains the rule only when both adjacent cardinal directions connect.
    #[must_use]
    pub fn blob(mask: u8) -> Self {
        use TileNeighborMatch::{Any, DifferentTerrain, SameTerrain};
        let connected = |index| mask & (1u8 << index) != 0;
        Self::new(std::array::from_fn(|index| {
            if index % 2 != 0 && !(connected(index - 1) && connected((index + 1) % 8)) {
                Any
            } else if connected(index) {
                SameTerrain
            } else {
                DifferentTerrain
            }
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TileRuleCandidate {
    pub tile: TileIndex,
    pub weight: u16,
    #[cfg_attr(feature = "serde", serde(default))]
    pub transform: TileTransform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TileAutotileRule {
    pub terrain: TileTerrainId,
    pub priority: i16,
    #[cfg_attr(feature = "serde", serde(default))]
    pub layer: u16,
    /// Probability in basis points. The roll uses the seed, layer, signed position
    /// and declaration index within the layer (per terrain for standard grids).
    /// Reordering competing declarations can therefore change the scatter.
    #[cfg_attr(feature = "serde", serde(default = "always"))]
    pub chance: u16,
    #[cfg_attr(feature = "serde", serde(default))]
    pub symmetry: TileRuleSymmetry,
    /// Additional logical offsets relative to the integer visual anchor in either topology.
    #[cfg_attr(feature = "serde", serde(default))]
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::source::bounded_list::<_, _, MAX_TILE_EXTRA_NEIGHBORS>")
    )]
    pub extra_neighbors: Vec<([i8; 2], TileNeighborMatch)>,
    /// Dual-grid constraints in SW, SE, NW, NE order. Omission leaves all corners free.
    #[cfg_attr(feature = "serde", serde(default))]
    pub dual_corners: Option<[TileNeighborMatch; 4]>,
    /// Standard-grid constraints centered on the painted cell.
    #[cfg_attr(feature = "serde", serde(default))]
    pub neighbors: TileRuleNeighbors,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::source::read_candidates")
    )]
    pub candidates: Vec<TileRuleCandidate>,
}

#[cfg(feature = "serde")]
fn always() -> u16 {
    TILE_CHANCE_ALWAYS
}

impl TileAutotileRule {
    pub(super) const fn order(&self) -> (TileTerrainId, Reverse<i16>) {
        (self.terrain, Reverse(self.priority))
    }

    fn choose(&self, seed: u64) -> Option<ResolvedRuleTile> {
        if let [only] = self.candidates.as_slice() {
            return Some(ResolvedRuleTile {
                tile: only.tile,
                transform: only.transform,
            });
        }
        let total = self
            .candidates
            .iter()
            .map(|entry| u32::from(entry.weight))
            .sum();
        let mut offset = DeterministicRng::from_seed(seed).next_u32_bounded(total);
        for candidate in &self.candidates {
            let weight = u32::from(candidate.weight);
            if offset < weight {
                return Some(ResolvedRuleTile {
                    tile: candidate.tile,
                    transform: candidate.transform,
                });
            }
            offset -= weight;
        }
        None
    }
}

impl TileSetAsset {
    // Unconditional implicit-layer rules have a canonical NTLS order. Explicit layers
    // can have cross-terrain ties and chance uses the original declaration ordinal.
    pub(super) fn canonical_rule_order(&self) -> bool {
        self.auto_layers.is_empty() && self.rules.iter().all(|r| r.chance == TILE_CHANCE_ALWAYS)
    }

    pub(super) fn validate_rule_data(&self) -> Result<(), TileSetAssetError> {
        validate_rule_counts(self.terrains.len(), self.rules.len())?;
        if self.auto_layers.len() > MAX_TILE_AUTO_LAYERS {
            return Err(InvalidTerrainRules("too many auto layers"));
        }
        let mut layers = std::collections::BTreeMap::new();
        if self.auto_layers.is_empty() {
            layers.insert(0, TileGridTopology::Standard);
        }
        for layer in &self.auto_layers {
            validate_name(layer.name.len())?;
            if layers.insert(layer.id, layer.topology).is_some() {
                return Err(InvalidTerrainRules("duplicate auto layer ID"));
            }
        }
        for terrain in &self.terrains {
            validate_name(terrain.name.len())?;
            validate_tile(terrain.default_tile, self.tiles.len())?;
        }
        for rule in &self.rules {
            let topology = layers
                .get(&rule.layer)
                .ok_or(InvalidTerrainRules("unknown auto layer"))?;
            if rule.dual_corners.is_some() && *topology != TileGridTopology::DualGrid {
                return Err(InvalidTerrainRules("corners require a dual grid"));
            }
            if rule.chance > TILE_CHANCE_ALWAYS
                || rule.extra_neighbors.len() > MAX_TILE_EXTRA_NEIGHBORS
            {
                return Err(InvalidTerrainRules(
                    "chance or extra neighbor count out of range",
                ));
            }
            if rule.extra_neighbors.iter().any(|(offset, _)| {
                offset
                    .iter()
                    .any(|v| !(-MAX_TILE_RULE_RADIUS..=MAX_TILE_RULE_RADIUS).contains(v))
            }) {
                return Err(InvalidTerrainRules("neighbor offset out of range"));
            }
            for &constraint in rule
                .extra_neighbors
                .iter()
                .map(|(_, m)| m)
                .chain(rule.dual_corners.iter().flatten())
            {
                if let TileNeighborMatch::Terrain(id) = constraint {
                    validate_terrain_id(id, self.terrains.len())?;
                }
            }
            validate_rule_header(
                rule.terrain,
                rule.neighbors,
                rule.candidates.len(),
                self.terrains.len(),
            )?;
            for &candidate in &rule.candidates {
                validate_candidate(candidate, self.tiles.len())?;
            }
        }
        lookup::validate_expansion_budget(&self.rules, &layers)
    }
}

pub(super) fn validate_rule_counts(terrains: usize, rules: usize) -> Result<(), TileSetAssetError> {
    if terrains > MAX_TILESET_TERRAINS || rules > MAX_TILESET_RULES {
        return Err(InvalidTerrainRules("too many terrains or rules"));
    }
    Ok(())
}

pub(super) fn validate_name(bytes: usize) -> Result<(), TileSetAssetError> {
    if !(1..=MAX_TILE_TERRAIN_NAME_BYTES).contains(&bytes) {
        return Err(InvalidTerrainRules("terrain name length is out of range"));
    }
    Ok(())
}

pub(super) fn validate_terrain_id(
    id: TileTerrainId,
    count: usize,
) -> Result<(), TileSetAssetError> {
    if usize::from(id.0) >= count {
        return Err(TileSetAssetError::UnknownTerrain(id));
    }
    Ok(())
}

pub(super) fn validate_tile(tile: TileIndex, count: usize) -> Result<(), TileSetAssetError> {
    if tile.raw() as usize >= count {
        return Err(TileSetAssetError::InvalidTerrainTile(tile));
    }
    Ok(())
}

pub(super) fn validate_rule_header(
    terrain: TileTerrainId,
    neighbors: TileRuleNeighbors,
    count: usize,
    terrains: usize,
) -> Result<(), TileSetAssetError> {
    validate_terrain_id(terrain, terrains)?;
    for neighbor in neighbors.as_array() {
        if let TileNeighborMatch::Terrain(id) = neighbor {
            validate_terrain_id(id, terrains)?;
        }
    }
    if !(1..=MAX_TILE_RULE_CANDIDATES).contains(&count) {
        return Err(InvalidTerrainRules("candidate count is out of range"));
    }
    Ok(())
}

pub(super) fn validate_candidate(
    candidate: TileRuleCandidate,
    count: usize,
) -> Result<(), TileSetAssetError> {
    validate_tile(candidate.tile, count)?;
    if candidate.weight == 0 {
        return Err(InvalidTerrainRules("candidate weight must be positive"));
    }
    Ok(())
}

/// Builds a 4-way cardinal bitmask in N (1), E (2), S (4), W (8) bit order.
#[must_use]
pub const fn cardinal_autotile_mask(north: bool, east: bool, south: bool, west: bool) -> u8 {
    north as u8 | ((east as u8) << 1) | ((south as u8) << 2) | ((west as u8) << 3)
}

// Rows grow along local +Y (north). Never wrap east/west across row boundaries.
fn cardinal_neighbors(index: usize, width: usize, len: usize) -> [Option<usize>; 4] {
    [
        index.checked_add(width).filter(|&n| n < len),
        (!(index + 1).is_multiple_of(width) && index + 1 < len).then_some(index + 1),
        index.checked_sub(width),
        (!index.is_multiple_of(width)).then(|| index - 1),
    ]
}

fn cardinal_block_tile(cells: &[u16], width: usize, index: usize, base: u16, last: u16) -> u16 {
    let [n, e, s, w] = cardinal_neighbors(index, width, cells.len())
        .map(|neighbor| neighbor.is_some_and(|j| (base..=last).contains(&cells[j])));
    base.saturating_add(u16::from(cardinal_autotile_mask(n, e, s, w)))
        .min(last)
}

/// Applies one 4-way cardinal block paint/erase to a one-based grid and updates its 4 neighbors.
pub fn resolve_cardinal_block_cell(
    cells: &mut [u16],
    width: usize,
    target: usize,
    base: u16,
    limit: u16,
    erase: bool,
) -> bool {
    cardinal_block_edits(cells, width, target, base, limit, erase) != [None; 5]
}

/// Applies a cardinal edit and reports only changed indices in target, N, E, S, W order.
pub fn cardinal_block_edits(
    cells: &mut [u16],
    width: usize,
    target: usize,
    base: u16,
    limit: u16,
    erase: bool,
) -> [Option<usize>; 5] {
    if width == 0 || target >= cells.len() || (!erase && (base == 0 || base > limit)) {
        return [None; 5];
    }
    let last = base.saturating_add(15).min(limit);
    let [n, e, s, w] = cardinal_neighbors(target, width, cells.len());
    [Some(target), n, e, s, w].map(|index| {
        let i = index?;
        if i != target && (base == 0 || !(base..=last).contains(&cells[i])) {
            return None;
        }
        let tile = if i == target && erase {
            0
        } else {
            cardinal_block_tile(cells, width, i, base, last)
        };
        (std::mem::replace(&mut cells[i], tile) != tile).then_some(i)
    })
}

/// Re-resolves every cell in `base..=base + 15` (clamped to `limit`) in a one-based grid.
pub fn resolve_cardinal_block_grid(cells: &mut [u16], width: usize, base: u16, limit: u16) -> bool {
    if width == 0 || base == 0 || base > limit {
        return false;
    }
    let last = base.saturating_add(15).min(limit);
    let mut changed = false;
    for i in 0..cells.len() {
        if (base..=last).contains(&cells[i]) {
            let tile = cardinal_block_tile(cells, width, i, base, last);
            changed |= std::mem::replace(&mut cells[i], tile) != tile;
        }
    }
    changed
}
