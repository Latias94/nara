use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, AssetStates, Assets, LoadState, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_product_sync, source::asset_id_path,
};
use nara_core::{Vec2, vfs::MemoryAssetSource};
use nara_ecs::DetectChanges;
use nara_scene::spatial::Spatial3dPlugin;
use nara_world_3d::{
    FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource,
    World3dSimulationPlugin,
};
use std::{sync::Arc, time::Duration};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Spatial3dPlugin, World3dSimulationPlugin))
        .unwrap();
    app
}

fn product() -> AssetProductRef {
    AssetProductRef::primary("0193f990-1111-7000-8000-000000000001".parse().unwrap())
}

#[test]
fn runtime_requests_a_dynamically_assigned_cloud_weather_map() {
    use nara_asset::{
        AssetAppExt,
        image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_world_3d::CloudWeatherMap3d;

    let mut app = app();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    let product = product();
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(product.source_id()),
            image.encode_cooked().unwrap(),
        )
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(product.source_id(), NpakEntryKind::Image)],
    ))
    .unwrap();
    let cloud = app
        .world_mut()
        .unwrap()
        .spawn(CloudWeatherMap3d::default())
        .id();
    app.update().unwrap();
    let requested = |app: &App| {
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<ImageAsset>(product)
            .is_some()
    };
    assert!(!requested(&app));
    app.world_mut()
        .unwrap()
        .get_mut::<CloudWeatherMap3d>(cloud)
        .unwrap()
        .image = Some(product.into());
    app.update().unwrap();
    assert!(requested(&app));
}

#[cfg(feature = "render")]
#[test]
fn world_plugins_can_share_simulation_and_render_setup() {
    use nara_app::PluginGroupBuilder;
    use nara_render_3d::Render3dCorePlugin;
    use nara_world_3d::{
        WaterPlanarReflections, World3dPlugin, World3dRenderPlugin, WorldInteractorState3d,
    };

    for combined_first in [false, true] {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Spatial3dPlugin, Render3dCorePlugin))
            .unwrap();
        if combined_first {
            app.add_plugins(World3dPlugin).unwrap();
        }
        app.add_plugins(
            PluginGroupBuilder::new()
                .add_default::<World3dRenderPlugin>()
                .add_default::<World3dSimulationPlugin>(),
        )
        .unwrap();
        if !combined_first {
            app.add_plugins(World3dPlugin).unwrap();
        }
        assert!(
            app.world()
                .resource::<AssetServer>()
                .loader_registry()
                .contains::<Heightfield3dAsset>()
        );
        assert!(app.world().contains_resource::<WorldInteractorState3d>());
        assert!(app.world().contains_resource::<WaterPlanarReflections>());
        app.update_with_delta(Duration::ZERO).unwrap();
    }
}

#[test]
fn source_hydration_tracks_residency_settings_revision_and_removal() {
    let mut app = app();
    let reference = product();
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Heightfield3dAsset>(reference)
        .unwrap();
    let entity = world
        .spawn((
            Terrain3dSource {
                heightfield: Some(reference),
                settings: nara_render_data::TerrainSettings3d {
                    lod_rings: 5,
                    ..Default::default()
                },
            },
            FoliageField3dSource {
                heightfield: Some(reference),
                settings: nara_render_data::FoliageSettings3d {
                    seed: 42,
                    ..Default::default()
                },
            },
        ))
        .id();
    app.update().unwrap();
    assert!(app.world().get::<Terrain3d>(entity).is_none());
    assert!(app.world().get::<FoliageField3d>(entity).is_none());
    let asset = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 2.0).unwrap();
    let revision = asset.generation();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<Heightfield3dAsset>>()
        .insert(handle, asset);
    app.update().unwrap();
    let terrain = app.world().get::<Terrain3d>(entity).unwrap();
    assert_eq!(terrain.settings.lod_rings, 5);
    assert_eq!(terrain.heightfield.generation(), revision);
    let resident = terrain.heightfield.clone();
    let foliage = app.world().get::<FoliageField3d>(entity).unwrap();
    assert_eq!(foliage.settings.seed, 42);
    assert_eq!(foliage.heightfield.generation(), revision);
    app.update().unwrap();
    assert!(Arc::ptr_eq(
        &resident,
        &app.world().get::<Terrain3d>(entity).unwrap().heightfield
    ));
    app.world_mut()
        .unwrap()
        .get_mut::<Terrain3dSource>(entity)
        .unwrap()
        .settings
        .lod_rings = 3;
    app.world_mut()
        .unwrap()
        .get_mut::<FoliageField3dSource>(entity)
        .unwrap()
        .settings
        .seed = 77;
    app.update().unwrap();
    assert_eq!(
        app.world()
            .get::<Terrain3d>(entity)
            .unwrap()
            .settings
            .lod_rings,
        3
    );
    assert_eq!(
        app.world()
            .get::<FoliageField3d>(entity)
            .unwrap()
            .settings
            .seed,
        77
    );
    let replacement = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 4.0).unwrap();
    let revision = replacement.generation();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<Heightfield3dAsset>>()
        .insert(handle, replacement);
    app.update().unwrap();
    assert_eq!(
        app.world()
            .get::<Terrain3d>(entity)
            .unwrap()
            .heightfield
            .generation(),
        revision
    );
    assert_eq!(
        app.world()
            .get::<FoliageField3d>(entity)
            .unwrap()
            .heightfield
            .generation(),
        revision
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Terrain3dSource>();
    app.world_mut()
        .unwrap()
        .get_mut::<FoliageField3dSource>(entity)
        .unwrap()
        .heightfield = None;
    app.update().unwrap();
    assert!(app.world().get::<Terrain3d>(entity).is_none());
    assert!(app.world().get::<FoliageField3d>(entity).is_none());
}

#[cfg(feature = "render")]
#[test]
fn authored_terrain_requests_and_publishes_layer_images() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePlugin};
    use nara_render_3d::Render3dCorePlugin;
    use nara_render_data::resolve_image_product;
    use nara_world_3d::World3dRenderPlugin;

    let mut app = app();
    app.add_plugins((ImagePlugin, Render3dCorePlugin, World3dRenderPlugin))
        .unwrap();
    let heightfield = product();
    let image = AssetProductRef::primary("0193f990-1111-7000-8000-000000000002".parse().unwrap());
    let pixels = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![126, 174, 205, 255],
    )
    .unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(heightfield.source_id()),
            Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.0)
                .unwrap()
                .encode_cooked()
                .unwrap(),
        )
        .unwrap();
    files
        .insert(
            &asset_id_path(image.source_id()),
            pixels.encode_cooked().unwrap(),
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    nara_asset::set_runtime_asset_source(
        world,
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [
                (heightfield.source_id(), NpakEntryKind::Heightfield),
                (image.source_id(), NpakEntryKind::Image),
            ],
        ),
    )
    .unwrap();
    load_asset_product_sync::<Heightfield3dAsset>(world, heightfield).unwrap();
    let mut source = Terrain3dSource {
        heightfield: Some(heightfield),
        ..Default::default()
    };
    source.settings.layers[3].albedo_texture = Some(image.into());
    let terrain = world.spawn(source).id();
    assert!(resolve_image_product(world, image).is_none());
    app.update().unwrap();
    let runtime = app.world().entity(terrain).get_ref::<Terrain3d>().unwrap();
    assert_eq!(
        runtime.settings.layers[3].albedo_texture,
        Some(image.into())
    );
    let hydration_tick = runtime.last_changed();

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while resolve_image_product(app.world(), image).is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "terrain image did not publish"
        );
        std::thread::sleep(Duration::from_millis(1));
        app.update().unwrap();
    }
    let world = app.world();
    assert_eq!(resolve_image_product(world, image), Some(&pixels));
    assert_eq!(
        world
            .entity(terrain)
            .get_ref::<Terrain3d>()
            .unwrap()
            .last_changed(),
        hydration_tick,
    );
}

#[test]
fn evicted_published_heightfield_rehydrates_terrain_and_foliage() {
    let mut app = app();
    let product = product();
    let asset = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 2.0).unwrap();
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(product.source_id()),
            asset.encode_cooked().unwrap(),
        )
        .unwrap();
    nara_asset::set_runtime_asset_source(
        app.world_mut().unwrap(),
        RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [(product.source_id(), NpakEntryKind::Heightfield)],
        ),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<Heightfield3dAsset>(world, product).unwrap();
    let entity = world
        .spawn((
            Terrain3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
            FoliageField3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
        ))
        .id();
    app.update().unwrap();
    let generation = app
        .world()
        .get::<Terrain3d>(entity)
        .unwrap()
        .heightfield
        .generation();
    assert_eq!(
        app.world()
            .get::<FoliageField3d>(entity)
            .unwrap()
            .heightfield
            .generation(),
        generation
    );

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<Heightfield3dAsset>>()
        .remove(handle)
        .unwrap();
    let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
    assert_eq!(state.load_state(), &LoadState::Loaded);
    let version = state.version();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        app.update().unwrap();
        let world = app.world();
        if let (Some(terrain), Some(foliage)) = (
            world.get::<Terrain3d>(entity),
            world.get::<FoliageField3d>(entity),
        ) && terrain.heightfield.generation() != generation
        {
            assert_eq!(
                terrain.heightfield.generation(),
                foliage.heightfield.generation()
            );
            assert_eq!(terrain.heightfield.sample_height(0.0, 0.0), Some(2.0));
            assert!(
                world
                    .resource::<AssetStates>()
                    .version(handle.id())
                    .unwrap()
                    > version
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "evicted heightfield did not republish"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn authored_fields_share_the_gpu_heightfield_key_across_appearance_edits() {
    let mut app = app();
    let product = product();
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Heightfield3dAsset>(product)
        .unwrap();
    world.resource_mut::<Assets<Heightfield3dAsset>>().insert(
        handle,
        Heightfield3dAsset::flat(2, 2, Vec2::ONE, 2.0).unwrap(),
    );
    let terrain = world
        .spawn(Terrain3dSource {
            heightfield: Some(product),
            ..Default::default()
        })
        .id();
    let [first, second] = std::array::from_fn(|_| {
        world
            .spawn(FoliageField3dSource {
                heightfield: Some(product),
                ..Default::default()
            })
            .id()
    });
    app.update().unwrap();
    let resident = Arc::clone(&app.world().get::<Terrain3d>(terrain).unwrap().heightfield);
    for field in [first, second] {
        assert!(Arc::ptr_eq(
            &resident,
            &app.world()
                .get::<FoliageField3d>(field)
                .unwrap()
                .heightfield
        ));
    }

    let mut source = app
        .world_mut()
        .unwrap()
        .get_mut::<FoliageField3dSource>(first)
        .unwrap();
    source.settings.seed = 23;
    source.settings.tip_color = nara_core::Color::WHITE;
    app.update().unwrap();
    let foliage = app.world().get::<FoliageField3d>(first).unwrap();
    assert_eq!(foliage.settings.seed, 23);
    assert_eq!(foliage.settings.tip_color, nara_core::Color::WHITE);
    assert!(Arc::ptr_eq(&resident, &foliage.heightfield));
}

#[test]
fn unchanged_nan_fields_do_not_reinsert_runtime_components() {
    let mut app = app();
    let product = product();
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<Heightfield3dAsset>(product)
        .unwrap();
    world.resource_mut::<Assets<Heightfield3dAsset>>().insert(
        handle,
        Heightfield3dAsset::flat(2, 2, Vec2::ONE, 2.0).unwrap(),
    );
    let entity = world
        .spawn((
            Terrain3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
            FoliageField3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
        ))
        .id();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    world
        .get_mut::<Terrain3dSource>(entity)
        .unwrap()
        .settings
        .skirt_depth = f32::NAN;
    world
        .get_mut::<FoliageField3dSource>(entity)
        .unwrap()
        .settings
        .spacing = f32::NAN;
    app.update().unwrap();
    let row = app.world().entity(entity);
    let terrain = row.get_ref::<Terrain3d>().unwrap();
    let foliage = row.get_ref::<FoliageField3d>().unwrap();
    assert!(terrain.settings.skirt_depth.is_nan());
    assert!(foliage.settings.spacing.is_nan());
    let ticks = (terrain.last_changed(), foliage.last_changed());
    for _ in 0..2 {
        app.update().unwrap();
        let row = app.world().entity(entity);
        assert_eq!(row.get_ref::<Terrain3d>().unwrap().last_changed(), ticks.0);
        assert_eq!(
            row.get_ref::<FoliageField3d>().unwrap().last_changed(),
            ticks.1
        );
    }
}
