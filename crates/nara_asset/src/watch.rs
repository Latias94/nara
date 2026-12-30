//! Runtime plugins backed by native asset change notifications.
use crate::image::{IMAGE_PLUGIN_ID, ImageAsset, ImageSourceDirectory};
use crate::{AssetEvents, AssetServer, AssetStates, Assets, LoadState};
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    PluginShutdownContext, RollbackCompatibility,
};
pub use nara_asset_authoring::watch::*;
use nara_ecs::{Res, ResMut, bevy_ecs::error::Result};

#[cfg(feature = "authoring")]
mod project_imports;
#[cfg(feature = "authoring")]
pub use project_imports::{PROJECT_IMPORT_WATCH_PLUGIN_ID, ProjectImportWatchPlugin};
#[cfg(feature = "authoring")]
pub(crate) use project_imports::{project_import_mount_changed, project_inputs_pending};

/// Refreshes loaded source images after a native change and retains usable pixels on failure.
/// Insert [`ImageSourceDirectory`] before adding this plugin to select a directory other than
/// `assets`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AssetWatchPlugin;

pub const ASSET_WATCH_PLUGIN_ID: PluginId = PluginId::new("nara.asset-watch");
pub const ASSET_WATCH_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(ASSET_WATCH_PLUGIN_ID, PluginCategory::Asset)
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "Image reloads depend on live filesystem events",
        })
        .requires_plugins(&[IMAGE_PLUGIN_ID]);

impl Plugin for AssetWatchPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &ASSET_WATCH_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> std::result::Result<(), PluginError> {
        if !app.world().contains_resource::<ImageSourceDirectory>() {
            let directory = ImageSourceDirectory::new("assets").map_err(watch_setup_error)?;
            app.insert_resource(directory)?;
        }
        let directory = app.world().resource::<ImageSourceDirectory>();
        let watcher = AssetWatcher::new(directory.path()).map_err(watch_setup_error)?;
        app.insert_resource(watcher)?;
        app.add_systems(CoreStage::TaskUpdate, refresh_images)?;
        Ok(())
    }

    fn shutdown(
        &self,
        context: &mut PluginShutdownContext<'_>,
    ) -> std::result::Result<(), PluginError> {
        context.world_mut().remove_resource::<AssetWatcher>();
        Ok(())
    }
}

fn watch_setup_error(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: ASSET_WATCH_PLUGIN_ID,
        message: error.to_string(),
    }
}

fn refresh_images(
    watcher: Res<AssetWatcher>,
    directory: Res<ImageSourceDirectory>,
    server: Res<AssetServer>,
    mut images: ResMut<Assets<ImageAsset>>,
    mut states: ResMut<AssetStates>,
    mut events: ResMut<AssetEvents>,
) -> Result {
    if watcher.root() != directory.path() || !watcher.take_image_change()? {
        return Ok(());
    }
    let loaded: Vec<_> = images
        .iter()
        .filter_map(|(handle, image)| {
            let path = server.path(handle.id())?;
            let state = states.state(handle.id())?;
            state
                .published_value(Some(images.slot_revision(handle)))
                .is_some()
                .then_some((
                    handle,
                    path,
                    image.color_space(),
                    image.content_hash(),
                    state.load_state() == &LoadState::Loaded,
                ))
        })
        .collect();
    for (handle, path, color_space, old_hash, was_loaded) in loaded {
        match directory.read_image(path, color_space) {
            Ok(image) => {
                if image.content_hash() != old_hash || !was_loaded {
                    images.commit_loaded(handle, image, &mut states, &mut events)?;
                }
            }
            Err(error) => {
                images.record_reload_failure(
                    handle,
                    &mut states,
                    &mut events,
                    error.to_string(),
                )?;
            }
        }
    }
    Ok(())
}
