use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    model::MeshAsset,
};
use nara_core::AssetId;
use nara_scene::spatial::SpatialPlugin;

use nara_render_3d::{MultiMesh3d, MultiMeshLod3d, Render3dCorePlugin};

#[test]
fn multimesh_requests_products_used_only_by_its_lods() {
    let source: AssetId = "0193f601-2100-7000-8000-000000000001".parse().unwrap();
    let products = ["middle", "far"].map(|name| AssetProductRef::named(source, name).unwrap());
    let quad = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
    let bytes = quad.encode_cooked().unwrap();
    let inputs = products.map(|product| {
        NpakInput::for_product(product, NpakEntryKind::Mesh, &bytes, NpakCompression::None)
    });
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let mut multi = MultiMesh3d::from_mesh(quad, Default::default());
    multi.lods = products
        .into_iter()
        .zip([10.0, 25.0])
        .map(|(product, min_distance)| MultiMeshLod3d {
            material: None,
            mesh: product.into(),
            min_distance,
            max_screen_fraction: None,
        })
        .collect();
    app.world_mut().unwrap().spawn(multi);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        if products.into_iter().all(|product| {
            world
                .resource::<AssetServer>()
                .get_product_handle::<MeshAsset>(product)
                .is_some_and(|handle| world.resource::<Assets<MeshAsset>>().get(handle).is_some())
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "multi-mesh LOD products did not load"
        );
        std::thread::yield_now();
    }
}

#[test]
fn projection_only_changes_invalidate_the_camera_snapshot() {
    use nara_render_3d::Camera;
    use nara_scene::components::CameraSource;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let entity = app.world_mut().unwrap().spawn(CameraSource::pbr_3d()).id();
    app.update().unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(entity)
        .unwrap()
        .order = 7;
    app.update().unwrap();
    let live = *app.world().get::<Camera>(entity).unwrap();
    assert_eq!(live.order, 7);
    app.world_mut()
        .unwrap()
        .get_mut::<CameraSource>(entity)
        .unwrap()
        .near = -1.;
    app.update().unwrap();
    assert_eq!(app.world().get::<Camera>(entity), Some(&live));
    app.world_mut()
        .unwrap()
        .get_mut::<CameraSource>(entity)
        .unwrap()
        .near = 0.25;
    app.update().unwrap();
    let updated = app.world().get::<Camera>(entity).unwrap();
    assert_eq!((updated.order, updated.projection.near()), (7, 0.25));
}

#[test]
fn settled_shared_and_unique_meshes_visit_only_the_changed_percent() {
    use nara_asset::{allocate_anonymous_handle, model::Material3dAsset};
    use nara_render_3d::{
        LodGroup3d, LodLevel3d, LodState, Mesh3d, Render3dPrepStats, StandardMaterial,
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let quad = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
    let shared = Arc::new(Material3dAsset::default());
    let mesh = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(mesh, (*quad).clone());
    let mut actors = Vec::new();
    let mut unique = Vec::new();
    for index in 0..1000 {
        let material = if index % 2 == 0 {
            StandardMaterial::from_asset(shared.clone())
        } else {
            let slot = allocate_anonymous_handle().unwrap();
            world
                .resource_mut::<Assets<Material3dAsset>>()
                .insert(slot, Material3dAsset::default());
            unique.push(slot);
            StandardMaterial(slot.into())
        };
        let mut entity = world.spawn((
            Mesh3d::from_mesh(quad.clone()),
            material,
            LodGroup3d {
                levels: vec![LodLevel3d {
                    mesh: mesh.into(),
                    max_distance: None,
                    material: None,
                }],
                ..Default::default()
            },
        ));
        if index % 4 == 0 {
            entity.insert(MultiMesh3d::from_mesh(quad.clone(), Default::default()));
        }
        actors.push(entity.id());
    }
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        *app.world().resource::<Render3dPrepStats>()
    };
    let warm = step(&mut app);
    assert_eq!(
        (warm.authored_entities_visited, warm.lod_groups_rebuilt),
        (1000, 1000)
    );
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    // Direct slot replacement has no component change tick or asset publication event.
    for &slot in &unique[..10] {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<Material3dAsset>>()
            .insert(slot, Material3dAsset::default());
    }
    let edited = step(&mut app);
    assert_eq!(
        (edited.authored_entities_visited, edited.lod_groups_rebuilt),
        (10, 0)
    );
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    for &actor in &actors[..10] {
        let world = app.world_mut().unwrap();
        world
            .entity_mut(actor)
            .insert(StandardMaterial::from_color(nara_core::Color::BLACK));
        world.get_mut::<LodGroup3d>(actor).unwrap().levels[0].max_distance = Some(10.);
    }
    let dirty = step(&mut app);
    assert_eq!(
        (
            dirty.authored_entities_visited,
            dirty.lod_groups_visited,
            dirty.lod_groups_rebuilt
        ),
        (10, 10, 10)
    );
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    let world = app.world_mut().unwrap();
    for &actor in &actors[..10] {
        world.despawn(actor);
    }
    world.resource_mut::<Assets<MeshAsset>>().remove(mesh);
    assert_eq!(step(&mut app).lod_groups_rebuilt, 990);
    assert!(
        app.world()
            .get::<LodState>(actors[10])
            .unwrap()
            .resident_mesh(0)
            .is_none()
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<MeshAsset>>()
        .insert(mesh, (*quad).clone());
    assert_eq!(step(&mut app).lod_groups_rebuilt, 990);
    assert!(
        app.world()
            .get::<LodState>(actors[10])
            .unwrap()
            .resident_mesh(0)
            .is_some()
    );
    assert_eq!(step(&mut app), Render3dPrepStats::default());
}

#[test]
fn detail_products_load_replace_and_stop_tracking_on_removal_and_remount() {
    use nara_asset::{
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        set_runtime_asset_source,
    };
    use nara_render_3d::{DetailLayer3d, Mesh3d, Render3dPrepStats, TextureRef};

    let products = [1, 2, 3, 4, 5].map(|id| AssetProductRef::from_bytes([id; 32]).unwrap());
    let source = || {
        let bytes = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4],
        )
        .unwrap()
        .encode_cooked()
        .unwrap();
        let inputs = products.map(|product| {
            NpakInput::for_product(product, NpakEntryKind::Image, &bytes, NpakCompression::None)
        });
        let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
        RuntimeAssetSource::from_npak_archive(Arc::new(archive))
    };
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        nara_asset::image::ImagePlugin,
        SpatialPlugin,
        Render3dCorePlugin,
    ))
    .unwrap();
    app.set_asset_source(source()).unwrap();
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        *app.world().resource::<Render3dPrepStats>()
    };
    let wait_for_images = |app: &mut App, layer: &DetailLayer3d| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while layer
            .textures()
            .any(|(_, map)| map.resolve(app.world()).is_none())
        {
            assert!(Instant::now() < deadline, "detail products did not load");
            step(app);
            std::thread::yield_now();
        }
    };
    let [albedo, normal, roughness, mask, replacement] = products.map(TextureRef::product);
    let mut layer = DetailLayer3d {
        albedo: Some(albedo),
        normal: Some(normal),
        roughness: Some(roughness),
        mask: Some(mask),
        ..Default::default()
    };
    assert!(
        layer
            .textures()
            .all(|(_, map)| map.resolve(app.world()).is_none())
    );
    let mesh = Mesh3d::from_mesh(nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap());
    let actor = app.world_mut().unwrap().spawn((mesh, layer.clone())).id();
    assert_eq!(step(&mut app).authored_unique_products_requested, 4);
    wait_for_images(&mut app, &layer);
    assert!(replacement.resolve(app.world()).is_none());
    layer = DetailLayer3d {
        normal: Some(replacement),
        ..Default::default()
    };
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(layer.clone());
    step(&mut app);
    wait_for_images(&mut app, &layer);
    set_runtime_asset_source(app.world_mut().unwrap(), source()).unwrap();
    assert_eq!(step(&mut app).authored_unique_products_requested, 1);
    wait_for_images(&mut app, &layer);
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .remove::<DetailLayer3d>();
    assert_eq!(step(&mut app).authored_entities_visited, 1);
    set_runtime_asset_source(app.world_mut().unwrap(), source()).unwrap();
    assert_eq!(step(&mut app).authored_unique_products_requested, 0);
}

#[test]
fn remount_and_hot_reload_refresh_only_live_product_bindings() {
    use nara_asset::{
        load_asset_product_sync, reload_asset_product_sync, set_runtime_asset_source,
    };
    use nara_render_3d::{LodGroup3d, LodLevel3d, LodState, Mesh3d, Render3dPrepStats};
    let product = AssetProductRef::primary("0193f601-2100-7000-8000-000000000015".parse().unwrap());
    let source = |size| {
        let bytes = nara_render_3d::geometry::quad(nara_core::Vec2::splat(size))
            .unwrap()
            .encode_cooked()
            .unwrap();
        let archive = NpakArchive::from_bytes(
            encode_npak(&[NpakInput::for_product(
                product,
                NpakEntryKind::Mesh,
                &bytes,
                NpakCompression::None,
            )])
            .unwrap(),
        )
        .unwrap();
        RuntimeAssetSource::from_npak_archive(Arc::new(archive))
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    app.set_asset_source(source(1.)).unwrap();
    let world = app.world_mut().unwrap();
    load_asset_product_sync::<MeshAsset>(world, product).unwrap();
    let group = LodGroup3d {
        levels: vec![LodLevel3d {
            mesh: product.into(),
            material: None,
            max_distance: None,
        }],
        ..Default::default()
    };
    let actors = [(); 2].map(|_| world.spawn((Mesh3d(product.into()), group.clone())).id());
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        *app.world().resource::<Render3dPrepStats>()
    };
    let initial = step(&mut app);
    assert_eq!(
        (
            initial.authored_unique_products_requested,
            initial.lod_levels_requested
        ),
        (1, 1)
    );
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    let bounds = |app: &App| {
        app.world()
            .get::<LodState>(actors[0])
            .unwrap()
            .resident_mesh(0)
            .unwrap()
            .bounds()
    };
    let before = bounds(&app);
    let world = app.world_mut().unwrap();
    world.despawn(actors[1]);
    set_runtime_asset_source(world, source(2.)).unwrap();
    assert_eq!(step(&mut app).lod_groups_rebuilt, 1);
    reload_asset_product_sync::<MeshAsset>(app.world_mut().unwrap(), product).unwrap();
    let changed = step(&mut app);
    assert_eq!(
        (
            changed.authored_entities_visited,
            changed.lod_groups_rebuilt
        ),
        (1, 1)
    );
    assert_ne!(bounds(&app), before);
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    app.world_mut().unwrap().despawn(actors[0]);
    step(&mut app);
    set_runtime_asset_source(app.world_mut().unwrap(), source(3.)).unwrap();
    assert_eq!(step(&mut app), Render3dPrepStats::default());
}

#[test]
fn shader_kind_loads_synchronously_immediately_after_plugins() {
    let product = AssetProductRef::from_bytes([41; 32]).unwrap();
    let bytes = include_bytes!("../fixtures/tint.nm3s");
    let input = NpakInput::for_product(
        product,
        NpakEntryKind::Shader3d,
        bytes,
        NpakCompression::None,
    );
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    app.set_asset_source(
        RuntimeAssetSource::from_npak_bytes(encode_npak(&[input]).unwrap()).unwrap(),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let id = nara_asset::load_product_dependency_sync(world, product).unwrap();
    let shader = world
        .resource::<AssetServer>()
        .get_product_handle::<nara_render_3d::Shader3dAsset>(product)
        .unwrap();
    assert_eq!(id, shader.id());
    assert!(
        world
            .resource::<Assets<nara_render_3d::Shader3dAsset>>()
            .get(shader)
            .is_some()
    );
}

#[test]
fn lod_exclusive_shader_retries_until_resident_and_retires_on_removal() {
    use nara_asset::model::{CustomShaderBinding3d, Material3dAsset, Material3dDescriptor};
    let product = AssetProductRef::from_bytes([42; 32]).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let material = Material3dAsset::new(Material3dDescriptor {
        custom_shader: Some(Box::new(CustomShaderBinding3d {
            shader: product,
            interface_digest: None,
            parameters: Default::default(),
            textures: vec![],
        })),
        ..Default::default()
    })
    .unwrap();
    let mesh = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
    let id = app
        .world_mut()
        .unwrap()
        .spawn(nara_render_3d::LodGroup3d {
            levels: vec![nara_render_3d::LodLevel3d {
                mesh: nara_asset::AssetSlot::Inline(mesh),
                material: Some(nara_asset::AssetSlot::Inline(Arc::new(material))),
                max_distance: None,
            }],
            hysteresis: 0.,
        })
        .id();
    for _ in 0..2 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    let bytes = include_bytes!("../fixtures/tint.nm3s");
    let input = NpakInput::for_product(
        product,
        NpakEntryKind::Shader3d,
        bytes,
        NpakCompression::None,
    );
    nara_asset::set_runtime_asset_source(
        app.world_mut().unwrap(),
        RuntimeAssetSource::from_npak_bytes(encode_npak(&[input]).unwrap()).unwrap(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        if world
            .resource::<AssetServer>()
            .get_product_handle::<nara_render_3d::Shader3dAsset>(product)
            .is_some_and(|h| {
                world
                    .resource::<Assets<nara_render_3d::Shader3dAsset>>()
                    .get(h)
                    .is_some()
            })
        {
            break;
        }
        assert!(Instant::now() < deadline);
    }
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .remove::<nara_render_3d::LodGroup3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<nara_render_3d::LodState>(id).is_none());
}

#[test]
fn multimesh_lod_material_requests_shader_product_even_with_ecs_shader_material() {
    use nara_asset::model::{CustomShaderBinding3d, Material3dAsset, Material3dDescriptor};
    use nara_render_data_3d::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
    };

    let product = AssetProductRef::from_bytes([43; 32]).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let bytes = include_bytes!("../fixtures/tint.nm3s");
    let input = NpakInput::for_product(
        product,
        NpakEntryKind::Shader3d,
        bytes,
        NpakCompression::None,
    );
    nara_asset::set_runtime_asset_source(
        app.world_mut().unwrap(),
        RuntimeAssetSource::from_npak_bytes(encode_npak(&[input]).unwrap()).unwrap(),
    )
    .unwrap();
    let lod_material = Material3dAsset::new(Material3dDescriptor {
        custom_shader: Some(Box::new(CustomShaderBinding3d {
            shader: product,
            interface_digest: None,
            parameters: Default::default(),
            textures: vec![],
        })),
        ..Default::default()
    })
    .unwrap();
    let mesh = nara_render_3d::geometry::quad(nara_core::Vec2::ONE).unwrap();
    let host_shader = {
        let world = app.world_mut().unwrap();
        let handle = world.resource_scope(|world, mut server: nara_ecs::Mut<AssetServer>| {
            world
                .resource_mut::<Assets<nara_render_3d::Shader3dAsset>>()
                .add(
                    &mut server,
                    nara_render_3d::Shader3dAsset::from_cooked(bytes).unwrap(),
                )
                .unwrap()
        });
        let shaders = world.resource::<Assets<nara_render_3d::Shader3dAsset>>();
        nara_render_3d::ShaderMaterial3d::from_live_asset(handle, shaders).unwrap()
    };
    let multi = MultiMesh3d::from_mesh(
        Arc::clone(&mesh),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
    )
    .with_lods([MultiMeshLod3d {
        mesh: nara_asset::AssetSlot::Inline(mesh),
        material: Some(nara_asset::AssetSlot::Inline(Arc::new(lod_material))),
        min_distance: 10.0,
        max_screen_fraction: None,
    }]);
    app.world_mut().unwrap().spawn((multi, host_shader));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        if world
            .resource::<AssetServer>()
            .get_product_handle::<nara_render_3d::Shader3dAsset>(product)
            .is_some_and(|h| {
                world
                    .resource::<Assets<nara_render_3d::Shader3dAsset>>()
                    .get(h)
                    .is_some()
            })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "LOD custom shader product was never requested when host has ECS ShaderMaterial3d"
        );
    }
}

#[test]
fn fog_tracks_changes_and_only_clears_owned_components() {
    use nara_render_3d::Fog3d;
    use nara_scene::components::Fog3dSource;

    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Render3dCorePlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let owned = world.spawn(Fog3dSource::default()).id();
    let runtime = world.spawn((Fog3dSource::default(), Fog3d::default())).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    for entity in [owned, runtime] {
        world.get_mut::<Fog3d>(entity).unwrap().base_height = 42.0;
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity).unwrap().base_height, 42.0);
        world.get_mut::<Fog3dSource>(entity).unwrap().mode = "invalid".into();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<Fog3d>(owned).is_none());
    assert_eq!(world.get::<Fog3d>(runtime).unwrap().base_height, 42.0);
    for entity in [owned, runtime] {
        world.entity_mut(entity).insert(Fog3dSource::default());
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    for entity in [owned, runtime] {
        assert_eq!(world.get::<Fog3d>(entity), Some(&Fog3d::default()));
        world.entity_mut(entity).remove::<Fog3dSource>();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<Fog3d>(owned).is_none());
    assert!(world.get::<Fog3d>(runtime).is_some());
}

#[test]
fn removing_a_group_retires_its_resident_state() {
    use nara_render_3d::{LodGroup3d, LodLevel3d, LodState};
    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, nara_scene::spatial::SpatialPlugin))
        .unwrap();
    app.add_plugins(Render3dCorePlugin).unwrap();
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn(LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(2.0),
                mesh: nara_asset::allocate_anonymous_handle().unwrap().into(),
                material: None,
            }],
            ..Default::default()
        })
        .id();
    assert!(world.get::<LodState>(entity).is_some());
    world.entity_mut(entity).remove::<LodGroup3d>();
    world.flush();
    assert!(world.get::<LodState>(entity).is_none());
    let authored = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: None,
            mesh: AssetProductRef::primary("d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap())
                .into(),
            material: None,
        }],
        ..Default::default()
    };
    world.entity_mut(entity).insert(authored.clone());
    assert_eq!(world.get::<LodGroup3d>(entity), Some(&authored));
    assert!(world.get::<LodState>(entity).is_some());
}
