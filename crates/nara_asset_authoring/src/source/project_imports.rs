use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex, PoisonError},
};

#[cfg(feature = "cook")]
use std::{path::Path, time::Duration};

use crate::{
    AssetDependencyEdge, AssetId, AssetProductRef, ImportContext, ImportedBundle, ImporterRegistry,
    ProjectAssetDatabase,
    importer::project_dependencies::DependencyManifest,
    source::{ProjectAssetSource, open_indexed_source},
};

#[cfg(feature = "cook")]
use crate::cook::{ImportCache, ImportCacheError, ImportCacheOptions};

#[cfg(feature = "cook")]
use crate::cook::IdleCacheGc;

#[cfg(test)]
#[path = "../../tests/unit/import_slot.rs"]
mod tests;

use super::mount::ProjectMount;
#[derive(Debug, thiserror::Error)]
pub enum ProjectImportError {
    #[error("could not read asset '{id}': {source}")]
    Read { id: AssetId, source: std::io::Error },
    #[error("could not read asset product '{reference}': {source}")]
    ReadProduct {
        reference: AssetProductRef,
        source: std::io::Error,
    },
    #[error("could not import asset product '{reference}': {source}")]
    ImportProduct {
        reference: AssetProductRef,
        source: crate::ImportError,
    },
}
pub struct ProjectImport {
    pub bundle: crate::ImportedBundle,
    pub inputs: Arc<ProjectImportInputs>,
    pub dependency_edges: BTreeMap<AssetProductRef, Vec<AssetDependencyEdge>>,
}

#[cfg_attr(feature = "hot-reload", derive(PartialEq, Eq))]
pub struct ProjectImportInputs {
    #[cfg(feature = "hot-reload")]
    pub mount: crate::revision::RevisionIdentity,
    identity: Option<crate::importer::ImportIdentity>,
    pub content: blake3::Hash,
    pub sidecar: blake3::Hash,
    pub source_path: Option<crate::AssetSourcePath>,
    pub dependencies: Option<crate::importer::project_dependencies::DependencyManifest>,
}

#[cfg(feature = "hot-reload")]
impl ProjectImportInputs {
    pub fn observed_manifests(&self) -> impl Iterator<Item = &DependencyManifest> {
        self.dependencies.iter().chain(
            self.identity
                .iter()
                .filter_map(|identity| identity.settings_inputs.as_ref()),
        )
    }

    pub fn matches(&self, current: &Self) -> bool {
        current.dependencies.is_some() && (std::ptr::eq(self, current) || self == current)
    }
}

pub struct ProjectImports {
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
    cache: Mutex<Option<ImportCache>>,
    gc: IdleCacheGc,
}

#[cfg(feature = "cook")]
impl ProjectImportCache {
    fn open(&self, root: &Path) -> Option<ImportCache> {
        {
            let slot = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cache) = slot.as_ref() {
                return Some(cache.clone());
            }
        }
        let created = ImportCache::new(root).ok().map(|cache| {
            cache
                .with_max_cache_bytes(self.max_cache_bytes)
                .best_effort()
        })?;
        let mut slot = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        // A racing opener may already have installed its cache. Close the
        // redundant directory handle only after releasing the slot lock.
        let selected = slot.get_or_insert_with(|| created.clone()).clone();
        drop(slot);
        Some(selected)
    }
}

impl ProjectImports {
    pub fn new(registry: ImporterRegistry, target: String) -> Self {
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
    pub fn with_disk_cache(mut self, max_cache_bytes: u64) -> Self {
        self.disk = Some(ProjectImportCache {
            max_cache_bytes,
            cache: Mutex::new(None),
            gc: IdleCacheGc::default(),
        });
        self
    }

    fn import(
        &self,
        reference: AssetProductRef,
        bytes: &[u8],
        context: &ImportContext<'_>,
        #[cfg(feature = "cook")] cache: Option<(&Path, &crate::importer::ImportIdentity)>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>), ProjectImportError> {
        #[cfg(feature = "cook")]
        if let Some(((root, identity), disk)) = cache.zip(self.disk.as_ref())
            && let Some(cache) = disk.open(root)
        {
            const DEV_CACHE_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
            let mut stop = || false;
            let mut options = ImportCacheOptions::new(&mut stop);
            options.lock_timeout = Some(DEV_CACHE_LOCK_TIMEOUT);
            match cache.import_identified(
                &self.registry,
                bytes,
                context,
                identity,
                || disk.gc.request(&cache),
                &mut options,
            ) {
                Ok((bundle, dependencies, hit)) => {
                    // A new mount can have a lower budget even when every product is cached.
                    if hit {
                        disk.gc.request(&cache);
                    }
                    return Ok((bundle, dependencies));
                }
                Err(ImportCacheError::Produce(source)) => {
                    return Err(ProjectImportError::ImportProduct { reference, source });
                }
                Err(ImportCacheError::Io(source)) => {
                    return Err(ProjectImportError::ReadProduct { reference, source });
                }
            }
        }
        let (bundle, dependencies) = self
            .registry
            .import_with_dependencies(bytes, context)
            .map_err(|source| ProjectImportError::ImportProduct { reference, source })?;
        for product in bundle.products() {
            crate::importer::check_product_size(product.kind, product.bytes.len(), None)
                .map_err(|source| ProjectImportError::ReadProduct { reference, source })?;
        }
        Ok((bundle, dependencies))
    }

    pub fn handles(&self, record: &crate::AssetRecord) -> bool {
        record
            .meta()
            .is_some_and(|meta| self.registry.get(meta.importer()).is_some())
    }

    fn slot(&self, id: AssetId) -> BundleSlot {
        const MAX_RESIDENT_BUNDLES: usize = 16;
        // This is a soft cap. Active slots must stay discoverable by concurrent callers.
        let mut retired = Vec::new();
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
            retired.push(slots.remove(idle).expect("idle slot exists"));
        }
        slots.push_back((id, Arc::clone(&slot)));
        drop(slots);
        drop(retired);
        slot
    }
}

impl ProjectMount {
    /// Call after the final import. Returns false while the last cache sweep
    /// is in progress. Dropping the mount also schedules the drain.
    #[cfg(feature = "cook")]
    pub fn poll_cache_shutdown(&self) -> bool {
        let Some(cache) = self
            .imports
            .as_ref()
            .and_then(|imports| imports.disk.as_ref())
        else {
            return true;
        };
        cache.gc.drain();
        cache.gc.poll_close()
    }

    /// The declared primary kind is available without opening the source or starting an import.
    pub fn declared_primary_kind(&self, id: AssetId) -> Option<nara_asset_core::NpakEntryKind> {
        let database = self.database();
        let record = database.record_for_stable_id(id)?;
        nara_asset_core::classification::authoring_importer_primary_kind(record.meta()?.importer())
    }

    pub fn imported(
        &self,
        reference: AssetProductRef,
        database: &ProjectAssetDatabase,
    ) -> Result<Option<Arc<ProjectImport>>, ProjectImportError> {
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
        {
            let slot = imports.slot(id);
            let (mut leader, cached) = slot.begin();
            let (mut file, meta) = open_indexed_source(&self.directory, record)
                .map_err(|source| ProjectImportError::Read { id, source })?;
            let importer = imports
                .registry
                .resolve(&meta)
                .map_err(|source| ProjectImportError::ImportProduct { reference, source })?;
            let cache_outputs = importer.caches_outputs();
            let bytes = nara_core::vfs::read_bounded(&mut file, importer.source_limit())
                .map_err(|source| ProjectImportError::Read { id, source })?;
            let content = crate::hash_bytes(&bytes);
            let sidecar = crate::hash_bytes(meta.as_ron().as_bytes());
            let context = ImportContext::new(&meta, &imports.target)
                .with_source(&source)
                .with_project_source(&source, self.scope.clone());
            let identity = cache_outputs
                .then(|| crate::importer::ImportIdentity::resolve(importer, &context))
                .transpose()
                .map_err(|source| ProjectImportError::ImportProduct { reference, source })?;
            let source_path = importer.uses_source_path().then(|| record.path().clone());
            if cache_outputs
                && let Some(cached) = cached.as_ref().filter(|cached| {
                    let inputs = &cached.inputs;
                    inputs.identity == identity
                        && inputs.content == content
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
                identity.as_ref().map(|key| (self.directory.root(), key)),
            )?;
            let dependencies = dependencies.filter(|_| {
                identity
                    .as_ref()
                    .is_some_and(|key| key.settings_inputs.is_some())
            });
            let mut dependency_edges = BTreeMap::new();
            for product in bundle.products() {
                let edges = importer
                    .product_dependency_edges(product)
                    .map_err(|source| ProjectImportError::ImportProduct { reference, source })?;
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
                    identity,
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
        }
    }
}
