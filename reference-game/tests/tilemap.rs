#![cfg(feature = "desktop")]

use nara::{
    physics2d::TilemapColliderCheckpoint2d,
    prelude::*,
    render2d::{
        lighting::TilemapOccluder2d,
        tilemap::{
            TerrainGroupMask, TileAutoLayerDef, TileGridTopology, TileRuleSymmetry, TileTransform,
        },
    },
};
use std::time::Duration;

const STONE: TileTerrainId = TileTerrainId(0);
const WATER: TileTerrainId = TileTerrainId(1);

fn dungeon() -> TileSetAsset {
    use TileNeighborMatch::{Group, NotGroup};
    let wall = TerrainGroupMask(8);
    let mut rules: Vec<_> = [0u8, 1, 3, 9, 7, 15]
        .into_iter()
        .enumerate()
        .map(|(index, mask)| TileAutotileRule {
            terrain: STONE,
            layer: 0,
            priority: 0,
            chance: 10_000,
            symmetry: TileRuleSymmetry::Rotate4,
            extra_neighbors: vec![],
            neighbors: Default::default(),
            dual_corners: Some(std::array::from_fn(|bit| {
                if mask & (1 << bit) != 0 {
                    Group(wall)
                } else {
                    NotGroup(wall)
                }
            })),
            candidates: vec![TileRuleCandidate {
                tile: TileIndex(index as u32),
                weight: 1,
                transform: TileTransform::IDENTITY,
            }],
        })
        .collect();
    rules.push(TileAutotileRule {
        terrain: STONE,
        layer: 1,
        priority: 0,
        chance: 5_000,
        symmetry: Default::default(),
        extra_neighbors: vec![([3, 0], Group(wall))],
        neighbors: Default::default(),
        dual_corners: None,
        candidates: vec![TileRuleCandidate {
            tile: TileIndex(6),
            weight: 1,
            transform: TileTransform::IDENTITY,
        }],
    });
    TileSetAsset {
        image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 7, 1),
        maps: Default::default(),
        sampler: Default::default(),
        animations: vec![],
        // Every atlas entry lies about the wall's collision, including the decoration.
        tiles: vec![
            TileDefinition {
                one_way: true,
                ..Default::default()
            };
            7
        ],
        terrains: [("stone", true), ("water", false)]
            .map(|(name, solid)| TileTerrain {
                name: name.into(),
                default_tile: TileIndex(0),
                group_mask: wall,
                collision: TileDefinition {
                    solid,
                    ..Default::default()
                },
            })
            .to_vec(),
        auto_layers: vec![
            TileAutoLayerDef {
                id: 1,
                topology: TileGridTopology::Standard,
                name: "moss".into(),
                z_order_offset: 1,
            },
            TileAutoLayerDef {
                id: 0,
                topology: TileGridTopology::DualGrid,
                name: "walls".into(),
                z_order_offset: -1,
            },
        ],
        rules,
    }
}

#[test]
fn dual_grid_dungeon_rollback_keeps_both_fixed_ticks_on_the_restored_timeline() {
    let asset = dungeon();
    let mut map = Tilemap::new(Vec2::ONE);
    let targets = [TileCoord::new(0, 0), TileCoord::new(32, 32)];
    for p in targets {
        for c in [p, TileCoord::new(p.x - 3, p.y)] {
            map.set_terrain(c, Some(STONE), &asset).unwrap();
        }
    }
    assert_eq!(map.auto_layers().map(|d| d.id).collect::<Vec<_>>(), [0, 1]);
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(map.into_synced_bundle(&asset.tiles))
        .id();
    let step = |app: &mut App| {
        app.step_fixed(Duration::from_millis(10)).unwrap();
    };
    let occluder = TilemapOccluder2d::default();
    let children = |app: &App| {
        app.world()
            .get::<TilemapColliders2d>(entity)
            .unwrap()
            .entities()
            .to_vec()
    };
    let check = |app: &App, p: TileCoord, owner: Option<TileTerrainId>| {
        let world = app.world();
        let map = world.get::<Tilemap>(entity).unwrap();
        let min = Vec2::new(p.x as f32, p.y as f32);
        let center = min + Vec2::splat(0.5);
        let solid = owner == Some(STONE);
        assert_eq!(map.terrain_at(p), owner);
        assert_eq!(
            map.world_to_tile(min + Vec2::splat(0.01), &GlobalTransform::IDENTITY),
            Some(p)
        );
        assert_eq!(
            map.tile_to_world(p, &GlobalTransform::IDENTITY),
            Some(center)
        );
        let shadows = occluder.capture(map, &GlobalTransform::IDENTITY);
        assert_eq!(
            shadows
                .iter()
                .any(|s| s.min == min && s.max == min + Vec2::ONE),
            solid
        );
        let mut found = false;
        for child in children(app) {
            assert!(world.get::<OneWayCollider2d>(child).is_none());
            assert_eq!(
                world.get::<CollisionGroups2d>(child).unwrap().memberships.0,
                8
            );
            let offset = world.get::<Transform>(child).unwrap().xy();
            for part in world.get::<CompoundCollider2d>(child).unwrap().boxes() {
                assert_eq!(part.half_extents, Vec2::splat(0.5));
                found |= part.center + offset == center;
            }
        }
        assert_eq!(found, solid);
        let hit = world
            .resource::<PhysicsWorld2d>()
            .cast_ray(center - Vec2::X, Vec2::X, 1., Default::default())
            .unwrap();
        assert_eq!(hit.is_some(), solid);
    };
    step(&mut app);
    let before = children(&app);
    let moss = TileCoord::new(-3, 0);
    let log = app
        .world()
        .get::<TilemapMutationLog>(entity)
        .unwrap()
        .clone();
    let revision = log.revisions().edit_revision;
    for present in [false, true] {
        let seed = (0..100)
            .find(|&seed| {
                asset
                    .rule_lookup()
                    .unwrap()
                    .resolve_layer_cell(1, (-3, 0), |_| Some(STONE), seed)
                    .is_some()
                    == present
            })
            .unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<Tilemap>(entity)
            .unwrap()
            .refresh_terrain_tiles(&asset, seed)
            .unwrap();
        step(&mut app);
        let map = app.world().get::<Tilemap>(entity).unwrap();
        assert_eq!(map.auto_cell(1, moss).is_some(), present);
        assert_eq!(children(&app), before);
        assert_eq!(map.edit_revision(), revision);
        for p in targets {
            check(&app, p, Some(STONE));
        }
    }
    for p in targets {
        let change = |app: &mut App, owner| {
            let mut map = app.world_mut().unwrap().get_mut::<Tilemap>(entity).unwrap();
            map.clear_dirty_chunks();
            assert!(map.set_terrain(p, owner, &asset).unwrap());
        };
        change(&mut app, Some(WATER));
        assert_eq!(
            app.world()
                .get::<Tilemap>(entity)
                .unwrap()
                .dirty_chunks()
                .count(),
            0
        );
        step(&mut app);
        check(&app, p, Some(WATER));
        change(&mut app, Some(STONE));
        step(&mut app);
        check(&app, p, Some(STONE));
        let checkpoint = TilemapColliderCheckpoint2d::capture(app.world());
        let logical = log.checkpoint();
        let retained = children(&app);
        change(&mut app, None);
        let map = app.world().get::<Tilemap>(entity).unwrap();
        assert_eq!(map.dirty_chunks().count(), 4);
        assert!(map.auto_cell(1, TileCoord::new(p.x - 3, p.y)).is_none());
        step(&mut app);
        check(&app, p, None);
        checkpoint.restore(app.world_mut().unwrap()).unwrap();
        assert_eq!(
            log.revisions().edit_revision,
            logical.revisions().edit_revision
        );
        for _ in 0..2 {
            step(&mut app);
            check(&app, p, Some(STONE));
            assert_eq!(children(&app), retained);
            assert!(
                app.world()
                    .get::<Tilemap>(entity)
                    .unwrap()
                    .auto_cell(0, p)
                    .is_some()
            );
        }
    }
}
