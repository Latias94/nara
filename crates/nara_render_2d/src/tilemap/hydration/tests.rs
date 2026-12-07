use std::time::Duration;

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
use crate::tilemap::{TileAtlasLayout, TileDefinition};

#[test]
fn removing_a_tilemap_source_only_removes_the_generated_instance() {
    let tileset_id = "0193f100-2222-7000-8000-000000000032".parse().unwrap();
    let image_id = "0193f100-2222-7000-8000-000000000033".parse().unwrap();
    let tileset = TileSetAsset {
        image: image_id,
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
        tileset: tileset_id,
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
    assert!(tracked.generated.is_none() && tracked.applied.is_some() && !tracked.grid_changed);
    for entity in [provided, generated, replaced, deferred] {
        let tracked = world.get::<HydratedTilemap>(entity).unwrap();
        assert!(tracked.applied.is_some());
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
