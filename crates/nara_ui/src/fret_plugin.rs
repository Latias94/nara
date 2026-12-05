use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    AssetAppExt,
    fret::{FretAtlasAssetLoader, FretShaderAssetLoader},
};

use crate::{Ui, surface::UiActionEvent};

pub const UI_PLUGIN_ID: PluginId = PluginId::new("nara.ui");

#[derive(Debug, Default, Clone, Copy)]
pub struct UiPlugin;

impl Plugin for UiPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(UI_PLUGIN_ID, PluginCategory::Runtime)
                .requires_plugins(&[nara_asset::ASSET_PLUGIN_ID, nara_input::INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: UI_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        app.register_asset_loader(FretAtlasAssetLoader)?
            .register_asset_loader(FretShaderAssetLoader)?
            .register_asset_loader(crate::FontFaceLoader)?
            .register_asset_loader(crate::mounted_asset::BundleLoader)?
            .init_resource::<crate::binding::CommitOrigins>()?
            .add_message::<UiActionEvent>()?;
        crate::mounted_asset::install(app)?;
        crate::world_ui::install(app)?;
        let ui = Ui::default();
        #[cfg(feature = "wgpu")]
        crate::native_ui::install(app, &ui)?;
        app.world_mut()?.insert_non_send(ui);
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: UI_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

#[cfg(feature = "wgpu")]
pub(crate) fn setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: UI_PLUGIN_ID,
        message: error.to_string(),
    }
}
