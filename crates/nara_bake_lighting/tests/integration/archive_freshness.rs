use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImportContext, ImportDependencyIo, ImportError, ImportedBundle, NpakEntryKind,
    cooked::{NpakCompression, NpakInput, encode_npak},
    model::{MeshAsset, MeshAttributes},
};
use nara_bake_lighting::{BakeLightingOptions, bake_project_lighting};
use nara_cook::{
    baked_scene::SceneFreshness,
    delivery::{
        DeliveryError, DeliveryReport, cook_project_with_importers, default_importers,
        verify_delivery_archive_interruptible,
    },
    process::ProjectTrust,
    schema::{SCHEMA_CACHE_PATH, builtin_subsystem_schemas},
    source::{Inspection, inspection_catalog},
};
use nara_core::{AssetId, Vec2, Vec3};
use nara_render_data_3d::{Lightmap3dSource, LightmapUvRect};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::Mesh3d,
    spatial::Transform,
};

const SCENE: &str = "0193a100-1111-7000-8000-000000000901";
const MESH: &str = "0193a100-1111-7000-8000-000000000902";
const COMPANION: &str = "0193a100-1111-7000-8000-000000000903";
const ENTITY: &str = "0193a100-1111-7000-8000-000000000904";
const OTHER: &str = "0193a100-1111-7000-8000-000000000905";
const ARCHIVE: &str = nara_core::ProjectWorkspaceLayout::COOK_ARCHIVE_REL;
const RECEIPT: &str = ".nara/derived/cook/game.npak.receipt.json";

#[test]
fn archive_verification_requires_the_current_cook_abi_and_schema_catalog() {
    use nara_reflect::{
        ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    };

    let project = fixture();
    let root = project.path();
    let verify = || verify_delivery_archive_interruptible(root, Path::new("content"), || false);
    let assert_stale = |expected| {
        assert!(
            matches!(verify(), Err(DeliveryError::RecookRequired(error)) if error.to_string().contains(expected))
        );
    };
    cook(root);
    assert!(verify().unwrap().is_some());
    let path = root.join(RECEIPT);
    let bytes = fs::read(&path).unwrap();
    let current: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(current["version"], 1);
    for unsupported in [0_u32, 2_u32] {
        let mut bad_version = current.clone();
        bad_version["version"] = unsupported.into();
        fs::write(&path, serde_json::to_vec(&bad_version).unwrap()).unwrap();
        assert_stale("unsupported Cook freshness receipt version");
    }
    let mut missing_compat = current.clone();
    missing_compat["cook"]
        .as_object_mut()
        .unwrap()
        .remove("compatibility");
    fs::write(&path, serde_json::to_vec(&missing_compat).unwrap()).unwrap();
    assert_stale("missing its ABI and Schema fingerprint");
    let mut missing_imports = current.clone();
    missing_imports["cook"]["inputs"]
        .as_object_mut()
        .unwrap()
        .remove("imports");
    fs::write(&path, serde_json::to_vec(&missing_imports).unwrap()).unwrap();
    assert_stale("invalid Cook freshness receipt");
    let mut old_abi = current;
    old_abi["cook"]["compatibility"]["abi"] = "nara.cook.previous".into();
    fs::write(&path, serde_json::to_vec(&old_abi).unwrap()).unwrap();
    assert_stale("Cook ABI changed");
    fs::write(&path, bytes).unwrap();

    let added = ComponentSchema::new(
        ComponentTypeId::new("fixture.AddedSchema"),
        "Added Schema",
        ComponentSchemaVersion::ONE,
    );
    let changed = ComponentSchemaCatalog::from_components([added]).unwrap();
    let schema_cache = root.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(schema_cache.parent().unwrap()).unwrap();
    fs::write(schema_cache, changed.to_json_string().unwrap()).unwrap();
    assert_stale("Cook Schema catalog changed");
    cook(root);
    assert!(verify().unwrap().is_some());
}

fn sidecar(id: &str, importer: &str, settings: &str) -> String {
    format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#)
}

fn fixture() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("content");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Archive freshness'\nversion = '0.1.0'\n[paths]\nassets = 'content'\n[delivery]\nscenes = ['{SCENE}']\n"
        ),
    )
    .unwrap();
    fs::write(assets.join("quad.fixture"), b"stable input").unwrap();
    fs::write(
        assets.join("quad.fixture.meta"),
        sidecar(MESH, "fixture.mesh", "()"),
    )
    .unwrap();
    fs::write(assets.join("geometry.mesh"), mesh()).unwrap();
    fs::write(
        assets.join("geometry.mesh.meta"),
        sidecar(COMPANION, "nara.raw", "()"),
    )
    .unwrap();

    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut row = SceneEntity::new(ENTITY.parse().unwrap(), "Receiver");
    row.set(&Transform::default()).unwrap();
    row.set(&Mesh3d::product(AssetProductRef::primary(
        MESH.parse().unwrap(),
    )))
    .unwrap();
    row.set(&Lightmap3dSource {
        uv_rect: LightmapUvRect::new(Vec2::splat(0.125), Vec2::splat(0.75)).unwrap(),
        ..Default::default()
    })
    .unwrap();
    scene.entities.push(row);
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    fs::write(
        assets.join("main.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    fs::write(
        assets.join("main.scene.ron.meta"),
        sidecar(SCENE, "nara.scene", "()"),
    )
    .unwrap();
    project
}

fn mesh() -> Vec<u8> {
    MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0u32, 1, 2],
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap()
    .encode_cooked()
    .unwrap()
}

fn cook(root: &Path) -> DeliveryReport {
    cook_observing(root, |_| {})
}

fn cook_observing(
    root: &Path,
    after_companion: impl Fn(&ImportDependencyIo) + Send + Sync + 'static,
) -> DeliveryReport {
    try_cook(root, after_companion).unwrap()
}

fn try_cook(
    root: &Path,
    after_companion: impl Fn(&ImportDependencyIo) + Send + Sync + 'static,
) -> Result<DeliveryReport, DeliveryError> {
    cook_with_mesh_importer(root, "1", move |context| {
        let io = context
            .dependency_io()
            .ok_or(ImportError::NoProjectSource)?;
        let (_, bytes) = io
            .read_path_with_extensions("geometry", &["mesh", "alternate"], 1024 * 1024)
            .map_err(ImportError::adapter)?;
        after_companion(&io);
        Ok(bytes)
    })
}

fn cook_with_mesh_importer(
    root: &Path,
    version: &str,
    import_mesh: impl Fn(&ImportContext<'_>) -> Result<Vec<u8>, ImportError> + Send + Sync + 'static,
) -> Result<DeliveryReport, DeliveryError> {
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.mesh", version, move |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Mesh,
                import_mesh(context)?,
                Vec::new(),
            ))
        })
        .unwrap();
    cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {})
}

fn assert_bake(root: &Path, error: Option<&str>) {
    let report = bake_project_lighting(
        root,
        &BakeLightingOptions {
            dry_run: true,
            atlas_size: 64,
            ..Default::default()
        },
        || false,
    );
    if let Some(error) = error {
        assert!(!report.ok, "{report:?}");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("recook required")
                    && diagnostic.message.contains(error)),
            "{report:?}"
        );
    } else {
        assert!(report.ok, "{report:?}");
        assert!(report.atlas_texel_coverage > 0, "{report:?}");
    }
}

#[test]
fn bake_rejects_source_and_import_settings_edits_even_with_identical_cooked_products() {
    let project = fixture();
    let root = project.path();
    let cooked = cook(root);
    let original = fs::read(&cooked.archive).unwrap();
    assert_bake(root, None);

    fs::write(root.join("content/quad.fixture"), b"edited input").unwrap();
    assert_bake(
        root,
        Some("source bytes changed for 'content/quad.fixture'"),
    );
    cook(root);
    assert_bake(root, None);

    fs::write(
        root.join("content/quad.fixture.meta"),
        sidecar(MESH, "fixture.mesh", "(changed: true)"),
    )
    .unwrap();
    assert_bake(root, Some("import settings or identity changed"));
    let recooked = cook(root);
    assert_eq!(fs::read(recooked.archive).unwrap(), original);
    assert_bake(root, None);
}

#[test]
fn warm_cook_receipt_keeps_companion_content_and_stem_observations() {
    let project = fixture();
    let root = project.path();
    cook(root);
    assert_eq!(cook(root).cache_hits, 2);
    assert_bake(root, None);

    let companion = root.join("content/geometry.mesh");
    let original = fs::read(&companion).unwrap();
    let mut changed = original.clone();
    changed[0] ^= 1;
    fs::write(&companion, changed).unwrap();
    assert_bake(
        root,
        Some("source bytes changed for 'content/geometry.mesh'"),
    );
    fs::write(companion, &original).unwrap();

    fs::write(root.join("content/geometry.alternate"), original).unwrap();
    fs::write(
        root.join("content/geometry.alternate.meta"),
        sidecar(OTHER, "nara.raw", "()"),
    )
    .unwrap();
    assert_bake(root, Some("companion lookup changed"));
}

fn bake(root: &Path) -> AssetId {
    let baked = bake_project_lighting(
        root,
        &BakeLightingOptions {
            samples: 1,
            atlas_size: 64,
            ..Default::default()
        },
        || false,
    );
    assert!(baked.ok, "{:?}", baked.diagnostics);
    baked.scenes[0].entry_uuid
}

#[test]
fn bake_carries_cached_import_companions_and_stem_lookups_into_delivery_validation() {
    let project = fixture();
    let root = project.path();
    cook(root);
    assert_eq!(cook(root).cache_hits, 2);
    let baked = bake(root);
    fs::write(root.join("nara.toml"), format!("[project]\nname = 'Archive freshness'\nversion = '0.1.0'\n[paths]\nassets = 'content'\n[delivery]\nscenes = ['{baked}']\n")).unwrap();
    cook(root);
    let file = "content/geometry.mesh";
    let assert_stale = |expected: &str| {
        let error = try_cook(root, |_| {}).unwrap_err();
        assert!(
            matches!(&error, DeliveryError::StaleBakedScene { first_changed_dependency, reason, .. } if first_changed_dependency == file && reason.contains(expected)),
            "{error:?}"
        );
    };
    fs::write(root.join(file), b"different companion").unwrap();
    assert_stale("source bytes changed");
    fs::write(root.join(file), mesh()).unwrap();
    fs::write(root.join("content/geometry.alternate"), mesh()).unwrap();
    fs::write(
        root.join("content/geometry.alternate.meta"),
        sidecar(OTHER, "nara.raw", "()"),
    )
    .unwrap();
    assert_stale("companion lookup changed");
}

#[test]
fn cook_checks_the_live_mesh_importer_version_and_inspection_reports_an_unknown_adapter() {
    let project = fixture();
    let root = project.path();
    let config = root.join("nara.toml");
    cook(root);
    let baked = bake(root);
    let authored_config = fs::read_to_string(&config).unwrap();
    fs::write(&config, authored_config.replace(SCENE, &baked.to_string())).unwrap();
    assert_eq!(
        cook(root).delivery_scenes[0].freshness,
        SceneFreshness::Fresh
    );

    let index = Inspection::open(root).unwrap();
    let asset = index.resolve(&baked.to_string()).unwrap();
    let schemas = inspection_catalog(root, &mut Vec::new()).unwrap();
    let inspected = index.delivery_scene(asset, &[], Some(&schemas)).unwrap();
    assert!(
        matches!(&inspected.freshness, SceneFreshness::Unverified { reason }
        if reason.contains("content/quad.fixture") && reason.contains("fixture.mesh")),
        "{inspected:?}"
    );

    let error = cook_with_mesh_importer(root, "2", |_| Ok(mesh())).unwrap_err();
    assert!(
        matches!(&error, DeliveryError::StaleBakedScene {
        id, first_changed_dependency, reason, ..
    } if *id == baked && first_changed_dependency == "content/quad.fixture"
        && reason.contains("changed version from '1' to '2'")),
        "{error:?}"
    );
}

#[test]
fn bake_ignores_companion_bytes_only_read_by_unrelated_imports() {
    let project = fixture();
    let root = project.path();
    let manifest = root.join("nara.toml");
    let config = fs::read_to_string(&manifest).unwrap();
    let config = format!("{config}assets = ['{COMPANION}']\n");
    fs::write(&manifest, &config).unwrap();

    let cook = || {
        cook_with_mesh_importer(root, "1", |context| {
            assert_eq!(
                context.resolve_relative_path("geometry.mesh")?,
                COMPANION.parse().unwrap()
            );
            Ok(mesh())
        })
    };
    cook().unwrap();
    let baked = bake(root);
    fs::write(&manifest, config.replace(SCENE, &baked.to_string())).unwrap();

    fs::write(
        root.join("content/geometry.mesh"),
        b"new raw asset contents",
    )
    .unwrap();
    assert_eq!(
        cook().unwrap().delivery_scenes[0].freshness,
        SceneFreshness::Fresh
    );

    let meta = "content/geometry.mesh.meta";
    fs::write(
        root.join(meta),
        sidecar(COMPANION, "nara.raw", "(changed: true)"),
    )
    .unwrap();
    let error = cook().unwrap_err();
    assert!(
        matches!(&error, DeliveryError::StaleBakedScene { first_changed_dependency, .. } if first_changed_dependency == meta),
        "{error:?}"
    );
}

#[test]
fn bake_requires_a_receipt_matching_the_archive_and_complete_import_inputs() {
    let project = fixture();
    let root = project.path();
    cook_observing(root, ImportDependencyIo::invalidate_observations);
    assert_bake(root, Some("could not fingerprint all inputs"));
    cook(root);
    assert_bake(root, None);

    let archive = root.join(ARCHIVE);
    let original = fs::read(&archive).unwrap();
    let bytes = mesh();
    let entries = [NpakInput::new(
        MESH.parse().unwrap(),
        NpakEntryKind::Mesh,
        &bytes,
        NpakCompression::None,
    )];
    fs::write(&archive, encode_npak(&entries).unwrap()).unwrap();
    assert_bake(root, Some("game.npak does not match"));
    fs::write(archive, original).unwrap();

    fs::remove_file(root.join(RECEIPT)).unwrap();
    assert_bake(root, Some("could not open the Cook freshness receipt"));
}

#[test]
fn receipt_records_the_consumed_snapshot_when_a_companion_changes_during_cook() {
    let project = fixture();
    let root = project.path();
    let companion = root.join("content/geometry.mesh");
    cook_observing(root, move |_| {
        fs::write(&companion, b"new contents").unwrap()
    });
    assert_bake(
        root,
        Some("source bytes changed for 'content/geometry.mesh'"),
    );
}
