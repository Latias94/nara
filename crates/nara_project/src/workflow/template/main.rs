use std::error::Error;

use game_components::Spin;
use nara::prelude::{
    App, AssetAppExt, Camera2d, Color, DefaultPlugins, Query, RegisterSceneComponent, Res,
    RuntimeAssetSource, Transform2d, Update, VirtualTime,
};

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
    #[cfg(all(not(target_arch = "wasm32"), feature = "source"))]
    let source = RuntimeAssetSource::from_project_dir(std::env::current_dir()?, "assets")?;
    #[cfg(all(not(target_arch = "wasm32"), not(feature = "source")))]
    let source = {
        let path = std::env::current_exe()?.with_file_name("game.npak");
        RuntimeAssetSource::from_npak(&path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?
    };

    build_app(source)?.run()?;
    Ok(())
}

fn build_app(source: RuntimeAssetSource) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    app.set_asset_source(source)?;
    app.register_scene_component::<Spin>()?;
    app.world_mut()?.spawn((
        Camera2d {
            clear_color: Some(Color::rgb(0.04, 0.06, 0.1)),
            ..Camera2d::default()
        },
        Transform2d::default(),
    ));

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
