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

const ENTRY_SCENE: &str = "{entry_scene}";

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
use nara::asset::web::{wasm_bindgen, wasm_bindgen_futures};

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        RuntimeAssetSource::preload_web(nara::asset::SegmentBudgetConfig::default()).await?;
        let source = RuntimeAssetSource::from_web_preload()?.ok_or("missing prepared boot pack")?;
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
    if let Some(snapshot) = editor_play::snapshot_argument(std::env::args_os().skip(1))? {
        return editor_play::run(&snapshot);
    }
    #[cfg(feature = "source")]
    let source = mount_project(&std::env::current_dir()?)?;
    #[cfg(not(feature = "source"))]
    let source = {
        let path = std::env::current_exe()?.with_file_name("game.npak");
        nara::scene::cooked::boot::open_scene_archive(&path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?
    };

    build_app(source)?.run()?;
    Ok(())
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn mount_project(project: &std::path::Path) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let paths = nara_project::workflow::read_project_paths(project)?;
        let schemas = game_components::game_component_schemas()?;
        let importers = nara_project::workflow::project_preview_importers(&schemas)?;
        Ok(
            RuntimeAssetSource::from_project_dir_with_cache_and_scan_options(
                project,
                &paths.assets,
                importers,
                nara_project::workflow::asset_scan_options(&paths),
            )?,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Ok(RuntimeAssetSource::from_project_dir(project, "assets")?)
}

fn build_app(source: RuntimeAssetSource) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    app.set_asset_source(source)?;
    #[cfg(all(feature = "source", any(unix, windows)))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?;
    register_game_components(&mut app)?;

    let entry = ENTRY_SCENE.parse()?;
    nara::scene::switch_scene_sync(app.world_mut()?, entry)?;

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut sprites: Query<(&mut Transform2d, &Spin)>) {
    for (mut transform, spin) in &mut sprites {
        transform.rotation += spin.radians_per_second * time.delta_seconds();
    }
}
