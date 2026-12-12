use std::error::Error;

use game_components::{Turntable, register_game_components};
use nara::{
    prelude::{
        App, AssetAppExt, DefaultPlugins, Quat, Query, Res, RuntimeAssetSource,
        Transform3d, Update, VirtualTime,
    },
    render_core::material::PsoManifest,
    render3d::configure_pso_prewarm,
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
        let manifest = nara::render_wgpu::desktop::load_web_pso_manifest()
            .await
            .map_err(|error| {
                error
                    .as_string()
                    .unwrap_or_else(|| "could not load the web PSO manifest".into())
            })?;
        build_app(source, manifest)?.run()?;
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
    let (source, manifest) = {
        let project = std::env::current_dir()?;
        (
            nara_project::workflow::preview::mount_project_source(&project, &game_components::game_component_schemas()?)?,
            nara::render3d::read_pso_manifest(&project.join(".nara"))?,
        )
    };
    #[cfg(not(all(feature = "source", any(target_os = "linux", target_os = "macos", windows))))]
    let (source, manifest) = nara::scene::cooked::boot::open_packaged_scene_archive_with(
        nara::render3d::read_pso_manifest,
    )?;
    build_app(source, manifest)?.run()?;
    Ok(())
}

fn build_app(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    use nara::asset::{AssetServer, Heightfield3dAsset, Heightfield3dLoader};
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    if !app
        .world()
        .resource::<AssetServer>()
        .loader_registry()
        .contains::<Heightfield3dAsset>()
    {
        app.register_asset_loader(Heightfield3dLoader)?;
    }
    app.set_asset_source(source.clone())?;
    #[cfg(all(feature = "source", any(target_os = "linux", target_os = "macos", windows)))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?
        .add_plugin(nara::scene::SceneHotReloadPlugin::default())?;
    configure_pso_prewarm(app.world_mut()?, manifest, &source)?;
    register_game_components(&mut app)?;

    #[cfg(not(target_arch = "wasm32"))]
    nara::scene::switch_scene_path_sync(app.world_mut()?, ENTRY_SCENE)?;
    #[cfg(target_arch = "wasm32")]
    nara::scene::switch_scene_sync(app.world_mut()?, ENTRY_SCENE_ID.parse()?)?;

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut beacons: Query<(&mut Transform3d, &Turntable)>) {
    for (mut transform, turntable) in &mut beacons {
        let angle = turntable.radians_per_second * time.delta_seconds();
        transform.rotation = Quat::from_rotation_y(angle) * transform.orientation();
    }
}
