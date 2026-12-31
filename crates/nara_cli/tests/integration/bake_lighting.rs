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
    const MATERIAL: &str = "0193a100-1111-7000-8000-000000000024";
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'floor-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        assets.join("floor.obj"),
        "mtllib floor.mtl\no Floor\nv -1 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0.5 1\nusemtl Paint\nf 1/1 2/2 3/3\n",
    )
    .unwrap();
    fs::write(assets.join("floor.mtl"), "newmtl Paint\nKd 0.5 0.5 0.5\n").unwrap();
    for (file, id, importer) in [
        ("floor.obj", MODEL, "nara.baozi"),
        ("floor.mtl", MATERIAL, "nara.raw"),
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
    let select = |scene| {
        fs::write(
            root.join("nara.toml"),
            format!(
                "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{scene}']\n"
            ),
        )
        .unwrap();
    };
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .env("NARA_SHARED_CACHE_MODE", "off")
            .args(args)
            .output()
            .unwrap()
    };
    let cook = |scene| -> Value {
        select(scene);
        let output = command(&["build", "--json"]);
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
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
    let cooked_report = cook(baked);
    let entry = &cooked_report["delivery_scenes"][0];
    assert_eq!(entry["freshness"], "fresh");
    assert_eq!(entry["entry_uuid"], row["entry_uuid"]);
    assert_eq!(entry["authored_scene_id"], row["authored_scene_id"]);
    assert_eq!(entry["source_digest"], row["authored_scene_digest"]);
    assert_eq!(entry["baked_digest"], row["baked_output_digest"]);
    let archive =
        NpakArchive::open(nara_core::ProjectWorkspaceLayout::new(root).cook_archive()).unwrap();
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

    let manifest = root.join("nara.toml");
    let base = fs::read_to_string(&manifest).unwrap();
    for (target, profile) in [("host", "bc"), ("web", "astc"), ("host", "etc2")] {
        fs::write(&manifest,format!("{base}default_preset='targeted'\n[delivery.presets.targeted]\ntarget='{target}'\ntexture_profile='{profile}'\nfeature_tags=['mobile']\naudio_profile='pcm'\n")).unwrap();
        for args in [
            &["build", "--preset", "targeted", "--json"][..],
            &["check", "--json"],
        ] {
            let result = command(args);
            let json: Value = serde_json::from_slice(&result.stdout).unwrap();
            assert!(result.status.success(), "{json}");
            assert_eq!(json["delivery_scenes"][0]["freshness"], "fresh");
        }
        nara_cook::delivery::verify_bake_archive(root, &assets).unwrap();
    }
    fs::write(assets.join("floor.mtl"), "newmtl Paint\nKd 0.8 0.5 0.2\n").unwrap();
    for args in [
        &["inspect", "project", "--json"][..],
        &["check", "--json"],
        &["build", "--json"],
    ] {
        let output = command(args);
        let name = args[0];
        assert_eq!(
            output.status.code(),
            Some(1),
            "{name}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let stale = &report["delivery_scenes"][0];
        assert_eq!(stale["entry_uuid"], baked);
        assert_eq!(stale["freshness"], "stale");
        assert_eq!(stale["first_changed_dependency"], "assets/floor.mtl");
        assert_eq!(stale["baked_digest"], entry["baked_digest"]);
    }
    let text = command(&["build"]);
    assert!(String::from_utf8_lossy(&text.stderr).contains("assets/floor.mtl"));
    assert!(
        String::from_utf8_lossy(&text.stdout).contains(&format!("Delivery scene {baked} (stale)"))
    );

    select(SCENE);
    let pinned = run(
        root,
        &["--pin-baked", "--samples", "1", "--atlas-size", "64"],
    );
    let report: Value = serde_json::from_slice(&pinned.stdout).unwrap();
    assert!(pinned.status.success(), "{report}");
    assert_eq!(report["scenes"][0]["freshness_status"], "pinned");
    assert_eq!(cook(baked)["delivery_scenes"][0]["freshness"], "pinned");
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
    assert_eq!(output.status.code(), Some(3));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["failure_kind"], "tool");
    assert_eq!(report["diagnostics"][0]["code"], "nara.bake_lighting.io");
    let reported_path = report["diagnostics"][0]["path"]
        .as_str()
        .unwrap()
        .replace('\\', "/");
    assert!(
        reported_path.ends_with(nara_core::ProjectWorkspaceLayout::LOCKS_REL),
        "{reported_path}"
    );

    let text = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["asset", "bake-lighting"])
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&text.stderr).contains("open the project lock directory"));
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["asset", "bake-lighting", "--json"])
        .args(args)
        .output()
        .unwrap()
}
