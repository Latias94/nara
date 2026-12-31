//! Tiled Wang masks and their ordered Nara terrain alternatives.
use super::{Import2dError, Invalid};
use serde::Deserialize;
use std::collections::BTreeMap;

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
