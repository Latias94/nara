use std::{collections::BTreeSet, fs, path::Path, process::ExitStatus};

use nara_asset::{AssetScanMode, AssetSourceKind, AssetSourcePath, ProjectAssetDatabase};
use nara_core::AssetId;
use nara_reflect::ComponentSchemaCatalog;

use super::{
    ProjectTrust, SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, StarterTemplate,
    create_project, create_project_with_template, read_schema_cache, refresh_schema,
    schema::finish_refresh,
};
use crate::{
    EditorPlayMode, ProjectManifest,
    play::{BuildError, BuildRequest},
};

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;

fn local_checkout(root: &Path) {
    fs::create_dir_all(root.join("vendor/winit")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[package]
name = "nara"
edition = "2024"
rust-version = "1.97.1"

[patch.crates-io]
winit = { path = "vendor/winit" }
"#,
    )
    .unwrap();
    fs::write(root.join("vendor/winit/Cargo.toml"), "").unwrap();
}

#[test]
fn starter_uses_the_checkout_winit_patch_and_a_code_first_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("engine with spaces");
    let project = temp.path().join("my-game");
    local_checkout(&checkout);
    create_project(&project, "my-game", &checkout).unwrap();

    let cargo: toml::Value =
        toml::from_str(&fs::read_to_string(project.join("Cargo.toml")).unwrap()).unwrap();
    assert_eq!(cargo["package"]["rust-version"].as_str(), Some("1.97.1"));
    let dependency = &cargo["dependencies"]["nara"];
    let patches = &cargo["patch"]["crates-io"];
    assert_eq!(dependency["path"].as_str(), Some("../engine with spaces"));
    assert_eq!(
        patches["winit"]["path"].as_str(),
        Some("../engine with spaces/vendor/winit")
    );
    assert!(patches.get("wgpu").is_none());
    assert_eq!(cargo["dependencies"].as_table().unwrap().len(), 1);
    let desktop = cargo["features"]["desktop"].as_array().unwrap();
    let source = cargo["features"]["source"].as_array().unwrap();
    assert!(
        desktop
            .iter()
            .any(|feature| feature.as_str() == Some("nara/scene-cooked"))
    );
    assert!(
        desktop
            .iter()
            .any(|feature| feature.as_str() == Some("nara/asset-cooked"))
    );
    for required in ["nara/scene-cook", "nara/asset-image-import"] {
        assert!(
            source
                .iter()
                .any(|feature| feature.as_str() == Some(required))
        );
    }
    assert!(project.join("src/bin/nara_schema.rs").is_file());
    assert!(!project.join("src/source.rs").exists());
    let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
    assert!(main.contains("open_web_scene_archive().await?"));

    assert!(super::check_project(&project).unwrap().is_empty());
    let manifest = super::read_manifest_config(&project).unwrap();
    assert_eq!(manifest.project.name, "my-game");
    assert_eq!(manifest.project.version, "0.1.0");
    assert_eq!(manifest.paths.assets, "assets");
    assert!(manifest.window.is_none());
    assert_eq!(manifest.editor.play, EditorPlayMode::Snapshot);
    let delivery = manifest.delivery.unwrap();
    assert_eq!(delivery.scenes.len(), 1);
    assert!(delivery.web_features.is_none());
}

#[test]
fn starter_works_with_the_live_checkout() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("my-game");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    create_project(&project, "my-game", &checkout).unwrap();

    let cargo: toml::Value =
        toml::from_str(&fs::read_to_string(project.join("Cargo.toml")).unwrap()).unwrap();
    assert_eq!(
        cargo["package"]["rust-version"].as_str(),
        Some(env!("CARGO_PKG_RUST_VERSION"))
    );
    let patches = cargo["patch"]["crates-io"].as_table().unwrap();
    assert_eq!(patches.len(), 1);
    assert!(patches.contains_key("winit"));
    super::check_project(&project).unwrap();
}

#[test]
fn starters_generate_fresh_ids_and_resolve_their_own_assets() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("engine");
    local_checkout(&checkout);
    let mut generated = BTreeSet::new();
    for directory in ["first", "second"] {
        let project = temp.path().join(directory);
        create_project(&project, "my-game", &checkout).unwrap();

        let assets = ProjectAssetDatabase::scan(
            &project,
            &[AssetSourcePath::new("assets").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap();
        assert_eq!(assets.len(), 3);
        let asset_ids = [
            ("assets/main.scene.ron", AssetSourceKind::Scene),
            ("assets/sprite.prefab.ron", AssetSourceKind::Prefab),
            ("assets/white.png", AssetSourceKind::Image),
        ]
        .map(|(path, kind)| {
            let path = AssetSourcePath::new(path).unwrap();
            let record = assets.record_for_path(&path).unwrap();
            assert_eq!(record.source_kind(), &kind);
            let id = AssetId::try_from(record.stable_id()).unwrap();
            assert_eq!(id.as_uuid().get_version_num(), 7);
            assert!(generated.insert(id.as_uuid()));
            assert_eq!(
                assets.record_for_stable_id(id.into()).unwrap().path(),
                &path
            );
            id
        });
        let manifest = super::read_manifest_config(&project).unwrap();
        assert_eq!(
            manifest.delivery.unwrap().scenes[0].to_string(),
            "main.scene.ron"
        );
        let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
        assert!(main.contains("const ENTRY_SCENE: &str = \"main.scene.ron\";"));
        assert!(
            fs::read(project.join("assets/white.png"))
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );

        #[cfg(feature = "delivery")]
        {
            use nara_reflect::{ComponentSchemaVersion, ComponentTypeId};
            use nara_scene::authoring::{SceneDocument, SpriteSource};

            let scene = SceneDocument::read(project.join("assets/main.scene.ron")).unwrap();
            let prefab = SceneDocument::read(project.join("assets/sprite.prefab.ron")).unwrap();
            for (document, entity_count) in [(&scene, 2), (&prefab, 1)] {
                assert_eq!(document.entities.len(), entity_count);
                for id in std::iter::once(document.id.as_uuid())
                    .chain(document.entities.iter().map(|entity| entity.id.as_uuid()))
                {
                    assert_eq!(id.get_version_num(), 7);
                    assert!(generated.insert(id));
                }
            }
            assert_eq!(scene.assets["sprite"].id, asset_ids[1]);
            assert_eq!(
                scene.entities[0].components[&ComponentTypeId::new("game.Spin")].version(),
                ComponentSchemaVersion::ONE
            );
            assert_eq!(
                scene.entities[0].prefab.as_ref().unwrap().asset,
                asset_ids[1]
            );
            assert_eq!(prefab.assets["white"].id, asset_ids[2]);
            let sprite = prefab.entities[0].typed::<SpriteSource>().unwrap().unwrap();
            assert_eq!(sprite.image, Some(asset_ids[2]));
        }
    }
}

#[test]
fn starter_3d_uses_the_checkout_winit_patch_and_a_code_first_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("engine with spaces");
    let project = temp.path().join("my-game");
    local_checkout(&checkout);
    create_project_with_template(&project, "my-game", &checkout, StarterTemplate::ThreeD).unwrap();

    let read = |path| fs::read_to_string(project.join(path)).unwrap();
    let cargo: toml::Value = toml::from_str(&read("Cargo.toml")).unwrap();
    assert_eq!(cargo["package"]["rust-version"].as_str(), Some("1.97.1"));
    assert_eq!(cargo["lib"]["name"].as_str(), Some("game_components"));
    let dependencies = cargo["dependencies"].as_table().unwrap();
    assert_eq!(dependencies.len(), 1);
    assert_eq!(
        dependencies["nara"]["path"].as_str(),
        Some("../engine with spaces")
    );
    assert_eq!(
        dependencies["nara"]["default-features"].as_bool(),
        Some(false)
    );
    let patches = cargo["patch"]["crates-io"].as_table().unwrap();
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches["winit"]["path"].as_str(),
        Some("../engine with spaces/vendor/winit")
    );
    let features = |name: &str| {
        cargo["features"][name]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(features("default"), ["desktop", "source", "schema"]);
    assert_eq!(
        features("source"),
        [
            "nara/scene-cook",
            "nara/asset-cook",
            "nara/asset-image-import",
            "nara/asset-watch",
            "nara/audio-authoring",
            "nara/shader-authoring",
            "dep:nara_project"
        ]
    );
    assert_eq!(
        features("editor-play"),
        ["desktop", "source", "nara/supervised-play"]
    );
    assert_eq!(features("schema"), ["nara/serde", "nara/scene-cooked"]);
    assert_eq!(features("hot-reload"), ["source"]);
    assert_eq!(
        features("desktop"),
        [
            "nara/asset-cooked",
            "nara/scene-cooked",
            "nara/render-3d",
            "nara/physics-3d",
            "nara/desktop-winit",
            "nara/gamepad",
            "nara/audio-device",
            "nara/presentation-ui",
            "nara/web-save",
        ]
    );

    assert!(read("src/lib.rs").contains("id = \"game.Turntable\", version = 1"));
    let main = read("src/main.rs");
    for expected in [
        "open_web_scene_archive",
        "Turntable",
        "switch_scene_path_sync",
        "editor_play::run",
    ] {
        assert!(main.contains(expected), "missing {expected}");
    }
    assert!(project.join("src/editor_play.rs").is_file());
    let project_dependency = &cargo["target"]["cfg(any(target_os = \"linux\", target_os = \"macos\", windows))"]
        ["dependencies"]["nara_project"];
    assert_eq!(
        project_dependency["features"][0].as_str(),
        Some("source-preview")
    );
    let schema = read("src/bin/nara_schema.rs");
    for expected in [
        "MinimalPlugins",
        "register_game_components(&mut app)",
        "schema_json",
    ] {
        assert!(schema.contains(expected), "missing {expected}");
    }
    let package = super::CargoPackage::read(&project).unwrap();
    assert!(package.has_feature("editor-play"));
    assert_eq!(package.default_binary(), super::GAME_BINARY);
    assert_eq!(
        package.required_features(super::GAME_BINARY),
        [super::DESKTOP_FEATURE]
    );
    assert_eq!(package.required_features(SCHEMA_BINARY), ["schema"]);
    assert!(super::check_project(&project).unwrap().is_empty());
    let manifest = super::read_manifest_config(&project).unwrap();
    assert_eq!(manifest.project.name, "my-game");
    assert_eq!(manifest.project.version, "0.1.0");
    assert_eq!(manifest.paths.assets, "assets");
    assert!(manifest.window.is_none());
    assert_eq!(manifest.editor.play, EditorPlayMode::Snapshot);
    assert_eq!(
        toml::from_str::<toml::Value>(&read("nara.toml")).unwrap()["editor"]["play"].as_str(),
        Some("snapshot")
    );
    assert_eq!(manifest.delivery.unwrap().scenes.len(), 1);
}

#[test]
fn starter_3d_generates_fresh_ids_and_cooks_cleanly() {
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId};
    use nara_scene::authoring::SceneDocument;

    let temp = tempfile::tempdir().unwrap();
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut generated = BTreeSet::new();
    for directory in ["first", "second"] {
        let project = temp.path().join(directory);
        create_project_with_template(&project, "my-game", &checkout, StarterTemplate::ThreeD)
            .unwrap();
        let assets = ProjectAssetDatabase::scan(
            &project,
            &[AssetSourcePath::new("assets").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap();
        assert_eq!(assets.len(), 4);
        let [scene_asset, prefab_asset] = [
            ("assets/main.scene.ron", AssetSourceKind::Scene),
            ("assets/beacon.prefab.ron", AssetSourceKind::Prefab),
        ]
        .map(|(path, kind)| {
            let path = AssetSourcePath::new(path).unwrap();
            let record = assets.record_for_path(&path).unwrap();
            assert_eq!(record.source_kind(), &kind);
            AssetId::try_from(record.stable_id()).unwrap()
        });
        let manifest = super::read_manifest_config(&project).unwrap();
        assert_eq!(
            manifest.delivery.unwrap().scenes[0].to_string(),
            "main.scene.ron"
        );
        let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
        assert!(main.contains("const ENTRY_SCENE: &str = \"main.scene.ron\";"));

        let mut scene = SceneDocument::read(project.join("assets/main.scene.ron")).unwrap();
        let mut prefab = SceneDocument::read(project.join("assets/beacon.prefab.ron")).unwrap();
        assert_eq!(scene.entities.len(), 5);
        assert_eq!(prefab.entities.len(), 1);
        for id in [
            scene_asset.as_uuid(),
            prefab_asset.as_uuid(),
            scene.id.as_uuid(),
            prefab.id.as_uuid(),
        ]
        .into_iter()
        .chain(
            scene
                .entities
                .iter()
                .chain(&prefab.entities)
                .map(|row| row.id.as_uuid()),
        ) {
            assert_eq!(id.get_version_num(), 7);
            assert!(generated.insert(id), "reused UUID {id}");
        }
        assert_eq!(scene.assets["beacon"].id, prefab_asset);
        assert_eq!(scene.assets["beacon"].hint.as_str(), "beacon.prefab.ron");
        let mount = scene
            .entities
            .iter()
            .find_map(|row| row.prefab.as_ref())
            .unwrap();
        assert_eq!(mount.asset, prefab_asset);
        assert_eq!(
            prefab.entities[0].components[&ComponentTypeId::new("game.Turntable")].version(),
            ComponentSchemaVersion::ONE
        );
        for document in [&mut scene, &mut prefab] {
            document.entities.sort_unstable_by_key(|row| row.id);
            assert_eq!(
                SceneDocument::parse(&document.to_ron().unwrap()).unwrap(),
                *document
            );
        }

        #[cfg(feature = "baozi-importer")]
        assert_starter_3d_cook(&project, scene_asset, &scene, &prefab);
    }
}

#[cfg(feature = "baozi-importer")]
fn assert_starter_3d_cook(
    project: &Path,
    scene_asset: AssetId,
    scene: &nara_scene::authoring::SceneDocument,
    prefab: &nara_scene::authoring::SceneDocument,
) {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, RuntimeAssetSource,
        model::register_model_asset_loaders, prepare_asset_product,
    };
    use nara_core::Vec3;
    use nara_reflect::{ComponentRegistryPlugin, Schema};
    use nara_scene::{
        Name, RegisterSceneComponent, SceneAssetLoader, SceneManager, ScenePlugin,
        components::{
            AmbientLight, Camera3dSource, Collider3dSource, DirectionalLight, PointLight,
            Transform3d,
        },
        switch_scene_path_sync,
    };

    #[derive(nara_ecs::Component, Default, Schema)]
    #[schema(id = "game.Turntable", version = 1, default, alias = "Turntable")]
    struct Turntable {
        #[schema(alias = "Radians per second")]
        radians_per_second: f32,
    }

    let catalog =
        ComponentSchemaCatalog::from_components([Turntable::type_schema().unwrap()]).unwrap();
    let error = super::delivery::cook_project(project, ProjectTrust::Untrusted, || false, |_| {})
        .unwrap_err();
    assert!(error.to_string().contains("Verify that nara_schema registers 'game.Turntable' and rerun Cook or Export with --trusted"), "{error}");
    let cache = project.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(cache, catalog.to_json_string().unwrap()).unwrap();
    let report = super::delivery::cook_project(
        project,
        ProjectTrust::Untrusted,
        || false,
        |_| panic!("untrusted Cook must not build project code"),
    )
    .unwrap();
    assert!(report.assets >= 7);
    let source = RuntimeAssetSource::from_npak(&report.archive).unwrap();
    let cooked = prepare_asset_product(
        &source,
        AssetProductRef::primary(scene_asset),
        &SceneAssetLoader::default(),
    )
    .unwrap();
    assert_eq!(cooked.value().asset_dependencies().len(), 2);

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap()
        .register_scene_component::<Turntable>()
        .unwrap();
    register_model_asset_loaders(&mut app).unwrap();
    let verify = |app: &App, instance| {
        let world = app.world();
        let entities = world.resource::<SceneManager>().entities(instance).unwrap();
        let entity = |name| {
            let row = scene.entities.iter().find(|row| row.name == name).unwrap();
            entities[&row.id]
        };
        assert_eq!(entities.len(), scene.entities.len());
        for row in &scene.entities {
            assert_eq!(
                world.get::<Name>(entities[&row.id]).unwrap().as_str(),
                row.name
            );
        }
        let mut cameras = entities
            .values()
            .copied()
            .filter(|&entity| world.get::<Camera3dSource>(entity).is_some());
        assert_eq!(cameras.next(), Some(entity("Camera")));
        assert_eq!(cameras.next(), None);
        assert_eq!(
            world
                .get::<Transform3d>(entity("Camera"))
                .unwrap()
                .translation,
            Vec3::new(5.0, 3.8, 5.8)
        );
        assert!(
            world
                .get::<DirectionalLight>(entity("Skylight"))
                .unwrap()
                .shadows_enabled
        );
        assert_eq!(
            world
                .get::<Transform3d>(entity("Skylight"))
                .unwrap()
                .rotation,
            nara_core::Quat::from_xyzw(-0.5, 0.0, 0.0, 0.8660254)
        );
        assert_eq!(
            world
                .get::<AmbientLight>(entity("Ambient fill"))
                .unwrap()
                .intensity,
            0.25
        );
        let floor = entity("Floor");
        let collider = world.get::<Collider3dSource>(floor).unwrap();
        assert_eq!(collider.shape, "cuboid");
        assert_eq!(collider.half_extents, Vec3::new(3.0, 0.15, 3.0));
        assert_eq!(
            world.get::<Transform3d>(floor).unwrap().translation,
            Vec3::new(0.0, -0.15, 0.0)
        );
        let beacon = entity("Spinning beacon");
        assert_eq!(
            world.get::<Collider3dSource>(beacon).unwrap(),
            &prefab.entities[0].typed().unwrap().unwrap()
        );
        assert_eq!(
            world.get::<PointLight>(beacon).unwrap(),
            &prefab.entities[0].typed().unwrap().unwrap()
        );
        assert_eq!(
            world.get::<Transform3d>(beacon).unwrap().translation,
            Vec3::new(0.85, 0.9, 0.2)
        );
        assert_eq!(
            world.get::<Turntable>(beacon).unwrap().radians_per_second,
            0.75
        );
    };
    app.set_asset_source(source).unwrap();
    let instance = switch_scene_path_sync(app.world_mut().unwrap(), "main.scene.ron").unwrap();
    verify(&app, instance);
    app.set_asset_source(super::preview::mount_project_source(project, &catalog).unwrap())
        .unwrap();
    let instance = switch_scene_path_sync(app.world_mut().unwrap(), "main.scene.ron").unwrap();
    verify(&app, instance);
}

#[test]
fn existing_project_is_never_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("engine");
    local_checkout(&checkout);
    let existing_manifest = "existing manifest";
    fs::write(temp.path().join("nara.toml"), existing_manifest).unwrap();

    assert!(create_project(temp.path(), "existing", &checkout).is_err());
    assert!(
        create_project_with_template(temp.path(), "existing", &checkout, StarterTemplate::ThreeD)
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("nara.toml")).unwrap(),
        existing_manifest
    );
    assert!(!temp.path().join("src").exists());
}

#[test]
fn manifest_accepts_portable_paths_and_partial_window_metadata() {
    let manifest = ProjectManifest::parse_toml(
        r#"
[project]
name = "My Game"
version = "0.2.0-dev"
[paths]
assets = "data/art"
[window]
title = "A Window"
width = 960
"#,
    )
    .unwrap();
    assert_eq!(manifest.paths.assets, "data/art");
    let window = manifest.window.unwrap();
    assert_eq!(window.title.as_deref(), Some("A Window"));
    assert_eq!(window.width.unwrap().get(), 960);
    assert!(window.height.is_none());
}

#[test]
fn snapshot_play_requires_explicit_project_opt_in() {
    let project = "[project]\nname = 'My Game'\nversion = '0.1.0'\n";
    for (editor, mode) in [
        ("", EditorPlayMode::External),
        ("[editor]\n", EditorPlayMode::External),
        ("[editor]\nplay = 'external'\n", EditorPlayMode::External),
        ("[editor]\nplay = 'snapshot'\n", EditorPlayMode::Snapshot),
    ] {
        let manifest = ProjectManifest::parse_toml(&format!("{project}{editor}")).unwrap();
        assert_eq!(manifest.editor.play, mode);
    }
    assert!(ProjectManifest::parse_toml(&format!("{project}[editor]\nplay = 'auto'\n")).is_err());
}

#[test]
fn check_validates_manifests_before_discovering_assets() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let source = "[project]\nname = 'My Game'\nversion = '0.1.0'\n";
    let nara_manifest = project.join("nara.toml");
    let cargo_manifest = project.join("Cargo.toml");
    fs::write(&nara_manifest, source).unwrap();
    fs::write(
        &cargo_manifest,
        "[package]\nname = 'my-game'\ndefault-run = 'demo'\n\
         [[bin]]\nname = 'demo'\nrequired-features = ['desktop']\n",
    )
    .unwrap();
    super::check_project(project).unwrap();
    let package = super::CargoPackage::read(project).unwrap();
    assert_eq!(package.name(), "my-game");
    assert_eq!(package.default_binary(), "demo");
    assert_eq!(package.required_features("demo"), ["desktop"]);

    for invalid_section in [
        "\n[paths]\nassets = '../outside'",
        "\n[paths]\nassets = 'art\\sprites'",
        "\n[window]\nwidth = 0",
        "\n[window]\nheight = 4294967296",
        "\n[window]\ntitle = ' '",
        "\n[profiles.desktop]",
    ] {
        fs::write(&nara_manifest, format!("{source}{invalid_section}\n")).unwrap();
        assert!(matches!(
            super::check_project(project),
            Err(super::ProjectCheckError::Parse { path, .. }) if path == nara_manifest
        ));
    }
    fs::write(&nara_manifest, source).unwrap();
    fs::write(&cargo_manifest, "[workspace]\n").unwrap();
    assert!(matches!(
        super::check_project(project),
        Err(super::ProjectCheckError::Parse { path, .. }) if path == cargo_manifest
    ));
}

#[test]
fn check_discovers_and_reuses_asset_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fs::write(
        project.join("nara.toml"),
        "[project]\nname = 'My Game'\nversion = '0.1.0'\n[paths]\nassets = 'content'\n",
    )
    .unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'my-game'\n").unwrap();
    fs::create_dir(project.join("content")).unwrap();
    let sources = [
        ("content/player.png", "nara.image"),
        ("content/ship.glb", "nara.baozi"),
        ("content/ship.GLTF", "nara.baozi"),
        ("content/ship.obj", "nara.baozi"),
        ("content/ship.PLY", "nara.baozi"),
        ("content/ship.stl", "nara.baozi"),
    ];
    for (path, _) in sources {
        fs::write(project.join(path), []).unwrap();
    }

    let scan = || {
        ProjectAssetDatabase::scan(
            project,
            &[AssetSourcePath::new("content").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap()
    };
    assert_eq!(super::check_project(project).unwrap().len(), sources.len());
    super::check_project_with_options(project, super::CheckOptions { fix_sidecars: true }).unwrap();
    let admitted = scan();
    for (path, importer) in sources {
        let record = admitted
            .record_for_path(&AssetSourcePath::new(path).unwrap())
            .unwrap();
        assert_eq!(record.meta().unwrap().importer(), importer, "{path}");
    }
    super::check_project(project).unwrap();
    assert_eq!(scan(), admitted);
}

#[test]
fn untrusted_schema_refresh_stops_before_building() {
    let temp = tempfile::tempdir().unwrap();
    let request = BuildRequest::new(temp.path(), "my-game", SCHEMA_BINARY);
    let error = refresh_schema(&request, ProjectTrust::Untrusted, |_| {
        panic!("the build must not start")
    })
    .unwrap_err();
    assert!(matches!(error, SchemaCacheError::UntrustedProject));
    assert!(read_schema_cache(temp.path()).unwrap().is_none());
}

#[test]
fn a_schema_request_cannot_select_a_manifest_outside_the_trusted_root() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let outside_manifest = temp.path().join("Cargo.toml");
    fs::create_dir(&project).unwrap();
    fs::write(&outside_manifest, "").unwrap();
    let request = BuildRequest {
        manifest_path: &outside_manifest,
        ..BuildRequest::new(&project, "my-game", SCHEMA_BINARY)
    };
    let error = refresh_schema(&request, ProjectTrust::Trusted, |_| {
        panic!("the build must not start")
    })
    .unwrap_err();
    assert!(matches!(
        error,
        SchemaCacheError::Build(BuildError::ManifestOutsideProject)
    ));
}

#[test]
fn only_successful_valid_producer_output_replaces_the_schema_cache() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cache_path = root.join(SCHEMA_CACHE_PATH);
    let success = ExitStatus::from_raw(0);
    let failure = ExitStatus::from_raw(256);
    let catalog = ComponentSchemaCatalog::default();
    let json = catalog.to_json_string().unwrap();

    assert_eq!(read_schema_cache(root).unwrap(), None);
    assert_eq!(
        finish_refresh(root, success, json.as_bytes(), || false).unwrap(),
        catalog
    );
    assert_eq!(read_schema_cache(root).unwrap(), Some(catalog));

    assert!(matches!(
        finish_refresh(root, failure, json.as_bytes(), || false),
        Err(SchemaCacheError::ProducerFailed(_))
    ));
    assert!(matches!(
        finish_refresh(root, success, b"{}", || false),
        Err(SchemaCacheError::InvalidCatalog(_))
    ));
    let mut cancelled = false;
    let replacement = format!("{json}\r\n");
    assert!(matches!(
        finish_refresh(root, success, replacement.as_bytes(), || {
            let previous = cancelled;
            cancelled = true;
            previous
        }),
        Err(SchemaCacheError::Interrupted)
    ));
    assert_eq!(fs::read_to_string(&cache_path).unwrap(), json);

    fs::write(root.join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[bitmasks.collision_layers]\n32 = 'Out of range'\n").unwrap();
    assert!(matches!(
        finish_refresh(root, success, replacement.as_bytes(), || false),
        Err(SchemaCacheError::BitmaskLabels(crate::BitmaskLabelError {
            bit: 32,
            width: 32,
            ..
        }))
    ));
    assert_eq!(fs::read_to_string(&cache_path).unwrap(), json);

    fs::write(root.join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[bitmasks.collision_layers]\n31 = 'Valid'\n").unwrap();
    finish_refresh(root, success, replacement.as_bytes(), || false).unwrap();
    assert_eq!(fs::read(cache_path).unwrap(), replacement.as_bytes());
}
