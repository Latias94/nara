use super::*;
use crate::tilemap::{
    TileAtlasLayout, TileAutotileRule, TileDefinition, TileIndex, TileNeighborMatch,
    TileRuleCandidate, TileRuleNeighbors, TileTerrain,
};
use nara_core::{Color, Vec2};

const LAND: TileTerrainId = TileTerrainId(0);
const SAND: TileTerrainId = TileTerrainId(1);

fn tileset() -> TileSetAsset {
    TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        sampler: Default::default(),
        tiles: vec![TileDefinition::default(); 2],
        terrains: ["land", "sand"]
            .map(|name| TileTerrain {
                group_mask: Default::default(),
                collision: Default::default(),
                name: name.into(),
                default_tile: TileIndex(0),
            })
            .to_vec(),
        rules: vec![TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain: LAND,
            priority: 0,
            neighbors: TileRuleNeighbors {
                ne: TileNeighborMatch::SameTerrain,
                ..Default::default()
            },
            candidates: vec![TileRuleCandidate {
                transform: Default::default(),
                tile: TileIndex(1),
                weight: 1,
            }],
        }],
    }
}

#[test]
fn paint_and_erase_refresh_only_changed_chunks_across_diagonal_border() {
    let mut map = Tilemap::default();
    let tileset = tileset();
    let previous = TileCoord::new(31, 31);
    let edited = TileCoord::new(32, 32);
    let unchanged = [
        TileCoord::new(31, 32),
        TileCoord::new(32, 31),
        TileCoord::new(-32, -32),
    ];
    let tint = Color::rgb(0.3, 0.2, 0.1);
    map.set_cell(previous, TileCell::new(TileIndex(0)).with_color(tint));
    for coord in std::iter::once(previous).chain(unchanged) {
        map.set_terrain(coord, Some(LAND), &tileset).unwrap();
    }
    map.clear_dirty_chunks();
    let collect = |map: &Tilemap| {
        map.dirty_chunks()
            .map(|chunk| chunk.coord)
            .collect::<Vec<_>>()
    };
    for terrain in [Some(LAND), None] {
        assert!(map.set_terrain(edited, terrain, &tileset).unwrap());
        let expected = TileIndex(u32::from(terrain.is_some()));
        assert_eq!(
            map.get_cell(previous),
            Some(&TileCell::new(expected).with_color(tint))
        );
        assert_eq!(collect(&map), [previous.chunk(), edited.chunk()]);
        map.clear_dirty_chunks();
        assert!(!map.set_terrain(edited, terrain, &tileset).unwrap());
        assert!(collect(&map).is_empty());
    }
    assert_eq!(map.get_cell(edited), None);
}

#[test]
fn equivalent_terrain_and_coordinate_limits_keep_tile_revisions() {
    let mut map = Tilemap::default();
    let tileset = tileset();
    let edge = TileCoord::new(i32::MAX, i32::MAX);
    let opposite = TileCoord::new(i32::MIN, i32::MIN);
    map.set_terrain(edge, Some(LAND), &tileset).unwrap();
    map.set_terrain(opposite, Some(LAND), &tileset).unwrap();
    assert_eq!(map.get_cell(edge).unwrap().tile, TileIndex(0));
    map.clear_dirty_chunks();
    assert!(map.set_terrain(edge, Some(SAND), &tileset).unwrap());
    assert_eq!(map.terrain_at(edge), Some(SAND));
    assert!(map.dirty_chunks().next().is_none());
    assert!(
        map.set_terrain(edge, Some(TileTerrainId(9)), &tileset)
            .is_err()
    );
    assert_eq!(map.terrain_at(edge), Some(SAND));
}

#[test]
fn manual_cell_edits_clear_terrain_and_refresh_across_chunk_borders() {
    let mut map = Tilemap::default();
    let tileset = tileset();
    let cell = TileCoord::new(31, 31);
    let southwest = TileCoord::new(30, 30);
    let northeast = TileCoord::new(32, 32);
    for coord in [southwest, cell, northeast] {
        map.set_terrain(coord, Some(LAND), &tileset).unwrap();
    }
    assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
    assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(1));

    map.remove_cell(cell).unwrap();
    assert_eq!(map.terrain_at(cell), None);
    assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(0));
    map.set_terrain(northeast, None, &tileset).unwrap();
    map.set_terrain(northeast, Some(LAND), &tileset).unwrap();
    assert!(map.get_cell(cell).is_none());
    assert!(map.set_terrain(cell, Some(LAND), &tileset).unwrap());
    assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
    assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(1));

    let manual = TileCell::new(TileIndex(0)).with_color(Color::BLACK);
    map.set_cell(cell, manual);
    assert_eq!(map.terrain_at(cell), None);
    assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(0));
    map.set_terrain(northeast, None, &tileset).unwrap();
    map.set_terrain(northeast, Some(LAND), &tileset).unwrap();
    assert_eq!(map.get_cell(cell), Some(&manual));
    assert!(map.set_terrain(cell, Some(LAND), &tileset).unwrap());
    assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
}

#[test]
fn synced_bundle_publishes_existing_solids_and_later_edits() {
    let mut map = Tilemap::new(Vec2::ONE);
    let coord = TileCoord::new(32, 32);
    map.set_cell(coord, TileCell::new(TileIndex(0)));
    let mut world = nara_ecs::World::new();
    let mut entity = world.spawn(map.into_synced_bundle(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]));
    let log = entity
        .get::<crate::tilemap::TilemapMutationLog>()
        .unwrap()
        .clone();
    assert!(entity.contains::<nara_scene::spatial::Transform>());
    assert!(log.source().is_none());
    assert!(log.snapshot().solid((32, 32)));
    entity.get_mut::<Tilemap>().unwrap().remove_cell(coord);
    assert!(!log.snapshot().solid((32, 32)));
}

#[test]
fn orientation_only_candidate_change_refreshes_the_cell() {
    use crate::tilemap::{TileRotation, TileTransform};
    let mut map = Tilemap::default();
    let mut asset = tileset();
    let coord = TileCoord::new(1, 1);
    asset.rules[0].neighbors = TileRuleNeighbors::default();
    map.set_terrain(coord, Some(LAND), &asset).unwrap();
    map.clear_dirty_chunks();
    asset.rules[0].candidates[0].transform = TileTransform::from_turns(true, false, 1);
    map.refresh_terrain_tiles(&asset, 0).unwrap();
    let expected = TileCell::new(TileIndex(1))
        .with_flip(true, false)
        .with_rotation(TileRotation::Ccw90);
    assert_eq!(map.get_cell(coord), Some(&expected));
    assert_eq!(map.dirty_chunks().count(), 1);
}
