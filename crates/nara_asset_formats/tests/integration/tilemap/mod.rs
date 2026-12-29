use TileGridTopology::{DualGrid, Standard};
use TileNeighborMatch::*;
use TileRuleSymmetry::{All8, Rotate4};
use nara_asset_formats::tilemap::*;
use nara_core::Vec2;

mod resolution;
mod symmetry;
mod wire;

const A: TileTerrainId = TileTerrainId(0);
const B: TileTerrainId = TileTerrainId(1);

fn layer(id: u16, topology: TileGridTopology) -> TileAutoLayerDef {
    TileAutoLayerDef {
        id,
        topology,
        name: format!("layer{id}"),
        z_order_offset: -i32::from(id),
    }
}

fn rule(layer: u16, tile: u32) -> TileAutotileRule {
    TileAutotileRule {
        terrain: A,
        layer,
        priority: 0,
        chance: TILE_CHANCE_ALWAYS,
        symmetry: TileRuleSymmetry::None,
        neighbors: TileRuleNeighbors::default(),
        dual_corners: None,
        extra_neighbors: vec![],
        candidates: vec![TileRuleCandidate {
            tile: TileIndex(tile),
            weight: 1,
            transform: TileTransform::IDENTITY,
        }],
    }
}

fn asset(auto_layers: Vec<TileAutoLayerDef>, rules: Vec<TileAutotileRule>) -> TileSetAsset {
    TileSetAsset {
        image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 16, 1),
        sampler: Default::default(),
        tiles: vec![TileDefinition::default(); 16],
        animations: vec![],
        auto_layers,
        rules,
        terrains: ["a", "b"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| TileTerrain {
                name: name.to_owned(),
                default_tile: TileIndex(0),
                group_mask: TerrainGroupMask(1 << i),
                collision: Default::default(),
            })
            .collect(),
    }
}

const DUAL_MASKS: [u8; 6] = [0, 1, 3, 9, 7, 15];
fn dual_rules() -> Vec<TileAutotileRule> {
    DUAL_MASKS
        .iter()
        .enumerate()
        .map(|(i, &mask)| {
            let mut r = rule(7, i as u32);
            r.symmetry = Rotate4;
            r.dual_corners = Some(std::array::from_fn(|j| {
                if mask & (1 << j) != 0 {
                    SameTerrain
                } else {
                    DifferentTerrain
                }
            }));
            r
        })
        .collect()
}
