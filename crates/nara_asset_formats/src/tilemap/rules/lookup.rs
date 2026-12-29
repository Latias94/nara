use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use super::*;

type Coord = (i32, i32);
const CORNERS: [Coord; 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];

#[derive(Debug, PartialEq, Eq)]
struct Variant {
    transform: TileTransform,
    checks: Vec<(Coord, TileNeighborMatch)>,
}

fn expand(rule: &TileAutotileRule, topology: TileGridTopology) -> Vec<Variant> {
    let mut variants = Vec::new();
    for &transform in rule.symmetry.elements() {
        let mut checks = Vec::new();
        let mut add = |offset, matcher| {
            if matcher != TileNeighborMatch::Any {
                checks.push((offset, matcher));
            }
        };
        match topology {
            TileGridTopology::Standard => {
                let ring = transform.transform_neighbors_8(rule.neighbors.as_array());
                for (offset, matcher) in TILE_NEIGHBOR_OFFSETS.into_iter().zip(ring) {
                    add(offset, matcher);
                }
            }
            TileGridTopology::DualGrid => {
                if let Some(corners) = rule.dual_corners {
                    for (offset, matcher) in CORNERS
                        .into_iter()
                        .zip(transform.transform_dual_corners_4(corners))
                    {
                        add(offset, matcher);
                    }
                }
            }
        }
        for &([dx, dy], matcher) in &rule.extra_neighbors {
            let (x, y) = transform.transform_offset(dx, dy);
            add((i32::from(x), i32::from(y)), matcher);
        }
        // Masks are conjunctions. Equivalent permutations retain the first orientation.
        checks.sort_unstable();
        checks.dedup();
        if !variants.iter().any(|v: &Variant| v.checks == checks) {
            variants.push(Variant { transform, checks });
        }
    }
    variants
}

// Usually the upper bound suffices. Only large inputs need an exact count, with
// at most one declaration's variants in memory before admitting the asset.
pub(super) fn validate_expansion_budget(
    rules: &[TileAutotileRule],
    layers: &BTreeMap<u16, TileGridTopology>,
) -> Result<(), TileSetAssetError> {
    if rules
        .iter()
        .map(|r| r.symmetry.elements().len())
        .sum::<usize>()
        > MAX_EXPANDED_TILESET_RULES
    {
        let mut budget = MAX_EXPANDED_TILESET_RULES;
        for rule in rules {
            let topology = layers
                .get(&rule.layer)
                .ok_or(InvalidTerrainRules("unknown auto layer"))?;
            budget = budget
                .checked_sub(expand(rule, *topology).len())
                .ok_or(InvalidTerrainRules("too many expanded rules"))?;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct CompiledRule {
    source: usize,
    chance_key: u64,
    variants: Vec<Variant>,
}

#[derive(Debug, PartialEq, Eq)]
struct Layer {
    topology: TileGridTopology,
    // Dual-grid masks compete across terrains, including at an empty SW corner.
    buckets: BTreeMap<Option<TileTerrainId>, Vec<CompiledRule>>,
    reverse: BTreeSet<Coord>,
}

impl Layer {
    fn new(topology: TileGridTopology) -> Self {
        let mut reverse = BTreeSet::from([(0, 0)]);
        if topology == TileGridTopology::DualGrid {
            reverse.extend(CORNERS.map(|(x, y)| (-x, -y)));
        }
        Self {
            topology,
            buckets: BTreeMap::new(),
            reverse,
        }
    }
}

/// Reusable index for a tileset revision. Each declaration retains one weighted
/// candidate list shared by all its oriented masks and one independent chance roll.
#[derive(Debug, PartialEq, Eq)]
pub struct TileRuleLookup<'a> {
    terrains: Cow<'a, [TileTerrain]>,
    pub(super) layers: Cow<'a, [TileAutoLayerDef]>,
    rules: Cow<'a, [TileAutotileRule]>,
    index: BTreeMap<u16, Layer>,
}

impl TileSetAsset {
    /// Validates and compiles the layer, terrain, symmetry and reverse dependency indices.
    pub fn rule_lookup(&self) -> Result<TileRuleLookup<'_>, TileSetAssetError> {
        self.validate_rule_data()?;
        let mut index: BTreeMap<_, _> = self
            .auto_layers
            .iter()
            .map(|l| (l.id, Layer::new(l.topology)))
            .collect();
        if index.is_empty() {
            index.insert(0, Layer::new(TileGridTopology::Standard));
        }
        for (source, rule) in self.rules.iter().enumerate() {
            let layer = index
                .get_mut(&rule.layer)
                .ok_or(InvalidTerrainRules("unknown auto layer"))?;
            let key = (layer.topology == TileGridTopology::Standard).then_some(rule.terrain);
            let bucket = layer.buckets.entry(key).or_default();
            // Use a declaration index local to the competing rules. The layer and
            // standard terrain own separate namespaces. Sorting and expansion cannot
            // shift a roll, nor can inserting a rule in another namespace.
            let chance_key = (u64::from(rule.layer) << 32)
                | (u64::from(key.map_or(0, |id| id.0)) << 16)
                | bucket.len() as u64;
            let variants = if rule.chance == 0 {
                Vec::new()
            } else {
                expand(rule, layer.topology)
            };
            for variant in &variants {
                layer
                    .reverse
                    .extend(variant.checks.iter().map(|&((x, y), _)| (-x, -y)));
            }
            bucket.push(CompiledRule {
                source,
                chance_key,
                variants,
            });
        }
        for layer in index.values_mut() {
            for bucket in layer.buckets.values_mut() {
                bucket.sort_unstable_by_key(|r| (Reverse(self.rules[r.source].priority), r.source));
            }
        }
        Ok(TileRuleLookup {
            layers: Cow::Borrowed(&self.auto_layers),
            terrains: Cow::Borrowed(&self.terrains),
            rules: Cow::Borrowed(&self.rules),
            index,
        })
    }

    /// For repeated queries, reuse [`Self::rule_lookup`].
    #[must_use]
    pub fn resolve_rule_tile(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.rule_lookup()
            .ok()?
            .resolve_rule_tile(terrain, neighbors, seed)
    }

    #[must_use]
    pub fn resolve_rule_tile_at(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        coordinate: Coord,
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.rule_lookup()
            .ok()?
            .resolve_rule_tile_at(terrain, neighbors, coordinate, layer_seed)
    }
}

impl TileRuleLookup<'_> {
    /// Retains the rule data independently of the original asset slot.
    #[must_use]
    pub fn into_owned(self) -> TileRuleLookup<'static> {
        TileRuleLookup {
            layers: Cow::Owned(self.layers.into_owned()),
            terrains: Cow::Owned(self.terrains.into_owned()),
            rules: Cow::Owned(self.rules.into_owned()),
            index: self.index,
        }
    }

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

    /// Returns each representable visual cell reading this logical coordinate once.
    pub fn affected_visual_cells(
        &self,
        layer_id: u16,
        logical_coord: Coord,
    ) -> impl Iterator<Item = Coord> + '_ {
        self.index
            .get(&layer_id)
            .into_iter()
            .flat_map(|l| &l.reverse)
            .filter_map(move |&offset| translate(logical_coord, offset))
    }

    /// Samples at signed world coordinates. Only standard layer zero falls back
    /// to the center terrain's default tile. Unmatched overlays are transparent.
    pub fn resolve_layer_cell(
        &self,
        layer_id: u16,
        coord: Coord,
        sample_logical: impl Fn(Coord) -> Option<TileTerrainId>,
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.solve(
            layer_id,
            coord,
            |offset| translate(coord, offset).and_then(&sample_logical),
            layer_seed,
        )
    }

    pub(super) fn solve(
        &self,
        layer_id: u16,
        coord: Coord,
        mut sample: impl FnMut(Coord) -> Option<TileTerrainId>,
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        let layer = self.index.get(&layer_id)?;
        // Oriented masks and competing rules often read the same cells. Cache
        // empty samples too, so each halo coordinate is requested at most once.
        const RADIUS: i32 = MAX_TILE_RULE_RADIUS as i32;
        const SIDE: i32 = 2 * RADIUS + 1;
        let mut cache = [None; (SIDE * SIDE) as usize];
        let mut read = |(x, y): Coord| {
            let slot = ((y + RADIUS) * SIDE + x + RADIUS) as usize;
            *cache[slot].get_or_insert_with(|| sample((x, y)))
        };
        let center = match layer.topology {
            TileGridTopology::Standard => {
                Some(read((0, 0)).filter(|&id| self.contains_terrain(id))?)
            }
            TileGridTopology::DualGrid => None,
        };
        let packed = u64::from(coord.0 as u32) << 32 | u64::from(coord.1 as u32);
        if let Some(bucket) = layer.buckets.get(&center) {
            for entry in bucket {
                let rule = &self.rules[entry.source];
                let Some(variant) = entry.variants.iter().find(|variant| {
                    variant.checks.iter().all(|&(offset, matcher)| {
                        matcher.matches(rule.terrain, read(offset), &self.terrains)
                    })
                }) else {
                    continue;
                };
                if rule.chance != TILE_CHANCE_ALWAYS {
                    let roll = DeterministicRng::from_seed(layer_seed)
                        .fork_u64(entry.chance_key)
                        .fork_u64(packed)
                        .next_u32_bounded(u32::from(TILE_CHANCE_ALWAYS));
                    if roll >= u32::from(rule.chance) {
                        continue;
                    }
                }
                // Orientation does not change weighted intervals. Compose only the
                // selected candidate and keep unsymmetrized raw encodings intact.
                let mut result = rule.choose(layer_seed ^ packed)?;
                if rule.symmetry != TileRuleSymmetry::None {
                    result.transform = variant.transform.compose(result.transform);
                }
                return Some(result);
            }
        }
        if layer_id != 0 {
            return None;
        }
        Some(self.terrains[usize::from(center?.0)].default_tile.into())
    }

    #[must_use]
    pub fn resolve_rule_tile(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.resolve_rule_tile_at(terrain, neighbors, (0, 0), seed)
    }

    /// Queries layer zero using only the supplied 3×3 neighborhood. More distant
    /// offsets are empty. Use [`Self::resolve_layer_cell`] for a wider halo.
    #[must_use]
    pub fn resolve_rule_tile_at(
        &self,
        terrain: TileTerrainId,
        neighbors: [Option<TileTerrainId>; 8],
        coordinate: Coord,
        layer_seed: u64,
    ) -> Option<ResolvedRuleTile> {
        self.solve(
            0,
            coordinate,
            |offset| {
                if offset == (0, 0) {
                    return Some(terrain);
                }
                TILE_NEIGHBOR_OFFSETS
                    .iter()
                    .position(|&o| o == offset)
                    .and_then(|i| neighbors[i])
            },
            layer_seed,
        )
    }
}

pub(super) fn translate((x, y): Coord, (dx, dy): Coord) -> Option<Coord> {
    x.checked_add(dx).zip(y.checked_add(dy))
}
