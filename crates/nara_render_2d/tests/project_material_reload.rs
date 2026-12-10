#![cfg(all(
    feature = "material-authoring",
    feature = "runtime",
    feature = "shader-wesl",
    any(unix, windows)
))]

use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use nara_app::{App, RuntimeInstance};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetStates, AssetVersion, Assets, ImporterRegistry, LoadState,
    MATERIAL_IMPORTER, RuntimeAssetSource, SHADER_LIB_IMPORTER, WESL_SHADER_IMPORTER,
    load_asset_sync, watch::ProjectImportWatchPlugin,
};
use nara_render_2d::material::{
    SpriteMaterialBindingAsset, SpriteMaterialLoader, register_wesl_importers,
};
use nara_render_core::shader::wesl_library_fingerprint;

const MATERIAL: &str = "0193a100-1111-7000-8000-000000000021";
const SHADER: &str = "0193a100-1111-7000-8000-000000000022";
const MODULE: &str = "0193a100-1111-7000-8000-000000000023";
const OTHER_MATERIAL: &str = "0193a100-1111-7000-8000-000000000024";
const OTHER_SHADER: &str = "0193a100-1111-7000-8000-000000000025";
const ENTRY: &str = "import package::tuning::gain;\n\
    fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {\n\
        return sampled * tint * gain() * 0.5;\n\
    }";

#[test]
fn sprite_wesl_importer_uses_the_v1_cache_identity() {
    let mut importers = ImporterRegistry::new();
    register_wesl_importers(&mut importers).unwrap();
    assert_eq!(
        importers.get(WESL_SHADER_IMPORTER).unwrap().version(),
        format!("nara.wesl.wgsl.v1.{}", wesl_library_fingerprint()),
    );
}

fn fixture(assets: &Path, name: &str, id: &str, importer: &str, source: &str) {
    fs::write(assets.join(name), source).unwrap();
    fs::write(
        assets.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn drive_until(runtime: &mut RuntimeInstance, ready: impl Fn(&RuntimeInstance) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready(runtime) {
        assert!(
            Instant::now() < deadline,
            "the watcher did not update the resident material"
        );
        thread::sleep(Duration::from_millis(10));
        runtime.drive(Duration::from_millis(10)).unwrap();
    }
}

#[test]
fn project_watcher_reloads_a_resident_material_on_wesl_entry_and_module_edits() {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fixture(
        &assets,
        "pulse.mat2d.ron",
        MATERIAL,
        MATERIAL_IMPORTER,
        &format!(r#"SpriteMaterial(shader: "{SHADER}")"#),
    );
    fixture(
        &assets,
        "pulse.2d.wesl",
        SHADER,
        WESL_SHADER_IMPORTER,
        ENTRY,
    );
    fixture(
        &assets,
        "other.mat2d.ron",
        OTHER_MATERIAL,
        MATERIAL_IMPORTER,
        &format!(r#"SpriteMaterial(shader: "{SHADER}")"#),
    );
    fixture(
        &assets,
        "other.2d.wesl",
        OTHER_SHADER,
        WESL_SHADER_IMPORTER,
        ENTRY.replace("0.5", "0.875").as_str(),
    );
    fixture(
        &assets,
        "tuning.wesl",
        MODULE,
        SHADER_LIB_IMPORTER,
        "fn gain() -> f32 { return 0.25; }",
    );

    let mut importers = ImporterRegistry::new();
    register_wesl_importers(&mut importers).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        project.path(),
        "assets",
        importers,
        "development",
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(SpriteMaterialLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    let handle = load_asset_sync::<SpriteMaterialBindingAsset>(
        app.world_mut().unwrap(),
        MATERIAL.parse().unwrap(),
    )
    .unwrap();
    let another = load_asset_sync::<SpriteMaterialBindingAsset>(
        app.world_mut().unwrap(),
        OTHER_MATERIAL.parse().unwrap(),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let version = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .resource::<AssetStates>()
            .version(handle.id())
    };
    let wgsl = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .resource::<Assets<SpriteMaterialBindingAsset>>()
            .get(handle)
            .unwrap()
            .0
            .generation()
            .shader()
            .user_source()
            .to_owned()
    };

    assert!(wgsl(&runtime).contains("0.25"));
    assert_eq!(version(&runtime), Some(AssetVersion::from_raw(1)));
    for (name, text, want, next) in [
        ("pulse.2d.wesl", ENTRY.replace("0.5", "0.75"), "0.75", 2),
        (
            "tuning.wesl",
            "fn gain() -> f32 { return 0.125; }".to_owned(),
            "0.125",
            3,
        ),
    ] {
        fs::write(assets.join(name), text).unwrap();
        drive_until(&mut runtime, |runtime| {
            version(runtime) == Some(AssetVersion::from_raw(next))
        });
        assert!(wgsl(&runtime).contains(want));
    }

    let previous = wgsl(&runtime);
    fs::write(
        assets.join("tuning.wesl"),
        "fn gain() -> f32 { return vec2f(0.5); }",
    )
    .unwrap();
    drive_until(&mut runtime, |runtime| {
        matches!(
            runtime
                .world()
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .load_state(),
            LoadState::Failed { .. }
        )
    });
    assert_eq!(version(&runtime), Some(AssetVersion::from_raw(3)));
    assert_eq!(wgsl(&runtime), previous);

    fs::write(
        assets.join("tuning.wesl"),
        "fn gain() -> f32 { return 0.625; }",
    )
    .unwrap();
    drive_until(&mut runtime, |runtime| {
        version(runtime) == Some(AssetVersion::from_raw(4))
    });
    assert!(wgsl(&runtime).contains("0.625"));

    fs::write(assets.join("other.mat2d.ron"), "broken").unwrap();
    fs::write(assets.join("pulse.2d.wesl"), ENTRY.replace("0.5", "0.375")).unwrap();
    drive_until(&mut runtime, |runtime| {
        version(runtime) == Some(AssetVersion::from_raw(5))
            && matches!(
                runtime
                    .world()
                    .resource::<AssetStates>()
                    .state(another.id())
                    .unwrap()
                    .load_state(),
                LoadState::Failed { .. }
            )
    });
    assert!(wgsl(&runtime).contains("0.375"));

    fs::write(assets.join("pulse.2d.wesl"), "broken old shader").unwrap();
    fs::write(
        assets.join("pulse.mat2d.ron"),
        format!(r#"SpriteMaterial(shader: "{OTHER_SHADER}")"#),
    )
    .unwrap();
    drive_until(&mut runtime, |runtime| {
        version(runtime) == Some(AssetVersion::from_raw(6))
    });
    assert!(wgsl(&runtime).contains("0.875"));
}

#[test]
fn project_watcher_reloads_a_resident_material_on_wgsl_shader_lib_edits() {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fixture(
        &assets,
        "pulse.mat2d.ron",
        MATERIAL,
        "nara.material",
        &format!(r#"SpriteMaterial(shader: "{SHADER}")"#),
    );
    fixture(&assets, "pulse.2d.wesl", SHADER, "nara.shader-wesl", ENTRY);
    fixture(
        &assets,
        "tuning.wgsl",
        MODULE,
        "nara.shader-lib",
        "fn gain() -> f32 { return 0.25; }",
    );

    let mut importers = ImporterRegistry::new();
    register_wesl_importers(&mut importers).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        project.path(),
        "assets",
        importers,
        "development",
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(SpriteMaterialLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    let handle = load_asset_sync::<SpriteMaterialBindingAsset>(
        app.world_mut().unwrap(),
        MATERIAL.parse().unwrap(),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let version = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .resource::<AssetStates>()
            .version(handle.id())
    };
    let wgsl = |runtime: &RuntimeInstance| {
        runtime
            .world()
            .resource::<Assets<SpriteMaterialBindingAsset>>()
            .get(handle)
            .unwrap()
            .0
            .generation()
            .shader()
            .user_source()
            .to_owned()
    };

    assert!(wgsl(&runtime).contains("0.25"));
    assert_eq!(version(&runtime), Some(AssetVersion::from_raw(1)));

    fs::write(
        assets.join("tuning.wgsl"),
        "fn gain() -> f32 { return 0.625; }",
    )
    .unwrap();
    drive_until(&mut runtime, |runtime| {
        version(runtime) == Some(AssetVersion::from_raw(2))
    });
    assert!(wgsl(&runtime).contains("0.625"));
}
