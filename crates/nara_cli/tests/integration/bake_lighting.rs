use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

#[test]
fn bake_cli_errors_use_the_workflow_json_envelope() {
    let project = tempfile::tempdir().unwrap();
    for args in [
        &["--samples", "0"][..],
        &["--output-dir", "--dry-run"],
        &["--mode", "unknown"],
        &["--mode", "indirect", "--include-direct"],
        &["--include-direct", "--mode", "mixed-shadowmask"],
    ] {
        let invalid = run(project.path(), args);
        assert_eq!(invalid.status.code(), Some(2));
        let report: Value = serde_json::from_slice(&invalid.stdout).unwrap();
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["ok"], false);
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }
    let missing = run(project.path(), &[]);
    assert!(!missing.status.success());
    let report: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        report["diagnostics"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn directional_mixed_bake_is_delivered_by_cook() {
    use nara_asset::{AssetProductRef, NpakEntryKind, cooked::NpakArchive};
    use nara_reflect::ComponentValue;
    use nara_scene::{
        authoring::{SceneComponent, SceneDocument, SceneEntity, builtin_component_schemas},
        components::{DirectionalLight, ModelScene3dSource},
        cooked::{CookedRegistry, CookedScene, UnknownComponentPolicy},
    };

    const SCENE: &str = "0193a100-1111-7000-8000-000000000021";
    const MODEL: &str = "0193a100-1111-7000-8000-000000000022";
    const LIGHT: &str = "0193a100-1111-7000-8000-000000000023";
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        assets.join("floor.obj"),
        "o Floor\nv -1 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0.5 1\nf 1/1 2/2 3/3\n",
    )
    .unwrap();
    for (file, id, importer) in [
        ("floor.obj", MODEL, "nara.baozi"),
        ("main.scene.ron", SCENE, "nara.scene"),
    ] {
        fs::write(
            assets.join(format!("{file}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(nara_cook::schema::builtin_subsystem_schemas().unwrap());
    let mut scene = SceneDocument::new(SCENE.parse().unwrap());
    let mut receiver = SceneEntity::new(SCENE.parse().unwrap(), "Floor");
    receiver
        .set(&ModelScene3dSource {
            model: AssetProductRef::primary(MODEL.parse().unwrap()),
            material: None,
            animation_root: None,
            enable_cameras: false,
            enable_shadows: true,
            collider: "none".into(),
        })
        .unwrap();
    let binding = schemas
        .iter()
        .find(|s| s.id().as_str() == "nara.Lightmap3dSource")
        .unwrap();
    let ComponentValue::Map(mut fields) = binding.authoring_initial_value().unwrap().clone() else {
        panic!("lightmap source defaults must be a component map");
    };
    fields.insert(
        "uv_set".into(),
        ComponentValue::map([("Uv0", ComponentValue::Null)]),
    );
    receiver.components.insert(
        binding.id().clone(),
        SceneComponent::known(binding.version(), ComponentValue::Map(fields)),
    );
    let mut light = SceneEntity::new(LIGHT.parse().unwrap(), "Sun");
    light
        .set(&DirectionalLight {
            intensity: 8.0,
            shadows_enabled: true,
            ..Default::default()
        })
        .unwrap();
    scene.entities.extend([receiver, light]);
    fs::write(
        assets.join("main.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    let cook = |scene| {
        fs::write(
            root.join("nara.toml"),
            format!(
                "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{scene}']\n"
            ),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .args(["cook", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    cook(SCENE);
    let output = run(
        root,
        &[
            "--mode",
            "mixed-shadowmask",
            "--directional",
            "--samples",
            "1",
            "--atlas-size",
            "64",
        ],
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{report}");
    assert_eq!(report["mode"], "mixed_shadowmask");
    assert_eq!(report["directional_lightmaps"], true);
    let row = &report["scenes"][0];
    assert_eq!(row["atlas_pages"], 5);
    let baked = row["baked_asset_id"].as_str().unwrap();
    cook(baked);
    let archive = NpakArchive::open(root.join(".nara/game.npak")).unwrap();
    let bytes = archive
        .read_product_kind(
            AssetProductRef::primary(baked.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    assert_eq!(
        bytes,
        fs::read(root.join(row["output"].as_str().unwrap())).unwrap()
    );
    let cooked = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = cooked
        .prepare_with_policy(&registry, UnknownComponentPolicy::Skip)
        .unwrap();
    assert!(
        prepared
            .row(LIGHT.parse().unwrap())
            .unwrap()
            .get::<DirectionalLight>()
            .unwrap()
            .shadows_enabled
    );
}

#[test]
fn bake_filesystem_failure_preserves_the_diagnostic_and_exit_code() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join(".nara"), "occupied").unwrap();
    let output = run(root, &[]);
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["failure_kind"], "tool");
    assert_eq!(report["diagnostics"][0]["code"], "nara.bake_lighting.io");
    assert!(
        report["diagnostics"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with(".nara")
    );

    let text = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .arg("bake-lighting")
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&text.stderr).contains("open the project state directory"));
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["bake-lighting", "--json"])
        .args(args)
        .output()
        .unwrap()
}
