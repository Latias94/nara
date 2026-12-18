use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex, PoisonError},
};

#[cfg(feature = "cook")]
use std::{
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};

use crate::{
    ImportContext, ImportedBundle, ImporterRegistry, ProjectAssetDatabase,
    importer::project_dependencies::DependencyManifest,
    runtime::catch_asset_load,
    source::{ProjectAssetSource, open_indexed_source},
};

#[cfg(feature = "cook")]
use crate::cook::{ImportCache, ImportCacheError, ImportCacheOptions};

#[cfg(feature = "cook")]
#[path = "project_imports/idle_gc.rs"]
mod idle_gc;

#[cfg(feature = "cook")]
use idle_gc::IdleCacheGc;

#[cfg(test)]
#[path = "../../../tests/unit/project_imports.rs"]
mod tests;

use super::{
    AssetId, AssetLoadError, AssetProductRef, ProjectBackend, ProjectImport, ProjectImportInputs,
};

pub(super) struct ProjectImports {
    registry: ImporterRegistry,
    target: String,
    #[cfg(feature = "hot-reload")]
    mount: crate::revision::RevisionIdentity,
    bundles: Mutex<VecDeque<(AssetId, BundleSlot)>>,
    #[cfg(feature = "cook")]
    disk: Option<ProjectImportCache>,
}

type BundleSlot = Arc<ImportSlot>;

#[derive(Default)]
struct ImportSlot {
    state: Mutex<ImportState>,
    changed: Condvar,
}

#[derive(Default)]
enum ImportState {
    #[default]
    Empty,
    Loading,
    Ready(Arc<ProjectImport>),
    Failed,
}

struct ImportLeader<'a> {
    slot: &'a ImportSlot,
    outcome: ImportState,
}

impl ImportSlot {
    fn begin(&self) -> (ImportLeader<'_>, Option<Arc<ProjectImport>>) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self
            .changed
            .wait_while(state, |state| matches!(state, ImportState::Loading))
            .unwrap_or_else(PoisonError::into_inner);
        let previous = std::mem::replace(&mut *state, ImportState::Loading);
        let cached = match previous {
            ImportState::Ready(import) => Some(import),
            _ => None,
        };
        let leader = ImportLeader {
            slot: self,
            outcome: ImportState::Failed,
        };
        (leader, cached)
    }
}

impl Drop for ImportLeader<'_> {
    fn drop(&mut self) {
        // Errors and unwinding leave the slot retryable. No importer runs under this mutex.
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *state = std::mem::take(&mut self.outcome);
        drop(state);
        self.slot.changed.notify_all();
    }
}

#[cfg(feature = "cook")]
struct ProjectImportCache {
    max_cache_bytes: u64,
    cache: OnceLock<Option<ImportCache>>,
    gc: IdleCacheGc,
}

#[cfg(feature = "cook")]
impl ProjectImportCache {
    fn open(&self, root: &Path) -> Option<&ImportCache> {
        self.cache
            .get_or_init(|| {
                ImportCache::new(root).ok().map(|cache| {
                    cache
                        .with_max_cache_bytes(self.max_cache_bytes)
                        .best_effort()
                })
            })
            .as_ref()
    }
}

impl ProjectImports {
    pub(super) fn new(registry: ImporterRegistry, target: String) -> Self {
        Self {
            registry,
            target,
            #[cfg(feature = "hot-reload")]
            mount: crate::revision::RevisionIdentity::capture(
                crate::revision::allocate_revision_id(),
                None,
            ),
            bundles: Mutex::default(),
            #[cfg(feature = "cook")]
            disk: None,
        }
    }

    #[cfg(feature = "cook")]
    pub(super) fn with_disk_cache(mut self, max_cache_bytes: u64) -> Self {
        self.disk = Some(ProjectImportCache {
            max_cache_bytes,
            cache: OnceLock::new(),
            gc: IdleCacheGc::default(),
        });
        self
    }

    fn import(
        &self,
        reference: AssetProductRef,
        bytes: &[u8],
        context: &ImportContext<'_>,
        #[cfg(feature = "cook")] cache_root: Option<&Path>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>), AssetLoadError> {
        #[cfg(feature = "cook")]
        if let Some((root, disk)) = cache_root.zip(self.disk.as_ref())
            && let Some(cache) = disk.open(root)
        {
            const DEV_CACHE_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
            let deadline = Instant::now() + DEV_CACHE_LOCK_TIMEOUT;
            let mut options = ImportCacheOptions {
                max_bytes: usize::MAX,
                max_entries: usize::MAX,
                stop: &mut || Instant::now() >= deadline,
            };
            match cache.get_or_import_bundle_observed_with_options(
                &self.registry,
                bytes,
                context,
                || disk.gc.request(cache),
                &mut options,
            ) {
                Ok((bundle, dependencies, hit)) => {
                    // A new mount can have a lower budget even when every product is cached.
                    if hit {
                        disk.gc.request(cache);
                    }
                    return Ok((bundle, dependencies));
                }
                Err(ImportCacheError::Produce(source)) => {
                    return Err(AssetLoadError::ImportProduct { reference, source });
                }
                Err(ImportCacheError::Io(source))
                    if source.kind() == std::io::ErrorKind::Interrupted =>
                {
                    // A preview can still import directly while another process holds the cache.
                }
                Err(ImportCacheError::Io(source)) => {
                    return Err(AssetLoadError::ReadProduct { reference, source });
                }
            }
        }
        self.registry
            .import_with_dependencies(bytes, context)
            .map_err(|source| AssetLoadError::ImportProduct { reference, source })
    }

    pub(super) fn handles(&self, record: &crate::AssetRecord) -> bool {
        record
            .meta()
            .is_some_and(|meta| self.registry.get(meta.importer()).is_some())
    }

    fn slot(&self, id: AssetId) -> BundleSlot {
        const MAX_RESIDENT_BUNDLES: usize = 16;
        let mut slots = self.bundles.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = match slots.iter().position(|(asset, _)| *asset == id) {
            Some(position) => {
                slots
                    .remove(position)
                    .expect("position came from the cache")
                    .1
            }
            None => Arc::default(),
        };
        while slots.len() >= MAX_RESIDENT_BUNDLES {
            let Some(idle) = slots
                .iter()
                .position(|(_, slot)| Arc::strong_count(slot) == 1)
            else {
                break;
            };
            slots.remove(idle);
        }
        slots.push_back((id, Arc::clone(&slot)));
        slot
    }
}

impl ProjectBackend {
    #[cfg(feature = "hot-reload")]
    pub(super) fn update_known_sources(
        &self,
        mut database: ProjectAssetDatabase,
        conflicts: &std::collections::BTreeSet<crate::AssetSourcePath>,
        paths: &std::collections::BTreeSet<crate::AssetSourcePath>,
    ) -> Option<ProjectAssetDatabase> {
        use std::{fs, io};

        use nara_core::vfs::join_native_path;

        for path in paths {
            if conflicts.contains(path)
                || conflicts.range(path.clone()..).next().is_some_and(|entry| {
                    entry
                        .as_str()
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
            {
                return None;
            }
            if let Some(record) = database.record_for_path(path) {
                // An editor can replace either file of a known pair by rename. Read only the
                // notified pair when the existing path and stable ID still identify the asset.
                let (_, meta) = open_indexed_source(&self.directory, record).ok()?;
                if record.meta() != Some(&meta) {
                    let record = record.clone();
                    database.remove_exact(&record);
                    database
                        .insert(crate::AssetRecord::from_meta(path.clone(), meta))
                        .ok()?;
                }
            } else {
                if database.record_for_path_ignoring_case(path).is_some()
                    || database
                        .records_with_prefix(&format!("{path}/"))
                        .next()
                        .is_some()
                {
                    return None;
                }
                // Temporary files without sidecars have no catalogue entry. A new directory
                // or registered pair requires the normal inventory and collision checks.
                let root = self.directory.root();
                match fs::symlink_metadata(join_native_path(root, path.as_str())) {
                    Ok(meta) if meta.is_file() && !crate::scan::is_link(&meta) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    _ => return None,
                }
                if !matches!(fs::symlink_metadata(join_native_path(root, path.meta_path())), Err(error) if error.kind() == io::ErrorKind::NotFound)
                {
                    return None;
                }
            }
        }
        Some(database)
    }

    pub(super) fn imported(
        &self,
        reference: AssetProductRef,
        database: &ProjectAssetDatabase,
    ) -> Result<Option<Arc<ProjectImport>>, AssetLoadError> {
        let Some(imports) = &self.imports else {
            return Ok(None);
        };
        let Some(record) = database
            .record_for_stable_id(reference.source_id())
            .filter(|record| imports.handles(record))
        else {
            return Ok(None);
        };
        let id = reference.source_id();
        let source = ProjectAssetSource::new(&self.directory, database);
        catch_asset_load(reference, || {
            let slot = imports.slot(id);
            let (mut leader, cached) = slot.begin();
            let (mut file, meta) = open_indexed_source(&self.directory, record)
                .map_err(|source| AssetLoadError::Read { id, source })?;
            let importer = imports
                .registry
                .resolve(&meta)
                .map_err(|source| AssetLoadError::ImportProduct { reference, source })?;
            let cache_outputs = importer.caches_outputs();
            let bytes = nara_core::vfs::read_bounded(&mut file, importer.source_limit())
                .map_err(|source| AssetLoadError::Read { id, source })?;
            let content = blake3::hash(&bytes);
            let sidecar = blake3::hash(meta.as_ron().as_bytes());
            let context = ImportContext::new(&meta, &imports.target)
                .with_source(&source)
                .with_project_source(&source, self.scope.clone());
            let source_path = importer.uses_source_path().then(|| record.path().clone());
            if cache_outputs
                && let Some(cached) = cached.as_ref().filter(|cached| {
                    let inputs = &cached.inputs;
                    inputs.content == content
                        && inputs.sidecar == sidecar
                        && inputs.source_path == source_path
                        && inputs
                            .dependencies
                            .as_ref()
                            .is_some_and(|dependencies| context.dependencies_match(dependencies))
                })
            {
                leader.outcome = ImportState::Ready(Arc::clone(cached));
                return Ok(Some(Arc::clone(cached)));
            }
            drop(cached);
            let (bundle, dependencies) = imports.import(
                reference,
                &bytes,
                &context,
                #[cfg(feature = "cook")]
                cache_outputs.then_some(self.directory.root()),
            )?;
            let mut dependency_edges = BTreeMap::new();
            for product in bundle.products() {
                let edges = importer
                    .product_dependency_edges(product)
                    .map_err(|source| AssetLoadError::ImportProduct { reference, source })?;
                if !edges.is_empty() {
                    dependency_edges.insert(product.reference, edges);
                }
            }
            let import = Arc::new(ProjectImport {
                bundle,
                dependency_edges,
                inputs: Arc::new(ProjectImportInputs {
                    #[cfg(feature = "hot-reload")]
                    mount: imports.mount,
                    content,
                    sidecar,
                    source_path,
                    dependencies,
                }),
            });
            leader.outcome = if cache_outputs && import.inputs.dependencies.is_some() {
                ImportState::Ready(Arc::clone(&import))
            } else {
                ImportState::Empty
            };
            Ok(Some(import))
        })
    }
}
