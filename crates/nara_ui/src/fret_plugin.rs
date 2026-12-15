use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginDomainError, PluginError, PluginId,
    PluginShutdownContext,
};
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
            .add_message::<UiActionEvent>()?
            .add_message::<crate::binding::UiProjectionRejection>()?;
        crate::mounted_asset::install(app)?;
        crate::world_ui::install(app)?;
        crate::ui_overlay::install(app)?;
        crate::binding::install_diagnostics(app)?;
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

    fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        crate::binding::cancel_all_live_edits(context.world_mut()).map_err(|error| {
            tracing::error!(%error, "could not restore live UI previews during shutdown");
            PluginDomainError::new(
                "ui-live-rollback-failed",
                "A live UI preview could not be restored",
            )
            .expect("valid UI shutdown error metadata")
            .into()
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
