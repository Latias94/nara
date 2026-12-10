use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    io,
    time::Instant,
};

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use nara_app::tasks::{Task, block_on, io_pool};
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
    ASSET_PLUGIN_ID, AssetLoadError, AssetLoadSet, AssetServer, AssetSourcePath,
    RuntimeAssetSource,
    runtime::{
        PreparedProjectReload, ProjectReload, PublishedProjectImports, prune_project_imports,
        resident_project_import_sources,
    },
};

use super::{AssetWatcher, ChangeKind, RELOAD_RETRY_DELAYS, is_transient_reload_error};

/// Refreshes resident products that read from the monitored project source.
///
/// Install after `AssetPlugin`. The development mount refreshes its read-only catalogue when
/// paths or sidecars change, then revalidates resident imports against the current registrations.
/// With `tasks`, catalogue reads and asset preparation run on the I/O pool and publish on a
/// later update.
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
    catalogue: Option<CatalogueRefresh>,
    reported_remount_error: bool,
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    reloads: Option<ActiveReloads>,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
type CatalogueRead = Result<Option<crate::source::ProjectCatalogueUpdate>, crate::AssetScanError>;
type ReloadBatch = Vec<(AssetId, Retry, PreparedProjectReload)>;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
struct ActiveReloads {
    sources: Vec<AssetId>,
    task: Task<ReloadBatch>,
}

struct CatalogueRefresh {
    paths: Option<BTreeSet<AssetSourcePath>>,
    retry: Retry,
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    task: Option<Task<CatalogueRead>>,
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
        if let Some(watcher) = &self.watcher
            && watcher.change_is_ready()
        {
            match watcher.take_change() {
                Ok(Some(change)) => {
                    self.invalidate(world);
                    let paths = source.project_changed_paths(&change.paths);
                    if change.kind >= ChangeKind::Catalogue {
                        let paths = match self.catalogue.take() {
                            Some(refresh) => paths.zip(refresh.paths).map(|(mut new, old)| {
                                new.extend(old);
                                new
                            }),
                            None => paths,
                        };
                        self.catalogue = Some(CatalogueRefresh {
                            paths,
                            retry: Retry {
                                due: now,
                                attempt: 0,
                            },
                            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
                            task: None,
                        });
                    } else {
                        let changed = paths.as_ref().map(|paths| source.project_sources_at(paths));
                        self.queue_sources(world, changed.as_ref(), now);
                    }
                    self.reported_remount_error = false;
                }
                Ok(None) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        self.invalidate(world);
                        self.pending.clear();
                        self.catalogue = None;
                        return Err(BevyError::warning(error));
                    }
                    return Ok(());
                }
            }
        }
        if self.reported_remount_error {
            return Ok(());
        }
        self.refresh_catalogue(world, source, now)
    }

    fn invalidate(&mut self, _world: &mut World) {
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        {
            if let Some(reloads) = self.reloads.take() {
                let now = Instant::now();
                self.pending.extend(reloads.sources.into_iter().map(|id| {
                    (
                        id,
                        Retry {
                            due: now,
                            attempt: 0,
                        },
                    )
                }));
            }
            crate::runtime::invalidate_pending_project_imports(_world);
        }
    }

    fn queue_sources(&mut self, world: &World, changed: Option<&BTreeSet<AssetId>>, now: Instant) {
        self.pending.extend(
            resident_project_import_sources(world, changed)
                .into_iter()
                .map(|id| {
                    (
                        id,
                        Retry {
                            due: now,
                            attempt: 0,
                        },
                    )
                }),
        );
    }

    fn refresh_catalogue(
        &mut self,
        world: &mut World,
        source: &RuntimeAssetSource,
        now: Instant,
    ) -> Result {
        let Some(refresh) = self
            .catalogue
            .as_mut()
            .filter(|refresh| refresh.retry.due <= now)
        else {
            return Ok(());
        };
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        let result = match refresh.task.take_if(|task| task.is_finished()) {
            Some(task) => block_on(task),
            None => {
                refresh.task.get_or_insert_with(|| {
                    let source = source.clone();
                    let paths = refresh.paths.clone();
                    io_pool().spawn(async move { source.read_project_catalogue(paths.as_ref()) })
                });
                return Ok(());
            }
        };
        #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
        let result = source.read_project_catalogue(refresh.paths.as_ref());
        match result {
            Ok(update) => {
                self.catalogue = None;
                if let Some(update) = update {
                    source.publish_project_catalogue(update.database);
                    // Override decoders may have consulted the old catalogue during the scan.
                    self.invalidate(world);
                    self.queue_sources(world, update.changed.as_ref(), now);
                }
                Ok(())
            }
            Err(error) => {
                if let Some(next) = refresh.retry.next() {
                    refresh.retry = next;
                    Ok(())
                } else {
                    let changed = refresh
                        .paths
                        .as_ref()
                        .map(|paths| source.project_sources_at(paths));
                    self.catalogue = None;
                    if let Some(changed) = &changed {
                        self.queue_sources(world, Some(changed), now);
                    }
                    Err(BevyError::warning(error))
                }
            }
        }
    }

    fn reloads_blocked(&self) -> bool {
        self.catalogue.is_some()
            || self.reported_remount_error
            || self.watcher.as_ref().is_some_and(|watcher| {
                // A worker can finish while a replacement is still being debounced.
                watcher.changes.lock().unwrap().batch.is_some()
            })
    }
}

fn retryable(error: &AssetLoadError) -> bool {
    std::iter::successors(Some(error as &dyn Error), |&error| error.source()).any(|error| {
        matches!(
            error.downcast_ref::<AssetLoadError>(),
            Some(AssetLoadError::Read { .. } | AssetLoadError::ReadProduct { .. })
        ) || error.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof | io::ErrorKind::WouldBlock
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

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
pub(crate) fn project_import_catalogue_pending(world: &World) -> bool {
    // A watch remount failure suspends automatic reloads. Ordinary loads can still use the
    // mounted source until the watcher establishes a new catalogue scan.
    world
        .get_resource::<ProjectImportWatch>()
        .is_some_and(|watch| watch.catalogue.is_some())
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
    let now = Instant::now();
    prune_project_imports(world, now);
    if world.resource::<ProjectImportWatch>().reloads_blocked() {
        return;
    }
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    {
        let mut watch = world.resource_mut::<ProjectImportWatch>();
        if let Some(reloads) = watch.reloads.take_if(|reloads| reloads.task.is_finished()) {
            publish_reloads(world, generation, block_on(reloads.task));
        } else if watch.reloads.is_some() {
            return;
        }
        if generation != world.resource::<AssetServer>().runtime_source_generation() {
            return;
        }
    }
    let due: Vec<_> = world
        .resource_mut::<ProjectImportWatch>()
        .pending
        .extract_if(.., |_, retry| retry.due <= now)
        .collect();
    let requests: Vec<_> = due
        .into_iter()
        .filter_map(|(id, retry)| Some((id, retry, ProjectReload::observe(world, &source, id)?)))
        .collect();
    if requests.is_empty() {
        return;
    }
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    let sources = requests.iter().map(|(id, _, _)| *id).collect();
    let prepare = move || {
        requests
            .into_iter()
            .map(|(id, retry, request)| (id, retry, request.prepare(&source)))
            .collect::<ReloadBatch>()
    };
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    {
        // One ordered batch keeps source order and bounds in-flight work. Its results are taken
        // before dispatch on a later tick so even a fast worker cannot publish in this tick.
        world.resource_mut::<ProjectImportWatch>().reloads = Some(ActiveReloads {
            sources,
            task: io_pool().spawn(async move { prepare() }),
        });
    }
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    publish_reloads(world, generation, prepare());
}

fn publish_reloads(world: &mut World, generation: u64, batch: ReloadBatch) {
    for (id, retry, prepared) in batch {
        if generation != world.resource::<AssetServer>().runtime_source_generation() {
            return;
        }
        let retry = match prepared.publish(world) {
            None => Some(retry),
            Some(Err(error)) if retryable(&error) => retry.next(),
            Some(_) => None,
        };
        if let Some(retry) = retry
            && generation == world.resource::<AssetServer>().runtime_source_generation()
        {
            world
                .resource_mut::<ProjectImportWatch>()
                .pending
                .insert(id, retry);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/project_import_watch.rs"]
mod tests;
