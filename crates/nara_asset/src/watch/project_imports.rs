use std::{collections::BTreeMap, time::Instant};

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    PluginShutdownContext,
};
use nara_core::AssetId;
use nara_ecs::{
    Resource, World,
    bevy_ecs::error::{BevyError, Result},
    schedule::IntoScheduleConfigs,
};

use crate::{
    ASSET_PLUGIN_ID, AssetLoadError, AssetLoadSet, RuntimeAssetSource,
    runtime::{refresh_project_import, resident_project_import_sources},
};

use super::{AssetWatcher, RELOAD_RETRY_DELAYS, is_transient_reload_error};

/// Refreshes resident imported products when their mounted project sources change.
///
/// Install after `AssetPlugin`. Uses the catalogue of the current development mount. Remount
/// with a fresh catalogue to discover newly registered files or reflect source moves.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProjectImportWatchPlugin;

pub const PROJECT_IMPORT_WATCH_PLUGIN_ID: PluginId = PluginId::new("nara.project-import-watch");

impl Plugin for ProjectImportWatchPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PROJECT_IMPORT_WATCH_PLUGIN_ID, PluginCategory::Asset)
                .requires_plugins(&[ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let watcher = app
            .world()
            .get_resource::<RuntimeAssetSource>()
            .map(watch_mount)
            .transpose()
            .map_err(|error| PluginError::SetupFailed {
                plugin: PROJECT_IMPORT_WATCH_PLUGIN_ID,
                message: error.to_string(),
            })?
            .flatten();
        app.insert_resource(ProjectImportWatch {
            watcher,
            ..ProjectImportWatch::default()
        })?;
        app.add_systems(
            CoreStage::TaskUpdate,
            refresh_imports.after(AssetLoadSet::Publish),
        )?;
        Ok(())
    }

    fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        context.world_mut().remove_resource::<ProjectImportWatch>();
        Ok(())
    }
}

#[derive(Default, Resource)]
struct ProjectImportWatch {
    watcher: Option<AssetWatcher>,
    pending: BTreeMap<AssetId, Retry>,
    attach_retry: Option<Retry>,
    reported_remount_error: bool,
}

struct Retry {
    due: Instant,
    attempt: usize,
}

impl Retry {
    fn next(&self) -> Option<Self> {
        let delay = *RELOAD_RETRY_DELAYS.get(self.attempt)?;
        Some(Self {
            due: Instant::now() + delay,
            attempt: self.attempt + 1,
        })
    }
}

impl ProjectImportWatch {
    fn update(&mut self, world: &mut World, source: &RuntimeAssetSource) -> Result {
        let now = Instant::now();
        if self
            .attach_retry
            .as_ref()
            .is_some_and(|retry| retry.due <= now)
            && let Some(retry) = self.attach_retry.take()
        {
            match watch_mount(source) {
                Ok(watcher) => self.watcher = watcher,
                Err(error) => {
                    self.attach_retry = retry.next();
                    if self.attach_retry.is_none() {
                        return Err(BevyError::warning(error));
                    }
                }
            }
        }
        if let Some(watcher) = &self.watcher
            && watcher.change_is_ready()
        {
            match watcher.take_changed() {
                Ok(true) => {
                    for id in resident_project_import_sources(world) {
                        self.pending.insert(
                            id,
                            Retry {
                                due: now,
                                attempt: 0,
                            },
                        );
                    }
                    self.reported_remount_error = false;
                }
                Ok(false) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        return Err(BevyError::warning(error));
                    }
                }
            }
        }

        let due = self
            .pending
            .extract_if(.., |_, retry| retry.due <= now)
            .collect::<Vec<_>>();
        for (id, retry) in due {
            if let Err(error) = refresh_project_import(world, source, id)
                && (matches!(
                    error,
                    AssetLoadError::Read { .. } | AssetLoadError::ImportProduct { .. }
                ) || is_transient_reload_error(&error))
                && let Some(next) = retry.next()
            {
                self.pending.insert(id, next);
            }
        }
        Ok(())
    }
}

fn watch_mount(source: &RuntimeAssetSource) -> notify::Result<Option<AssetWatcher>> {
    source
        .project_import_watch_root()
        .map(|(project, root)| AssetWatcher::under(project, &project.join(root)))
        .transpose()
}

pub(crate) fn project_import_mount_changed(world: &mut World, source: &RuntimeAssetSource) {
    if let Some(mut watch) = world.get_resource_mut::<ProjectImportWatch>() {
        *watch = ProjectImportWatch::default();
        match watch_mount(source) {
            Ok(watcher) => watch.watcher = watcher,
            Err(_) => {
                watch.attach_retry = Retry {
                    due: Instant::now(),
                    attempt: 0,
                }
                .next()
            }
        }
    }
}

fn refresh_imports(world: &mut World) -> Result {
    let Some(source) = world.get_resource::<RuntimeAssetSource>().cloned() else {
        return Ok(());
    };
    world.resource_scope(|world, mut watch: nara_ecs::Mut<ProjectImportWatch>| {
        watch.update(world, &source)
    })
}
