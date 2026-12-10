#![cfg(feature = "delivery")]

use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImportDependencyIo, ImportError, ImportedBundle, NpakEntryKind,
    cooked::{NpakCompression, NpakInput, encode_npak},
    model::{MeshAsset, MeshAttributes},
};
use nara_core::{Vec2, Vec3};
use nara_project::workflow::{
    ProjectTrust,
    bake_lighting::{BakeLightingOptions, bake_project_lighting},
    builtin_subsystem_schemas,
    delivery::{DeliveryReport, cook_project_with_importers, default_importers},
};
use nara_render_data::{Lightmap3dSource, LightmapUvRect};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
    components::Mesh3dSource,
    spatial::Transform3d,
};

const SCENE: &str = "0193a100-1111-7000-8000-000000000901";
const MESH: &str = "0193a100-1111-7000-8000-000000000902";
const COMPANION: &str = "0193a100-1111-7000-8000-000000000903";
const ENTITY: &str = "0193a100-1111-7000-8000-000000000904";
const OTHER: &str = "0193a100-1111-7000-8000-000000000905";
const ARCHIVE: &str = ".nara/game.npak";
const RECEIPT: &str = ".nara/game.npak.receipt.json";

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
    row.set(&Transform3d::default()).unwrap();
    row.set(&Mesh3dSource {
        mesh: AssetProductRef::primary(MESH.parse().unwrap()),
    })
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
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.mesh", "1", move |_, context| {
            let io = context
                .dependency_io()
                .ok_or(ImportError::NoProjectSource)?;
            let (_, bytes) = io
                .read_path_with_extensions("geometry", &["mesh", "alternate"], 1024 * 1024)
                .map_err(ImportError::adapter)?;
            after_companion(&io);
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Mesh,
                bytes,
                Vec::new(),
            ))
        })
        .unwrap();
    cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {}).unwrap()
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
