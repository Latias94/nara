use std::{collections::BTreeMap, error::Error, io, time::Instant};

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
    runtime::{
        PublishedProjectImports, prune_project_imports, refresh_project_import,
        resident_project_import_sources,
    },
};

use super::{AssetWatcher, ChangeKind, RELOAD_RETRY_DELAYS, is_transient_reload_error};

/// Refreshes resident products that read from the monitored project source.
///
/// Install after `AssetPlugin`. The development mount refreshes its read-only catalogue when
/// paths or sidecars change, then revalidates resident imports against the current registrations.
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
        app.init_resource::<PublishedProjectImports>()?;
        // First accepts watcher batches before TaskUpdate can publish finished workers.
        app.add_systems(CoreStage::First, poll_import_changes)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            refresh_imports.before(AssetLoadSet::Publish),
        )?;
        Ok(())
    }

    fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        context.world_mut().remove_resource::<ProjectImportWatch>();
        context
            .world_mut()
            .remove_resource::<PublishedProjectImports>();
        Ok(())
    }
}

#[derive(Default, Resource)]
struct ProjectImportWatch {
    watcher: Option<AssetWatcher>,
    pending: BTreeMap<AssetId, Retry>,
    attach_retry: Option<Retry>,
    catalogue_retry: Option<Retry>,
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
    fn poll_changes(&mut self, world: &mut World, source: &RuntimeAssetSource) -> Result {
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
        let mut changed = false;
        if let Some(watcher) = &self.watcher
            && watcher.change_is_ready()
        {
            match watcher.take_change() {
                Ok(Some(kind)) => {
                    if kind >= ChangeKind::Catalogue {
                        self.catalogue_retry = Some(Retry {
                            due: now,
                            attempt: 0,
                        });
                    }
                    changed = true;
                    self.reported_remount_error = false;
                }
                Ok(None) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        return Err(BevyError::warning(error));
                    }
                }
            }
        }
        if let Some(retry) = self.catalogue_retry.take_if(|retry| retry.due <= now) {
            if let Err(error) = source.refresh_project_catalogue() {
                self.catalogue_retry = retry.next();
                if self.catalogue_retry.is_none() {
                    self.pending.clear();
                    return Err(BevyError::warning(error));
                }
                return Ok(());
            }
            changed = true;
        }
        if changed && self.catalogue_retry.is_none() {
            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
            crate::runtime::invalidate_pending_project_imports(world);
            for id in resident_project_import_sources(world) {
                self.pending.insert(
                    id,
                    Retry {
                        due: now,
                        attempt: 0,
                    },
                );
            }
        }
        Ok(())
    }

    fn refresh_pending(&mut self, world: &mut World, source: &RuntimeAssetSource) {
        let now = Instant::now();
        prune_project_imports(world, now);
        if self.catalogue_retry.is_some() {
            return;
        }
        let due = self
            .pending
            .extract_if(.., |_, retry| retry.due <= now)
            .collect::<Vec<_>>();
        for (id, retry) in due {
            if let Err(error) = refresh_project_import(world, source, id)
                && retryable(&error)
                && let Some(next) = retry.next()
            {
                self.pending.insert(id, next);
            }
        }
    }
}

fn retryable(error: &AssetLoadError) -> bool {
    std::iter::successors(Some(error as &dyn Error), |&error| error.source()).any(|error| {
        matches!(
            error.downcast_ref::<AssetLoadError>(),
            Some(
                AssetLoadError::Read { .. }
                    | AssetLoadError::ReadProduct { .. }
                    | AssetLoadError::ImportProduct { .. }
            )
        ) || error.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            )
        })
    }) || is_transient_reload_error(error)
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

fn poll_import_changes(world: &mut World) -> Result {
    let Some(source) = world.get_resource::<RuntimeAssetSource>().cloned() else {
        return Ok(());
    };
    world.resource_scope(|world, mut watch: nara_ecs::Mut<ProjectImportWatch>| {
        watch.poll_changes(world, &source)
    })
}

fn refresh_imports(world: &mut World) {
    let Some(source) = world.get_resource::<RuntimeAssetSource>().cloned() else {
        return;
    };
    world.resource_scope(|world, mut watch: nara_ecs::Mut<ProjectImportWatch>| {
        watch.refresh_pending(world, &source);
    });
}

#[cfg(test)]
mod tests {
    use crate::AssetProductRef;

    use super::*;

    #[test]
    fn nested_dependency_reads_get_backoff_but_decode_errors_do_not() {
        #[derive(Debug, thiserror::Error)]
        #[error("{0}")]
        struct LoaderError(#[source] AssetLoadError);

        let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let reference = AssetProductRef::primary(id);
        let wrap = |source: AssetLoadError| AssetLoadError::Decode {
            reference,
            source: Box::new(AssetLoadError::Decode {
                reference,
                source: Box::new(source),
            }),
        };
        assert!(retryable(&wrap(AssetLoadError::Read {
            id,
            source: io::ErrorKind::NotFound.into()
        })));
        assert!(retryable(&wrap(AssetLoadError::ReadProduct {
            reference,
            source: io::ErrorKind::UnexpectedEof.into()
        })));
        assert!(retryable(&AssetLoadError::Decode {
            reference,
            source: Box::new(io::Error::from(io::ErrorKind::NotFound)),
        }));
        assert!(retryable(&AssetLoadError::Decode {
            reference,
            source: Box::new(LoaderError(AssetLoadError::Read {
                id,
                source: io::ErrorKind::WouldBlock.into()
            })),
        }));
        assert!(!retryable(&wrap(AssetLoadError::DependencyDecodeCycle {
            reference
        })));
    }
}
