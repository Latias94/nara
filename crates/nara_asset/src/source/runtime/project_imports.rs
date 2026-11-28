use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{Arc, Mutex, PoisonError},
};

use crate::{
    AssetImporter, AssetRecord, ImportContext, ImportedBundle, ImporterRegistry,
    source::ProjectAssetSource,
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
        if slots.len() >= MAX_RESIDENT_BUNDLES {
            slots.pop_front();
        }
        slots.push_back((id, Arc::clone(&slot)));
        slot
    }
}

impl ProjectBackend {
    pub(super) fn importer_record(
        &self,
        reference: AssetProductRef,
    ) -> Option<(&AssetRecord, &dyn AssetImporter)> {
        let imports = self.imports.as_ref()?;
        let record = self.database.record_for_stable_id(reference.source())?;
        Some((record, imports.registry.get(record.meta()?.importer())?))
    }

    pub(super) fn read_source(&self, id: AssetId, limit: u64) -> Result<Vec<u8>, AssetLoadError> {
        let file = ProjectAssetSource::new(&self.directory, &self.database)
            .open_asset(id)
            .map_err(|source| AssetLoadError::Read { id, source })?;
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| AssetLoadError::Read { id, source })?;
        if bytes.len() as u64 > limit {
            return Err(AssetLoadError::Read {
                id,
                source: io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    format!("asset exceeds {limit} bytes"),
                ),
            });
        }
        Ok(bytes)
    }

    pub(super) fn imported(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<ImportedBundle>>, AssetLoadError> {
        let Some((record, importer)) = self.importer_record(reference) else {
            return Ok(None);
        };
        let imports = self.imports.as_ref().expect("an importer was configured");
        let meta = record
            .meta()
            .expect("an importer was resolved from metadata");
        let id = reference.source_id();
        let source = ProjectAssetSource::new(&self.directory, &self.database);
        let context = ImportContext::new(meta, &imports.target)
            .with_source(&source)
            .with_source_path(record.path());
        let import = |bytes: &[u8]| {
            imports
                .registry
                .import(bytes, &context)
                .map(Arc::new)
                .map_err(|source| AssetLoadError::ImportProduct { reference, source })
        };
        let limit = importer.source_limit() as u64;
        if !importer.caches_outputs() {
            return import(&self.read_source(id, limit)?).map(Some);
        }
        let slot = imports.slot(id);
        let mut cached = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = self.read_source(id, limit)?;
        let content = blake3::hash(&bytes);
        if let Some(cached) = cached.as_ref().filter(|cached| cached.content == content) {
            return Ok(Some(Arc::clone(&cached.bundle)));
        }
        let bundle = import(&bytes)?;
        *cached = Some(CachedBundle {
            content,
            bundle: Arc::clone(&bundle),
        });
        Ok(Some(bundle))
    }
}
