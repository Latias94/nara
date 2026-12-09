use std::error::Error;

use nara::{asset::SegmentBudgetConfig, prelude::*};

const ENTRY_SCENE: &str = "4a239b26-2f83-450e-98fa-12cdeac03197";

pub async fn app(plugins: DefaultPlugins) -> Result<App, Box<dyn Error>> {
    RuntimeAssetSource::preload_web(SegmentBudgetConfig::default()).await?;
    let source = RuntimeAssetSource::from_web_preload()?.ok_or("missing prepared boot pack")?;
    let mut app = App::new();
    app.add_plugins(plugins)?;
    app.set_asset_source(source)?;
    nara::scene::switch_scene_sync(app.world_mut()?, ENTRY_SCENE.parse()?)?;
    Ok(app)
}
