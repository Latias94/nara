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
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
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
        #[cfg(feature = "world-ui")]
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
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
        #[cfg(feature = "world-ui")]
        crate::world_ui::install(app)?;
        crate::world_hud::install(app)?;
        crate::ui_overlay::install(app)?;
        crate::binding::install_diagnostics(app)?;
        #[cfg(feature = "a11y")]
        crate::accessibility::install(app)?;
        crate::navigation::install(app)?;
        crate::tooltip_stack::install(app)?;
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
        })?;
        #[cfg(feature = "world-ui")]
        nara_render_data_3d::register_render_data_3d_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: UI_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        Ok(())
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

#[cfg(any(feature = "wgpu", feature = "a11y"))]
pub(crate) fn publish_actions(
    id: crate::UiId,
    document: &mut crate::UiDocument,
    binding_generation: u64,
    actions: &mut nara_ecs::bevy_ecs::message::MessageWriter<UiActionEvent>,
    mut origins: Option<&mut crate::binding::CommitOrigins>,
) -> bool {
    use fret_core::UiAction;
    #[cfg(feature = "wgpu")]
    use nara_app::diagnostics::emit_diagnostic_to_tracing;
    #[cfg(feature = "wgpu")]
    use nara_core::{Diagnostic, DiagnosticSeverity};
    if !document.tree().has_input_output() {
        return false;
    }
    let batch = match document.publish_actions() {
        Ok(batch) => batch,
        Err(error) => {
            #[cfg(not(feature = "wgpu"))]
            tracing::warn!(%error,"UI action publication failed");
            #[cfg(feature = "wgpu")]
            emit_diagnostic_to_tracing(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("ui.input_publication".into()),
                message: error.to_string(),
                location: None,
            });
            return false;
        }
    };
    for action in batch.into_actions() {
        let records_generation = matches!(
            action,
            UiAction::SetPath {
                phase: fret_core::EditPhase::Begin | fret_core::EditPhase::Commit,
                ..
            }
        );
        let name = action_name(document, &action);
        // The node alone is ambiguous after pool reconciliation. Only the lease queue owns rows.
        if name.as_deref() == Some("collection.activate") {
            continue;
        }
        let message = actions.write(UiActionEvent {
            ui: id,
            action,
            name,
        });
        if records_generation && let Some(origins) = origins.as_deref_mut() {
            origins.record(message, binding_generation);
        }
    }
    true
}

#[cfg(any(feature = "wgpu", feature = "a11y", feature = "ui-inspect"))]
pub(crate) fn action_name(
    document: &crate::UiDocument,
    action: &fret_core::UiAction,
) -> Option<String> {
    use fret_core::UiAction;
    let data = document.data();
    match action {
        UiAction::Trigger { action, .. } => data.action_interner().resolve(*action),
        UiAction::SetPath { path, .. } => data.resolve_path(data.row_source_path(*path)),
        _ => None,
    }
    .map(str::to_owned)
}
