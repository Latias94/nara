use std::error::Error;

use game_components::{Turntable, register_game_components};
#[cfg(not(all(
    feature = "source",
    any(target_os = "linux", target_os = "macos", windows)
)))]
use nara::scene::cooked::boot;
use nara::{
    pbr_shader::PsoManifest,
    prelude::{
        App, AssetAppExt, AssetId, DefaultPlugins, Query, Res, RuntimeAssetSource, Transform,
        Update, VirtualTime,
    },
    render3d::configure_pso_prewarm,
};

#[cfg(all(
    feature = "editor-play",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod editor_play;

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
use nara::asset::web::{wasm_bindgen, wasm_bindgen_futures};

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        let source = boot::open_web_scene_archive().await?;
        let entry = boot::entry_scene(&source)?.source_id();
        let manifest = nara::render3d::load_web_pso_manifest()
            .await
            .map_err(|error| {
                error
                    .as_string()
                    .unwrap_or_else(|| "could not load the web PSO manifest".into())
            })?;
        build_app(source, entry, manifest)?.run()?;
        Ok::<(), Box<dyn Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    if let Some(snapshot) = nara_cook::preview::snapshot_argument(std::env::args_os().skip(1))? {
        return editor_play::run(&snapshot);
    }
    #[cfg(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    let (source, entry, manifest) = {
        let project = std::env::current_dir()?;
        let (source, entry) = nara_cook::preview::mount_project_entry_scene(
            &project,
            &game_components::game_component_schemas()?,
        )?;
        (
            source,
            entry,
            nara::render3d::read_pso_manifest(&project.join(".nara"))?,
        )
    };
    #[cfg(not(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    )))]
    let (source, entry, manifest) = {
        let (source, manifest) =
            boot::open_packaged_scene_archive_with(nara::render3d::read_pso_manifest)?;
        let entry = boot::entry_scene(&source)?.source_id();
        (source, entry, manifest)
    };
    build_app(source, entry, manifest)?.run()?;
    Ok(())
}

fn build_app(
    source: RuntimeAssetSource,
    entry: AssetId,
    manifest: Option<PsoManifest>,
) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    // DefaultPlugins installs CameraRigPlugin once for the selected camera pipeline.
    debug_assert!(app.has_plugin(nara::camera_rig::CAMERA_RIG_PLUGIN_ID));
    app.set_asset_source(source.clone())?;
    #[cfg(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?
        .add_plugin(nara::scene::SceneHotReloadPlugin::default())?;
    if app.has_plugin(nara::render_core::RENDER_PLUGIN_ID) {
        configure_pso_prewarm(app.world_mut()?, manifest, &source)?;
    }
    register_game_components(&mut app)?;

    nara::scene::switch_scene_sync(app.world_mut()?, entry)?;

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut beacons: Query<(&mut Transform, &Turntable)>) {
    for (mut transform, turntable) in &mut beacons {
        transform.rotate_y(turntable.radians_per_second * time.delta_seconds());
    }
}

#[cfg(test)]
#[test]
fn default_plugins_install_the_heightfield_loader() -> Result<(), Box<dyn Error>> {
    use nara::asset::{AssetServer, Heightfield3dAsset};

    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Starter smoke test"))?;
    let server = app.world().resource::<AssetServer>();
    assert!(server.loader_registry().contains::<Heightfield3dAsset>());
    Ok(())
}
