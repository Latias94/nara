use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use nara_app::{App, RuntimeInstance};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetStates, AssetVersion, Assets, ImporterRegistry, LoadState,
    MATERIAL_2D_IMPORTER, RuntimeAssetSource, SHADER_2D_IMPORTER, SHADER_LIB_IMPORTER,
    load_asset_sync, watch::ProjectImportWatchPlugin,
};
use nara_render_2d::material::{Material2dBindingAsset, Material2dLoader, register_wesl_importers};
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
fn sprite_wesl_importer_uses_the_v3_cache_identity() {
    let mut importers = ImporterRegistry::new();
    register_wesl_importers(&mut importers).unwrap();
    assert_eq!(
        importers.get(SHADER_2D_IMPORTER).unwrap().version(),
        format!("nara.shader-2d.wgsl.v3.{}", wesl_library_fingerprint()),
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
    let mut backoff = Duration::from_millis(1);
    loop {
        assert!(
            Instant::now() < deadline,
            "the watcher did not update the resident material"
        );
        runtime.drive(Duration::from_millis(10)).unwrap();
        if ready(runtime) {
            break;
        }
        thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(10));
    }
}

#[test]
fn importer_free_mount_binds_wgsl_but_requires_lowering_for_wesl() {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fixture(
        &assets,
        "pulse.mat2d.ron",
        MATERIAL,
        MATERIAL_2D_IMPORTER,
        &format!(r#"Material2d(shader: "{SHADER}")"#),
    );
    fixture(
        &assets,
        "pulse.2d.wgsl",
        SHADER,
        SHADER_2D_IMPORTER,
        "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f { return sampled * tint; }",
    );
    fixture(
        &assets,
        "other.2d.wesl",
        OTHER_SHADER,
        SHADER_2D_IMPORTER,
        ENTRY,
    );
    let source = RuntimeAssetSource::from_project_dir(project.path(), "assets").unwrap();
    assert_eq!(
        source
            .backend()
            .kind(OTHER_SHADER.parse().unwrap())
            .unwrap(),
        None
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(Material2dLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap();
    load_asset_sync::<Material2dBindingAsset>(app.world_mut().unwrap(), MATERIAL.parse().unwrap())
        .unwrap();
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
        MATERIAL_2D_IMPORTER,
        &format!(r#"Material2d(shader: "{SHADER}")"#),
    );
    fixture(&assets, "pulse.2d.wesl", SHADER, SHADER_2D_IMPORTER, ENTRY);
    fixture(
        &assets,
        "other.mat2d.ron",
        OTHER_MATERIAL,
        MATERIAL_2D_IMPORTER,
        &format!(r#"Material2d(shader: "{SHADER}")"#),
    );
    fixture(
        &assets,
        "other.2d.wesl",
        OTHER_SHADER,
        SHADER_2D_IMPORTER,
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
        .register_asset_loader(Material2dLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    let handle = load_asset_sync::<Material2dBindingAsset>(
        app.world_mut().unwrap(),
        MATERIAL.parse().unwrap(),
    )
    .unwrap();
    let another = load_asset_sync::<Material2dBindingAsset>(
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
            .resource::<Assets<Material2dBindingAsset>>()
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
        format!(r#"Material2d(shader: "{OTHER_SHADER}")"#),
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
        "nara.material-2d",
        &format!(r#"Material2d(shader: "{SHADER}")"#),
    );
    fixture(&assets, "pulse.2d.wesl", SHADER, "nara.shader-2d", ENTRY);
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
        .register_asset_loader(Material2dLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    let handle = load_asset_sync::<Material2dBindingAsset>(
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
            .resource::<Assets<Material2dBindingAsset>>()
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

#[test]
fn image_edits_and_slot_reassignment_reload_the_resident_material() {
    use nara_asset::{AssetProductRef, TextureRef};
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let descriptor = |image: &str| {
        format!(
            r#"Material2d(shader:"{SHADER}", parameters:{{"progress":F32(0.45)}}, textures:{{"noise":"{image}"}})"#
        )
    };
    fixture(
        &assets,
        "pulse.mat2d.ron",
        MATERIAL,
        MATERIAL_2D_IMPORTER,
        &descriptor(MODULE),
    );
    fixture(
        &assets,
        "pulse.2d.wgsl",
        SHADER,
        SHADER_2D_IMPORTER,
        "fn material_fragment(c:vec4f,t:vec4f,uv:vec2f)->vec4f { return c*t*textureSample(noise,sprite_sampler,uv)*material_parameters.progress; }",
    );
    for (name, id) in [("first.png", MODULE), ("second.png", OTHER_SHADER)] {
        fixture(&assets, name, id, "nara.image", "");
        fs::write(
            assets.join(name),
            include_bytes!("../fixtures/noise_black.png"),
        )
        .unwrap();
    }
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
        .register_asset_loader(Material2dLoader)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .add_plugin(ProjectImportWatchPlugin)
        .unwrap();
    let handle = load_asset_sync::<Material2dBindingAsset>(
        app.world_mut().unwrap(),
        MATERIAL.parse().unwrap(),
    )
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let version = |rt: &RuntimeInstance| rt.world().resource::<AssetStates>().version(handle.id());
    let product = |id: &str| AssetProductRef::primary(id.parse().unwrap());
    let previous = version(&runtime);
    fs::write(
        assets.join("first.png"),
        include_bytes!("../fixtures/noise_white.png"),
    )
    .unwrap();
    drive_until(&mut runtime, |rt| version(rt) > previous);
    let previous = version(&runtime);
    fs::write(assets.join("pulse.mat2d.ron"), descriptor(OTHER_SHADER)).unwrap();
    drive_until(&mut runtime, |rt| version(rt) > previous);
    let state = runtime
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .unwrap();
    assert!(state.dependencies().contains(&product(OTHER_SHADER)));
    assert!(!state.dependencies().contains(&product(MODULE)));
    let binding = &runtime
        .world()
        .resource::<Assets<Material2dBindingAsset>>()
        .get(handle)
        .unwrap()
        .0;
    assert_eq!(
        binding.get_texture("noise"),
        Some(&TextureRef::product(product(OTHER_SHADER)))
    );
}
