use std::error::Error;

use game_components::{Spin, register_game_components};
use nara::prelude::{
    App, AssetAppExt, AssetId, DefaultPlugins, Query, Res, RuntimeAssetSource, Transform, Update,
    VirtualTime,
};
#[cfg(not(all(
    feature = "source",
    any(target_os = "linux", target_os = "macos", windows)
)))]
use nara::scene::cooked::boot;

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
        build_app(source, entry)?.run()?;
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
    let (source, entry) = nara_cook::preview::mount_project_entry_scene(
        &std::env::current_dir()?,
        &game_components::game_component_schemas()?,
    )?;
    #[cfg(not(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    )))]
    let (source, entry) = {
        let source = boot::open_packaged_scene_archive()?;
        let entry = boot::entry_scene(&source)?.source_id();
        (source, entry)
    };

    build_app(source, entry)?.run()?;
    Ok(())
}

fn build_app(source: RuntimeAssetSource, entry: AssetId) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    // DefaultPlugins installs CameraRigPlugin once for the selected camera pipeline.
    debug_assert!(app.has_plugin(nara::camera_rig::CAMERA_RIG_PLUGIN_ID));
    app.set_asset_source(source)?;
    #[cfg(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?
        .add_plugin(nara::scene::SceneHotReloadPlugin::default())?;
    register_game_components(&mut app)?;

    nara::scene::switch_scene_sync(app.world_mut()?, entry)?;

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut sprites: Query<(&mut Transform, &Spin)>) {
    for (mut transform, spin) in &mut sprites {
        transform.rotate_z(spin.radians_per_second * time.delta_seconds());
    }
}
