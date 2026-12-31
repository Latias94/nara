use std::{collections::BTreeSet, fs, path::Path};

use nara_asset::{AssetScanMode, AssetSourceKind, AssetSourcePath, ProjectAssetDatabase};
#[cfg(feature = "delivery")]
use nara_core::AssetId;
#[cfg(feature = "delivery")]
use nara_reflect::ComponentSchemaCatalog;

#[cfg(feature = "delivery")]
use nara_cook::process::ProjectTrust;
use nara_cook::project::read_manifest_config;
use nara_cook::schema::SCHEMA_BINARY;
#[cfg(feature = "delivery")]
use nara_cook::schema::SCHEMA_CACHE_PATH;
use nara_manifest::EditorPlayMode;
use nara_project::workflow::{self, StarterTemplate, create_project, create_project_with_template};

fn local_checkout(root: &Path) {
    fs::create_dir_all(root.join("vendor/winit")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"
[package]
name = "nara"
edition = "2024"
rust-version = "1.100.0"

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
    assert_eq!(cargo["package"]["rust-version"].as_str(), Some("1.100.0"));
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
            .any(|feature| feature.as_str() == Some("nara/full-2d"))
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
    assert!(project.join("src/gameplay.rs").is_file());
    assert!(!project.join("src/source.rs").exists());
    let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
    assert!(main.contains("open_web_scene_archive().await?"));
    assert!(!main.contains("\".nara\""));
    let gitignore = fs::read_to_string(project.join(".gitignore")).unwrap();
    for line in ["/target/", "/.nara/", "/dist/"] {
        assert!(gitignore.lines().any(|entry| entry == line), "{gitignore}");
    }
    let gitattributes = fs::read_to_string(project.join(".gitattributes")).unwrap();
    for ext in [
        "rs", "toml", "ron", "meta", "wesl", "wgsl", "fret", "json", "md",
    ] {
        assert!(
            gitattributes.contains(&format!("*.{ext} text eol=lf")),
            "{ext}: {gitattributes}"
        );
    }
    for meta_rel in [
        "assets/main.scene.ron.meta",
        "assets/sprite.prefab.ron.meta",
        "assets/white.png.meta",
    ] {
        let bytes = fs::read(project.join(meta_rel)).unwrap();
        assert!(bytes.contains(&b'\n'), "{meta_rel} should contain LF");
        assert!(
            !bytes.contains(&b'\r'),
            "{meta_rel} must use LF line endings, not CRLF"
        );
    }
    for ext in ["glb", "vrm", "png", "ktx2", "opus", "wav", "ttf"] {
        assert!(
            gitattributes.contains(&format!("# *.{ext} filter=lfs diff=lfs merge=lfs -text")),
            "{ext}: {gitattributes}"
        );
    }

    let diagnostics = workflow::check_project(&project).unwrap();
    assert!(
        diagnostics
            .iter()
            .all(|entry| entry.code == "nara.delivery.partial_schema_inspection"),
        "{diagnostics:?}"
    );
    let manifest = read_manifest_config(&project).unwrap();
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
    workflow::check_project(&project).unwrap();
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
            let id = record.stable_id();
            assert_eq!(id.as_uuid().get_version_num(), 7);
            assert!(generated.insert(id.as_uuid()));
            assert_eq!(assets.record_for_stable_id(id).unwrap().path(), &path);
            id
        });
        let manifest = read_manifest_config(&project).unwrap();
        assert_eq!(
            manifest.delivery.unwrap().scenes[0].to_string(),
            "main.scene.ron"
        );
        let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
        assert!(!main.contains("main.scene.ron"));
        assert_eq!(main.matches("boot::entry_scene(&source)").count(), 2);
        assert!(
            fs::read(project.join("assets/white.png"))
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );

        #[cfg(not(feature = "delivery"))]
        let _ = &asset_ids;

        #[cfg(feature = "delivery")]
        {
            use nara_reflect::{ComponentSchemaVersion, ComponentTypeId};
            use nara_scene::{
                authoring::{SceneDocument, SpriteSource},
                spatial::Transform,
            };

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
            assert_eq!(
                sprite.image,
                Some(nara_asset::AssetProductRef::primary(asset_ids[2]))
            );
            for row in [&scene.entities[1], &prefab.entities[0]] {
                assert_eq!(row.typed::<Transform>().unwrap(), Some(Transform::IDENTITY));
            }
            assert_starter_2d_cook(&project, asset_ids[0]);
        }
    }
}

#[cfg(feature = "delivery")]
fn assert_starter_2d_cook(project: &Path, scene: AssetId) {
    use nara_asset::cooked::{NpakArchive, NpakEntryKind};
    use nara_reflect::Schema;
    use nara_scene::{
        cooked::{CookedRegistry, CookedScene},
        spatial::Transform,
    };

    #[derive(nara_ecs::Component, Default, Schema)]
    #[schema(id = "game.Spin", version = 1, default, alias = "Spin")]
    struct Spin {
        #[schema(alias = "Radians per second")]
        radians_per_second: f32,
    }

    let schemas = ComponentSchemaCatalog::from_components([Spin::type_schema().unwrap()]).unwrap();
    let cache = project.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(cache, schemas.to_json_string().unwrap()).unwrap();
    let report =
        nara_cook::delivery::cook_project(project, ProjectTrust::Untrusted, || false, |_| {})
            .unwrap();
    let archive = NpakArchive::open(report.archive).unwrap();
    let bytes = archive.read_kind(scene, NpakEntryKind::Scene).unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<Spin>()
        .unwrap();
    let mut world = nara_ecs::World::new();
    CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    use nara_scene::components::CameraSource;
    let camera = world.query::<&CameraSource>().single(&world).unwrap();
    assert_eq!(
        *camera,
        CameraSource {
            clear_color: Some(nara_core::Color::rgb(0.04, 0.06, 0.1)),
            ..CameraSource::flat_2d()
        }
    );
    let (transform, spin) = world.query::<(&Transform, &Spin)>().single(&world).unwrap();
    assert_eq!(*transform, Transform::IDENTITY);
    assert_eq!(spin.radians_per_second, 0.8);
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
    assert_eq!(cargo["package"]["rust-version"].as_str(), Some("1.100.0"));
    assert_eq!(cargo["lib"]["name"].as_str(), Some("game_components"));
    let dependencies = cargo["dependencies"].as_table().unwrap();
    assert_eq!(dependencies.len(), 1);
    assert!(cargo.get("dev-dependencies").is_none());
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
            "dep:nara_cook"
        ]
    );
    assert_eq!(
        features("editor-play"),
        ["desktop", "source", "nara/dev-agent"]
    );
    assert_eq!(features("schema"), ["nara/serde", "nara/scene-cooked"]);
    assert_eq!(features("hot-reload"), ["source"]);
    let main = read("src/main.rs");
    assert!(main.contains("boot::project_cook_dir(&project)"));
    assert!(!main.contains("\".nara\""));
    let gitignore = read(".gitignore");
    for line in ["/target/", "/.nara/", "/dist/"] {
        assert!(gitignore.lines().any(|entry| entry == line), "{gitignore}");
    }
    let gitattributes = read(".gitattributes");
    assert!(gitattributes.contains("*.rs text eol=lf"));
    assert!(gitattributes.contains("*.meta text eol=lf"));
    assert!(gitattributes.contains("# *.glb filter=lfs diff=lfs merge=lfs -text"));
    for meta_rel in [
        "assets/main.scene.ron.meta",
        "assets/beacon.prefab.ron.meta",
        "assets/beacon.gltf.meta",
        "assets/floor.gltf.meta",
    ] {
        let bytes = fs::read(project.join(meta_rel)).unwrap();
        assert!(bytes.contains(&b'\n'), "{meta_rel} should contain LF");
        assert!(
            !bytes.contains(&b'\r'),
            "{meta_rel} must use LF line endings, not CRLF"
        );
    }
    assert_eq!(features("desktop"), ["nara/full-3d", "nara/asset-cooked"]);

    assert!(read("src/lib.rs").contains("id = \"game.Turntable\", version = 1"));
    let main = read("src/main.rs");
    for expected in [
        "open_web_scene_archive",
        "Turntable",
        "switch_scene_sync",
        "editor_play::run",
    ] {
        assert!(main.contains(expected), "missing {expected}");
    }
    assert!(project.join("src/editor_play.rs").is_file());
    assert!(project.join("src/gameplay.rs").is_file());
    let cook = &cargo["target"]["cfg(any(target_os = \"linux\", target_os = \"macos\", windows))"]
        ["dependencies"]["nara_cook"];
    assert!(
        cargo["target"]
            .as_table()
            .unwrap()
            .values()
            .all(|target| target.get("dev-dependencies").is_none())
    );
    assert_eq!(cook["default-features"].as_bool(), Some(false));
    assert_eq!(
        cook["features"].as_array().unwrap(),
        &["3d", "source-preview", "baozi-importer"]
            .map(|feature| toml::Value::String(feature.into()))
    );
    let schema = read("src/bin/nara_schema.rs");
    assert!(schema.contains("game_component_schemas()?"));
    assert!(schema.contains("catalog.to_json_string()"));
    let library = read("src/lib.rs");
    for expected in [
        "MinimalPlugins",
        "register_game_components(&mut app)",
        "builtins.get(s.id().as_str()).is_none()",
    ] {
        assert!(library.contains(expected), "missing {expected}");
    }
    let package = workflow::CargoPackage::read(&project).unwrap();
    assert!(package.has_feature("editor-play"));
    assert_eq!(package.default_binary(), workflow::GAME_BINARY);
    assert_eq!(
        package.required_features(workflow::GAME_BINARY),
        [workflow::DESKTOP_FEATURE]
    );
    assert_eq!(package.required_features(SCHEMA_BINARY), ["schema"]);
    let diagnostics = workflow::check_project(&project).unwrap();
    // The generated game enables Baozi, but a delivery-only inspector lacks that importer.
    #[cfg(all(feature = "delivery", not(feature = "baozi-importer")))]
    let diagnostics = {
        let (missing, other): (Vec<_>, Vec<_>) = diagnostics.into_iter().partition(|entry| {
            entry.code == "nara.delivery.cook_asset"
                && entry
                    .message
                    .contains("no asset importer is registered for 'nara.baozi'")
        });
        let mut paths: Vec<_> = missing
            .iter()
            .map(|entry| entry.path.as_deref().unwrap())
            .collect();
        paths.sort_unstable();
        let registry = nara_cook::delivery::default_importers().unwrap();
        if registry.get("nara.baozi").is_none() {
            assert_eq!(paths, ["assets/beacon.gltf", "assets/floor.gltf"]);
        } else {
            assert!(paths.is_empty());
        }
        other
    };
    assert!(
        diagnostics
            .iter()
            .all(|entry| entry.code == "nara.delivery.partial_schema_inspection"),
        "{diagnostics:?}"
    );
    let manifest = read_manifest_config(&project).unwrap();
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
            record.stable_id()
        });
        let manifest = read_manifest_config(&project).unwrap();
        assert_eq!(
            manifest.delivery.unwrap().scenes[0].to_string(),
            "main.scene.ron"
        );
        let main = fs::read_to_string(project.join("src/main.rs")).unwrap();
        assert!(!main.contains("main.scene.ron"));
        assert_eq!(main.matches("boot::entry_scene(&source)").count(), 2);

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
#[derive(nara_ecs::Component, Default, nara_reflect::Schema)]
#[schema(id = "game.Turntable", version = 1, default, alias = "Turntable")]
struct Turntable {
    #[schema(alias = "Radians per second")]
    radians_per_second: f32,
}

#[cfg(feature = "baozi-importer")]
#[test]
fn starter_3d_snapshot_cooks_the_prefab_schema_and_heightfield()
-> Result<(), Box<dyn std::error::Error>> {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, HEIGHTFIELD_IMPORTER,
        Heightfield3dAsset, Heightfield3dLoader, NpakEntryKind, RuntimeAssetMode,
        model::register_model_asset_loaders,
    };
    use nara_physics3d::PhysicsMaterial;
    use nara_reflect::{ComponentRegistryPlugin, ComponentTypeId, Schema};
    use nara_render_data_3d::Terrain3dSource;
    use nara_scene::{
        RegisterSceneComponent, SceneInstantiateOptions, ScenePlugin,
        cooked::{CookedScene, UnknownComponentPolicy, skipped_component},
        instantiate_scene_sync, register_builtin_scene_component,
    };

    let temp = tempfile::tempdir()?;
    let project = temp.path().join("starter");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    create_project_with_template(&project, "starter", &checkout, StarterTemplate::ThreeD)?;
    let id: AssetId = "0193f990-1111-7000-8000-000000000001".parse()?;
    let product = AssetProductRef::primary(id);
    let assets = project.join("assets");
    fs::write(
        assets.join("hill.heightfield.ron"),
        r#"(
            version: 1,
            size: (4.0, 2.0),
            height_scale: 2.0,
            data: Grid(rows: 2, columns: 2, heights: [0.0, 2.0, 1.0, 9.0]),
        )"#,
    )?;
    fs::write(
        assets.join("hill.heightfield.ron.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "{HEIGHTFIELD_IMPORTER}", settings: ())"#),
    )?;

    let scene = fs::read_to_string(assets.join("main.scene.ron"))?;
    let snapshot = project.join("snapshot.scene.ron");
    fs::write(
        &snapshot,
        scene.replacen(
            "entities: [",
            &format!(
                r#"entities: [(
                    id: "0193f990-1111-7000-8000-000000000002", name: "Hill",
                    components: {{
                        "nara.Terrain3dSource": (heightfield: "{id}"),
                        "nara.PhysicsMaterial": (friction: 0.875),
                        "nara.AudioOcclusionProbe3d": (spread_radius: 0.25),
                    }},
                ),"#
            ),
            1,
        ),
    )?;
    let catalog = ComponentSchemaCatalog::from_components([Turntable::type_schema()?])?;
    let (source, entry) = nara_cook::preview::mount_scene_snapshot(&project, &snapshot, &catalog)?;
    let payload = source
        .backend()
        .read_product(AssetProductRef::primary(entry), Some(NpakEntryKind::Scene))?;
    assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
    assert!(
        CookedScene::parse(&payload.bytes)?
            .asset_dependencies()
            .contains(&product)
    );

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))?
        .register_scene_component::<Turntable>()?
        .register_asset_loader(Heightfield3dLoader)?;
    register_builtin_scene_component::<Terrain3dSource>(&mut app)?;
    register_builtin_scene_component::<PhysicsMaterial>(&mut app)?;
    register_model_asset_loaders(&mut app)?;
    app.set_asset_source(source)?;
    let world = app.world_mut()?;
    instantiate_scene_sync(
        world,
        entry,
        SceneInstantiateOptions {
            unknown_components: UnknownComponentPolicy::Skip,
            ..Default::default()
        },
    )?;

    assert_eq!(
        world
            .query::<&Turntable>()
            .single(world)?
            .radians_per_second,
        0.75
    );
    let (hill, terrain, material) = world
        .query::<(nara_ecs::Entity, &Terrain3dSource, &PhysicsMaterial)>()
        .single(world)?;
    assert_eq!(terrain.heightfield, Some(product));
    assert_eq!(material.friction, 0.875);
    assert!(skipped_component(
        world,
        hill,
        &ComponentTypeId::new("nara.AudioOcclusionProbe3d")
    ));
    let handle = world
        .resource::<AssetServer>()
        .get_product_handle(product)
        .ok_or("heightfield dependency did not get a handle")?;
    let heightfield = world
        .resource::<Assets<Heightfield3dAsset>>()
        .get(handle)
        .ok_or("heightfield dependency was not published")?;
    assert_eq!((heightfield.rows(), heightfield.columns()), (2, 2));
    assert_eq!(heightfield.sample_height(0.0, 0.0), Some(3.0));
    Ok(())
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
            AmbientLight, CameraSource, Collider3dSource, DirectionalLight, PointLight, Transform,
        },
        switch_scene_path_sync,
    };

    let catalog =
        ComponentSchemaCatalog::from_components([Turntable::type_schema().unwrap()]).unwrap();
    let error =
        nara_cook::delivery::cook_project(project, ProjectTrust::Untrusted, || false, |_| {})
            .unwrap_err();
    assert!(error.to_string().contains("Verify that nara_schema registers 'game.Turntable' and rerun Cook or Export with --trusted"), "{error}");
    let cache = project.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(cache, catalog.to_json_string().unwrap()).unwrap();
    let report = nara_cook::delivery::cook_project(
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
        let mut cameras = entities.values().copied().filter(|&entity| {
            world
                .get::<CameraSource>(entity)
                .is_some_and(|source| source.pipeline == nara_scene::components::CameraKind::Pbr3d)
        });
        assert_eq!(cameras.next(), Some(entity("Camera")));
        assert_eq!(cameras.next(), None);
        assert_eq!(
            entities
                .values()
                .filter(|&&id| world.get::<CameraSource>(id).is_some())
                .count(),
            1
        );
        let camera = world.get::<CameraSource>(entity("Camera")).unwrap();
        assert_eq!(
            *camera,
            CameraSource {
                clear_color: Some(nara_core::Color::rgb(0.025, 0.04, 0.07)),
                ..CameraSource::pbr_3d()
            }
        );
        assert_eq!(
            world
                .get::<Transform>(entity("Camera"))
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
            world.get::<Transform>(entity("Skylight")).unwrap().rotation,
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
            world.get::<Transform>(floor).unwrap().translation,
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
            world.get::<Transform>(beacon).unwrap().translation,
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
    app.set_asset_source(nara_cook::preview::mount_project_source(project, &catalog).unwrap())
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
fn starter_3d_static_verify_warns_on_deferred_custom_override_without_failing() {
    use nara_cook::diagnostics::DiagnosticSeverity;

    let temp = tempfile::tempdir().unwrap();
    let checkout = temp.path().join("engine");
    let project = temp.path().join("beacon");
    local_checkout(&checkout);
    create_project_with_template(&project, "beacon", &checkout, StarterTemplate::ThreeD).unwrap();

    let report = workflow::inspect::verify_static_spatial(&project, None).unwrap();
    assert!(
        report.ok,
        "fresh 3D starter should pass untrusted static inspection before schema refresh: {:?}",
        report.diagnostics
    );
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.severity != DiagnosticSeverity::Error),
        "unexpected error diagnostics: {:?}",
        report.diagnostics
    );
    let deferred = report
        .diagnostics
        .iter()
        .find(|d| d.code == "nara.spatial.deferred_override")
        .expect("expected deferred override warning for uncached game.Turntable");
    assert_eq!(deferred.severity, DiagnosticSeverity::Warning);
    assert_eq!(
        deferred.component_id.as_ref().map(|id| id.as_str()),
        Some("game.Turntable")
    );
    assert_eq!(
        deferred.suggested_command.as_deref(),
        Some("nara asset schema-refresh --trusted")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.code != "nara.spatial.unresolved"),
        "deferred override must not duplicate as nara.spatial.unresolved error: {:?}",
        report.diagnostics
    );
}
