use std::error::Error;

use nara::{asset::SegmentBudgetConfig, prelude::*};

const ENTRY_SCENE: &str = "4a239b26-2f83-450e-98fa-12cdeac03197";

pub async fn app(plugins: DefaultPlugins) -> Result<App, Box<dyn Error>> {
    app_with_budget(plugins, SegmentBudgetConfig::default()).await
}

pub async fn app_with_budget(
    plugins: DefaultPlugins,
    budget: SegmentBudgetConfig,
) -> Result<App, Box<dyn Error>> {
    let source = RuntimeAssetSource::preload_web_source(budget).await?;
    let mut app = App::new();
    app.add_plugins(plugins)?;
    app.set_asset_source(source)?;
    nara::scene::switch_scene_sync(app.world_mut()?, ENTRY_SCENE.parse()?)?;
    Ok(app)
}
