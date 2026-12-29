use std::{borrow::Cow, cmp::Reverse};

use nara_core::DeterministicRng;

use super::{TileDefinition, TileIndex, TileSetAsset, TileSetAssetError};
use TileSetAssetError::InvalidTerrainRules;

pub const MAX_TILESET_TERRAINS: usize = 4096;
pub const MAX_TILE_TERRAIN_NAME_BYTES: usize = 128;
pub const MAX_TILESET_RULES: usize = 16_384;
pub const MAX_TILE_RULE_CANDIDATES: usize = 64;

pub const MAX_TILE_AUTO_LAYERS: usize = 256;
pub const MAX_TILE_EXTRA_NEIGHBORS: usize = 16;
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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

    fn matches(
        self,
        terrain: TileTerrainId,
        cells: [Option<TileTerrainId>; 8],
        terrains: &[TileTerrain],
    ) -> bool {
        self.as_array()
            .into_iter()
            .zip(cells)
            .all(|(constraint, cell)| constraint.matches(terrain, cell, terrains))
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
    /// Probability in basis points.
    #[cfg_attr(feature = "serde", serde(default = "always"))]
    pub chance: u16,
    #[cfg_attr(feature = "serde", serde(default))]
    pub symmetry: TileRuleSymmetry,
    #[cfg_attr(feature = "serde", serde(default))]
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::source::bounded_list::<_, _, MAX_TILE_EXTRA_NEIGHBORS>")
    )]
    pub extra_neighbors: Vec<([i8; 2], TileNeighborMatch)>,
    /// SW, SE, NW, NE in logical grid coordinates.
    #[cfg_attr(feature = "serde", serde(default))]
    pub dual_corners: Option<[TileNeighborMatch; 4]>,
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
    // Only unconditional layer-zero masks are evaluated until the multi-layer solver lands.
    fn matches(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        terrains: &[TileTerrain],
    ) -> bool {
        self.layer == 0
            && self.chance == TILE_CHANCE_ALWAYS
            && self.extra_neighbors.is_empty()
            && self.dual_corners.is_none()
            && self.neighbors.matches(terrain, neighbors, terrains)
    }
    pub(super) const fn order(&self) -> (TileTerrainId, Reverse<i16>) {
        (self.terrain, Reverse(self.priority))
    }

    fn choose(&self, seed: u64) -> Option<ResolvedRuleTile> {
        if self.candidates.len() > MAX_TILE_RULE_CANDIDATES {
            return None;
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

/// Indexed rule data for repeated solves against one tileset revision. The index preserves
/// declaration order for equal priorities, even for code-authored, unsorted rule lists.
#[derive(Debug, PartialEq, Eq)]
pub struct TileRuleLookup<'a> {
    terrains: Cow<'a, [TileTerrain]>,
    layers: Cow<'a, [TileAutoLayerDef]>,
    rules: Cow<'a, [TileAutotileRule]>,
    order: Vec<usize>,
    offsets: Vec<usize>,
}

impl TileRuleLookup<'_> {
    /// Retains the rule data independently of the original asset slot.
    #[must_use]
    pub fn into_owned(self) -> TileRuleLookup<'static> {
        TileRuleLookup {
            layers: Cow::Owned(self.layers.into_owned()),
            terrains: Cow::Owned(self.terrains.into_owned()),
            rules: Cow::Owned(self.rules.into_owned()),
            order: self.order,
            offsets: self.offsets,
        }
    }

    /// Checks whether the indexed terrain definitions and rules still match this tileset.
    #[must_use]
    pub fn matches_tileset(&self, tileset: &TileSetAsset) -> bool {
        self.layers.as_ref() == tileset.auto_layers
            && self.terrains.as_ref() == tileset.terrains
            && self.rules.as_ref() == tileset.rules
    }

    #[must_use]
    pub fn contains_terrain(&self, terrain: TileTerrainId) -> bool {
        usize::from(terrain.0) < self.terrains.len()
    }

    #[must_use]
    pub fn resolve_rule_tile(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        seed: u64,
    ) -> Option<ResolvedRuleTile> {
        let index = usize::from(terrain.0);
        let default = self.terrains.get(index)?.default_tile;
        let rules = &self.order[self.offsets[index]..self.offsets[index + 1]];
        Some(
            rules
                .iter()
                .map(|&index| &self.rules[index])
                .find(|rule| rule.matches(terrain, neighbors, &self.terrains))
                .and_then(|rule| rule.choose(seed))
                .unwrap_or_else(|| default.into()),
        )
    }

    #[must_use]
    pub fn resolve_rule_tile_at(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        coordinate: (i32, i32),
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.resolve_rule_tile(terrain, neighbors, coordinate_seed(coordinate, layer_seed))
    }
}

fn coordinate_seed((x, y): (i32, i32), layer_seed: u64) -> u64 {
    layer_seed ^ (u64::from(x as u32) << 32 | u64::from(y as u32))
}

impl TileSetAsset {
    /// Builds a per-terrain index once for a batch of rule queries.
    pub fn rule_lookup(&self) -> Result<TileRuleLookup<'_>, TileSetAssetError> {
        validate_rule_counts(self.terrains.len(), self.rules.len())?;
        let mut order = Vec::new();
        order.try_reserve_exact(self.rules.len())?;
        order.extend(0..self.rules.len());
        order.sort_unstable_by_key(|&index| (self.rules[index].order(), index));
        let mut offsets = Vec::new();
        offsets.try_reserve_exact(self.terrains.len() + 1)?;
        offsets.resize(self.terrains.len() + 1, 0);
        for rule in &self.rules {
            if let Some(count) = offsets.get_mut(usize::from(rule.terrain.0) + 1) {
                *count += 1;
            }
        }
        for index in 1..offsets.len() {
            offsets[index] += offsets[index - 1];
        }
        Ok(TileRuleLookup {
            layers: Cow::Borrowed(&self.auto_layers),
            terrains: Cow::Borrowed(&self.terrains),
            rules: Cow::Borrowed(&self.rules),
            order,
            offsets,
        })
    }

    /// Resolves the highest-priority matching rule for a known terrain. Equal priorities
    /// use declaration order. Candidate order determines the weighted intervals.
    /// For repeated queries, use [`Self::rule_lookup`].
    #[must_use]
    pub fn resolve_rule_tile(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        seed: u64,
    ) -> Option<ResolvedRuleTile> {
        let default = self.terrains.get(usize::from(terrain.0))?.default_tile;
        let best = self
            .rules
            .iter()
            .filter(|rule| {
                rule.terrain == terrain && rule.matches(terrain, neighbors, &self.terrains)
            })
            .min_by_key(|rule| Reverse(rule.priority));
        Some(
            best.and_then(|rule| rule.choose(seed))
                .unwrap_or_else(|| default.into()),
        )
    }

    /// Resolves a tile using a stable seed for this signed grid coordinate within a layer.
    #[must_use]
    pub fn resolve_rule_tile_at(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        coordinate: (i32, i32),
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.resolve_rule_tile(terrain, neighbors, coordinate_seed(coordinate, layer_seed))
    }

    /// Resolves a row-major grid in increasing X and Y from `origin`. Positions beyond the
    /// grid are empty. Unknown terrain IDs are errors, and empty input cells stay empty.
    pub fn resolve_terrain_grid(
        &self,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: (i32, i32),
        layer_seed: u64,
    ) -> Result<Vec<Option<ResolvedRuleTile>>, TileSetAssetError> {
        self.resolve_terrain_grid_with_halo(cells, width, height, origin, layer_seed, |_, _| None)
    }

    /// Resolves a row-major grid from `origin`, querying `outer_neighbor` at signed world
    /// coordinates `(x, y)` for the 1-cell border halo. Unknown terrains error; empty cells stay empty.
    pub fn resolve_terrain_grid_with_halo(
        &self,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: (i32, i32),
        layer_seed: u64,
        mut outer_neighbor: impl FnMut(i32, i32) -> Option<TileTerrainId>,
    ) -> Result<Vec<Option<ResolvedRuleTile>>, TileSetAssetError> {
        if usize::try_from(u64::from(width) * u64::from(height)).ok() != Some(cells.len()) {
            return Err(TileSetAssetError::InvalidTerrainGrid);
        }
        if cells.is_empty() {
            return Ok(Vec::new());
        }
        if i64::from(origin.0) + i64::from(width) - 1 > i64::from(i32::MAX)
            || i64::from(origin.1) + i64::from(height) - 1 > i64::from(i32::MAX)
        {
            return Err(TileSetAssetError::InvalidTerrainGrid);
        }
        for terrain in cells.iter().flatten() {
            validate_terrain_id(*terrain, self.terrains.len())?;
        }
        let rules = self.rule_lookup()?;
        let mut resolved = Vec::new();
        resolved.try_reserve_exact(cells.len())?;
        let (w, h) = (i64::from(width), i64::from(height));
        for (index, &terrain) in cells.iter().enumerate() {
            let Some(terrain) = terrain else {
                resolved.push(None);
                continue;
            };
            let (x, y) = (
                (index % width as usize) as i64,
                (index / width as usize) as i64,
            );
            let (wx, wy) = (
                (i64::from(origin.0) + x) as i32,
                (i64::from(origin.1) + y) as i32,
            );
            let mut neighbors = [None; 8];
            for (slot, (dx, dy)) in neighbors.iter_mut().zip(TILE_NEIGHBOR_OFFSETS) {
                let (nx, ny) = (x + i64::from(dx), y + i64::from(dy));
                if (0..w).contains(&nx) && (0..h).contains(&ny) {
                    *slot = cells[ny as usize * width as usize + nx as usize];
                } else if let Some((ox, oy)) = wx.checked_add(dx).zip(wy.checked_add(dy)) {
                    let outer = outer_neighbor(ox, oy);
                    outer.map_or(Ok(()), |id| validate_terrain_id(id, self.terrains.len()))?;
                    *slot = outer;
                }
            }
            resolved.push(rules.resolve_rule_tile_at(terrain, neighbors, (wx, wy), layer_seed));
        }
        Ok(resolved)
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
            if rule
                .extra_neighbors
                .iter()
                .any(|(offset, _)| offset.iter().any(|v| !(-3..=3).contains(v)))
            {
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
        Ok(())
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
