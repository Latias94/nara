use std::fs;

use super::*;

const SCENE: &str = "f2ccaa32-1010-7000-8000-000000000001";

fn manifest() -> ProjectManifest {
    ProjectManifest::parse_toml(&format!(
        "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}']\n"
    ))
    .unwrap()
}

#[test]
fn shot_uuid_and_configured_scene_skip_source_scan() {
    let fixture = tempfile::tempdir().unwrap();
    let absent_project = fixture.path().join("no-source-tree");
    let mut diagnostics = Vec::new();
    for selector in [None, Some(SCENE)] {
        let scene = resolve_shot_scene(
            &absent_project,
            &manifest(),
            selector,
            true,
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(scene.to_string(), SCENE);
    }
    assert!(diagnostics.is_empty());
}

#[test]
fn shot_path_selection_keeps_only_its_asset_diagnostics() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("unrelated.bin"), []).unwrap();
    fs::write(assets.join("scene.scene.ron"), []).unwrap();
    let manifest = manifest();

    let mut diagnostics = Vec::new();
    let error = resolve_shot_scene(
        root,
        &manifest,
        Some("scene.scene.ron"),
        false,
        &mut diagnostics,
    )
    .unwrap_err();
    let [unresolved, missing] = error.diagnostics() else {
        panic!("unexpected diagnostics: {:?}", error.diagnostics());
    };
    assert_eq!(unresolved.code, "nara.inspect.asset_not_found");
    assert_eq!(missing.code, "nara.assets.missing_sidecar");
    assert_eq!(missing.path.as_deref(), Some("assets/scene.scene.ron"));
    assert!(diagnostics.is_empty());

    fs::write(
        assets.join("scene.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let scene = resolve_shot_scene(
        root,
        &manifest,
        Some("assets/scene.scene.ron"),
        false,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(scene.to_string(), SCENE);
    assert!(diagnostics.is_empty());
    assert!(!assets.join("unrelated.bin.meta").exists());
    assert!(!root.join(".nara").exists());
}

fn scene_project(selector: &str) -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join("assets/assets")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'scene-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{selector}']\n"
        ),
    )
    .unwrap();
    project
}

fn write_scene(path: &Path, asset: AssetId, scene: &nara_scene::authoring::SceneDocument) {
    scene.write(path).unwrap();
    fs::write(
        path.with_extension("ron.meta"),
        format!(r#"AssetMeta(id: "{asset}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
}

fn bake_scene_fixture(root: &Path) -> AssetId {
    use nara_bake_lighting::{BakeLightingOptions, bake_project_lighting};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    scene.entities.push(SceneEntity::new(
        "f2ccaa32-1010-7000-8000-000000000002".parse().unwrap(),
        "Authored",
    ));
    write_scene(
        &root.join("assets/level.scene.ron"),
        SCENE.parse().unwrap(),
        &scene,
    );
    let report = bake_project_lighting(
        root,
        &BakeLightingOptions {
            scene: Some(SCENE.into()),
            samples: 1,
            ..Default::default()
        },
        || false,
    );
    assert!(report.ok, "{:?}", report.diagnostics);
    report.scenes[0].baked_asset_id
}

#[test]
fn verify_checks_explicitly_selected_baked_scene_once() {
    use crate::workflow::verify::{VerifyOptions, verify_project};
    use nara_cook::baked_scene::SceneFreshness;

    let fixture = scene_project(SCENE);
    let root = fixture.path();
    let baked = bake_scene_fixture(root);
    let options = VerifyOptions {
        scene: Some(baked.to_string()),
        ..Default::default()
    };
    let verify = || verify_project(root, &options, || false, |_| {}, |_| {});
    let fresh = verify();
    assert!(fresh.ok, "{:?}", fresh.diagnostics);
    assert_eq!(fresh.delivery_scenes.len(), 2);
    assert_eq!(fresh.delivery_scenes[1].entry_uuid, baked);
    assert_eq!(fresh.delivery_scenes[1].freshness, SceneFreshness::Fresh);

    let source = root.join("assets/level.scene.ron");
    let mut edited = fs::read_to_string(&source).unwrap();
    edited.push_str("\n// Changed after baking\n");
    fs::write(source, edited).unwrap();
    let assert_stale = || {
        let report = verify();
        assert!(!report.ok);
        let [_, row] = &report.delivery_scenes[..] else {
            panic!("expected one report for each delivery scene");
        };
        assert_eq!(row.entry_uuid, baked);
        assert!(matches!(
            &row.freshness,
            SceneFreshness::Stale { first_changed_dependency, .. }
                if first_changed_dependency == "assets/level.scene.ron"
        ));
        assert_eq!(
            report
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.code == "nara.delivery.stale_baked_scene"
                        && diagnostic.asset_id == Some(baked)
                })
                .count(),
            1
        );
    };
    assert_stale();

    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}', '{baked}']\n"),
    )
    .unwrap();
    assert_stale();
}

#[test]
fn verify_checks_non_entry_bakes_without_adding_spatial_runs() {
    use crate::workflow::verify::{VerifyOptions, verify_project};
    let fixture = scene_project(SCENE);
    let root = fixture.path();
    let baked = bake_scene_fixture(root);
    for field in ["assets", "boot_assets"] {
        fs::write(root.join("nara.toml"), format!(
            "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}']\n{field} = ['{baked}']\n"
        )).unwrap();
        let inspected = inspect_project(root).unwrap();
        assert_eq!(inspected.delivery_scenes.len(), 2);
        assert_eq!(inspected.delivery_scenes[1].entry_uuid, baked);
        let report = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
        assert!(report.ok, "{:?}", report.diagnostics);
        assert_eq!(report.delivery_scenes.len(), 2);
        assert_eq!(report.static_scenes.unwrap().len(), 1);
    }
    let path = root.join("assets/level.scene.ron");
    let previous = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{previous}\n// modified")).unwrap();
    let report = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(report.diagnostics.iter().any(|diagnostic| diagnostic.code
        == "nara.delivery.stale_baked_scene"
        && diagnostic.asset_id == Some(baked)));
}

#[test]
fn delivery_commands_agree_on_stale_transitive_bake_and_its_dependency_chain() {
    use crate::workflow::{
        ProjectTrust,
        verify::{VerifyOptions, verify_project},
    };
    use nara_cook::{check::check_project, delivery::cook_project};
    use nara_scene::{
        StreamingVolume3d,
        authoring::{PrefabInstance, SceneDocument, SceneEntity},
    };

    const ENTRY: &str = "f2ccaa32-1010-7000-8000-000000000011";
    const BRANCH: &str = "f2ccaa32-1010-7000-8000-000000000012";
    const PREFAB: &str = "f2ccaa32-1010-7000-8000-000000000013";
    let fixture = scene_project(ENTRY);
    let root = fixture.path();
    let baked = bake_scene_fixture(root);
    let volume = |id, next| {
        let mut entity = SceneEntity::new(id, "Streaming volume");
        entity
            .set(&StreamingVolume3d {
                scenes: vec![next],
                ..Default::default()
            })
            .unwrap();
        entity
    };
    let mut entry = SceneDocument::new(ENTRY.parse().unwrap());
    entry
        .entities
        .push(volume(ENTRY.parse().unwrap(), BRANCH.parse().unwrap()));
    write_scene(
        &root.join("assets/entry.scene.ron"),
        ENTRY.parse().unwrap(),
        &entry,
    );
    let mut branch = SceneDocument::new(BRANCH.parse().unwrap());
    let mut instance = SceneEntity::new(BRANCH.parse().unwrap(), "Prefab instance");
    instance.prefab = Some(PrefabInstance::new(PREFAB.parse().unwrap()));
    branch.entities.push(instance);
    write_scene(
        &root.join("assets/branch.scene.ron"),
        BRANCH.parse().unwrap(),
        &branch,
    );
    let mut prefab = SceneDocument::new(PREFAB.parse().unwrap());
    prefab.entities.push(volume(PREFAB.parse().unwrap(), baked));
    prefab.write(root.join("assets/region.prefab.ron")).unwrap();
    fs::write(
        root.join("assets/region.prefab.ron.meta"),
        format!(r#"AssetMeta(id: "{PREFAB}", importer: "nara.prefab", settings: ())"#,),
    )
    .unwrap();

    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let original = fs::read(&report.archive).unwrap();
    assert_eq!(
        report
            .delivery_scenes
            .iter()
            .filter(|scene| scene.entry_uuid == baked)
            .count(),
        1
    );
    let path = root.join("assets/level.scene.ron");
    let previous = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{previous}\n// modified after baking")).unwrap();
    let cook_error = Diagnostic::from(&cook().unwrap_err());
    let derived =
        [ENTRY.parse().unwrap(), BRANCH.parse().unwrap(), baked].map(AssetProductRef::primary);
    assert_eq!(cook_error.code, "nara.delivery.stale_baked_scene");
    assert_eq!(cook_error.asset_id, Some(baked));
    assert_eq!(cook_error.dependency_chain, derived);
    for diagnostics in [
        inspect_project(root).unwrap().diagnostics,
        inspect_scene(root, ENTRY).unwrap().diagnostics,
        verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {}).diagnostics,
        check_project(root).unwrap(),
    ] {
        let failures: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == cook_error.code && diagnostic.asset_id == Some(baked)
            })
            .collect();
        assert_eq!(failures, [&cook_error], "{diagnostics:?}");
    }
    assert_eq!(fs::read(report.archive).unwrap(), original);
}

#[test]
fn inspect_and_verify_report_cook_delivery_resolution_errors() {
    use crate::workflow::{
        ProjectTrust,
        verify::{VerifyOptions, VerifySuite, verify_project},
    };
    use nara_cook::delivery::cook_project;
    use nara_scene::authoring::SceneDocument;

    for (selector, code) in [
        (SCENE, "nara.manifest.unknown_delivery_asset"),
        ("missing.scene.ron", "nara.manifest.unknown_delivery_asset"),
        (
            "assets/level.scene.ron",
            "nara.manifest.ambiguous_delivery_path",
        ),
    ] {
        let fixture = scene_project(selector);
        let root = fixture.path();
        if code == "nara.manifest.ambiguous_delivery_path" {
            for (path, id) in [
                (selector, SCENE),
                (
                    "assets/assets/level.scene.ron",
                    "f2ccaa32-1010-7000-8000-000000000002",
                ),
            ] {
                write_scene(
                    &root.join(path),
                    id.parse().unwrap(),
                    &SceneDocument::new(id.parse().unwrap()),
                );
            }
        }
        let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
        let expected = Diagnostic::from(&error);
        assert_eq!(expected.code, code);

        let inspection = inspect_project(root).unwrap();
        assert!(!inspection.ok);
        assert!(inspection.delivery_scenes.is_empty());
        assert!(inspection.diagnostics.contains(&expected));

        for suite in [
            VerifySuite::Static,
            VerifySuite::Perf,
            VerifySuite::Gameplay,
        ] {
            let verified = verify_project(
                root,
                &VerifyOptions {
                    suite,
                    ..Default::default()
                },
                || false,
                |_| {},
                |_| {},
            );
            assert!(!verified.ok);
            assert!(verified.delivery_scenes.is_empty());
            assert!(
                verified.diagnostics.contains(&expected),
                "{:?}",
                verified.diagnostics
            );
        }
    }
}

#[test]
fn inspect_and_verify_report_unknown_asset_and_boot_asset_roots() {
    use crate::workflow::verify::{VerifyOptions, verify_project};
    use nara_cook::project::{ProjectCheckError, read_manifest_config};
    use nara_scene::authoring::SceneDocument;

    let fixture = scene_project(SCENE);
    let root = fixture.path();
    let id = SCENE.parse().unwrap();
    write_scene(
        &root.join("assets/level.scene.ron"),
        id,
        &SceneDocument::new(SCENE.parse().unwrap()),
    );
    let unknown = "f2ccaa32-1010-7000-8000-000000000002";
    let manifest_path = root.join("nara.toml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    fs::write(
        &manifest_path,
        format!("{manifest}assets = ['{unknown}']\nboot_assets = ['{unknown}']\n"),
    )
    .unwrap();
    let delivery = read_manifest_config(root).unwrap().delivery.unwrap();
    let inspected = inspect_project(root).unwrap();
    let verified = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(!inspected.ok);
    assert!(!verified.ok);
    assert_eq!(inspected.delivery_scenes[0].entry_uuid, id);
    assert_eq!(inspected.delivery_scenes.len(), 1);
    assert_eq!(verified.static_scenes.unwrap().len(), 1);
    for (field, reference) in [
        ("assets", delivery.assets),
        ("boot_assets", delivery.boot_assets),
    ] {
        let expected = Diagnostic::from(&ProjectCheckError::UnknownDeliveryAsset {
            field,
            reference: reference.into_iter().next().unwrap(),
        });
        assert!(inspected.diagnostics.contains(&expected));
        assert!(verified.diagnostics.contains(&expected));
    }
}

#[test]
fn inspect_and_verify_preserve_pinned_delivery_when_the_authored_scene_is_removed() {
    use crate::workflow::verify::{VerifyOptions, verify_project};
    use nara_cook::baked_scene::SceneFreshness;

    let fixture = scene_project(SCENE);
    let root = fixture.path();
    let baked = bake_scene_fixture(root);
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{baked}']\npinned_baked_scenes = ['{baked}']\n"),
    )
    .unwrap();
    let source = root.join("assets/level.scene.ron");
    fs::remove_file(&source).unwrap();
    fs::remove_file(source.with_extension("ron.meta")).unwrap();

    let report = inspect_scene(root, &baked.to_string()).unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    assert_eq!(report.asset_id, baked);
    assert!(report.entities.is_empty());
    assert_eq!(report.prefab_expansion.expanded_entity_count, None);
    let scene = report.delivery_scene.unwrap();
    assert_eq!(scene.entry_uuid, baked);
    assert_eq!(scene.freshness, SceneFreshness::Pinned);
    assert_eq!(scene.source_digest, None);
    assert_eq!(scene.authored_scene_path, "assets/level.scene.ron");
    for code in [
        "nara.delivery.pinned_baked_scene",
        "nara.inspect.authored_scene_unavailable",
    ] {
        assert!(
            report.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == code && diagnostic.asset_id == Some(baked)
            })
        );
    }
    let verified = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(verified.ok, "{:?}", verified.diagnostics);
    assert!(verified.static_scenes.unwrap().is_empty());
    assert!(verified.diagnostics.iter().any(|entry| {
        entry.code == "nara.inspect.authored_scene_unavailable" && entry.asset_id == Some(baked)
    }));
}

#[test]
fn inspect_audio_clip_source_uses_the_builtin_catalog() {
    let fixture = scene_project(SCENE);
    let example = inspect_schema_example(fixture.path(), "nara.AudioClipSource").unwrap();
    assert!(example.ok, "{:?}", example.diagnostics);
    assert!(example.example_ron.unwrap().contains("clip"));
    assert!(!fixture.path().join(".nara").exists());
}

#[test]
fn multi_scene_verify_keeps_one_inventory_for_all_scene_selectors() {
    use crate::workflow::verify::{VerifyOptions, VerifySuite, verify_project};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    let second = "f2ccaa32-1010-7000-8000-000000000004";
    let fixture = scene_project(SCENE);
    let root = fixture.path();
    fs::write(root.join("nara.toml"), format!(
        "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}', '{second}']\n"
    )).unwrap();
    let document = "f2ccaa32-1010-7000-8000-000000000005".parse().unwrap();
    let first_scene = SceneDocument::new(document);
    let mut second_scene = SceneDocument::new(document);
    second_scene.entities.push(SceneEntity::new(
        "f2ccaa32-1010-7000-8000-000000000006".parse().unwrap(),
        "Second scene entity",
    ));
    write_scene(
        &root.join("assets/first.scene.ron"),
        SCENE.parse().unwrap(),
        &first_scene,
    );
    write_scene(
        &root.join("assets/second.scene.ron"),
        second.parse().unwrap(),
        &second_scene,
    );

    let duplicate = root.join("assets/duplicate.scene.ron");
    for (suite, second_scene_check) in [(VerifySuite::Static, 3), (VerifySuite::Perf, 4)] {
        let mut checks = 0;
        let report = verify_project(
            root,
            &VerifyOptions {
                suite,
                ..Default::default()
            },
            || {
                checks += 1;
                if checks == second_scene_check {
                    // A fresh scan rejects the duplicate ID. The indexed scene is still intact.
                    write_scene(&duplicate, second.parse().unwrap(), &second_scene);
                }
                false
            },
            |_| {},
            |_| {},
        );
        assert!(report.ok, "{suite:?}: {:?}", report.diagnostics);
        assert!(inspect_scene(root, second).is_err());
        if let Some(scenes) = report.static_scenes {
            assert_eq!(
                scenes
                    .iter()
                    .map(|scene| scene.asset_id.unwrap().to_string())
                    .collect::<Vec<_>>(),
                [SCENE, second]
            );
        } else {
            assert_eq!(report.perf.unwrap().max_scene_entities, Some(1));
        }
        fs::remove_file(&duplicate).unwrap();
        fs::remove_file(duplicate.with_extension("ron.meta")).unwrap();
    }
}

#[test]
fn perf_verify_reports_scene_edited_after_indexing() {
    use crate::workflow::verify::{PerfBudgets, VerifyOptions, VerifySuite, verify_project};
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    let project = scene_project(SCENE);
    let root = project.path();
    let path = root.join("assets/level.scene.ron");
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    scene.entities.push(SceneEntity::new(
        "f2ccaa32-1010-7000-8000-000000000002".parse().unwrap(),
        "Before",
    ));
    write_scene(&path, SCENE.parse().unwrap(), &scene);
    let indexed = fs::read(&path).unwrap();
    let mut checks = 0;
    let report = verify_project(
        root,
        &VerifyOptions {
            suite: VerifySuite::Perf,
            budgets: PerfBudgets {
                max_entities: Some(1),
                max_source_bytes: Some(indexed.len() as u64),
                ..Default::default()
            },
            ..Default::default()
        },
        || {
            checks += 1;
            if checks == 2 {
                scene.entities[0].name = "Edited".into();
                scene.write(&path).unwrap();
                let edited = fs::read(&path).unwrap();
                assert_eq!(indexed.len(), edited.len());
                assert_ne!(indexed, edited);
            }
            false
        },
        |_| {},
        |_| {},
    );
    assert!(!report.ok);
    assert!(
        report.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "nara.scene.stale_source"
                && diagnostic.path.as_deref() == Some("assets/level.scene.ron")
        }),
        "{:?}",
        report.diagnostics
    );
    let perf = report.perf.unwrap();
    assert_eq!(perf.source_bytes, indexed.len() as u64);
    assert_eq!(perf.max_scene_entities, None);
}

#[test]
fn combined_verify_uses_one_budget_configuration() {
    use crate::workflow::verify::{
        BudgetOptions, BudgetValue, VerifyOptions, VerifySuite, verify_project,
    };

    let project = scene_project(SCENE);
    let root = project.path();
    write_scene(
        &root.join("assets/level.scene.ron"),
        SCENE.parse().unwrap(),
        &nara_scene::authoring::SceneDocument::new(SCENE.parse().unwrap()),
    );
    let manifest = root.join("nara.toml");
    let base_manifest = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{base_manifest}\n[verify.budget]\nmax_assets = 3\nmax_resident_assets = 3\n"),
    )
    .unwrap();
    let config = root.join("budget.json");
    fs::write(&config, r#"{"max_entities":5}"#).unwrap();
    let evidence = root.join("report.json");
    fs::write(&evidence, r#"{"entity_count":4,"resident_asset_count":2}"#).unwrap();
    let mut checks = 0;
    let report = verify_project(
        root,
        &VerifyOptions {
            suite: VerifySuite::All,
            budget: Some(BudgetOptions {
                config_file: Some(config.clone()),
                report_file: Some(evidence),
                ..Default::default()
            }),
            ..Default::default()
        },
        || {
            checks += 1;
            if checks == 2 {
                fs::write(
                    &manifest,
                    format!("{base_manifest}\n[verify.budget]\nmax_assets = 1\nmax_resident_assets = 1\n"),
                )
                .unwrap();
                fs::write(&config, r#"{"max_entities":1}"#).unwrap();
            }
            false
        },
        |_| {},
        |_| {},
    );
    let perf = report.perf.unwrap();
    assert_eq!(perf.budgets.max_entities, Some(5));
    assert_eq!(perf.budgets.max_assets, Some(3));
    let budget = report.budget.unwrap();
    assert!(budget.ok, "{:?}", budget.checks);
    let entities = budget
        .checks
        .iter()
        .find(|check| check.metric == "entities")
        .unwrap();
    assert_eq!(entities.limit, BudgetValue::Count(5));
    let resident_assets = budget
        .checks
        .iter()
        .find(|check| check.metric == "resident_assets")
        .unwrap();
    assert_eq!(resident_assets.limit, BudgetValue::Count(3));
}

#[test]
fn baked_delivery_entry_resolves_to_authored_preview_snapshot_and_verification() {
    use crate::workflow::{
        ProjectTrust,
        verify::{VerifyOptions, verify_project},
    };
    use nara_asset::cooked::NpakArchive;
    use nara_cook::{
        baked_scene::{
            BakeDependencies, BakeLightingMode, BakeRecipe, BakedSceneFreshness, freshness_filename,
        },
        delivery::{cook_capture_archive, cook_project, open_project_archive},
        preview::{mount_project_entry_scene, mount_scene_snapshot, project_scene_schemas},
        source::{SceneProvenance, baked_scene_id},
    };
    use nara_reflect::ComponentSchemaCatalog;
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        cook::cook_scene,
    };

    let fixture = scene_project("baked.nscn");
    let root = fixture.path();
    let authored = SCENE.parse().unwrap();
    let baked = baked_scene_id(authored).unwrap();
    let document = "f2ccaa32-1010-7000-8000-000000000002".parse().unwrap();
    let entity = "f2ccaa32-1010-7000-8000-000000000003".parse().unwrap();
    let mut scene = SceneDocument::new(document);
    scene.entities.push(SceneEntity::new(entity, "Baked"));
    let project_schemas = ComponentSchemaCatalog::default();
    let catalog = project_scene_schemas(&project_schemas).unwrap();
    let encode = |scene: &SceneDocument| {
        cook_scene(scene, &catalog, |_| -> Result<_, std::io::Error> {
            panic!("fixture has no prefabs")
        })
        .unwrap()
        .bytes
    };
    let baked_bytes = encode(&scene);
    let baked_scene = scene.clone();
    fs::write(root.join("assets/baked.nscn"), &baked_bytes).unwrap();
    fs::write(
        root.join("assets/baked.nscn.meta"),
        format!(r#"AssetMeta(id: "{baked}", importer: "nara.baked-scene", settings: (authored_scene: "{authored}", freshness: true))"#),
    )
    .unwrap();
    scene.entities[0].name = "Authored".into();
    write_scene(&root.join("assets/level.scene.ron"), authored, &scene);
    let authored_bytes = encode(&scene);
    assert_ne!(authored_bytes, baked_bytes);

    let index = Inspection::open(root).unwrap();
    let source = index.resolve("level.scene.ron").unwrap();
    let freshness = BakedSceneFreshness::new(
        (
            source,
            blake3::hash(&fs::read(root.join(source.path())).unwrap()),
        ),
        &baked_scene,
        &catalog,
        BakeDependencies::default(),
        BakeRecipe {
            mode: BakeLightingMode::Indirect,
            directional: false,
            samples: 1,
            bounces: 1,
            atlas_size: 64,
        },
        &baked_bytes,
        false,
    )
    .unwrap();
    fs::write(
        root.join("assets").join(freshness_filename(baked)),
        freshness.encode(baked).unwrap(),
    )
    .unwrap();
    let selected = index.resolve_scene("baked.nscn").unwrap();
    assert_eq!(selected.delivery_product, AssetProductRef::primary(baked));
    assert_eq!(selected.authored_asset, authored);
    assert_eq!(selected.provenance, SceneProvenance::Baked);
    let (preview, entry) = mount_project_entry_scene(root, &project_schemas).unwrap();
    assert_eq!(entry, authored);
    assert_eq!(
        preview
            .backend()
            .read_asset(entry, Some(NpakEntryKind::Scene))
            .unwrap(),
        authored_bytes
    );
    scene.entities[0].name = "Snapshot".into();
    let snapshot = root.join("edits.scene.ron");
    scene.write(&snapshot).unwrap();
    let (preview, entry) = mount_scene_snapshot(root, &snapshot, &project_schemas).unwrap();
    assert_eq!(entry, authored);
    assert_eq!(
        preview
            .backend()
            .read_asset(entry, Some(NpakEntryKind::Scene))
            .unwrap(),
        encode(&scene)
    );

    cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::from_file(open_project_archive(root).unwrap()).unwrap();
    assert_eq!(archive.read(baked).unwrap(), baked_bytes);
    let verify = verify_project(root, &VerifyOptions::default(), || false, |_| {}, |_| {});
    assert!(verify.ok, "{:?}", verify.diagnostics);
    let [verified] = verify.static_scenes.as_deref().unwrap() else {
        panic!("expected one scene")
    };
    assert_eq!(
        (verified.asset_id, verified.document_id),
        (Some(authored), Some(document))
    );
    assert_eq!(
        inspect_scene(root, "baked.nscn").unwrap().entities[0].name,
        "Authored"
    );

    let manifest = read_manifest_config(root).unwrap();
    let shot = resolve_shot_scene(root, &manifest, None, false, &mut Vec::new()).unwrap();
    assert_eq!(shot, baked);
    let (archive, diagnostics) = cook_capture_archive(
        root,
        manifest,
        shot,
        ProjectTrust::Untrusted,
        || false,
        |_| {},
    )
    .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(
        NpakArchive::open(&archive).unwrap().read(shot).unwrap(),
        baked_bytes
    );

    use crate::workflow::{
        shot::{ArchiveSelection, ShotOptions, capture_project},
        verify::VerifySuite,
    };
    let perf = VerifyOptions {
        suite: VerifySuite::Perf,
        ..Default::default()
    };
    assert!(
        verify_project(root, &perf, || false, |_| {}, |_| {})
            .perf
            .unwrap()
            .cooked_products
            .is_some()
    );
    fs::write(
        nara_core::ProjectWorkspaceLayout::new(root).cook_pending(),
        b"interrupted",
    )
    .unwrap();
    let verify = verify_project(root, &perf, || false, |_| {}, |_| {});
    assert!(
        verify
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.verify.archive_read")
    );
    assert!(verify.perf.unwrap().cooked_products.is_none());
    let args = ShotOptions {
        scene: None,
        out: root.join("shot.png"),
        archive: ArchiveSelection::Existing,
        helper: None,
        settings: Default::default(),
        timeout: std::time::Duration::from_secs(1),
    };
    let report = capture_project(root, &args, || false, |_| {}, |_| {});
    assert!(!report.ok);
    assert_eq!(report.diagnostics[0].code, "nara.shot.invalid_archive");
    assert!(report.diagnostics[0].message.contains("interrupted Cook"));
}

#[test]
fn project_and_asset_root_paths_conflict_in_cook_inspect_shot_and_bake() {
    use nara_bake_lighting::{BakeLightingOptions, bake_project_lighting};
    use nara_cook::project::{ProjectCheckError, read_project_manifest};
    use nara_scene::authoring::SceneDocument;

    let selector = "assets/level.scene.ron";
    let fixture = scene_project(selector);
    let root = fixture.path();
    for (path, id) in [
        (selector, SCENE),
        (
            "assets/assets/level.scene.ron",
            "f2ccaa32-1010-7000-8000-000000000002",
        ),
    ] {
        write_scene(
            &root.join(path),
            id.parse().unwrap(),
            &SceneDocument::new(id.parse().unwrap()),
        );
    }
    assert!(matches!(
        read_project_manifest(root),
        Err(ProjectCheckError::AmbiguousDeliveryPath { .. })
    ));
    let manifest = read_manifest_config(root).unwrap();
    let errors = [
        inspect_scene(root, selector).unwrap_err(),
        verify_static_spatial(root, Some(selector)).unwrap_err(),
        resolve_shot_scene(root, &manifest, None, false, &mut Vec::new()).unwrap_err(),
    ];
    let bake = bake_project_lighting(
        root,
        &BakeLightingOptions {
            dry_run: true,
            ..Default::default()
        },
        || false,
    );
    assert!(!bake.ok);
    for diagnostics in errors
        .iter()
        .map(InspectError::diagnostics)
        .chain([bake.diagnostics.as_slice()])
    {
        assert_eq!(diagnostics[0].code, "nara.manifest.ambiguous_delivery_path");
        assert!(
            diagnostics[0]
                .message
                .contains("assets/assets/level.scene.ron")
        );
    }
    let valid = inspect_scene(root, SCENE).unwrap();
    assert_eq!(valid.asset_id.to_string(), SCENE);
    assert_eq!(valid.path, selector);
}

#[test]
fn authoring_session_pins_settings_and_rescans_only_visible_sources() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::create_dir(root.join("content")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Fixture'\nversion='1.0.0'\n\
         [paths]\nassets='content'\nignore=['content/skip.bin']\n",
    )
    .unwrap();
    let session = crate::AuthoringSession::open(root).unwrap();
    assert_eq!(session.asset_root().as_str(), "content");
    assert_eq!(session.scan_options().ignore_patterns, ["content/skip.bin"]);
    assert!(
        session
            .importers()
            .get(nara_asset::IMAGE_IMPORTER)
            .is_some()
    );
    fs::write(root.join("nara.toml"), "invalid").unwrap();
    fs::write(root.join("content/skip.bin"), [1]).unwrap();
    fs::write(root.join("content/live.bin"), [2]).unwrap();
    fs::write(
        root.join("content/live.bin.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let index = session.inspect().unwrap();
    assert!(index.diagnostics().is_empty());
    assert_eq!(index.scan_report().database.records().count(), 1);
    assert_eq!(
        index
            .scan_report()
            .database
            .records()
            .next()
            .unwrap()
            .path()
            .as_str(),
        "content/live.bin"
    );
}

#[test]
fn authoring_session_reports_missing_and_invalid_manifests() {
    use crate::workflow::ProjectCheckError;
    let fixture = tempfile::tempdir().unwrap();
    assert!(matches!(
        crate::AuthoringSession::open(fixture.path()),
        Err(ProjectCheckError::Read { .. })
    ));
    fs::write(
        fixture.path().join("nara.toml"),
        "[project]\nname='Fixture'\nversion='1.0.0'\n[paths]\nassets='../outside'\n",
    )
    .unwrap();
    assert!(matches!(
        crate::AuthoringSession::open(fixture.path()),
        Err(ProjectCheckError::Parse { .. })
    ));
}

#[test]
fn static_verification_validates_binary_leaves_and_interrupts_during_inspection() {
    use crate::workflow::verify::{VerifyOptions, verify_project};
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/test.png"), b"bad PNG").unwrap();
    fs::write(
        root.join("assets/test.png.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname='Fixture'\nversion='0.1.0'\n[delivery]\nassets=['{SCENE}']\n"),
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    assert!(inspect_project(root).unwrap().ok);
    let run = |stop: &mut dyn FnMut() -> bool| {
        verify_project(root, &VerifyOptions::default(), stop, |_| {}, |_| {})
    };
    let report = run(&mut || false);
    assert!(!report.ok);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.message.contains("test.png")),
        "{:?}",
        report.diagnostics
    );
    let mut polls = 0;
    let report = run(&mut || {
        polls += 1;
        polls == 4
    });
    assert_eq!(report.diagnostics.len(), 1);
    assert_eq!(report.diagnostics[0].code, "nara.verify.interrupted");
}
