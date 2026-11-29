use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
};

use crate::{
    ImportContext, ImportedBundle, ImporterRegistry,
    importer::project_dependencies::DependencyManifest,
    runtime::catch_asset_load,
    source::{ProjectAssetSource, open_indexed_source, read_bounded},
};

use super::{AssetId, AssetLoadError, AssetProductRef, ProjectBackend};

pub(super) struct ProjectImports {
    registry: ImporterRegistry,
    target: String,
    bundles: Mutex<VecDeque<(AssetId, BundleSlot)>>,
}

type BundleSlot = Arc<Mutex<Option<CachedBundle>>>;

struct CachedBundle {
    content: blake3::Hash,
    sidecar: blake3::Hash,
    dependencies: DependencyManifest,
    bundle: Arc<ImportedBundle>,
}

impl ProjectImports {
    pub(super) fn new(registry: ImporterRegistry, target: String) -> Self {
        Self {
            registry,
            target,
            bundles: Mutex::default(),
        }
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
    pub(super) fn read_source(&self, id: AssetId, limit: u64) -> Result<Vec<u8>, AssetLoadError> {
        ProjectAssetSource::new(&self.directory, &self.database)
            .open_asset(id)
            .and_then(|file| read_bounded(file, limit))
            .map_err(|source| AssetLoadError::Read { id, source })
    }

    pub(super) fn imported(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<ImportedBundle>>, AssetLoadError> {
        let Some(imports) = &self.imports else {
            return Ok(None);
        };
        let Some(record) = self.database.record_for_stable_id(reference.source()) else {
            return Ok(None);
        };
        if !record
            .meta()
            .is_some_and(|meta| imports.registry.get(meta.importer()).is_some())
        {
            return Ok(None);
        }
        let id = reference.source_id();
        let source = ProjectAssetSource::new(&self.directory, &self.database);
        catch_asset_load(reference, || {
            let slot = imports.slot(id);
            let mut cached = slot.lock().unwrap_or_else(PoisonError::into_inner);
            let (file, meta) = open_indexed_source(&self.directory, record)
                .map_err(|source| AssetLoadError::Read { id, source })?;
            let importer = imports
                .registry
                .resolve(&meta)
                .map_err(|source| AssetLoadError::ImportProduct { reference, source })?;
            let bytes = read_bounded(file, importer.source_limit() as u64)
                .map_err(|source| AssetLoadError::Read { id, source })?;
            let content = blake3::hash(&bytes);
            let sidecar = blake3::hash(meta.as_ron().as_bytes());
            let context = ImportContext::new(&meta, &imports.target)
                .with_project_source(&source, self.scope.clone());
            if let Some(cached) = cached.as_ref().filter(|cached| {
                cached.content == content
                    && cached.sidecar == sidecar
                    && context.dependencies_match(&cached.dependencies)
            }) {
                return Ok(Some(Arc::clone(&cached.bundle)));
            }
            *cached = None;
            let (bundle, dependencies) = imports
                .registry
                .import_with_dependencies(&bytes, &context)
                .map_err(|source| AssetLoadError::ImportProduct { reference, source })?;
            let bundle = Arc::new(bundle);
            if let Some(dependencies) = dependencies {
                *cached = Some(CachedBundle {
                    content,
                    sidecar,
                    dependencies,
                    bundle: Arc::clone(&bundle),
                });
            }
            Ok(Some(bundle))
        })
    }
}
