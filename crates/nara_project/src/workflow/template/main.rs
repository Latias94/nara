use std::error::Error;

use game_components::{Spin, register_game_components};
use nara::prelude::{
    App, AssetAppExt, DefaultPlugins, Query, Res, RuntimeAssetSource, Transform2d, Update,
    VirtualTime,
};

#[cfg(all(
    feature = "editor-play",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod editor_play;

#[cfg(not(target_arch = "wasm32"))]
const ENTRY_SCENE: &str = "main.scene.ron";
#[cfg(target_arch = "wasm32")]
const ENTRY_SCENE_ID: &str = "{entry_scene_id}";

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
use nara::asset::web::{wasm_bindgen, wasm_bindgen_futures};

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        let source = nara::scene::cooked::boot::open_web_scene_archive().await?;
        build_app(source)?.run()?;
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
    if let Some(snapshot) = nara_project::workflow::preview::snapshot_argument(std::env::args_os().skip(1))? {
        return editor_play::run(&snapshot);
    }
    #[cfg(all(feature = "source", any(target_os = "linux", target_os = "macos", windows)))]
    let source = nara_project::workflow::preview::mount_project_source(
        &std::env::current_dir()?, &game_components::game_component_schemas()?,
    )?;
    #[cfg(not(all(feature = "source", any(target_os = "linux", target_os = "macos", windows))))]
    let source = nara::scene::cooked::boot::open_packaged_scene_archive()?;

    build_app(source)?.run()?;
    Ok(())
}

fn build_app(source: RuntimeAssetSource) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    app.set_asset_source(source)?;
    #[cfg(all(feature = "source", any(target_os = "linux", target_os = "macos", windows)))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?
        .add_plugin(nara::scene::SceneHotReloadPlugin::default())?;
    register_game_components(&mut app)?;

    #[cfg(not(target_arch = "wasm32"))]
    nara::scene::switch_scene_path_sync(app.world_mut()?, ENTRY_SCENE)?;
    #[cfg(target_arch = "wasm32")]
    nara::scene::switch_scene_sync(app.world_mut()?, ENTRY_SCENE_ID.parse()?)?;

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut sprites: Query<(&mut Transform2d, &Spin)>) {
    for (mut transform, spin) in &mut sprites {
        transform.rotation += spin.radians_per_second * time.delta_seconds();
    }
}
