use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    io,
    time::Instant,
};

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
use nara_app::tasks::{Task, io_pool};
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
    sync::{ReloadSyncCoordinator, ReloadSyncReason},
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
        app.init_resource::<ReloadSyncCoordinator>()?;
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
    // Assigned once, even if a poll sees the notification before its debounce expires.
    pending_generation: Option<u64>,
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
    generation: u64,
    retry: Retry,
    outgoing: Option<u64>,
    consumers: BTreeSet<u64>,
}

struct CatalogueRefresh {
    generation: u64,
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

impl ProjectImportWatchPlugin {
    /// Includes debounced notifications, queued scans, retries and unpublished worker results.
    pub fn is_idle(world: &World) -> bool {
        let Some(watch) = world.get_resource::<ProjectImportWatch>() else {
            return true;
        };
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        if watch.next_catalogue.is_some() || watch.reloads.is_some() {
            return false;
        }
        watch.pending_generation.is_none()
            && watch.pending.is_empty()
            && watch.catalogue.is_none()
            && watch.attach_retry.is_none()
            && !watch
                .watcher
                .as_ref()
                .is_some_and(|watcher| watcher.pending_matches(|_| true))
    }

    pub(crate) fn check_sync(world: &mut World) {
        let watch = world.get_resource::<ProjectImportWatch>();
        let Some(watcher) = watch.and_then(|watch| watch.watcher.as_ref()) else {
            world
                .resource_mut::<ReloadSyncCoordinator>()
                .fail_watch(ReloadSyncReason::MissingWatcher);
            return;
        };
        // A notification can arrive between the last update and a presentation poll.
        // Do not certify an old frame during the next batch's debounce interval.
        if watch.is_some_and(|watch| watch.pending_generation.is_none())
            && watcher.pending_matches(|_| true)
        {
            let mut sync = world.resource_mut::<ReloadSyncCoordinator>();
            let generation = sync.input_generation() + 1;
            sync.note_input_generation(generation);
            world
                .resource_mut::<ProjectImportWatch>()
                .pending_generation = Some(generation);
            return;
        }
        world.resource_scope(|world, mut sync: nara_ecs::Mut<ReloadSyncCoordinator>| {
            let validation = world.get_resource::<ProjectReloadValidation>();
            let consumers = std::cell::LazyCell::new(|| reload_consumers(world));
            sync.retire_consumers(|id, product| {
                validation.is_some_and(|v| {
                    consumers
                        .iter()
                        .any(|consumer| consumer.id == id && v.subscribes(world, consumer, product))
                })
            });
        });
    }

    pub(crate) fn force_sync(world: &mut World, explicit_paths: Vec<String>) -> bool {
        let Some(source) = world.get_resource::<RuntimeAssetSource>() else {
            return false;
        };
        let Some((project, root)) = source.project_import_watch_root() else {
            return false;
        };
        let Some(watcher) = world
            .get_resource::<ProjectImportWatch>()
            .and_then(|watch| watch.watcher.as_ref())
        else {
            return false;
        };
        let paths = explicit_paths
            .into_iter()
            .map(|path| {
                let path = std::path::PathBuf::from(path);
                if path.starts_with(root) || path.is_absolute() {
                    project.join(path)
                } else {
                    project.join(root).join(path)
                }
            })
            .collect();
        let paths_in_project = source.project_changed_paths(&paths);
        let changed = paths_in_project
            .as_ref()
            .map(|paths| source.project_inputs_at(paths));
        source.advance_project_inputs(changed.as_ref());
        // Native notifications already in the debounce window and the explicit scan
        // form one batch. Invalidating inputs above also fences already running workers.
        watcher.record_change(
            Instant::now(),
            super::AssetChange {
                kind: ChangeKind::Catalogue,
                paths,
            },
        );
        let source = source.clone();
        let mut coordinator = world.resource_mut::<ReloadSyncCoordinator>();
        coordinator.watch_inputs(changed);
        let generation = coordinator.input_generation();
        // Keep the initial versions and subscriptions for eviction/unsubscribe diagnostics.
        ProjectImportWatch::collect_sync_targets(world, &source, generation);
        world
            .resource_mut::<ProjectImportWatch>()
            .pending_generation = Some(generation);
        true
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
                    let generation = self.pending_generation.take().unwrap_or_else(|| {
                        let mut coordinator = world.resource_mut::<ReloadSyncCoordinator>();
                        let generation = coordinator.input_generation() + 1;
                        coordinator.note_input_generation(generation);
                        generation
                    });
                    let paths = source.project_changed_paths(&change.paths);
                    let changed = paths.as_ref().map(|paths| source.project_inputs_at(paths));
                    source.advance_project_inputs(changed.as_ref());
                    if change.kind >= ChangeKind::Catalogue {
                        self.queue_catalogue(paths, now, generation);
                    } else {
                        self.queue_sources(world, changed.as_ref(), now, generation);
                    }
                    self.reported_remount_error = false;
                }
                Ok(None) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        source.advance_project_inputs(None);
                        world
                            .resource_mut::<ReloadSyncCoordinator>()
                            .fail_watch(ReloadSyncReason::MissingWatcher);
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
        let result = self.refresh_catalogue(world, source, now);
        if result.is_ok()
            && self.pending_generation.is_none()
            && self.catalogue.is_none()
            && !self
                .watcher
                .as_ref()
                .is_some_and(|watcher| watcher.pending_matches(|_| true))
        {
            world.resource_mut::<ReloadSyncCoordinator>().observed();
        }
        result
    }

    fn queue_catalogue(
        &mut self,
        paths: Option<BTreeSet<AssetSourcePath>>,
        now: Instant,
        generation: u64,
    ) {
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
            generation,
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
        world: &mut World,
        changed: Option<&BTreeSet<ProjectInput>>,
        now: Instant,
        generation: u64,
    ) {
        let sources = resident_project_import_sources(world, changed);
        world.resource_scope(|world, mut sync: nara_ecs::Mut<ReloadSyncCoordinator>| {
            sync.reconcile_targets(generation, |reference| {
                sources.contains(&reference.source_id())
                    && ProjectReload::is_watched(world, reference)
            });
        });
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
                    generation,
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

    fn collect_sync_targets(world: &mut World, source: &RuntimeAssetSource, generation: u64) {
        let Some(inputs) = world
            .resource::<ReloadSyncCoordinator>()
            .requested_inputs(generation)
        else {
            return;
        };
        // Resolve explicit paths in both snapshots. Debounced unrelated edits must not
        // enlarge the request or freeze versions before the new UUID mapping exists.
        let changed = inputs.clone().map(|mut inputs| {
            let paths = inputs
                .iter()
                .filter_map(|input| match input {
                    ProjectInput::Path(path) => Some(path.clone()),
                    ProjectInput::Source(_) => None,
                })
                .collect();
            inputs.extend(source.project_inputs_at(&paths));
            inputs
        });
        let (mut targets, overrides) = ProjectReload::sync_targets(world, source, changed.as_ref());
        if let Some(validation) = world.get_resource::<ProjectReloadValidation>() {
            for consumer in reload_consumers(world) {
                for source in &consumer.sources {
                    if let Some(target) = targets.get_mut(source) {
                        for &product in target.products.keys() {
                            if validation.subscribes(world, &consumer, product) {
                                target.consumers.insert((consumer.id, product));
                            }
                        }
                    }
                }
            }
        }
        world
            .resource_mut::<ReloadSyncCoordinator>()
            .watch_targets(targets, overrides);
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
        let result = match refresh.task.as_mut().and_then(crate::runtime::poll_task) {
            Some(result) => {
                refresh.task = None;
                result
            }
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
        let generation = refresh.generation;
        match result {
            Ok(update) => {
                self.finish_catalogue();
                let changed = update.and_then(|update| {
                    let changed = update.changed.clone();
                    source.publish_project_catalogue(update);
                    changed
                });
                Self::collect_sync_targets(world, source, generation);
                self.queue_sources(world, changed.as_ref(), now, generation);
                Ok(())
            }
            Err(error) => {
                if let Some(next) = refresh.retry.next() {
                    refresh.retry = next;
                    Ok(())
                } else {
                    self.finish_catalogue();
                    Self::collect_sync_targets(world, source, generation);
                    let mut coordinator = world.resource_mut::<ReloadSyncCoordinator>();
                    if coordinator.input_generation() == generation {
                        coordinator.fail_catalogue(&error);
                    }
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
                watcher.pending_matches(|change| {
                    matches(source.project_changed_paths(&change.paths).as_ref())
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

fn watch_mount(
    source: &RuntimeAssetSource,
) -> std::result::Result<Option<AssetWatcher>, super::WatchError> {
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
    if let Some(mut coordinator) = world.get_resource_mut::<ReloadSyncCoordinator>() {
        let generation = coordinator.input_generation() + 1;
        coordinator.note_input_generation(generation);
    }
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
        if let Some(reloads) = watch.reloads.as_mut().and_then(crate::runtime::poll_task) {
            watch.reloads = None;
            reloads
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
            .extract_if(.., |id, queued| {
                queued.retry.due <= now
                    && !consumers.iter().any(|consumer| {
                        consumer.defer
                            && Some(consumer.id) == queued.outgoing
                            && consumer.sources.contains(id)
                    })
            })
            .collect::<Vec<_>>()
    };
    let mut requests = Vec::new();
    for (id, retry) in due {
        if consumer_retired(&retry, &consumers) {
            finish_source(
                world,
                retry.generation,
                id,
                Some("Original consumers retired".into()),
            );
        } else if let Some(request) = ProjectReload::observe(world, &source, id) {
            if request.is_pending(world, &source) {
                world
                    .resource_mut::<ProjectImportWatch>()
                    .pending
                    .insert(id, retry);
            } else {
                requests.push((id, retry, request));
            }
        } else {
            finish_source(
                world,
                retry.generation,
                id,
                Some("No resident product".into()),
            );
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
    for (id, queued, _) in &batch {
        if consumer_retired(queued, &consumers)
            && !world
                .resource::<ProjectImportWatch>()
                .pending
                .contains_key(id)
        {
            finish_source(
                world,
                queued.generation,
                *id,
                Some("Original consumers retired".into()),
            );
        }
    }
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
    } else if let Some(outcome) = result {
        finish_source(
            world,
            queued.generation,
            id,
            outcome.as_ref().err().map(ToString::to_string),
        );
    }
}

fn finish_source(world: &mut World, generation: u64, id: AssetId, error: Option<String>) {
    world.resource_scope(|world, mut sync: nara_ecs::Mut<ReloadSyncCoordinator>| {
        sync.finish_source(world, generation, id, error);
    });
}

#[cfg(test)]
#[path = "../../tests/unit/project_import_watch.rs"]
mod tests;
