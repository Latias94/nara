use std::sync::Arc;

use nara_app::App;

use nara_asset::{
    AssetAppExt, AssetError, AssetLoadError, AssetPlugin, AssetServer, AssetStates, Assets,
    RuntimeAssetMode, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    load_asset_product_sync, prepare_asset_product,
    source::{MemoryAssetSource, asset_product_path},
};

use super::*;

#[test]
fn registered_loaders_publish_npak_products_and_record_exact_dependency_edges() {
    let mesh = mesh();
    let skeleton = skeleton();
    let material = material();
    let model = model();
    let model_bytes = model.encode_cooked().unwrap();
    let mesh_bytes = mesh.encode_cooked().unwrap();
    let material_bytes = material.encode_cooked().unwrap();
    let skeleton_bytes = skeleton.encode_cooked().unwrap();
    let raw = NpakCompression::None;
    let archive = encode_npak(&[
        NpakInput::for_product(product(10, 0), NpakEntryKind::Model, &model_bytes, raw),
        NpakInput::for_product(product(10, 1), NpakEntryKind::Mesh, &mesh_bytes, raw),
        NpakInput::for_product(
            product(10, 2),
            NpakEntryKind::Material3d,
            &material_bytes,
            raw,
        ),
        NpakInput::for_product(
            product(10, 3),
            NpakEntryKind::Skeleton,
            &skeleton_bytes,
            raw,
        ),
        NpakInput::for_product(product(10, 4), NpakEntryKind::Image, b"", raw),
        NpakInput::for_product(product(10, 5), NpakEntryKind::PropertyAnimation, b"", raw),
        NpakInput::for_product(product(10, 6), NpakEntryKind::PropertyAnimation, b"", raw),
        NpakInput::for_product(product(30, 0), NpakEntryKind::Image, b"", raw),
    ])
    .unwrap();
    let source =
        RuntimeAssetSource::from_npak_archive(Arc::new(NpakArchive::from_bytes(archive).unwrap()));
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    register_model_asset_loaders(&mut app).unwrap();
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();

    let model_handle = load_asset_product_sync::<ModelAsset>(world, product(10, 0)).unwrap();
    let mesh_handle = load_asset_product_sync::<MeshAsset>(world, product(10, 1)).unwrap();
    let material_handle =
        load_asset_product_sync::<Material3dAsset>(world, product(10, 2)).unwrap();
    let skeleton_handle = load_asset_product_sync::<SkeletonAsset>(world, product(10, 3)).unwrap();

    assert_eq!(
        world.resource::<Assets<ModelAsset>>().get(model_handle),
        Some(&model)
    );
    assert_eq!(
        world.resource::<Assets<MeshAsset>>().get(mesh_handle),
        Some(&mesh)
    );
    assert_eq!(
        world
            .resource::<Assets<Material3dAsset>>()
            .get(material_handle),
        Some(&material)
    );
    assert_eq!(
        world
            .resource::<Assets<SkeletonAsset>>()
            .get(skeleton_handle),
        Some(&skeleton)
    );
    let states = world.resource::<AssetStates>();
    assert_eq!(
        states.state(model_handle.id()).unwrap().dependencies(),
        &[
            product(10, 1),
            product(10, 2),
            product(10, 3),
            product(10, 5),
            product(10, 6)
        ]
    );
    assert_eq!(
        states.state(material_handle.id()).unwrap().dependencies(),
        &[product(10, 4), product(30, 0)]
    );
}

#[test]
fn model_loader_checks_the_linked_clip_kind_and_product_payload_mode() {
    let reference = product(10, 0);
    let clip = product(10, 5);
    let bytes = ModelAsset::with_animations(Vec::new(), vec![clip])
        .unwrap()
        .encode_cooked()
        .unwrap();
    let memory_source = |mode, clip_kind| {
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_product_path(reference), bytes.clone())
            .unwrap();
        RuntimeAssetSource::from_memory_products(
            mode,
            files,
            [(reference, NpakEntryKind::Model), (clip, clip_kind)],
        )
    };

    let source = memory_source(RuntimeAssetMode::Cooked, NpakEntryKind::Raw);
    let Err(AssetLoadError::Decode { source, .. }) =
        prepare_asset_product(&source, reference, &ModelAssetLoader)
    else {
        panic!("model loader accepted an animation reference to a raw product");
    };
    assert!(matches!(
        source.downcast_ref::<ModelAssetLoaderError>(),
        Some(ModelAssetLoaderError::Link(AssetError::WrongRuntimeProductKind {
            reference, expected: NpakEntryKind::PropertyAnimation, actual: NpakEntryKind::Raw
        })) if *reference == clip
    ));

    let source = memory_source(RuntimeAssetMode::Cooked, NpakEntryKind::PropertyAnimation);
    let prepared = prepare_asset_product(&source, reference, &ModelAssetLoader).unwrap();
    assert_eq!(prepared.dependencies(), &[clip]);

    let source = memory_source(RuntimeAssetMode::Source, NpakEntryKind::PropertyAnimation);
    let Err(AssetLoadError::Decode { source, .. }) =
        prepare_asset_product(&source, reference, &ModelAssetLoader)
    else {
        panic!("model loader decoded source bytes as a cooked product");
    };
    assert!(matches!(
        source.downcast_ref::<ModelAssetLoaderError>(),
        Some(ModelAssetLoaderError::SourceUnsupported)
    ));
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[test]
fn development_model_loader_checks_an_imported_link_kind() {
    use std::fs;

    use nara_asset::{ImportedBundle, ImportedProduct, ImporterRegistry};

    let reference = product(10, 0);
    let clip = product(10, 5);
    let bytes = ModelAsset::with_animations(Vec::new(), vec![clip])
        .unwrap()
        .encode_cooked()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("model.fixture"), b"").unwrap();
    fs::write(
        assets.join("model.fixture.meta"),
        format!(
            "(id:\"{}\",importer:\"test.model\",settings:())",
            reference.source_id()
        ),
    )
    .unwrap();
    let mut importers = ImporterRegistry::new();
    importers
        .register_adapter("test.model", "1", move |_, _| {
            ImportedBundle::new(
                ImportedProduct::new(reference, NpakEntryKind::Model, bytes.clone(), vec![clip]),
                vec![ImportedProduct::new(
                    clip,
                    NpakEntryKind::Raw,
                    vec![],
                    vec![],
                )],
            )
        })
        .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        root.path(),
        "assets",
        importers,
        "test",
    )
    .unwrap();
    let Err(AssetLoadError::Decode { source, .. }) =
        prepare_asset_product(&source, reference, &ModelAssetLoader)
    else {
        panic!("model loader accepted an imported clip reference to a raw product");
    };
    assert!(matches!(source.downcast_ref::<ModelAssetLoaderError>(),
        Some(ModelAssetLoaderError::Link(AssetError::WrongRuntimeProductKind {
            reference, expected: NpakEntryKind::PropertyAnimation, actual: NpakEntryKind::Raw
        })) if *reference == clip));
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
#[test]
fn watched_image_companion_only_advances_its_own_product_revision() {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    use nara_ecs::World;

    use nara_asset::{
        Asset, AssetEvent, AssetEventKind, AssetEvents, AssetSlotRevision, AssetVersion, Handle,
        ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
        image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
        watch::ProjectImportWatchPlugin,
    };

    fn revision<T: Asset>(world: &World, handle: Handle<T>) -> (AssetVersion, AssetSlotRevision) {
        (
            world
                .resource::<AssetStates>()
                .version(handle.id())
                .unwrap(),
            world.resource::<Assets<T>>().slot_revision(handle),
        )
    }

    let model_ref = product(10, 0);
    let mesh_ref = product(10, 1);
    let material_ref = product(10, 2);
    let skeleton_ref = product(10, 3);
    let image_ref = product(10, 4);
    let model = ModelAsset::new(model().nodes().to_vec()).unwrap();
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color_texture: Some(texture(image_ref)),
        ..Default::default()
    })
    .unwrap();
    let primary = ImportedProduct::new(
        model_ref,
        NpakEntryKind::Model,
        model.encode_cooked().unwrap(),
        model
            .dependencies()
            .map(|(reference, _)| reference)
            .collect(),
    );
    let model_products = [
        ImportedProduct::new(
            mesh_ref,
            NpakEntryKind::Mesh,
            mesh().encode_cooked().unwrap(),
            vec![],
        ),
        ImportedProduct::new(
            material_ref,
            NpakEntryKind::Material3d,
            material.encode_cooked().unwrap(),
            vec![image_ref],
        ),
        ImportedProduct::new(
            skeleton_ref,
            NpakEntryKind::Skeleton,
            skeleton().encode_cooked().unwrap(),
            vec![],
        ),
    ];
    let mut importers = ImporterRegistry::new();
    importers
        .register_adapter("test.model", "1", move |_, context| {
            let pixels = context
                .dependency_io()
                .unwrap()
                .read_path("albedo.rgba", 4)
                .map_err(ImportError::adapter)?;
            let image = ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                pixels,
            )
            .map_err(ImportError::adapter)?;
            let mut products = model_products.to_vec();
            products.push(ImportedProduct::new(
                image_ref,
                NpakEntryKind::Image,
                image.encode_cooked().map_err(ImportError::adapter)?,
                vec![],
            ));
            ImportedBundle::new(primary.clone(), products)
        })
        .unwrap();

    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let initial_pixels = [12, 34, 56, 255];
    let edited_pixels = [98, 76, 54, 255];
    for (path, id, importer, bytes) in [
        (
            "model.fixture",
            model_ref.source_id(),
            "test.model",
            &b"model"[..],
        ),
        (
            "albedo.rgba",
            product(30, 0).source_id(),
            "nara.raw",
            &initial_pixels[..],
        ),
    ] {
        fs::write(assets.join(path), bytes).unwrap();
        fs::write(
            assets.join(format!("{path}.meta")),
            format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        root.path(),
        "assets",
        importers,
        "test",
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    register_model_asset_loaders(&mut app).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.set_asset_source(source).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let model = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let mesh = load_asset_product_sync::<MeshAsset>(world, mesh_ref).unwrap();
    let material = load_asset_product_sync::<Material3dAsset>(world, material_ref).unwrap();
    let skeleton = load_asset_product_sync::<SkeletonAsset>(world, skeleton_ref).unwrap();
    let image = load_asset_product_sync::<ImageAsset>(world, image_ref).unwrap();
    let model_revisions = |world: &World| {
        [
            revision(world, model),
            revision(world, mesh),
            revision(world, material),
            revision(world, skeleton),
        ]
    };
    let before = model_revisions(world);
    let image_before = revision(world, image);
    world.resource_mut::<AssetEvents>().drain();

    fs::write(assets.join("albedo.rgba"), edited_pixels).unwrap();
    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if app
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(image)
            .unwrap()
            .pixels()
            == edited_pixels
        {
            break;
        }
        assert!(Instant::now() < deadline, "watched image did not reload");
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }

    let world = app.world_mut().unwrap();
    assert_eq!(model_revisions(world), before);
    let image_after = revision(world, image);
    assert_eq!(
        image_after.0,
        AssetVersion::from_raw(image_before.0.raw() + 1)
    );
    assert_ne!(image_after.1, image_before.1);
    assert_eq!(
        world.resource_mut::<AssetEvents>().drain(),
        [AssetEvent::new(
            image.id(),
            image_after.0,
            AssetEventKind::Modified
        )]
    );
}

#[test]
fn registering_after_one_loader_exists_does_not_change_the_registry() {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.register_asset_loader(ModelAssetLoader).unwrap();
    assert!(register_model_asset_loaders(&mut app).is_err());
    let registry = app.world().resource::<AssetServer>().loader_registry();
    assert!(registry.contains::<ModelAsset>());
    assert!(!registry.contains::<MeshAsset>());
    assert!(!registry.contains::<Material3dAsset>());
    assert!(!registry.contains::<SkeletonAsset>());
}
