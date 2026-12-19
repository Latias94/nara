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
    PluginShutdownContext, RollbackCompatibility,
};
use nara_core::AssetId;
use nara_ecs::{
    Resource, World,
    bevy_ecs::error::{BevyError, Result},
    schedule::IntoScheduleConfigs,
};

use crate::{
    ASSET_PLUGIN_ID, AssetLoadError, AssetLoadSet, AssetServer, AssetSourcePath,
    ProjectReloadConsumer, ProjectReloadValidation, RuntimeAssetSource,
    runtime::{
        PreparedProjectReload, ProjectReload, PublishedProjectImports, prune_project_imports,
        resident_project_import_sources,
    },
    source::ProjectInput,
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
                .with_rollback_compatibility(RollbackCompatibility::Incompatible {
                    reason: "Project reimports depend on live files and worker completion",
                })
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
    pending: BTreeMap<AssetId, QueuedReload>,
    attach_retry: Option<Retry>,
    catalogue: Option<CatalogueRefresh>,
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    next_catalogue: Option<CatalogueRefresh>,
    reported_remount_error: bool,
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    reloads: Option<Task<ReloadBatch>>,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
type CatalogueRead = Result<Option<crate::source::ProjectCatalogueUpdate>, crate::AssetScanError>;
type ReloadBatch = Vec<(AssetId, QueuedReload, PreparedProjectReload)>;

struct QueuedReload {
    retry: Retry,
    outgoing: Option<u64>,
    consumers: BTreeSet<u64>,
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
                    let paths = source.project_changed_paths(&change.paths);
                    let changed = paths.as_ref().map(|paths| source.project_inputs_at(paths));
                    source.advance_project_inputs(changed.as_ref());
                    if change.kind >= ChangeKind::Catalogue {
                        self.queue_catalogue(paths, now);
                    } else {
                        self.queue_sources(world, changed.as_ref(), now);
                    }
                    self.reported_remount_error = false;
                }
                Ok(None) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        source.advance_project_inputs(None);
                        self.pending.clear();
                        self.finish_catalogue();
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

    fn queue_catalogue(&mut self, paths: Option<BTreeSet<AssetSourcePath>>, now: Instant) {
        let queue = &mut self.catalogue;
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        let queue = if queue.as_ref().is_some_and(|refresh| refresh.task.is_some()) {
            &mut self.next_catalogue
        } else {
            queue
        };
        let paths = match queue.take() {
            Some(refresh) => paths.zip(refresh.paths).map(|(mut new, old)| {
                new.extend(old);
                new
            }),
            None => paths,
        };
        *queue = Some(CatalogueRefresh {
            paths,
            retry: Retry {
                due: now,
                attempt: 0,
            },
            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
            task: None,
        });
    }

    fn finish_catalogue(&mut self) {
        self.catalogue = None;
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        {
            self.catalogue = self.next_catalogue.take();
        }
    }

    fn queue_sources(
        &mut self,
        world: &World,
        changed: Option<&BTreeSet<ProjectInput>>,
        now: Instant,
    ) {
        let sources = resident_project_import_sources(world, changed);
        if sources.is_empty() {
            return;
        }
        let consumers = reload_consumers(world);
        self.pending.extend(sources.into_iter().map(|id| {
            let outgoing = consumers
                .iter()
                .find(|consumer| consumer.defer && consumer.sources.contains(&id));
            (
                id,
                QueuedReload {
                    retry: Retry {
                        due: now,
                        attempt: 0,
                    },
                    outgoing: outgoing.map(|consumer| consumer.id),
                    consumers: consumers
                        .iter()
                        .filter(|consumer| consumer.sources.contains(&id))
                        .map(|consumer| consumer.id)
                        .collect(),
                },
            )
        }));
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
                self.finish_catalogue();
                if let Some(update) = update {
                    self.queue_sources(world, update.changed.as_ref(), now);
                    source.publish_project_catalogue(update);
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
                        .map(|paths| source.project_inputs_at(paths));
                    self.finish_catalogue();
                    self.queue_sources(world, changed.as_ref(), now);
                    Err(BevyError::warning(error))
                }
            }
        }
    }

    fn inputs_pending(
        &self,
        source: &RuntimeAssetSource,
        observed: impl Fn(&ProjectInput) -> bool,
    ) -> bool {
        let matches = |paths: Option<&BTreeSet<AssetSourcePath>>| {
            paths.is_none_or(|paths| source.project_inputs_at(paths).iter().any(&observed))
        };
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        if self
            .next_catalogue
            .as_ref()
            .is_some_and(|scan| matches(scan.paths.as_ref()))
        {
            return true;
        }
        self.catalogue
            .as_ref()
            .is_some_and(|scan| matches(scan.paths.as_ref()))
            || self.watcher.as_ref().is_some_and(|watcher| {
                watcher
                    .changes
                    .lock()
                    .unwrap()
                    .batch
                    .as_ref()
                    .is_some_and(|batch| {
                        matches(source.project_changed_paths(&batch.change.paths).as_ref())
                    })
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
        .map(|(project, root)| {
            let source = source.clone();
            AssetWatcher::under_with_filter(project, &project.join(root), move |path, folder| {
                source.ignores_project_watch_path(path, folder)
            })
        })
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

pub(crate) fn project_inputs_pending(
    world: &World,
    source: &RuntimeAssetSource,
    observed: impl Fn(&ProjectInput) -> bool,
) -> bool {
    world
        .get_resource::<ProjectImportWatch>()
        .is_some_and(|watch| {
            !watch.reported_remount_error && watch.inputs_pending(source, observed)
        })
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
    if world
        .resource::<ProjectImportWatch>()
        .reported_remount_error
    {
        return;
    }
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    let finished = {
        let mut watch = world.resource_mut::<ProjectImportWatch>();
        if let Some(reloads) = watch.reloads.take_if(|task| task.is_finished()) {
            block_on(reloads)
        } else if watch.reloads.is_some() {
            return;
        } else {
            Vec::new()
        }
    };
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    publish_reloads(world, generation, finished);
    if generation != world.resource::<AssetServer>().runtime_source_generation() {
        return;
    }
    if world.resource::<ProjectImportWatch>().pending.is_empty() {
        return;
    }
    let consumers = reload_consumers(world);
    let due = {
        let mut watch = world.resource_mut::<ProjectImportWatch>();
        watch
            .pending
            .retain(|_, queued| !consumer_retired(queued, &consumers));
        watch
            .pending
            .extract_if(.., |_, queued| {
                queued.retry.due <= now
                    && !consumers
                        .iter()
                        .any(|consumer| consumer.defer && Some(consumer.id) == queued.outgoing)
            })
            .collect::<Vec<_>>()
    };
    let mut requests = Vec::new();
    for (id, retry) in due {
        if let Some(request) = ProjectReload::observe(world, &source, id) {
            if request.is_pending(world, &source) {
                world
                    .resource_mut::<ProjectImportWatch>()
                    .pending
                    .insert(id, retry);
            } else {
                requests.push((id, retry, request));
            }
        }
    }
    if requests.is_empty() {
        return;
    }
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
        world.resource_mut::<ProjectImportWatch>().reloads =
            Some(io_pool().spawn(async move { prepare() }));
    }
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    publish_reloads(world, generation, prepare());
}

fn publish_reloads(world: &mut World, generation: u64, batch: ReloadBatch) {
    if batch.is_empty() {
        return;
    }
    let consumers = reload_consumers(world);
    let pending = &world.resource::<ProjectImportWatch>().pending;
    let mut ready: BTreeMap<_, _> = batch
        .into_iter()
        // A new request supersedes the completed worker's candidate, including failures.
        .filter(|(id, queued, _)| {
            !pending.contains_key(id) && !consumer_retired(queued, &consumers)
        })
        .map(|(id, queued, prepared)| (id, (queued, prepared)))
        .collect();
    let sources: BTreeSet<_> = ready
        .keys()
        .copied()
        .chain(
            pending
                .iter()
                .filter(|(_, queued)| !consumer_retired(queued, &consumers))
                .map(|(&id, _)| id),
        )
        .collect();
    let mut groups: Vec<_> = ready.keys().map(|&id| BTreeSet::from([id])).collect();
    for consumer in &consumers {
        join_groups(
            &mut groups,
            consumer.sources.intersection(&sources).copied().collect(),
        );
    }
    for (&id, (_, candidate)) in &ready {
        join_groups(
            &mut groups,
            std::iter::once(id)
                .chain(
                    candidate
                        .dependency_sources()
                        .filter(|dep| sources.contains(dep)),
                )
                .collect(),
        );
    }
    for group in groups {
        if generation != world.resource::<AssetServer>().runtime_source_generation() {
            return;
        }
        let outgoing = consumers
            .iter()
            .find(|consumer| consumer.defer && !group.is_disjoint(&consumer.sources));
        let wait = outgoing.is_some()
            || group.iter().any(|id| {
                ready
                    .get(id)
                    .is_none_or(|(_, prepared)| prepared.inputs_pending(world))
            });
        let mut retries = Vec::new();
        let prepared = group
            .into_iter()
            .filter_map(|id| {
                let (mut queued, prepared) = ready.remove(&id)?;
                if let Some(consumer) = outgoing {
                    queued.outgoing = Some(consumer.id);
                }
                retries.push((id, queued));
                Some(prepared)
            })
            .reduce(PreparedProjectReload::join);
        let result = prepared
            .filter(|_| !wait)
            .and_then(|prepared| prepared.publish(world));
        for (id, queued) in retries {
            retry_reload(world, generation, id, queued, result.as_ref());
        }
    }
}

fn reload_consumers(world: &World) -> Vec<ProjectReloadConsumer> {
    world
        .get_resource::<ProjectReloadValidation>()
        .map_or_else(Vec::new, |validation| (validation.consumers)(world))
}

fn consumer_retired(queued: &QueuedReload, consumers: &[ProjectReloadConsumer]) -> bool {
    queued.outgoing.is_some()
        && !queued.consumers.is_empty()
        && !consumers
            .iter()
            .any(|consumer| queued.consumers.contains(&consumer.id))
}

fn join_groups(groups: &mut Vec<BTreeSet<AssetId>>, mut joined: BTreeSet<AssetId>) {
    if joined.len() < 2 {
        return;
    }
    // A scene and the linked products in its candidate graph must be checked together.
    let matching: Vec<_> = groups
        .extract_if(.., |group| !group.is_disjoint(&joined))
        .collect();
    for group in matching {
        joined.extend(group);
    }
    groups.push(joined);
}

fn retry_reload(
    world: &mut World,
    generation: u64,
    id: AssetId,
    queued: QueuedReload,
    result: Option<&Result<(), AssetLoadError>>,
) {
    let retry = match result {
        None => Some(queued.retry),
        Some(Err(error)) if retryable(error) => queued.retry.next(),
        Some(_) => None,
    };
    if let Some(retry) = retry
        && generation == world.resource::<AssetServer>().runtime_source_generation()
    {
        world
            .resource_mut::<ProjectImportWatch>()
            .pending
            .entry(id)
            .or_insert(QueuedReload { retry, ..queued });
    }
}

#[cfg(test)]
#[path = "../../tests/unit/project_import_watch.rs"]
mod tests;
