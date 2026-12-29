//! NTLS v2 tail. All numbers are little endian. Names are length-prefixed UTF-8
//! (u8). Each constraint has a u8 tag and a u32 terrain ID or group mask.
//!
//! - Layers: u16 count, then (u16 id, u8 topology, i32 z offset, name).
//! - Terrains: u16 default tile, name, u32 group mask, u8 flags, u32 collision group.
//! - Rules: u16 terrain, i16 priority, eight constraints, u16 layer, u16 chance,
//!   u8 symmetry, u8 extra count, u8 corners flag, u8 candidate count. Each extra is
//!   (i8 x, i8 y, constraint). Optional SW/SE/NW/NE constraints precede candidates.
//! - Candidates: u16 tile, u16 weight, u8 orientation with the high nibble reserved.
use super::super::{TileDefinition, TileIndex, TileSetAsset, TileSetAssetError, rules::*};
use TileSetAssetError::InvalidCooked;
use nara_core::wire::{ByteReader, WireError};

const LAYER_HEADER: usize = 2 + 1 + 4 + 1;
const TERRAIN_HEADER: usize = 2 + 1 + 4 + 5;
const MATCH_BYTES: usize = 5;
const RULE_HEADER: usize = 2 + 2 + 8 * MATCH_BYTES + 2 + 2 + 1 + 1 + 1 + 1;
const CANDIDATE_BYTES: usize = 5;

pub(super) fn wire_len(asset: &TileSetAsset) -> usize {
    let layers = asset
        .auto_layers
        .iter()
        .map(|l| LAYER_HEADER + l.name.len())
        .sum::<usize>();
    let terrains = asset
        .terrains
        .iter()
        .map(|t| TERRAIN_HEADER + t.name.len())
        .sum::<usize>();
    let rules = asset
        .rules
        .iter()
        .map(|r| {
            RULE_HEADER
                + r.extra_neighbors.len() * (2 + MATCH_BYTES)
                + usize::from(r.dual_corners.is_some()) * 4 * MATCH_BYTES
                + r.candidates.len() * CANDIDATE_BYTES
        })
        .sum::<usize>();
    2 + layers + terrains + rules
}
fn write_name(bytes: &mut Vec<u8>, name: &str) {
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name.as_bytes());
}
fn write_match(bytes: &mut Vec<u8>, value: TileNeighborMatch) {
    use TileNeighborMatch::*;
    let (tag, data) = match value {
        Any => (0, 0),
        SameTerrain => (1, 0),
        DifferentTerrain => (2, 0),
        Empty => (3, 0),
        Terrain(id) => (4, u32::from(id.0)),
        NotEmpty => (5, 0),
        Group(mask) => (6, mask.0),
        NotGroup(mask) => (7, mask.0),
    };
    bytes.push(tag);
    bytes.extend_from_slice(&data.to_le_bytes());
}
pub(super) fn write(asset: &TileSetAsset, bytes: &mut Vec<u8>) -> Result<(), TileSetAssetError> {
    let start = bytes.len();
    bytes.extend_from_slice(&(asset.auto_layers.len() as u16).to_le_bytes());
    for layer in &asset.auto_layers {
        bytes.extend_from_slice(&layer.id.to_le_bytes());
        bytes.push(layer.topology as u8);
        bytes.extend_from_slice(&layer.z_order_offset.to_le_bytes());
        write_name(bytes, &layer.name);
    }
    for terrain in &asset.terrains {
        bytes.extend_from_slice(&(terrain.default_tile.raw() as u16).to_le_bytes());
        write_name(bytes, &terrain.name);
        bytes.extend_from_slice(&terrain.group_mask.0.to_le_bytes());
        let tile = terrain.collision;
        bytes.push(u8::from(tile.solid) | (u8::from(tile.one_way) << 1));
        bytes.extend_from_slice(&tile.collision_group.to_le_bytes());
    }
    let mut sorted = Vec::new();
    sorted.try_reserve_exact(asset.rules.len())?;
    sorted.extend(asset.rules.iter().enumerate());
    sorted.sort_unstable_by_key(|&(i, rule)| (rule.order(), i));
    for (_, rule) in sorted {
        bytes.extend_from_slice(&rule.terrain.0.to_le_bytes());
        bytes.extend_from_slice(&rule.priority.to_le_bytes());
        for neighbor in rule.neighbors.as_array() {
            write_match(bytes, neighbor);
        }
        bytes.extend_from_slice(&rule.layer.to_le_bytes());
        bytes.extend_from_slice(&rule.chance.to_le_bytes());
        bytes.extend_from_slice(&[
            rule.symmetry as u8,
            rule.extra_neighbors.len() as u8,
            u8::from(rule.dual_corners.is_some()),
            rule.candidates.len() as u8,
        ]);
        for &([x, y], neighbor) in &rule.extra_neighbors {
            bytes.extend_from_slice(&[x as u8, y as u8]);
            write_match(bytes, neighbor);
        }
        if let Some(corners) = rule.dual_corners {
            for corner in corners {
                write_match(bytes, corner);
            }
        }
        for candidate in &rule.candidates {
            bytes.extend_from_slice(&(candidate.tile.raw() as u16).to_le_bytes());
            bytes.extend_from_slice(&candidate.weight.to_le_bytes());
            bytes.push(candidate.transform.nibble());
        }
    }
    debug_assert_eq!(bytes.len() - start, wire_len(asset));
    Ok(())
}

fn malformed(_: WireError) -> TileSetAssetError {
    InvalidCooked("invalid or truncated tile rule record")
}
fn read_name(input: &mut ByteReader<'_>) -> Result<String, TileSetAssetError> {
    let len = usize::from(input.u8().map_err(malformed)?);
    validate_name(len)?;
    let name = std::str::from_utf8(input.take(len).map_err(malformed)?)
        .map_err(|_| InvalidCooked("invalid UTF-8 name"))?;
    Ok(name.to_owned())
}
fn read_match(input: &mut ByteReader<'_>) -> Result<TileNeighborMatch, TileSetAssetError> {
    use TileNeighborMatch::*;
    Ok(
        match (
            input.u8().map_err(malformed)?,
            input.u32().map_err(malformed)?,
        ) {
            (0, 0) => Any,
            (1, 0) => SameTerrain,
            (2, 0) => DifferentTerrain,
            (3, 0) => Empty,
            (4, id) => Terrain(TileTerrainId(
                u16::try_from(id).map_err(|_| InvalidCooked("invalid terrain ID"))?,
            )),
            (5, 0) => NotEmpty,
            (6, mask) => Group(TerrainGroupMask(mask)),
            (7, mask) => NotGroup(TerrainGroupMask(mask)),
            _ => return Err(InvalidCooked("invalid neighbor match")),
        },
    )
}
fn read_matches<const N: usize>(
    input: &mut ByteReader<'_>,
) -> Result<[TileNeighborMatch; N], TileSetAssetError> {
    let mut values = [TileNeighborMatch::Any; N];
    for value in &mut values {
        *value = read_match(input)?;
    }
    Ok(values)
}
pub(super) fn decode(
    mut input: ByteReader<'_>,
    asset: &mut TileSetAsset,
    terrain_count: usize,
    rule_count: usize,
) -> Result<(), TileSetAssetError> {
    let layer_count = usize::from(input.u16().map_err(malformed)?);
    if layer_count > MAX_TILE_AUTO_LAYERS {
        return Err(InvalidCooked("too many auto layers"));
    }
    input
        .expect_remaining(
            layer_count * (LAYER_HEADER + 1)
                + terrain_count * (TERRAIN_HEADER + 1)
                + rule_count * (RULE_HEADER + CANDIDATE_BYTES),
        )
        .map_err(malformed)?;
    asset.auto_layers.try_reserve_exact(layer_count)?;
    for _ in 0..layer_count {
        let id = input.u16().map_err(malformed)?;
        let topology = match input.u8().map_err(malformed)? {
            0 => TileGridTopology::Standard,
            1 => TileGridTopology::DualGrid,
            _ => return Err(InvalidCooked("invalid topology")),
        };
        let z_order_offset = input.i32().map_err(malformed)?;
        asset.auto_layers.push(TileAutoLayerDef {
            id,
            topology,
            z_order_offset,
            name: read_name(&mut input)?,
        });
    }
    asset.terrains.try_reserve_exact(terrain_count)?;
    for _ in 0..terrain_count {
        let default_tile = TileIndex(input.u16().map_err(malformed)?.into());
        let name = read_name(&mut input)?;
        let group_mask = TerrainGroupMask(input.u32().map_err(malformed)?);
        let flags = input.u8().map_err(malformed)?;
        if flags & !3 != 0 {
            return Err(InvalidCooked("invalid collision flags"));
        }
        let collision = TileDefinition {
            solid: flags & 1 != 0,
            one_way: flags & 2 != 0,
            collision_group: input.u32().map_err(malformed)?,
        };
        asset.terrains.push(TileTerrain {
            name,
            default_tile,
            group_mask,
            collision,
        });
    }
    asset.rules.try_reserve_exact(rule_count)?;
    for _ in 0..rule_count {
        let rule = read_rule(&mut input)?;
        if asset
            .rules
            .last()
            .is_some_and(|prev| prev.order() > rule.order())
        {
            return Err(InvalidCooked("rules are out of order"));
        }
        asset.rules.push(rule);
    }
    if !input.is_empty() {
        return Err(InvalidCooked("trailing tile set bytes"));
    }
    asset.validate_rule_data()
}
fn read_rule(input: &mut ByteReader<'_>) -> Result<TileAutotileRule, TileSetAssetError> {
    let terrain = TileTerrainId(input.u16().map_err(malformed)?);
    let priority = input.i16().map_err(malformed)?;
    let neighbors = TileRuleNeighbors::new(read_matches(input)?);
    let layer = input.u16().map_err(malformed)?;
    let chance = input.u16().map_err(malformed)?;
    let symmetry = match input.u8().map_err(malformed)? {
        0 => TileRuleSymmetry::None,
        1 => TileRuleSymmetry::MirrorX,
        2 => TileRuleSymmetry::MirrorY,
        3 => TileRuleSymmetry::MirrorXY,
        4 => TileRuleSymmetry::Rotate4,
        5 => TileRuleSymmetry::All8,
        _ => return Err(InvalidCooked("invalid symmetry")),
    };
    let extra = usize::from(input.u8().map_err(malformed)?);
    let dual = input.bool().map_err(malformed)?;
    let count = usize::from(input.u8().map_err(malformed)?);
    if extra > MAX_TILE_EXTRA_NEIGHBORS || !(1..=MAX_TILE_RULE_CANDIDATES).contains(&count) {
        return Err(InvalidCooked("invalid tile rule counts"));
    }
    let mut extra_neighbors = Vec::with_capacity(extra);
    for _ in 0..extra {
        let offset = input.array().map_err(malformed)?.map(|v| v as i8);
        extra_neighbors.push((offset, read_match(input)?));
    }
    let dual_corners = dual.then(|| read_matches(input)).transpose()?;
    let mut candidates = Vec::with_capacity(count);
    for _ in 0..count {
        let tile = TileIndex(input.u16().map_err(malformed)?.into());
        let weight = input.u16().map_err(malformed)?;
        let transform = TileTransform::from_nibble(input.u8().map_err(malformed)?)
            .ok_or(InvalidCooked("invalid transform"))?;
        candidates.push(TileRuleCandidate {
            tile,
            weight,
            transform,
        });
    }
    Ok(TileAutotileRule {
        terrain,
        priority,
        neighbors,
        layer,
        chance,
        symmetry,
        extra_neighbors,
        dual_corners,
        candidates,
    })
}
