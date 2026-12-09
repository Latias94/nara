use std::{collections::BTreeMap, error::Error, io, time::Instant};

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
    ASSET_PLUGIN_ID, AssetLoadError, AssetLoadSet, AssetServer, RuntimeAssetSource,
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
    reloads: Option<Task<ReloadBatch>>,
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
type CatalogueRead = Result<Option<crate::ProjectAssetDatabase>, crate::AssetScanError>;
type ReloadBatch = Vec<(AssetId, Retry, PreparedProjectReload)>;

struct CatalogueRefresh {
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
        let mut changed = false;
        if let Some(watcher) = &self.watcher
            && watcher.change_is_ready()
        {
            match watcher.take_change() {
                Ok(Some(kind)) => {
                    self.invalidate(world);
                    if kind >= ChangeKind::Catalogue {
                        self.catalogue = Some(CatalogueRefresh {
                            retry: Retry {
                                due: now,
                                attempt: 0,
                            },
                            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
                            task: None,
                        });
                    }
                    changed = true;
                    self.reported_remount_error = false;
                }
                Ok(None) => {}
                Err(error) => {
                    if !std::mem::replace(&mut self.reported_remount_error, true) {
                        self.invalidate(world);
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
        if self.refresh_catalogue(source, now)? {
            // Override decoders may have consulted the old catalogue during the scan.
            self.invalidate(world);
            changed = true;
        }
        if changed && self.catalogue.is_none() {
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

    fn invalidate(&mut self, _world: &mut World) {
        self.pending.clear();
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        {
            self.reloads = None;
            crate::runtime::invalidate_pending_project_imports(_world);
        }
    }

    fn refresh_catalogue(&mut self, source: &RuntimeAssetSource, now: Instant) -> Result<bool> {
        let Some(refresh) = self
            .catalogue
            .as_mut()
            .filter(|refresh| refresh.retry.due <= now)
        else {
            return Ok(false);
        };
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        let result = match refresh.task.take_if(|task| task.is_finished()) {
            Some(task) => block_on(task),
            None => {
                refresh.task.get_or_insert_with(|| {
                    let source = source.clone();
                    io_pool().spawn(async move { source.read_project_catalogue() })
                });
                return Ok(false);
            }
        };
        #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
        let result = source.read_project_catalogue();
        match result {
            Ok(database) => {
                if let Some(database) = database {
                    source.publish_project_catalogue(database);
                }
                self.catalogue = None;
                Ok(true)
            }
            Err(error) => {
                if let Some(next) = refresh.retry.next() {
                    refresh.retry = next;
                    Ok(false)
                } else {
                    self.catalogue = None;
                    Err(BevyError::warning(error))
                }
            }
        }
    }

    fn reloads_waiting_for_catalogue(&self) -> bool {
        self.catalogue.is_some() || self.reported_remount_error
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
    if world
        .resource::<ProjectImportWatch>()
        .reloads_waiting_for_catalogue()
    {
        return;
    }
    let generation = world.resource::<AssetServer>().runtime_source_generation();
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    {
        let mut watch = world.resource_mut::<ProjectImportWatch>();
        if let Some(task) = watch.reloads.take_if(|task| task.is_finished()) {
            publish_reloads(world, generation, block_on(task));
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

    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    #[test]
    fn catalogue_scans_and_watch_remount_errors_allow_runtime_loads_to_progress() {
        use std::{
            fs,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };

        use crate::{
            AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, Assets, ImporterRegistry,
            NpakEntryKind,
        };

        struct Bytes(Arc<AtomicUsize>);

        impl AssetLoader for Bytes {
            type Asset = Vec<u8>;
            type Error = std::convert::Infallible;

            fn cooked_kind(&self) -> Option<NpakEntryKind> {
                None
            }

            fn load(
                &self,
                bytes: &[u8],
                _: &mut AssetLoadContext<'_>,
            ) -> Result<Vec<u8>, Self::Error> {
                if bytes == b"in flight" {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
                Ok(bytes.to_vec())
            }
        }

        let [project, in_flight, queued] = [
            "0193a100-1111-7000-8000-000000000001",
            "0193a100-1111-7000-8000-000000000002",
            "0193a100-1111-7000-8000-000000000003",
        ]
        .map(|id| id.parse::<AssetId>().unwrap());
        let directory = tempfile::tempdir().unwrap();
        let assets = directory.path().join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(assets.join("raw.bin"), b"project").unwrap();
        fs::write(
            assets.join("raw.bin.meta"),
            format!(r#"(id: "{project}", importer: "nara.raw", settings: ())"#),
        )
        .unwrap();
        let source = RuntimeAssetSource::from_project_dir_with_importers(
            directory.path(),
            "assets",
            ImporterRegistry::new(),
            "test",
        )
        .unwrap()
        .with_product_overrides(
            [
                (in_flight, b"in flight".to_vec()),
                (queued, b"queued".to_vec()),
            ]
            .map(|(id, bytes)| (AssetProductRef::primary(id), NpakEntryKind::Raw, bytes)),
            None,
        );
        let reads = Arc::new(AtomicUsize::new(0));
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.set_asset_source(source).unwrap();
        app.register_asset_loader(Bytes(Arc::clone(&reads)))
            .unwrap();
        app.add_plugin(ProjectImportWatchPlugin).unwrap();
        let request = |app: &mut App, id| {
            app.world_mut()
                .unwrap()
                .resource_mut::<AssetServer>()
                .load_id::<Vec<u8>>(id)
                .unwrap()
        };
        let in_flight = request(&mut app, in_flight);
        app.update_with_delta(Duration::ZERO).unwrap();
        app.world_mut().unwrap().resource_scope(
            |world, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
                watcher.invalidate(world);
                watcher.catalogue = Some(CatalogueRefresh {
                    retry: Retry {
                        due: Instant::now() + Duration::from_secs(30),
                        attempt: 0,
                    },
                    task: None,
                });
            },
        );
        let queued = request(&mut app, queued);
        let project = request(&mut app, project);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            let assets = app.world().resource::<Assets<Vec<u8>>>();
            assert!(assets.get(project).is_none());
            if let (Some(old), Some(new)) = (assets.get(in_flight), assets.get(queued)) {
                assert_eq!(old, b"in flight");
                assert_eq!(new, b"queued");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "override loads waited on the catalogue scan"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        app.world_mut().unwrap().resource_scope(
            |world, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
                watcher.invalidate(world);
                watcher.catalogue = None;
                watcher.reported_remount_error = true;
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            if let Some(bytes) = app.world().resource::<Assets<Vec<u8>>>().get(project) {
                assert_eq!(bytes, b"project");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the watch remount error blocked an available load"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
