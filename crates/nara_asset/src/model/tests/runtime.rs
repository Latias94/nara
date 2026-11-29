use std::sync::Arc;

use nara_app::App;

use crate::{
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

    use crate::{ImportedBundle, ImportedProduct, ImporterRegistry};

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
