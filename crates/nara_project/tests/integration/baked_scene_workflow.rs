use std::{fs, path::Path};

use nara_asset::{AssetProductRef, NpakEntryKind, cooked::NpakArchive};
use nara_bake_lighting::{BakeLightingOptions, BakedLightingScene, bake_project_lighting};
use nara_cook::{
    baked_scene::{DeliveryScene, SceneFreshness},
    delivery::{DeliveryError, DeliveryReport, cook_project},
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{AssetId, Vec3};
use nara_project::workflow::{
    inspect::{inspect_project, inspect_scene},
    verify::{VerifyOptions, verify_project},
};
use nara_render_data::{Lightmap3dSource, LightmapUvSet};
use nara_scene::{
    authoring::{PrefabInstance, SceneDocument, SceneEntity, builtin_component_schemas},
    components::ModelScene3dSource,
    cooked::{CookedRegistry, CookedScene, UnknownComponentPolicy},
    spatial::Transform3d,
};

const SCENE: &str = "f2ccaa32-1010-7000-8000-000000000701";
const MODEL: &str = "f2ccaa32-1010-7000-8000-000000000702";
const PREFAB: &str = "f2ccaa32-1010-7000-8000-000000000703";
const MOUNT: &str = "f2ccaa32-1010-7000-8000-000000000704";
const SPAWN: &str = "f2ccaa32-1010-7000-8000-000000000705";
const SOURCE: &str = "assets/relay.scene.ron";
const PREFAB_SOURCE: &str = "assets/beacon.prefab.ron";

#[test]
fn stale_baked_delivery_is_visible_and_rebake_delivers_the_gameplay_edits() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'relay-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/floor.obj"),
        "o Floor\nv -1 0 0\nv 1 0 0\nv 0 0 -1\nvt 0 0\nvt 1 0\nvt 0.5 1\nf 1/1 2/2 3/3\n",
    )
    .unwrap();
    for (path, id, importer) in [
        (SOURCE, SCENE, "nara.scene"),
        (PREFAB_SOURCE, PREFAB, "nara.prefab"),
        ("assets/floor.obj", MODEL, "nara.baozi"),
    ] {
        fs::write(
            root.join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let mut prefab = SceneDocument::parse(&format!(
        r#"Prefab(version: 1, id: "{PREFAB}", entities: [(id: "{PREFAB}", name: "Beacon")])"#
    ))
    .unwrap();
    prefab.entities[0]
        .set(&Transform3d::from_xyz(1., 0., 0.))
        .unwrap();
    prefab.write(root.join(PREFAB_SOURCE)).unwrap();
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut floor = SceneEntity::new(SCENE.parse().unwrap(), "Floor");
    floor
        .set(&ModelScene3dSource {
            model: AssetProductRef::primary(MODEL.parse().unwrap()),
            material: None,
            animation_root: None,
            enable_cameras: false,
            enable_shadows: true,
            collider: "none".into(),
        })
        .unwrap();
    floor
        .set(&Lightmap3dSource {
            uv_set: LightmapUvSet::Uv0,
            ..Default::default()
        })
        .unwrap();
    let mut beacon = SceneEntity::new(MOUNT.parse().unwrap(), "Beacon mount");
    beacon.prefab = Some(PrefabInstance::new(PREFAB.parse().unwrap()));
    scene.entities.extend([floor, beacon]);
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    scene.write_with(root.join(SOURCE), &schemas).unwrap();

    select(root, SOURCE);
    let authored = cook(root).unwrap();
    let authored_report = &authored.delivery_scenes[0];
    assert_eq!(authored_report.entry_uuid.to_string(), SCENE);
    assert_eq!(authored_report.freshness, SceneFreshness::Fresh);
    assert_eq!(
        authored_report,
        &inspect_project(root).unwrap().delivery_scenes[0]
    );

    let baked = bake(root);
    let entry = baked.entry_uuid;
    select(root, &entry.to_string());
    let first_delivery = cook(root).unwrap();
    assert_fresh(root, &baked, &first_delivery.delivery_scenes[0]);

    let position = Vec3::new(2., 0.25, 3.);
    prefab.entities[0]
        .set(&Transform3d::from_translation(position))
        .unwrap();
    prefab.write(root.join(PREFAB_SOURCE)).unwrap();
    assert_stale(root, entry, PREFAB_SOURCE);

    let mut marker = SceneEntity::new(SPAWN.parse().unwrap(), "RespawnPoint");
    marker.set(&Transform3d::from_xyz(3., 1., 0.)).unwrap();
    scene.entities.push(marker);
    scene.write_with(root.join(SOURCE), &schemas).unwrap();
    assert_stale(root, entry, SOURCE);

    select(root, SOURCE);
    let recooked = cook(root).unwrap();
    let rebaked = bake(root);
    assert_eq!(rebaked.entry_uuid, entry);
    assert_ne!(rebaked.authored_scene_digest, baked.authored_scene_digest);
    assert_ne!(rebaked.baked_output_digest, baked.baked_output_digest);
    assert_eq!(
        recooked.delivery_scenes[0].source_digest.as_deref(),
        Some(rebaked.authored_scene_digest.as_str())
    );
    select(root, &entry.to_string());
    let delivery = cook(root).unwrap();
    assert_fresh(root, &rebaked, &delivery.delivery_scenes[0]);

    let archive = NpakArchive::open(delivery.archive).unwrap();
    let payload = archive.read_kind(entry, NpakEntryKind::Scene).unwrap();
    assert_eq!(
        blake3::hash(&payload).to_hex().as_str(),
        rebaked.baked_output_digest.as_deref().unwrap()
    );
    let cooked = CookedScene::parse(&payload).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let document = cooked
        .prepare_with_policy(&registry, UnknownComponentPolicy::Skip)
        .unwrap();
    assert!(document.row(SPAWN.parse().unwrap()).is_some());
    let beacon = document.row(MOUNT.parse().unwrap()).unwrap();
    assert_eq!(beacon.get::<Transform3d>().unwrap().translation, position);
}

fn select(root: &Path, entry: &str) {
    fs::write(root.join("nara.toml"), format!("[project]\nname = 'Relay fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{entry}']\n")).unwrap();
}

fn cook(root: &Path) -> Result<DeliveryReport, DeliveryError> {
    cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
}

fn bake(root: &Path) -> BakedLightingScene {
    let mut report = bake_project_lighting(
        root,
        &BakeLightingOptions {
            samples: 1,
            bounces: 1,
            atlas_size: 64,
            ..Default::default()
        },
        || false,
    );
    assert!(report.ok, "{:?}", report.diagnostics);
    assert!(report.atlas_texel_coverage > 0);
    report.scenes.pop().unwrap()
}

fn assert_fresh(root: &Path, baked: &BakedLightingScene, cooked: &DeliveryScene) {
    let inspect = inspect_project(root).unwrap();
    let selected = inspect_scene(root, &baked.entry_uuid.to_string()).unwrap();
    let verify = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(verify.ok, "{:?}", verify.diagnostics);
    assert!(inspect.ok, "{:?}", inspect.diagnostics);
    assert_eq!(inspect.delivery_scenes, std::slice::from_ref(cooked));
    assert_eq!(verify.delivery_scenes, std::slice::from_ref(cooked));
    assert_eq!(selected.delivery_scene.as_ref(), Some(cooked));
    assert_eq!(cooked.entry_uuid, baked.entry_uuid);
    assert_eq!(cooked.authored_scene_id, baked.authored_scene_id);
    assert_eq!(cooked.baked_asset_id, Some(baked.baked_asset_id));
    assert_eq!(
        cooked.source_digest.as_deref(),
        Some(baked.authored_scene_digest.as_str())
    );
    assert_eq!(cooked.baked_digest, baked.baked_output_digest);
    assert_eq!(cooked.freshness, SceneFreshness::Fresh);
    assert_eq!(baked.freshness_status, "fresh");
}

fn assert_stale(root: &Path, id: AssetId, dependency: &str) {
    let verify = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(!verify.ok);
    let error = cook(root).unwrap_err();
    assert!(
        matches!(&error, DeliveryError::StaleBakedScene { id: baked, first_changed_dependency, .. } if *baked == id && first_changed_dependency == dependency),
        "{error:?}"
    );
    let diagnostic = nara_cook::diagnostics::Diagnostic::from(&error);
    assert!(verify.diagnostics.contains(&diagnostic));
    let inspect = inspect_project(root).unwrap();
    assert!(inspect.diagnostics.contains(&diagnostic));
    assert_eq!(inspect.delivery_scenes, verify.delivery_scenes);
}
