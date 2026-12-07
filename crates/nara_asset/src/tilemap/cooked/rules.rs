use std::cmp::Reverse;

use super::super::{
    TileAutotileRule, TileIndex, TileNeighborMatch, TileRuleCandidate, TileRuleNeighbors,
    TileSetAsset, TileSetAssetError, TileTerrain, TileTerrainId,
    rules::{validate_candidate, validate_name, validate_rule_header, validate_tile},
};

const TERRAIN_HEADER: usize = 3;
const RULE_HEADER: usize = 30;
const CANDIDATE_BYTES: usize = 4;

pub(super) fn wire_len(asset: &TileSetAsset) -> usize {
    let terrain_bytes = asset
        .terrains
        .iter()
        .map(|terrain| TERRAIN_HEADER + terrain.name.len())
        .sum::<usize>();
    let rule_bytes = asset
        .rules
        .iter()
        .map(|rule| RULE_HEADER + rule.candidates.len() * CANDIDATE_BYTES)
        .sum::<usize>();
    terrain_bytes + rule_bytes
}

pub(super) fn write(asset: &TileSetAsset, bytes: &mut Vec<u8>) -> Result<(), TileSetAssetError> {
    let mut sorted = Vec::new();
    sorted.try_reserve_exact(asset.rules.len())?;
    sorted.extend(asset.rules.iter().enumerate());
    // IDs follow the terrain list. Ties use original declaration order.
    sorted.sort_unstable_by_key(|&(index, rule)| (rule.order(), index));
    for terrain in &asset.terrains {
        bytes.extend_from_slice(&(terrain.default_tile.raw() as u16).to_le_bytes());
        bytes.push(terrain.name.len() as u8);
        bytes.extend_from_slice(terrain.name.as_bytes());
    }
    for (_, rule) in sorted {
        bytes.extend_from_slice(&rule.terrain.0.to_le_bytes());
        bytes.extend_from_slice(&rule.priority.to_le_bytes());
        for neighbor in rule.neighbors.as_array() {
            let (tag, id) = match neighbor {
                TileNeighborMatch::Any => (0, 0),
                TileNeighborMatch::SameTerrain => (1, 0),
                TileNeighborMatch::DifferentTerrain => (2, 0),
                TileNeighborMatch::Empty => (3, 0),
                TileNeighborMatch::Terrain(id) => (4, id.0),
            };
            bytes.push(tag);
            bytes.extend_from_slice(&id.to_le_bytes());
        }
        bytes.extend_from_slice(&(rule.candidates.len() as u16).to_le_bytes());
        for candidate in &rule.candidates {
            bytes.extend_from_slice(&(candidate.tile.raw() as u16).to_le_bytes());
            bytes.extend_from_slice(&candidate.weight.to_le_bytes());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct Records<'a> {
    input: &'a [u8],
    tile_count: usize,
    terrain_count: usize,
    rule_count: usize,
}

impl<'a> Records<'a> {
    pub(super) fn validate(
        input: &'a [u8],
        tile_count: usize,
        terrain_count: usize,
        rule_count: usize,
    ) -> Result<Self, TileSetAssetError> {
        let min =
            terrain_count * (TERRAIN_HEADER + 1) + rule_count * (RULE_HEADER + CANDIDATE_BYTES);
        if input.len() < min {
            return Err(TileSetAssetError::InvalidCooked("truncated terrain rules"));
        }
        let records = Self {
            input,
            tile_count,
            terrain_count,
            rule_count,
        };
        let mut scan = records;
        for _ in 0..terrain_count {
            scan.terrain()?;
        }
        let mut previous = None;
        for _ in 0..rule_count {
            let (terrain, priority, _, candidates) = scan.rule()?;
            let key = (terrain, Reverse(priority));
            if previous.is_some_and(|previous| key < previous) {
                return Err(TileSetAssetError::InvalidCooked("rules are out of order"));
            }
            previous = Some(key);
            for &bytes in candidates {
                validate_candidate(read_candidate(bytes), tile_count)?;
            }
        }
        if !scan.input.is_empty() {
            return Err(TileSetAssetError::InvalidCooked("trailing tile set bytes"));
        }
        Ok(records)
    }

    pub(super) fn decode(
        mut self,
    ) -> Result<(Vec<TileTerrain>, Vec<TileAutotileRule>), TileSetAssetError> {
        let mut terrains = Vec::new();
        terrains.try_reserve_exact(self.terrain_count)?;
        let mut rules = Vec::new();
        rules.try_reserve_exact(self.rule_count)?;
        for _ in 0..self.terrain_count {
            let (default_tile, text) = self.terrain()?;
            let mut name = String::new();
            name.try_reserve_exact(text.len())?;
            name.push_str(text);
            terrains.push(TileTerrain { name, default_tile });
        }
        for _ in 0..self.rule_count {
            let (terrain, priority, neighbors, encoded) = self.rule()?;
            let mut candidates = Vec::new();
            candidates.try_reserve_exact(encoded.len())?;
            candidates.extend(encoded.iter().copied().map(read_candidate));
            rules.push(TileAutotileRule {
                terrain,
                priority,
                neighbors,
                candidates,
            });
        }
        Ok((terrains, rules))
    }

    fn terrain(&mut self) -> Result<(TileIndex, &'a str), TileSetAssetError> {
        let [low, high, len] = *self.take::<TERRAIN_HEADER>()?;
        let tile = TileIndex(u32::from(u16::from_le_bytes([low, high])));
        validate_tile(tile, self.tile_count)?;
        validate_name(usize::from(len))?;
        let (name, remainder) = self
            .input
            .split_at_checked(usize::from(len))
            .ok_or(TileSetAssetError::InvalidCooked("truncated terrain name"))?;
        self.input = remainder;
        let name = std::str::from_utf8(name)
            .map_err(|_| TileSetAssetError::InvalidCooked("terrain name is not UTF-8"))?;
        Ok((tile, name))
    }

    fn rule(&mut self) -> Result<RuleRecord<'a>, TileSetAssetError> {
        let header = self.take::<RULE_HEADER>()?;
        let terrain = TileTerrainId(u16::from_le_bytes([header[0], header[1]]));
        let priority = i16::from_le_bytes([header[2], header[3]]);
        let mut constraints = [TileNeighborMatch::Any; 8];
        for (constraint, &[tag, low, high]) in
            constraints.iter_mut().zip(header[4..28].as_chunks::<3>().0)
        {
            let id = u16::from_le_bytes([low, high]);
            *constraint = match (tag, id) {
                (0, 0) => TileNeighborMatch::Any,
                (1, 0) => TileNeighborMatch::SameTerrain,
                (2, 0) => TileNeighborMatch::DifferentTerrain,
                (3, 0) => TileNeighborMatch::Empty,
                (4, id) => TileNeighborMatch::Terrain(TileTerrainId(id)),
                _ => return Err(TileSetAssetError::InvalidCooked("invalid neighbor match")),
            };
        }
        let neighbors = TileRuleNeighbors::new(constraints);
        let count = usize::from(u16::from_le_bytes([header[28], header[29]]));
        validate_rule_header(terrain, neighbors, count, self.terrain_count)?;
        let (candidates, remainder) = self.input.split_at_checked(count * CANDIDATE_BYTES).ok_or(
            TileSetAssetError::InvalidCooked("truncated rule candidates"),
        )?;
        self.input = remainder;
        Ok((
            terrain,
            priority,
            neighbors,
            candidates.as_chunks::<CANDIDATE_BYTES>().0,
        ))
    }

    fn take<const N: usize>(&mut self) -> Result<&'a [u8; N], TileSetAssetError> {
        let (header, remainder) =
            self.input
                .split_first_chunk::<N>()
                .ok_or(TileSetAssetError::InvalidCooked(
                    "truncated terrain or rule header",
                ))?;
        self.input = remainder;
        Ok(header)
    }
}

type RuleRecord<'a> = (
    TileTerrainId,
    i16,
    TileRuleNeighbors,
    &'a [[u8; CANDIDATE_BYTES]],
);

fn read_candidate([a, b, c, d]: [u8; CANDIDATE_BYTES]) -> TileRuleCandidate {
    TileRuleCandidate {
        tile: TileIndex(u32::from(u16::from_le_bytes([a, b]))),
        weight: u16::from_le_bytes([c, d]),
    }
}
