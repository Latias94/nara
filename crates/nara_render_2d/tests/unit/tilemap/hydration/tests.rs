use std::time::{Duration, Instant};

use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::Vec2;
use nara_ecs::{IntoSystem, bevy_ecs::system::System};
use nara_reflect::ComponentRegistryPlugin;
use nara_render_core::image::{ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin};
use nara_scene::ScenePlugin;

use super::*;
use crate::material::SamplerDescriptor;
use crate::tilemap::{
    TileAtlasLayout, TileAutotileRule, TileDefinition, TileRuleCandidate, TileRuleNeighbors,
    TileTerrain, TileTerrainId,
};

fn publish_tileset(world: &mut World, handle: Handle<TileSetAsset>, value: TileSetAsset) {
    world.resource_scope(|world, mut assets: nara_ecs::Mut<Assets<TileSetAsset>>| {
        world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
            assets
                .commit_loaded(
                    handle,
                    value,
                    &mut states,
                    &mut world.resource_mut::<nara_asset::AssetEvents>(),
                )
                .unwrap();
        });
    });
}

fn two_tile_app(tileset_id: AssetId, tileset: &TileSetAsset) -> (App, Handle<TileSetAsset>) {
    let image_id = tileset.image;
    let image = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 8],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(tileset_id), tileset.encode_cooked().unwrap())
        .unwrap();
    files
        .insert(&asset_id_path(image_id), image.encode_cooked().unwrap())
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ImagePlugin,
        ScenePlugin,
        TilemapSourceHydrationPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<TileSetAsset>(world, tileset_id).unwrap();
    load_asset_sync::<ImageAsset>(world, image_id).unwrap();
    (app, handle)
}

#[test]
fn hydrated_terrain_resolves_runtime_neighbors_with_the_persisted_seed() {
    let terrain = TileTerrainId(0);
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: "0193f100-2222-7000-8000-000000000033".parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default(); 2],
        terrains: vec![TileTerrain {
            group_mask: Default::default(),
            collision: Default::default(),
            name: "land".into(),
            default_tile: TileIndex(0),
        }],
        rules: vec![TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain,
            priority: 0,
            neighbors: TileRuleNeighbors {
                e: crate::tilemap::TileNeighborMatch::SameTerrain,
                ..Default::default()
            },
            candidates: vec![
                TileRuleCandidate {
                    transform: Default::default(),
                    tile: TileIndex(0),
                    weight: 1,
                },
                TileRuleCandidate {
                    transform: Default::default(),
                    tile: TileIndex(1),
                    weight: 1,
                },
            ],
        }],
    };
    let source = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary("0193f100-2222-7000-8000-000000000032".parse().unwrap()),
        tile_size: Vec2::ONE,
        width: 2,
        height: 1,
        origin_x: -2,
        origin_y: 3,
        layer: 0,
        cells: vec![1, 0].into(),
    };
    let connected = |seed| {
        TilemapTerrainIntent::from_terrains(seed, &[Some(terrain); 2])
            .resolve_tilemap(&source, &tileset)
            .unwrap()[0]
    };
    let zero = connected(0);
    let seed = (1..1024).find(|&seed| connected(seed) != zero).unwrap();
    let seeded = connected(seed);
    let (mut app, _) = two_tile_app(source.tileset.source_id(), &tileset);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            source,
            TilemapTerrainIntent::from_terrains(seed, &[Some(terrain), None]),
        ))
        .id();
    let first = TileCoord::new(-2, 3);
    let second = TileCoord::new(-1, 3);
    for (layer_seed, expected) in [(seed, seeded), (0, zero)] {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        {
            let mut map = world.get_mut::<Tilemap>(entity).unwrap();
            assert_eq!(map.terrain_at(first), Some(terrain));
            assert_eq!(map.terrain_seed(), layer_seed);
            if layer_seed == seed {
                assert!(map.set_terrain(second, Some(terrain), &tileset).unwrap());
            } else {
                assert_eq!(map.terrain_at(second), Some(terrain));
                assert!(!map.set_terrain(second, Some(terrain), &tileset).unwrap());
            }
            assert_eq!(
                map.get_cell(first).unwrap().tile,
                TileIndex(u32::from(expected - 1))
            );
        }
        if layer_seed != 0 {
            world.get_mut::<TilemapTerrainIntent>(entity).unwrap().seed = 0;
        }
    }
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<TilemapTerrainIntent>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let restored = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(restored.terrain_at(first), None);
    assert!(restored.get_cell(second).is_none());
}

#[test]
fn tileset_reload_resolves_painted_terrain_and_source_edits_preserve_it() {
    let tileset_id = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000033".parse().unwrap();
    let terrain = TileTerrainId(0);
    let mut tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: image_id,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default(); 2],
        terrains: vec![TileTerrain {
            group_mask: Default::default(),
            collision: Default::default(),
            name: "land".into(),
            default_tile: TileIndex(0),
        }],
        rules: vec![TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain,
            priority: 0,
            neighbors: TileRuleNeighbors::default(),
            candidates: vec![TileRuleCandidate {
                transform: Default::default(),
                tile: TileIndex(0),
                weight: 1,
            }],
        }],
    };
    use nara_asset::tilemap::{TileAnimationFrame, TileAnimationSequence};
    tileset.animations.push(TileAnimationSequence {
        tile_id: 0,
        frames: vec![
            TileAnimationFrame {
                tile_id: 0,
                duration_ms: 60,
            },
            TileAnimationFrame {
                tile_id: 1,
                duration_ms: 120,
            },
        ],
    });
    let (mut app, handle) = two_tile_app(tileset_id, &tileset);
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn(TilemapSource {
            projection: Default::default(),
            tileset: AssetProductRef::primary(tileset_id),
            tile_size: Vec2::ONE,
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: vec![1, 0].into(),
        })
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let painted = TileCoord::new(1, 0);
    let authored = TileCoord::new(0, 0);
    let manual = TileCoord::new(2, 0);
    let mut map = app.world_mut().unwrap().get_mut::<Tilemap>(entity).unwrap();
    let set = map.authored_tileset().unwrap();
    assert_eq!(
        [0, 59, 60, 179, 180].map(|ms| set.resolve_animated_tile(0, ms)),
        [0, 0, 1, 1, 0]
    );
    assert!(map.get_cell(painted).is_none());
    assert!(map.set_terrain(painted, Some(terrain), &tileset).unwrap());
    assert_eq!(map.get_cell(painted).unwrap().tile, TileIndex(0));
    map.set_cell(manual, TileCell::new(TileIndex(0)));
    map.clear_dirty_chunks();

    let mut reloaded = tileset.clone();
    reloaded.rules[0].candidates[0].tile = TileIndex(1);
    publish_tileset(app.world_mut().unwrap(), handle, reloaded.clone());
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.terrain_at(painted), Some(terrain));
    assert_eq!(
        map.get_cell(painted).map(|cell| cell.tile),
        Some(TileIndex(1))
    );
    assert_eq!(map.get_cell(authored).unwrap().tile, TileIndex(0));
    assert_eq!(map.get_cell(manual).unwrap().tile, TileIndex(0));

    app.world_mut()
        .unwrap()
        .get_mut::<TilemapSource>(entity)
        .unwrap()
        .cells = vec![0, 1].into();
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert!(map.get_cell(authored).is_none());
    assert!(map.get_cell(manual).is_none());
    assert_eq!(map.terrain_at(painted), Some(terrain));
    assert_eq!(map.get_cell(painted).unwrap().tile, TileIndex(1));

    let mut invalid = reloaded.clone();
    invalid.terrains.clear();
    invalid.rules.clear();
    invalid.sampler = SamplerDescriptor::LINEAR_CLAMP;
    publish_tileset(app.world_mut().unwrap(), handle, invalid);
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.get_cell(painted).unwrap().tile, TileIndex(1));
    assert_eq!(map.terrain_at(painted), Some(terrain));
    assert_eq!(
        map.authored_tileset().unwrap().material().sampler,
        tileset.sampler
    );

    publish_tileset(app.world_mut().unwrap(), handle, tileset);
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.get_cell(painted).unwrap().tile, TileIndex(0));
}

#[test]
fn removing_a_tilemap_source_only_removes_the_generated_instance() {
    let tileset_id = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000033".parse().unwrap();
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: image_id,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default()],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(&asset_id_path(tileset_id), tileset.encode_cooked().unwrap())
        .unwrap();
    files
        .insert(&asset_id_path(image_id), image.encode_cooked().unwrap())
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ImagePlugin,
        ScenePlugin,
        TilemapSourceHydrationPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    load_asset_sync::<TileSetAsset>(world, tileset_id).unwrap();
    load_asset_sync::<ImageAsset>(world, image_id).unwrap();
    let source = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary(tileset_id),
        tile_size: Vec2::ONE,
        width: 1,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: vec![1].into(),
    };
    let caller_map = Tilemap::new(Vec2::ONE);
    let caller = Arc::clone(caller_map.instance());
    let provided = world.spawn((source.clone(), caller_map)).id();
    let generated = world.spawn(source.clone()).id();
    let replaced = world.spawn(source.clone()).id();
    let deferred = world.spawn(source).id();
    let late_insert = world
        .spawn(world.get::<TilemapSource>(provided).unwrap().clone())
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    world
        .entity_mut(late_insert)
        .remove::<(Tilemap, HydratedTilemap)>();
    let mut hydrate = IntoSystem::into_system(hydrate_tilemaps);
    hydrate.initialize(world);
    hydrate.run_without_applying_deferred((), world).unwrap();
    let map = Tilemap::new(Vec2::splat(8.0));
    let caller_instance = Arc::clone(map.instance());
    world.entity_mut(late_insert).insert(map);
    hydrate.apply_deferred(world);
    let map = world.get::<Tilemap>(late_insert).unwrap();
    assert!(Arc::ptr_eq(map.instance(), &caller_instance));
    assert_eq!(map.tile_size, Vec2::ONE);
    assert!(map.get_cell(TileCoord::new(0, 0)).is_some());
    let tracked = world.get::<HydratedTilemap>(late_insert).unwrap();
    assert!(tracked.generated.is_none() && tracked.published.is_some() && !tracked.grid_changed);
    for entity in [provided, generated, replaced, deferred] {
        let tracked = world.get::<HydratedTilemap>(entity).unwrap();
        assert!(tracked.published.is_some());
        let map = world.get::<Tilemap>(entity).unwrap();
        assert_eq!(
            map.get_cell(TileCoord::new(0, 0)),
            Some(&TileCell::new(TileIndex::new(0)))
        );
        world.entity_mut(entity).remove::<TilemapSource>();
    }
    // A clone can match the complete generated value, including all dirty revisions.
    let replacement = world.get::<Tilemap>(replaced).unwrap().clone();
    let replacement_instance = Arc::clone(replacement.instance());
    world.entity_mut(replaced).insert(replacement);
    let mut hydrate = IntoSystem::into_system(hydrate_tilemaps);
    hydrate.initialize(world);
    hydrate.run_without_applying_deferred((), world).unwrap();
    assert!(world.get::<Tilemap>(generated).is_some());
    let late_replacement = world.get::<Tilemap>(deferred).unwrap().clone();
    let late_instance = Arc::clone(late_replacement.instance());
    world.entity_mut(deferred).insert(late_replacement);
    hydrate.apply_deferred(world);

    assert!(Arc::ptr_eq(
        world.get::<Tilemap>(provided).unwrap().instance(),
        &caller
    ));
    assert!(world.get::<Tilemap>(generated).is_none());
    assert!(Arc::ptr_eq(
        world.get::<Tilemap>(replaced).unwrap().instance(),
        &replacement_instance
    ));
    assert!(Arc::ptr_eq(
        world.get::<Tilemap>(deferred).unwrap().instance(),
        &late_instance
    ));
    for entity in [provided, generated, replaced, deferred] {
        assert!(world.get::<HydratedTilemap>(entity).is_none());
    }
}

#[test]
fn orientation_plane_hydrates_all_boundary_cells_and_can_be_removed() {
    use crate::tilemap::TileRotation;
    let source = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary("0193f100-2222-7000-8000-000000000032".parse().unwrap()),
        width: 4,
        height: 2,
        tile_size: Vec2::new(2.0, 3.0),
        origin_x: -4,
        origin_y: -2,
        layer: 0,
        cells: vec![1; 8].into(),
    };
    let plane = TileOrientations {
        words: vec![0x6475, 0x3210].into(),
    };
    let mut map = Tilemap::new(source.tile_size);
    sync_grid(&mut map, &source, Some(&plane));
    for i in 0..8 {
        let (x, y) = source.cell_coordinates(i).unwrap();
        let cell = map.get_cell(TileCoord::new(x, y)).unwrap();
        let rotation = if i < 4 {
            TileRotation::Ccw90
        } else {
            TileRotation::None
        };
        assert_eq!(cell.rotation, rotation);
        assert_eq!(cell.flip_x, if i < 4 { i & 2 == 0 } else { i & 1 != 0 });
        assert_eq!(cell.flip_y, if i < 4 { i & 1 != 0 } else { i & 2 != 0 });
    }
    sync_grid(&mut map, &source, None);
    map.clear_dirty_chunks();
    let mut source = source;
    source.projection = crate::tilemap::TileGridProjection2d::IsometricDiamond;
    sync_grid(&mut map, &source, None);
    assert_eq!(map.projection, source.projection);
    assert_eq!(map.dirty_chunks().count(), 1);
    map.clear_dirty_chunks();
    sync_grid(&mut map, &source, None);
    assert_eq!(map.dirty_chunks().count(), 0);
    assert!(
        map.cells()
            .all(|(_, cell)| !cell.flip_x && !cell.flip_y && cell.rotation == TileRotation::None)
    );
}

fn drive_hydration_until(app: &mut App, target: &str, ready: impl Fn(&World) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if ready(app.world()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "hydration stalled waiting for {target}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn two_state_leased_hydration_handles_companion_maps_pending_failure_revisions_and_cleanup() {
    use nara_asset::{AssetEvents, AssetProductRef, AssetServer, AssetStates, Assets};

    let tileset_v1_id: AssetId = "0193f100-7777-7000-8000-000000000001".parse().unwrap();
    let tileset_v2_id: AssetId = "0193f100-7777-7000-8000-000000000002".parse().unwrap();
    let albedo_id: AssetId = "0193f100-7777-7000-8000-000000000010".parse().unwrap();
    let normal_v1_id: AssetId = "0193f100-7777-7000-8000-000000000011".parse().unwrap();
    let spec_v1_id: AssetId = "0193f100-7777-7000-8000-000000000012".parse().unwrap();
    let mask_v1_id: AssetId = "0193f100-7777-7000-8000-000000000013".parse().unwrap();
    let normal_v2_id: AssetId = "0193f100-7777-7000-8000-000000000014".parse().unwrap();
    let missing_map_id: AssetId = "0193f100-7777-7000-8000-000000000015".parse().unwrap();

    let solid_image = |rgba: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            rgba.to_vec(),
        )
        .unwrap()
    };

    let tileset_v1 = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: albedo_id,
        maps: TileSetMaps {
            normal_map: Some(normal_v1_id),
            specular_roughness_map: Some(spec_v1_id),
            mask_map: Some(mask_v1_id),
        },
        layout: TileAtlasLayout::grid(Vec2::ONE, 1, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default()],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let tileset_v2 = TileSetAsset {
        auto_layers: vec![],
        maps: TileSetMaps {
            normal_map: Some(normal_v2_id),
            specular_roughness_map: None,
            mask_map: Some(mask_v1_id),
        },
        ..tileset_v1.clone()
    };

    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(tileset_v1_id),
            tileset_v1.encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(tileset_v2_id),
            tileset_v2.encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(albedo_id),
            solid_image([255, 255, 255, 255]).encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(normal_v1_id),
            solid_image([128, 128, 255, 255]).encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(spec_v1_id),
            solid_image([200, 150, 100, 128]).encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(mask_v1_id),
            solid_image([255, 255, 255, 255]).encode_cooked().unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(normal_v2_id),
            solid_image([220, 128, 200, 255]).encode_cooked().unwrap(),
        )
        .unwrap();

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ImagePlugin,
        ScenePlugin,
        TilemapSourceHydrationPlugin,
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();

    // Load only the tileset + albedo + 2 of 3 companion maps; reserve mask_v1_id WITHOUT publishing it.
    let world = app.world_mut().unwrap();
    let ts1_handle = load_asset_sync::<TileSetAsset>(world, tileset_v1_id).unwrap();
    let _albedo_h = load_asset_sync::<ImageAsset>(world, albedo_id).unwrap();
    let normal_v1_h = load_asset_sync::<ImageAsset>(world, normal_v1_id).unwrap();
    let spec_v1_h = load_asset_sync::<ImageAsset>(world, spec_v1_id).unwrap();
    let mask_v1_reserved = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(AssetProductRef::primary(mask_v1_id))
        .unwrap();

    let entity = world
        .spawn(TilemapSource {
            projection: Default::default(),
            tileset: AssetProductRef::primary(tileset_v1_id),
            tile_size: Vec2::ONE,
            width: 1,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: vec![1].into(),
        })
        .id();

    // Tick 1: tileset_v1 is ready, but mask_v1 is only reserved (NOT resident yet!).
    // Hydration MUST initiate independent requests for all 4 images and MUST NOT publish an
    // incomplete visual tileset!
    app.update_with_delta(Duration::ZERO).unwrap();
    {
        let world = app.world();
        assert!(
            world.get::<Tilemap>(entity).is_none(),
            "must not publish tilemap while companion mask_map is only reserved and not resident"
        );
        let tracked = world
            .get::<HydratedTilemap>(entity)
            .expect("candidate tracked on first tick");
        let cand = tracked.candidate.as_ref().expect("candidate initialized");
        assert!(cand.albedo.handle.is_some());
        assert!(cand.normal_map.as_ref().unwrap().handle.is_some());
        assert!(
            cand.specular_roughness_map
                .as_ref()
                .unwrap()
                .handle
                .is_some()
        );
        assert_eq!(
            cand.mask_map.as_ref().unwrap().handle,
            Some(mask_v1_reserved)
        );
    }

    // Pump ticks until async loader commits mask_v1 and hydration publishes the complete visual tileset.
    drive_hydration_until(&mut app, "mask_v1 publication", |world| {
        world.get::<Tilemap>(entity).is_some()
    });
    let world = app.world();
    let map = world.get::<Tilemap>(entity).expect("hydrated tilemap");
    let visual = map.authored_tileset().expect("published visual tileset");
    assert_eq!(visual.normal_map(), Some(normal_v1_h));
    assert_eq!(visual.specular_roughness_map(), Some(spec_v1_h));
    assert_eq!(visual.mask_map(), Some(mask_v1_reserved));
    assert_eq!(visual.maps(), tileset_v1.maps);

    let leases = world.resource::<AssetServer>().leases();
    for id in [
        tileset_v1_id,
        albedo_id,
        normal_v1_id,
        spec_v1_id,
        mask_v1_id,
    ] {
        assert!(
            leases.lease_count(AssetProductRef::primary(id)) >= 1,
            "published asset {id} must be leased"
        );
    }

    // Now switch tileset_v1 in-place to reference a missing companion map:
    // candidate fails to become resident -> MUST retain the last complete published visual tileset + leases!
    let mut broken = tileset_v1.clone();
    broken.maps.normal_map = Some(missing_map_id);
    publish_tileset(app.world_mut().unwrap(), ts1_handle, broken);
    drive_hydration_until(&mut app, "missing normal map rejection", |world| {
        let request = world
            .get::<HydratedTilemap>(entity)
            .unwrap()
            .candidate
            .as_ref()
            .unwrap()
            .normal_map
            .as_ref()
            .unwrap();
        request.id == missing_map_id
            && request.attempted
            && request.handle.is_none_or(|handle| {
                world
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .is_some_and(|state| {
                        matches!(state.load_state(), nara_asset::LoadState::Failed { .. })
                    })
            })
    });
    // The previous publication must survive subsequent updates after rejection.
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    let map = app.world().get::<Tilemap>(entity).unwrap();
    let visual = map.authored_tileset().unwrap();
    assert_eq!(visual.normal_map(), Some(normal_v1_h));
    assert_eq!(visual.specular_roughness_map(), Some(spec_v1_h));
    assert_eq!(visual.mask_map(), Some(mask_v1_reserved));
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .lease_count(AssetProductRef::primary(normal_v1_id))
            >= 1
    );

    // Same-UUID revision update on normal_v1_h (after restoring tileset_v1): propagates cleanly!
    publish_tileset(app.world_mut().unwrap(), ts1_handle, tileset_v1.clone());
    app.update_with_delta(Duration::ZERO).unwrap();
    let prev_normal_rev = app
        .world()
        .get::<HydratedTilemap>(entity)
        .unwrap()
        .published
        .as_ref()
        .unwrap()
        .images
        .normal_map
        .unwrap()
        .revision;
    {
        let world = app.world_mut().unwrap();
        // A raw replacement at the same handle is invisible until a typed commit.
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(normal_v1_h, solid_image([0; 4]));
        assert!(!is_image_resident(
            normal_v1_h,
            world.resource(),
            world.resource()
        ));
        let updated_normal = solid_image([200, 128, 220, 255]);
        world.resource_scope(|world, mut images: nara_ecs::Mut<Assets<ImageAsset>>| {
            world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                images
                    .commit_loaded(
                        normal_v1_h,
                        updated_normal,
                        &mut states,
                        &mut world.resource_mut::<AssetEvents>(),
                    )
                    .unwrap();
            });
        });
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let next_normal_rev = app
        .world()
        .get::<HydratedTilemap>(entity)
        .unwrap()
        .published
        .as_ref()
        .unwrap()
        .images
        .normal_map
        .unwrap()
        .revision;
    assert_ne!(prev_normal_rev, next_normal_rev);

    // Switch to tileset_v2: atomically swaps visual tileset and leases once tileset_v2 + normal_v2 are resident!
    // normal_v1 & spec_v1 leases drop to 0, while normal_v2 & shared mask_v1 & albedo stay leased.
    app.world_mut()
        .unwrap()
        .get_mut::<TilemapSource>(entity)
        .unwrap()
        .tileset = AssetProductRef::primary(tileset_v2_id);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .get::<Tilemap>(entity)
            .unwrap()
            .authored_tileset()
            .unwrap()
            .maps(),
        tileset_v1.maps
    );
    drive_hydration_until(&mut app, "tileset_v2 publication", |world| {
        world
            .get::<Tilemap>(entity)
            .and_then(|m| m.authored_tileset())
            .is_some_and(|v| v.maps() == tileset_v2.maps)
    });
    let world = app.world();
    let visual = world
        .get::<Tilemap>(entity)
        .unwrap()
        .authored_tileset()
        .unwrap();
    assert_eq!(visual.maps(), tileset_v2.maps);
    assert!(visual.normal_map().is_some());
    assert!(visual.specular_roughness_map().is_none());
    assert_eq!(visual.mask_map(), Some(mask_v1_reserved));

    let leases = world.resource::<AssetServer>().leases();
    assert_eq!(
        leases.lease_count(AssetProductRef::primary(tileset_v1_id)),
        0
    );
    assert_eq!(
        leases.lease_count(AssetProductRef::primary(normal_v1_id)),
        0
    );
    assert_eq!(leases.lease_count(AssetProductRef::primary(spec_v1_id)), 0);
    assert!(leases.lease_count(AssetProductRef::primary(tileset_v2_id)) >= 1);
    assert!(leases.lease_count(AssetProductRef::primary(albedo_id)) >= 1);
    assert!(leases.lease_count(AssetProductRef::primary(normal_v2_id)) >= 1);
    assert!(leases.lease_count(AssetProductRef::primary(mask_v1_id)) >= 1);

    // Late-arriving stale command guard: queue hydration for tileset_v2, then mutate source
    // to tileset_v1 before applying deferred commands -> stale command must NOT overwrite!
    {
        let world = app.world_mut().unwrap();
        let mut hydrate = IntoSystem::into_system(hydrate_tilemaps);
        hydrate.initialize(world);
        world.get_mut::<TilemapSource>(entity).unwrap().layer = 7;
        hydrate.run_without_applying_deferred((), world).unwrap();
        // Mutate source before deferred apply_hydration runs.
        world.get_mut::<TilemapSource>(entity).unwrap().layer = 9;
        hydrate.apply_deferred(world);
        // Layer 7 stale command was rejected cleanly (map still at old layer 0 until next tick).
        assert_eq!(
            world.get::<Tilemap>(entity).unwrap().layer,
            TileLayer::new(0)
        );
    }

    // Removing TilemapSource removes HydratedTilemap and releases ALL leases cleanly.
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<TilemapSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let leases = app.world().resource::<AssetServer>().leases();
    for id in [tileset_v2_id, albedo_id, normal_v2_id, mask_v1_id] {
        assert_eq!(
            leases.lease_count(AssetProductRef::primary(id)),
            0,
            "removed tilemap must release lease on {id}"
        );
    }
}

#[test]
fn terrain_refresh_rejection_does_not_requeue_hydration_until_revision_or_grid_changes() {
    let tileset_id = "0193f100-2222-7000-8000-000000000042".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000043".parse().unwrap();
    let terrain = TileTerrainId(0);
    let tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: image_id,
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default(); 2],
        terrains: vec![TileTerrain {
            group_mask: Default::default(),
            collision: Default::default(),
            name: "land".into(),
            default_tile: TileIndex(0),
        }],
        rules: vec![TileAutotileRule {
            layer: 0,
            chance: 10_000,
            symmetry: Default::default(),
            extra_neighbors: vec![],
            dual_corners: None,
            terrain,
            priority: 0,
            neighbors: TileRuleNeighbors::default(),
            candidates: vec![TileRuleCandidate {
                transform: Default::default(),
                tile: TileIndex(0),
                weight: 1,
            }],
        }],
    };
    let (mut app, handle) = two_tile_app(tileset_id, &tileset);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(TilemapSource {
            projection: Default::default(),
            tileset: AssetProductRef::primary(tileset_id),
            tile_size: Vec2::ONE,
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: vec![1, 0].into(),
        })
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    // Paint a runtime terrain cell so a terrainless tileset reload fails `prepare_terrain_refresh`.
    let painted = TileCoord::new(1, 0);
    assert!(
        app.world_mut()
            .unwrap()
            .get_mut::<Tilemap>(entity)
            .unwrap()
            .set_terrain(painted, Some(terrain), &tileset)
            .unwrap()
    );

    let mut invalid = tileset.clone();
    invalid.terrains.clear();
    invalid.rules.clear();
    publish_tileset(app.world_mut().unwrap(), handle, invalid);
    app.update_with_delta(Duration::ZERO).unwrap();

    let invalid_rev = app
        .world()
        .resource::<Assets<TileSetAsset>>()
        .slot_revision(handle);
    assert_eq!(
        app.world().get::<HydratedTilemap>(entity).unwrap().rejected,
        Some((handle, invalid_rev))
    );

    // On subsequent unchanged ticks, `hydrate_tilemaps` must NOT re-queue `apply_hydration`.
    // Clearing `rejected` between `run_without_applying_deferred` and `apply_deferred` observes
    // directly whether a hydration command was enqueued (an enqueued `apply_hydration` would
    // re-run `prepare_terrain_refresh` and restore `rejected = Some((handle, invalid_rev))`).
    {
        let world = app.world_mut().unwrap();
        let mut hydrate = IntoSystem::into_system(hydrate_tilemaps);
        hydrate.initialize(world);
        hydrate.set_last_run(world.read_change_tick());
        assert!(!world.get::<HydratedTilemap>(entity).unwrap().grid_changed);

        for _ in 0..3 {
            world.increment_change_tick();
            hydrate.run_without_applying_deferred((), world).unwrap();
            world.get_mut::<HydratedTilemap>(entity).unwrap().rejected = None;
            hydrate.apply_deferred(world);
            assert_eq!(
                world.get::<HydratedTilemap>(entity).unwrap().rejected,
                None,
                "rejected tileset revision must not re-queue hydration on unchanged ticks"
            );
            world.get_mut::<HydratedTilemap>(entity).unwrap().rejected =
                Some((handle, invalid_rev));
        }

        // Mutating the grid (e.g. TileOrientations) MUST bypass the rejection skip and re-queue hydration.
        world.increment_change_tick();
        world.entity_mut(entity).insert(TileOrientations {
            words: vec![0].into(),
        });
        hydrate.run_without_applying_deferred((), world).unwrap();
        world.get_mut::<HydratedTilemap>(entity).unwrap().rejected = None;
        hydrate.apply_deferred(world);
        assert_eq!(
            world.get::<HydratedTilemap>(entity).unwrap().rejected,
            Some((handle, invalid_rev)),
            "grid change must re-trigger hydration attempt"
        );
    }

    // Publishing a new valid tileset revision clears `rejected` and applies both tileset and grid.
    app.world_mut()
        .unwrap()
        .get_mut::<TilemapSource>(entity)
        .unwrap()
        .layer = 3;
    let mut fixed = tileset;
    fixed.rules[0].candidates[0].tile = TileIndex(1);
    publish_tileset(app.world_mut().unwrap(), handle, fixed);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert_eq!(world.get::<HydratedTilemap>(entity).unwrap().rejected, None);
    let map = world.get::<Tilemap>(entity).unwrap();
    assert_eq!(map.layer, TileLayer::new(3));
    assert_eq!(
        map.get_cell(painted).map(|cell| cell.tile),
        Some(TileIndex(1))
    );
}

#[test]
fn dual_grid_hydration_covers_empty_edges_without_adopting_cached_atlas_collision() {
    use crate::tilemap::{TileAutoLayerDef, TileGridTopology, TileTransform};
    let id = TileTerrainId(0);
    let terrain = TileTerrain {
        name: "stone".into(),
        default_tile: TileIndex(0),
        group_mask: Default::default(),
        collision: TileDefinition {
            solid: true,
            ..Default::default()
        },
    };
    let tileset = TileSetAsset {
        image: "0193f100-2222-7000-8000-000000000033".parse().unwrap(),
        maps: Default::default(),
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        animations: Vec::new(),
        tiles: vec![
            TileDefinition::default(),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        ],
        terrains: vec![terrain],
        auto_layers: vec![TileAutoLayerDef {
            id: 4,
            name: "dual".into(),
            topology: TileGridTopology::DualGrid,
            z_order_offset: 0,
        }],
        rules: vec![TileAutotileRule {
            layer: 4,
            terrain: id,
            chance: 10_000,
            symmetry: Default::default(),
            priority: 0,
            extra_neighbors: vec![],
            dual_corners: None,
            neighbors: Default::default(),
            candidates: vec![TileRuleCandidate {
                tile: TileIndex(1),
                weight: 1,
                transform: TileTransform::from_turns(false, true, 1),
            }],
        }],
    };
    let source = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary("0193f100-2222-7000-8000-000000000032".parse().unwrap()),
        tile_size: Vec2::ONE,
        width: 3,
        height: 1,
        origin_x: -1,
        origin_y: 0,
        layer: 0,
        cells: vec![1, 0, 2].into(),
    };
    let (mut app, handle) = two_tile_app(source.tileset.source_id(), &tileset);
    let intent = TilemapTerrainIntent::from_terrains(17, &[Some(id), None, None]);
    let expected = tileset
        .rule_lookup()
        .unwrap()
        .resolve_auto_layers_grid(&intent.to_terrain_vec(), 3, 1, (-1, 0), 17)
        .unwrap();
    let entity = app.world_mut().unwrap().spawn((source, intent)).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.cell_count(), 9);
    for (i, tile) in expected[0].cells.iter().enumerate() {
        let p = TileCoord::new(-2 + (i % 4) as i32, -1 + (i / 4) as i32);
        let cell = map.auto_cell(4, p).unwrap();
        assert_eq!(cell.tile, tile.unwrap().tile);
        assert!(cell.flip_y);
        assert_eq!(cell.rotation, tile.unwrap().transform.rotation);
    }
    let state = map.checkpoint();
    assert_eq!(state.solid_count(), 2);
    assert!(state.solid((-1, 0)) && state.solid((1, 0)));
    assert!(!state.solid((0, 0)) && !state.solid((-2, -1)));

    // A new rule changes every dual-grid anchor, while only logical owners
    // and the manual tile can affect the collision plane.
    let log = map.mutation_log().clone();
    let before = log.revisions();
    let mut updated = tileset;
    updated.rules[0].candidates[0].tile = TileIndex(0);
    updated.terrains[0].collision.one_way = true;
    updated.tiles[1].solid = false;
    publish_tileset(app.world_mut().unwrap(), handle, updated);
    app.update_with_delta(Duration::ZERO).unwrap();
    let map = app.world().get::<Tilemap>(entity).unwrap();
    assert_eq!(map.mutation_log(), &log);
    assert!(log.revisions().logical_revision > before.logical_revision);
    assert_eq!(log.snapshot().solid_count(), 0);
    assert_eq!(map.terrain_at(TileCoord::new(-1, 0)), Some(id));
    for x in -2..=1 {
        for y in -1..=0 {
            assert_eq!(
                map.auto_cell(4, TileCoord::new(x, y)).unwrap().tile,
                TileIndex(0)
            );
        }
    }
}
