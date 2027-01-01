use crate::delivery::product_validation::{Inspection, spec};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use nara_asset::cook::hash;
use nara_asset::{
    AssetMeta, AssetProductRef, AssetRecord, BAKED_SCENE_IMPORTER, ImportContext, ImportError,
    ImportedBundle, ImportedProduct, PREFAB_IMPORTER, RAW_IMPORTER, SCENE_IMPORTER,
    SHADER_LIB_IMPORTER,
    cook::{ImportCacheError, ImportCacheKey, ImportCacheOptions},
    cooked::NpakEntryKind,
    requires_cooked_importer,
    source::ProjectAssetSource,
};
use nara_core::AssetId;
use nara_scene::{
    authoring::prefab::{PrefabError, PrefabOverrideError},
    cook::CookSceneError,
};

use super::{Cooker, DeliveryError};
use crate::delivery::freshness::CookInputs;

fn run_external_import<T: Send>(
    cancel: &AtomicBool,
    options: &mut ImportCacheOptions<'_>,
    import: impl FnOnce(&mut ImportCacheOptions<'_>) -> Result<T, DeliveryError> + Send,
) -> Result<T, DeliveryError> {
    // Only the calling thread may poll the borrowed stop callback. Check both
    // sides of the exchange, including workers that finish before the first poll.
    let mut cancelled = || {
        if !cancel.load(Ordering::Acquire) && (options.stop)() {
            cancel.store(true, Ordering::Release);
        }
        cancel.load(Ordering::Acquire)
    };
    if cancelled() {
        return Err(DeliveryError::Interrupted);
    }
    let shared_ddc = options.shared_ddc.clone();
    thread::scope(|scope| {
        let (done, completion) = mpsc::channel::<()>();
        let worker = thread::Builder::new().spawn_scoped(scope, || {
            let _done = done;
            let mut stop = || cancel.load(Ordering::Acquire);
            let mut worker_options = ImportCacheOptions {
                stop: &mut stop,
                shared_ddc,
                last_hit_tier: None,
                ..*options
            };
            let result = import(&mut worker_options);
            (result, worker_options.last_hit_tier)
        })?;
        // Signal cancellation before scope teardown joins the worker if the caller's
        // callback unwinds while the worker is waiting on a tool or a cache lock.
        struct CancelOnPanic<'a>(&'a AtomicBool);
        impl Drop for CancelOnPanic<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0.store(true, Ordering::Release);
                }
            }
        }
        let _guard = CancelOnPanic(cancel);
        // Dropping the sender wakes the caller on either completion or panic.
        while matches!(
            completion.recv_timeout(Duration::from_millis(5)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            if cancelled() {
                break;
            }
        }
        let (result, tier) = worker
            .join()
            .map_err(|_| io::Error::other("external importer worker failed"))?;
        options.last_hit_tier = tier;
        if cancelled() {
            Err(DeliveryError::Interrupted)
        } else {
            result
        }
    })
}

impl Cooker {
    /// Stock single-product binary leaves cannot introduce any dependency edges.
    /// Verify the sidecar, confinement and size without running their codecs.
    pub(super) fn inspect_leaf(
        &self,
        source: Source<'_>,
    ) -> Result<Option<(NpakEntryKind, usize)>, DeliveryError> {
        let importer = source.meta.importer();
        let Some(kind) = nara_asset::authoring_importer_primary_kind(importer) else {
            return Ok(None);
        };
        let inspection = spec(kind).inspection;
        if !matches!(inspection, Inspection::CopyLeaf | Inspection::EncodedLeaf) {
            return Ok(None);
        }
        if importer == RAW_IMPORTER && requires_cooked_importer(source.record.path()) {
            return Err(source.error("authoring files require a cooked importer"));
        }
        let adapter = self
            .importers
            .resolve(source.meta)
            .map_err(|error| source.error(error))?;
        // A host can supply a different adapter under the same ID.
        if !super::importers::is_stock(adapter)? {
            return Ok(None);
        }
        if importer == nara_asset::IMAGE_IMPORTER {
            nara_asset::image::ImageImportSettings::from_meta(source.meta)
                .map_err(|error| source.error(error))?;
        } else if importer == nara_asset::HDR_IMAGE_IMPORTER {
            nara_asset::image::HdrImageImportSettings::from_meta(source.meta)
                .map_err(|error| source.error(error))?;
        }
        let len = self.inspect_source_size(source, adapter)?;
        // Only byte-preserving adapters have a known cooked length before import.
        Ok(Some((
            kind,
            if inspection == Inspection::CopyLeaf {
                len
            } else {
                0
            },
        )))
    }

    /// Metadata-only inspections must never spawn external importer subprocesses even when
    /// constructed from a trusted `AuthoringSession`. Verify confinement and source size only.
    pub(super) fn inspect_external_tool(&self, source: Source<'_>) -> Result<bool, DeliveryError> {
        let importer = source.meta.importer();
        if !self.tools.bridges.contains_key(importer) {
            return Ok(false);
        }
        let adapter = self
            .importers
            .resolve(source.meta)
            .map_err(|error| source.error(error))?;
        self.inspect_source_size(source, adapter)?;
        Ok(true)
    }

    fn inspect_source_size(
        &self,
        source: Source<'_>,
        adapter: &dyn nara_asset::AssetImporter,
    ) -> Result<usize, DeliveryError> {
        let file = self.open_source(source)?;
        let limit = source.source_limit(adapter);
        let len = file
            .metadata()
            .map_err(|error| source.io_error(error))?
            .len();
        if len > limit as u64 {
            return Err(source.error(format!("source exceeds {limit} bytes")));
        }
        Ok(len as usize)
    }

    pub(super) fn cook_asset(
        &self,
        asset: Source<'_>,
        constraints: Option<&nara_asset::image::TextureConstraints>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(ImportedBundle, bool), DeliveryError> {
        let importer = asset.meta.importer();
        if let Err(reason) =
            crate::delivery::product_validation::ensure_importer_available(importer)
        {
            return Err(asset.import_error(ImportError::UnknownImporter(format!(
                "{importer}: {reason}"
            ))));
        }
        // Scene documents need the project Schema catalog and prefab graph before wire encoding.
        if importer == SCENE_IMPORTER {
            let (bytes, hit) = self.cook_scene(asset, inputs.as_deref_mut(), options)?;
            return Ok((
                ImportedBundle::primary_only(asset.id, NpakEntryKind::Scene, bytes, Vec::new()),
                hit,
            ));
        }
        if importer == PREFAB_IMPORTER {
            let (bytes, hit) = self.cook_prefab(asset, inputs.as_deref_mut(), options)?;
            return Ok((
                ImportedBundle::primary_only(asset.id, NpakEntryKind::Prefab, bytes, Vec::new()),
                hit,
            ));
        }
        if importer == SHADER_LIB_IMPORTER {
            return Err(asset
                .error("shader library modules are compiled through entry shaders during Cook"));
        }
        if importer == RAW_IMPORTER && requires_cooked_importer(asset.record.path()) {
            return Err(asset.error("authoring files require a cooked importer"));
        }
        let adapter = self
            .importers
            .resolve(asset.meta)
            .map_err(|error| asset.error(error))?;
        let bytes = self.read(asset, asset.source_limit(adapter), inputs.as_deref_mut())?;
        if importer == BAKED_SCENE_IMPORTER {
            self.check_baked_bytes(asset.id, asset.record.path(), &bytes)?;
        }
        let source = ProjectAssetSource::new(&self.source, &self.database);
        let context = ImportContext::new(asset.meta, &self.platform).with_texture_profile(
            self.export_profile
                .as_ref()
                .and_then(|p| p.texture_profile)
                .unwrap_or_default(),
        );
        let context = if let Some(constraints) = constraints {
            context.with_texture_constraints(constraints)
        } else {
            context
        };
        let context = if adapter.uses_source_path() {
            context.with_project_source(&source, self.scope.clone())
        } else {
            context.with_source(&source)
        };
        let cache = &self.cache;
        let import = |registry: &nara_asset::ImporterRegistry,
                      options: &mut ImportCacheOptions<'_>| match cache {
            Some(cache) => cache
                .get_or_import_bundle_bounded(registry, &bytes, &context, options)
                .map_err(|error| match error {
                    ImportCacheError::Io(error) => asset.cache_error(error),
                    ImportCacheError::Produce(error) => asset.import_error(error),
                }),
            None => {
                let (bundle, dependencies) = registry
                    .import_with_dependencies(&bytes, &context)
                    .map_err(|error| asset.import_error(error))?;
                options
                    .check_bundle(&bundle)
                    .map_err(|error| asset.cache_error(error))?;
                Ok((bundle, dependencies, false))
            }
        };
        // AssetImporter is 'static. Keep the caller's borrowed cancellation callback
        // on this thread while an external import (including its cache lookup) runs.
        let (bundle, dependencies, hit) = if let Some(bridge) = self.tools.bridges.get(importer) {
            let mut registry = nara_asset::ImporterRegistry::new();
            registry.register(bridge.for_operation(self.external_cancel.clone()))?;
            run_external_import(&self.external_cancel, options, |options| {
                import(&registry, options)
            })?
        } else {
            import(&self.importers, options)?
        };
        crate::delivery::product_validation::check_primary(importer, bundle.primary().kind)
            .map_err(|message| asset.error(message))?;
        if crate::delivery::raw_primary_forbidden(asset.record.path(), bundle.primary().kind) {
            return Err(
                asset.error("authoring files require a cooked importer, found Raw primary product")
            );
        }
        #[cfg(feature = "ai")]
        if importer == nara_asset::AI_IMPORTER {
            let warnings = crate::ai::diagnose(&bytes)
                .map_err(|e| asset.import_error(ImportError::adapter(e)))?;
            self.ai_warnings
                .borrow_mut()
                .extend(warnings.into_iter().map(|mut d| {
                    d.asset_id = Some(asset.id);
                    d.at_path(asset.record.path().to_string())
                }));
        }
        if let Some(inputs) = inputs
            && importer != BAKED_SCENE_IMPORTER
        {
            // Receipts cover the whole bundle. Metadata-only dependency walks do
            // not produce receipts and can traverse undecoded character products.
            for product in bundle.products() {
                crate::delivery::product_validation::ensure_available(product.kind)
                    .map_err(|reason| asset.error(reason))?;
            }
            if let Some(constraints) = constraints {
                inputs.textures.insert(asset.id, constraints.clone());
            }
            inputs.record_dependencies(
                asset.record.path(),
                asset.id,
                super::importers::ImportOrigin::capture(adapter, &self.tools)?,
                adapter.version(),
                context.target(),
                dependencies.as_ref(),
            );
        }
        Ok((bundle, hit))
    }
    pub(super) fn missing_product(
        &self,
        reference: AssetProductRef,
        owner: Option<AssetProductRef>,
    ) -> DeliveryError {
        let source_path = |product: AssetProductRef| {
            self.database
                .record_for_stable_id(product.source_id())
                .map(|record| record.path().to_string())
        };
        DeliveryError::MissingProduct {
            reference,
            source_path: source_path(reference),
            owner,
            owner_path: owner.and_then(source_path),
        }
    }

    pub(super) fn asset(&self, id: AssetId) -> Result<Source<'_>, DeliveryError> {
        let record = self
            .database
            .record_for_stable_id(id)
            .ok_or(DeliveryError::MissingAsset(id))?;
        let meta = record.meta().ok_or(DeliveryError::MissingAsset(id))?;
        Ok(Source { id, record, meta })
    }

    pub(super) fn require_importer(
        &self,
        id: AssetId,
        expected: &'static str,
    ) -> Result<Source<'_>, DeliveryError> {
        let source = self.asset(id)?;
        if source.meta.importer() != expected {
            return Err(DeliveryError::AssetImporter {
                id,
                path: source.record.path().to_string(),
                expected,
                importer: source.meta.importer().to_owned(),
            });
        }
        Ok(source)
    }

    fn open_source(&self, source: Source<'_>) -> Result<std::fs::File, DeliveryError> {
        ProjectAssetSource::new(&self.source, &self.database)
            .open_verified_asset(source.id)
            .map_err(|error| {
                if crate::diagnostics::is_import_io_failure(&error) {
                    source.io_error(error)
                } else {
                    source.error(error)
                }
            })
    }
    pub(super) fn read(
        &self,
        source: Source<'_>,
        limit: usize,
        cook_inputs: Option<&mut CookInputs>,
    ) -> Result<Vec<u8>, DeliveryError> {
        let mut file = self.open_source(source)?;
        let bytes = nara_core::vfs::read_bounded(&mut file, limit).map_err(|error| {
            if error.kind() == io::ErrorKind::FileTooLarge {
                source.error(format!("source exceeds {limit} bytes"))
            } else {
                source.io_error(error)
            }
        })?;
        if let Some(expected) = self.document_hashes.get(&source.id) {
            let expected = expected.as_ref().map_err(|error| source.error(error))?;
            if hash::hash_bytes(&bytes) != *expected {
                return Err(source.error("scene or prefab changed during verification"));
            }
        }
        if let Some(cook_inputs) = cook_inputs {
            let sidecar = source.meta.as_ron();
            cook_inputs.record_source(source.record.path(), source.id, sidecar, &bytes);
        }
        Ok(bytes)
    }
    pub(super) fn cached(
        &self,
        asset: Source<'_>,
        source: &[u8],
        version: &str,
        kind: NpakEntryKind,
        options: &mut ImportCacheOptions<'_>,
        produce: impl FnOnce() -> Result<Vec<u8>, DeliveryError>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let key = ImportCacheKey::new(
            source,
            asset.meta.as_ron().as_bytes(),
            version,
            &self.platform,
        );
        let mut miss = false;
        let produce = || {
            miss = true;
            let bytes = produce()?;
            ImportedBundle::new(
                ImportedProduct::new(AssetProductRef::primary(asset.id), kind, bytes, Vec::new()),
                Vec::new(),
            )
            .map_err(|error| asset.error(error))
        };
        let bundle = match &self.cache {
            Some(cache) => cache
                .get_or_insert_bundle_bounded(key, produce, options)
                .map_err(|error| match error {
                    ImportCacheError::Io(error) => asset.cache_error(error),
                    ImportCacheError::Produce(error) => error,
                })?,
            None => produce()?,
        };
        if bundle.source_id() != asset.id
            || bundle.primary().kind != kind
            || !bundle.primary().dependencies.is_empty()
            || !bundle.subproducts().is_empty()
        {
            return Err(asset.error("cached bundle does not match the requested single product"));
        }
        let primary = bundle
            .into_products()
            .next()
            .ok_or_else(|| asset.error("cached bundle is missing its primary product"))?;
        Ok((primary.bytes, !miss))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pub(super) id: AssetId,
    pub(super) record: &'a AssetRecord,
    pub(super) meta: &'a AssetMeta,
}

impl Source<'_> {
    fn source_limit(self, adapter: &dyn nara_asset::AssetImporter) -> usize {
        let limit = adapter.source_limit();
        #[cfg(feature = "gameplay")]
        if self.meta.importer() == nara_asset::GAMEPLAY_IMPORTER {
            return limit.min(nara_gameplay::MAX_GAMEPLAY_SOURCE_BYTES);
        }
        limit
    }

    pub(super) fn utf8(self, bytes: &[u8]) -> Result<&str, DeliveryError> {
        std::str::from_utf8(bytes).map_err(|error| self.error(error))
    }

    pub(super) fn error(self, message: impl std::fmt::Display) -> DeliveryError {
        DeliveryError::Asset {
            id: self.id,
            path: self.record.path().to_string(),
            message: message.to_string(),
        }
    }

    pub(super) fn io_error(self, source: io::Error) -> DeliveryError {
        DeliveryError::AssetIo {
            id: self.id,
            path: self.record.path().to_string(),
            source,
        }
    }

    pub(super) fn cache_error(self, source: io::Error) -> DeliveryError {
        match source.kind() {
            io::ErrorKind::Interrupted => DeliveryError::Interrupted,
            // The cache reader enforces the cook's product and byte budgets.
            io::ErrorKind::FileTooLarge => self.error(source),
            _ => self.io_error(source),
        }
    }

    pub(super) fn import_error(self, source: ImportError) -> DeliveryError {
        if matches!(
            self.meta.importer(),
            nara_asset::HEIGHTFIELD_IMPORTER
                | nara_asset::SHADER_GRAPH_IMPORTER
                | nara_asset::VFX_GRAPH_IMPORTER
                | nara_asset::AI_IMPORTER
                | nara_asset::GAMEPLAY_IMPORTER
        ) || crate::diagnostics::import_tool_error(&source)
        {
            DeliveryError::AssetImport {
                id: self.id,
                path: self.record.path().to_string(),
                source: Box::new(source),
            }
        } else {
            self.error(source)
        }
    }

    pub(super) fn cook_error(self, error: CookSceneError) -> DeliveryError {
        match error {
            CookSceneError::Prefab(error) => self.prefab_error(error),
            CookSceneError::Opaque {
                component, version, ..
            } => DeliveryError::MissingComponentSchema {
                id: self.id,
                path: self.record.path().to_string(),
                component: component.to_string(),
                version: version.0,
            },
            error => self.error(error),
        }
    }

    pub(super) fn prefab_error(self, error: PrefabError) -> DeliveryError {
        if let PrefabError::Override {
            source:
                PrefabOverrideError::OpaqueComponent(component)
                | PrefabOverrideError::MissingSchema(component),
            ..
        } = &error
        {
            return DeliveryError::MissingPrefabSchema {
                id: self.id,
                path: self.record.path().to_string(),
                component: component.to_string(),
                source: Box::new(error),
            };
        }
        error.into()
    }
}

#[test]
fn external_import_cancellation_covers_both_sides_of_the_worker() {
    let cancel = AtomicBool::new(false);
    let mut stop = || true;
    let result =
        run_external_import::<()>(&cancel, &mut ImportCacheOptions::new(&mut stop), |_| {
            panic!("cancelled before launch")
        });
    assert!(matches!(result, Err(DeliveryError::Interrupted)));
    assert!(cancel.load(Ordering::Acquire));

    let cancel = AtomicBool::new(false);
    let completed = AtomicBool::new(false);
    let mut stop = || completed.load(Ordering::Acquire);
    let result = run_external_import(&cancel, &mut ImportCacheOptions::new(&mut stop), |_| {
        completed.store(true, Ordering::Release);
        Ok(())
    });
    assert!(matches!(result, Err(DeliveryError::Interrupted)));
    assert!(cancel.load(Ordering::Acquire));
}
