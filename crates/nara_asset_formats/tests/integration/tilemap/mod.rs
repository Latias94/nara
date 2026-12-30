use TileGridTopology::{DualGrid, Standard};
use TileNeighborMatch::*;
use TileRuleSymmetry::{All8, Rotate4};
use nara_asset_formats::tilemap::*;
use nara_core::Vec2;

mod projection;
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

#[cfg(feature = "runtime")]
#[test]
fn logical_checkpoint_restores_independent_pending_bounds_and_non_solid_owners() {
    use TilemapConsumer::{Lighting, Nav, Physics, Render};
    let log = TilemapMutationLog::new(Vec2::ONE);
    let point = (-1, 0);
    let owner = |id| {
        Some(LogicalTile::Terrain {
            id,
            group_mask: TerrainGroupMask(8),
            color: nara_core::Color::WHITE,
        })
    };
    let wall = TileDefinition {
        solid: true,
        collision_group: 8,
        ..Default::default()
    };
    {
        let mut state = log.snapshot();
        state.set_logical_cell(point, owner(A), wall);
        state.commit(Physics, 1);
        state.set_logical_cell((32, 32), owner(B), TileDefinition::default());
        state.commit(Lighting, 1);
        state.commit(Render, 2);
        state.record_visual((-2, -1));
        assert_eq!(state.revisions().edit_revision, 2);
        assert_eq!(state.pending(Render), Some(TileRect::cell(-2, -1)));
        assert_eq!(state.pending(Physics), Some(TileRect::cell(32, 32)));
        assert_eq!(state.pending(Lighting), None);
    }
    let saved = log.checkpoint();
    let shared = log.clone();
    for _ in 0..2 {
        {
            let mut state = shared.snapshot();
            state.set_logical_cell(point, None, TileDefinition::default());
            state.set_logical_cell((32, 32), owner(A), wall);
            state.set_logical_cell((99, 99), owner(A), wall);
            for consumer in [Render, Physics, Lighting, Nav] {
                state.commit(consumer, 3);
            }
        }
        let epoch = log.snapshot().epoch();
        log.restore(&saved);
        let state = shared.snapshot();
        assert_ne!(state.epoch(), epoch);
        assert_eq!(state.revisions(), saved.revisions());
        assert_eq!(state.terrain_at(point), Some(A));
        assert_eq!(state.terrain_at((32, 32)), Some(B));
        assert_eq!(state.terrain_at((99, 99)), None);
        assert!(state.solid(point));
        assert_eq!(state.solid_count(), 1);
        assert_eq!(state.collision_chunk_count(), 1);
        for consumer in [Render, Physics, Lighting, Nav] {
            assert_eq!(state.pending(consumer), saved.pending(consumer));
        }
    }
}
