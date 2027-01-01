use super::*;
#[test]
fn triangle_selection_skips_lines_and_degenerate_faces() {
    use nara_asset::model::Indices;
    let points = vec![Vec3::ZERO, Vec3::X, Vec3::Y];
    let line = MeshAsset::from_streams(
        points.clone(),
        Indices::U32(vec![0, 1]),
        Default::default(),
        MeshTopology::LineList,
        vec![],
    )
    .unwrap();
    let flat = MeshAsset::new(points.clone(), vec![0, 0, 0], Default::default()).unwrap();
    let tri = MeshAsset::new(points, vec![0, 1, 2], Default::default()).unwrap();
    let mesh = ColliderProduct::MeshBounds;
    let strict = mesh.intersection(ColliderProduct::MeshTrimesh).unwrap();
    assert_eq!(strict, ColliderProduct::MeshTrimesh);
    assert!(mesh.intersection(ColliderProduct::ConvexHullSet).is_none());
    assert_eq!(
        select_mesh([(0, &line), (1, &tri)].into_iter(), true).unwrap(),
        1
    );
    assert_eq!(
        select_mesh([(0, &line), (1, &tri)].into_iter(), false).unwrap(),
        0
    );
    for invalid in [&line, &flat] {
        assert!(
            select_mesh([(0, invalid)].into_iter(), true)
                .unwrap_err()
                .contains("TriangleList")
        );
    }
}
#[test]
fn prepared_model_reuses_pick_triangles_and_retains_embedded_images() {
    use nara_asset::{
        AssetScanMode,
        model::{GlbExportMaterial, GlbExportTexture, export_mesh_to_glb},
    };
    use nara_scene::authoring::SceneEntity;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let directory = root.join("assets");
    std::fs::create_dir(&directory).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let key = AssetProductRef::primary(id);
    let mesh = nara_geometry_gen::cuboid(Vec3::splat(40.)).unwrap();
    let material = GlbExportMaterial {
        base_color_texture: Some(GlbExportTexture::Rgba8 {
            width: 1,
            height: 1,
            pixels: &[42, 168, 152, 255],
        }),
        ..Default::default()
    };
    std::fs::write(
        directory.join("large.glb"),
        export_mesh_to_glb(&mesh, &material).unwrap(),
    )
    .unwrap();
    std::fs::write(
        directory.join("large.glb.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.baozi",settings:())"#),
    )
    .unwrap();

    let mut document = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838373".parse().unwrap());
    let mut row = SceneEntity::new(
        "80b87da8-b82a-4a5f-90d0-ab6ea3770001".parse().unwrap(),
        "Large",
    );
    row.set(&ModelScene3dSource {
        model: key,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "none".into(),
    })
    .unwrap();
    document.entities.push(row);
    let source = DirAssetSource::new(root).unwrap();
    let database = ProjectAssetDatabase::scan(
        root,
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::ReadOnly,
    )
    .unwrap();
    let load = |previous: &PreviewAssets| {
        PreviewAssets::load(&document, &source, &database, previous).unwrap()
    };
    let first = load(&PreviewAssets::default());
    let second = load(&first);
    assert_eq!(first.models[&key].triangles.len(), 12);
    assert!(Arc::ptr_eq(
        &first.models[&key].triangles,
        &second.models[&key].triangles
    ));
    assert!(!first.models[&key].images.is_empty());
}

#[test]
fn collision_only_model_cache_reuses_import_and_rechecks_the_source() {
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    std::fs::write(
        root.path().join("nara.toml"),
        "[project]\nname = 'Collision cache'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d/assets");
    for name in ["relay-robot.glb", "relay-robot.glb.meta"] {
        std::fs::copy(fixture.join(name), assets.join(name)).unwrap();
    }
    let project = EditorProject::open(root.path()).unwrap();
    let id = project
        .asset_reference(&VfsPath::new("relay-robot.glb").unwrap())
        .unwrap()
        .id;
    let cache = CollisionModels::default();
    let first = cache.load(&project, id).unwrap();
    assert!(Arc::ptr_eq(&first, &cache.load(&project, id).unwrap()));
    let sidecar = project.asset_directory().join("relay-robot.glb.meta");
    let original = std::fs::read(&sidecar).unwrap();
    std::fs::write(&sidecar, b"invalid").unwrap();
    assert!(cache.load(&project, id).is_err());
    std::fs::write(&sidecar, original).unwrap();
    assert!(Arc::ptr_eq(&first, &cache.load(&project, id).unwrap()));
    std::fs::write(
        project.asset_directory().join("relay-robot.glb"),
        b"invalid",
    )
    .unwrap();
    assert!(cache.load(&project, id).is_err());
}
