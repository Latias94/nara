use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use nara_asset::cook::hash;
use nara_asset::{
    AssetPathScope, AssetScanError, AssetSourcePath, ImporterRegistry, ProjectAssetDatabase,
    cook::ImportCache,
};
use nara_core::{AssetId, vfs::DirAssetSource};
use nara_manifest::ProjectDelivery;
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId};

use super::{CookPolicy, DeliveryError, DeliveryReport, PSO_MANIFEST, PSO_MANIFEST_COOKED};
use crate::{
    baked_scene::{BakeValidation, DeliveryScene, SceneFiles, SceneFreshness},
    diagnostics::{Diagnostic, DiagnosticSeverity},
    project::{DeliveryField, delivery_entries, resolve_delivery_asset},
    schema::scene_schemas,
    source::{IndexedAsset, InspectError, Inspection},
};

pub(super) use nara_asset::cook::host_import_target as host_platform;
#[cfg(any(test, feature = "3d"))]
pub(super) use pack::Payload;
pub(super) use pack::{ArchiveKind, Pack};
pub use pack::{CookPackLimits, DEFAULT_COOK_TOTAL_BYTES, DEFAULT_MAX_PACK_BYTES};

#[cfg(feature = "schema-3d")]
pub(super) mod biome;
mod discovery;
pub(super) mod importers;
mod links;
mod pack;
mod products;
#[cfg(feature = "3d")]
pub(crate) use products::prove_material_3d;
#[cfg(feature = "3d")]
pub(super) mod pso;
mod scene;
mod source;

pub(super) struct Cooker {
    pub(super) font_delivery: super::FontDeliveryPlan,
    pub(super) contracts: Option<super::ProductContractRegistry>,
    target: super::ExportTarget,
    limits: CookPackLimits,
    tools: crate::external_importer::ToolRun,
    external_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    source: DirAssetSource,
    database: ProjectAssetDatabase,
    automatic_assets: Vec<AssetId>,
    scope: AssetPathScope,
    catalog: ComponentSchemaCatalog,
    catalog_fingerprint: nara_reflect::CatalogFingerprint,
    cache: Option<ImportCache>,
    cache_warnings: Vec<Diagnostic>,
    importers: std::sync::Arc<ImporterRegistry>,
    required_textures: nara_asset::image::TextureCapabilities,
    platform: String,
    export_profile: Option<nara_manifest::ResolvedExportProfile>,
    cache_hits: usize,
    cache_misses: usize,
    scan_errors: Vec<AssetScanError>,
    #[cfg(feature = "ai")]
    ai_warnings: RefCell<Vec<Diagnostic>>,
    delivery_scenes: Vec<DeliveryScene>,
    delivery_scene_indices: BTreeMap<AssetId, usize>,
    pinned_baked_scenes: BTreeSet<AssetId>,
    document_hashes: BTreeMap<AssetId, Result<hash::Hash, InspectError>>,
    inspection_unknowns: Option<RefCell<BTreeMap<AssetId, BTreeSet<ComponentTypeId>>>>,
}

pub(super) struct DeliveryRoots {
    pub(super) scenes: Vec<AssetId>,
    pub(super) assets: Vec<AssetId>,
    pub(super) boot_assets: Vec<AssetId>,
}

// ADR-005 keeps imported products usable under storage pressure. Surface the
// failed operation in the delivery report without failing a valid build.
fn cache_warning(operation: &str, error: std::io::Error) -> Diagnostic {
    Diagnostic::warning(
        "nara.delivery.cache_io",
        "cook",
        format!("Could not {operation}: {error}"),
    )
}

impl Cooker {
    fn prune_caches(&mut self) {
        let Some(cache) = &self.cache else { return };
        let stats = cache.stats();
        if (self.cache_misses > 0 || stats.l2_promotions > 0)
            && let Err(error) = cache.prune_configured()
        {
            self.cache_warnings
                .push(cache_warning("prune import cache", error));
        }
        if stats.l2_writes > 0
            && let Err(error) = cache.prune_shared_ddc()
        {
            self.cache_warnings
                .push(cache_warning("prune shared cache", error));
        }
    }

    pub(super) fn catalog_fingerprint(&self) -> nara_reflect::CatalogFingerprint {
        self.catalog_fingerprint
    }

    pub(super) fn external_importer_fingerprints(
        &self,
    ) -> BTreeMap<String, crate::external_importer::ExternalImporterFingerprint> {
        self.tools.fingerprints.clone()
    }

    pub(super) fn cache_stats(&self) -> nara_asset::cook::ImportCacheStats {
        self.cache
            .as_ref()
            .map(ImportCache::stats)
            .unwrap_or_default()
    }

    pub(super) fn open(
        session: &crate::project::AuthoringSession,
        export: Option<&super::ExportPlan>,
        policy: CookPolicy,
        project_schemas: ComponentSchemaCatalog,
    ) -> Result<Self, DeliveryError> {
        let root = session.asset_root().clone();
        let source = session.directory().clone();
        let scan = session.scan()?;
        // Only Cook admits new sources. Export packages the same indexed roots
        // without changing authoring files. Capture follows explicit roots only.
        let scan = if policy.discover_sources {
            discovery::admit(session, scan)?
        } else {
            scan
        };
        let automatic_assets =
            if matches!(policy.schema_publication, super::SchemaPublication::None) {
                Vec::new()
            } else {
                scan.database
                    .records()
                    .filter(|record| {
                        record
                            .meta()
                            .is_some_and(|meta| discovery::automatic(meta.importer()))
                    })
                    .map(|record| record.stable_id())
                    .collect()
            };
        let importers = session.importers.clone();
        // A selected bake can give a more specific diagnostic than the inventory scan.
        let scan_errors = scan.errors;
        let catalog = ComponentSchemaCatalog::from_components(scene_schemas(&project_schemas)?)?;
        let mut cache_warnings = Vec::new();
        let cache = if policy.use_import_cache {
            match ImportCache::new(source.root()) {
                Ok(cache) => Some(
                    cache
                        .best_effort()
                        .with_optional_shared_ddc(policy.shared_ddc.clone()),
                ),
                Err(error) => {
                    cache_warnings.push(cache_warning("open import cache", error));
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            contracts: None,
            font_delivery: Default::default(),
            target: export.map_or(super::ExportTarget::Host, |plan| plan.target),
            source,
            limits: policy.limits,
            tools: session.tools.clone(),
            external_cancel: Default::default(),
            database: scan.database,
            automatic_assets,
            scope: AssetPathScope::under(root),
            catalog_fingerprint: catalog.fingerprint(),
            catalog,
            cache,
            cache_warnings,
            importers,
            platform: export.map_or_else(host_platform, |plan| plan.import_target.clone()),
            required_textures: Default::default(),
            export_profile: export.map(|plan| plan.profile.clone()),
            cache_hits: 0,
            cache_misses: 0,
            scan_errors,
            #[cfg(feature = "ai")]
            ai_warnings: RefCell::default(),
            delivery_scenes: Vec::new(),
            delivery_scene_indices: BTreeMap::new(),
            pinned_baked_scenes: BTreeSet::new(),
            document_hashes: BTreeMap::new(),
            inspection_unknowns: None,
        })
    }

    pub(super) fn for_inspection(
        index: &Inspection,
        catalog: &ComponentSchemaCatalog,
        pinned_baked_scenes: &[AssetId],
    ) -> Self {
        Self {
            font_delivery: Default::default(),
            contracts: index.contracts.clone(),
            target: super::ExportTarget::Host,
            limits: CookPackLimits::default(),
            tools: index.tools.clone(),
            external_cancel: Default::default(),
            source: index.directory().clone(),
            database: index.scan_report().database.clone(),
            automatic_assets: Vec::new(),
            scope: AssetPathScope::under(index.asset_root().clone()),
            catalog: catalog.clone(),
            catalog_fingerprint: catalog.fingerprint(),
            cache: None,
            cache_warnings: vec![],
            importers: index.importers.clone(),
            platform: host_platform(),
            required_textures: Default::default(),
            export_profile: None,
            cache_hits: 0,
            cache_misses: 0,
            scan_errors: Vec::new(),
            #[cfg(feature = "ai")]
            ai_warnings: RefCell::default(),
            delivery_scenes: Vec::new(),
            delivery_scene_indices: BTreeMap::new(),
            pinned_baked_scenes: pinned_baked_scenes.iter().copied().collect(),
            document_hashes: index.document_hashes().clone(),
            inspection_unknowns: Some(RefCell::default()),
        }
    }

    pub(super) fn inspect_closure(
        mut self,
        profile: Option<&ProjectDelivery>,
        additional: &[IndexedAsset<'_>],
        diagnostics: &mut Vec<Diagnostic>,
        mode: crate::source::InspectionMode,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<DeliveryScene>, DeliveryError> {
        if let Some(delivery) = profile {
            let plan = super::ExportPlan::resolve(delivery, None, None)?;
            self.target = plan.target;
            self.platform = plan.import_target;
            self.export_profile = Some(plan.profile);
        }
        let mut scenes = Vec::new();
        let mut assets = Vec::new();
        let mut freshness = Vec::new();
        for (field, entry) in profile.into_iter().flat_map(delivery_entries) {
            super::check_stop(stop)?;
            match resolve_delivery_asset(&self.database, &self.scope, field.as_str(), entry) {
                Ok(id) => {
                    if field == DeliveryField::Scenes {
                        scenes.push(id);
                        freshness.push(id);
                    } else {
                        assets.push(id);
                        if self.asset(id).is_ok_and(|asset| {
                            asset.meta.importer() == nara_asset::BAKED_SCENE_IMPORTER
                        }) {
                            freshness.push(id);
                        }
                    }
                }
                Err(error) => diagnostics.push(Diagnostic::from(&error)),
            }
        }
        for asset in additional {
            super::check_stop(stop)?;
            assets.push(asset.id());
            if asset.meta().importer() == nara_asset::BAKED_SCENE_IMPORTER {
                freshness.push(asset.id());
            }
        }
        for id in freshness {
            super::check_stop(stop)?;
            if let Err(error) = self.record_delivery_scene(id, Vec::new(), stop) {
                if error.is_interrupted() {
                    return Err(error);
                }
                diagnostics.push(Diagnostic::from(&error));
            }
        }
        self.inspect_products(&scenes, &assets, diagnostics, mode, stop)?;
        diagnostics.extend(self.scene_diagnostics());
        if let Some(unknowns) = self.inspection_unknowns.as_ref() {
            for (&id, components) in unknowns.borrow().iter() {
                super::check_stop(stop)?;
                let Ok(asset) = self.asset(id) else { continue };
                let mut diagnostic = Diagnostic::new(
                    "nara.delivery.partial_schema_inspection",
                    DiagnosticSeverity::Warning,
                    "schema",
                    format!(
                        "Could not inspect delivery links for unrecognized components: {}.",
                        components
                            .iter()
                            .map(ComponentTypeId::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
                .at_path(asset.record.path().to_string());
                diagnostic.asset_id = Some(id);
                diagnostics.push(diagnostic);
            }
        }
        Ok(self.delivery_scenes)
    }

    pub(super) fn resolve_roots(
        &mut self,
        profile: &ProjectDelivery,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<DeliveryRoots, DeliveryError> {
        let mut scenes = Vec::new();
        let mut assets = Vec::new();
        let mut boot_assets = Vec::new();
        let mut freshness = Vec::new();
        for (field, entry) in delivery_entries(profile) {
            super::check_stop(stop)?;
            let id = resolve_delivery_asset(&self.database, &self.scope, field.as_str(), entry)?;
            if field.checks_scene_freshness(self.asset(id)?.meta.importer()) {
                freshness.push(id);
            }
            match field {
                DeliveryField::Scenes => scenes.push(id),
                DeliveryField::Assets => assets.push(id),
                DeliveryField::BootAssets => {
                    assets.push(id);
                    boot_assets.push(id);
                }
            }
        }
        // The product walk deduplicates explicitly selected and discovered roots.
        assets.extend_from_slice(&self.automatic_assets);
        self.pinned_baked_scenes = profile.pinned_baked_scenes.iter().copied().collect();
        for id in freshness {
            self.record_delivery_scene(id, Vec::new(), stop)?;
        }
        DeliveryError::check_baked_scenes(&self.delivery_scenes)?;
        let mut orphans = Vec::new();
        for error in std::mem::take(&mut self.scan_errors) {
            match error {
                AssetScanError::MissingSidecar { .. }
                | AssetScanError::AmbiguousImporter { .. }
                | AssetScanError::UnsupportedDiscovery { .. } => {}
                AssetScanError::OrphanSidecar { .. } => orphans.push(error),
                _ => return Err(error.into()),
            }
        }
        self.scan_errors = orphans;
        Ok(DeliveryRoots {
            scenes,
            assets,
            boot_assets,
        })
    }

    fn check_orphan_sidecars(&self) -> Result<(), DeliveryError> {
        let obsolete_sidecars = self
            .delivery_scenes
            .iter()
            .filter(|scene| {
                scene.freshness == SceneFreshness::Pinned && scene.source_digest.is_none()
            })
            .map(|scene| format!("{}.meta", scene.authored_scene_path))
            .collect::<BTreeSet<_>>();
        // A complete pinned snapshot can outlive its editable scene and sidecar pair.
        for issue in &self.scan_errors {
            if let AssetScanError::OrphanSidecar { path } = issue
                && !obsolete_sidecars.contains(path.as_str())
            {
                return Err(AssetScanError::OrphanSidecar { path: path.clone() }.into());
            }
        }
        Ok(())
    }

    fn record_delivery_scene(
        &mut self,
        id: AssetId,
        mut chain: Vec<nara_asset::AssetProductRef>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        super::check_stop(stop)?;
        if self.delivery_scene_indices.contains_key(&id) {
            return Ok(());
        }
        let source = self.asset(id)?;
        let asset = IndexedAsset::new(source.record).ok_or(DeliveryError::MissingAsset(id))?;
        let mut scene = SceneFiles::new(&self.source, &self.database)
            .delivery_scene(
                asset,
                self.pinned_baked_scenes.contains(&id),
                Some(&self.catalog),
                stop,
                BakeValidation {
                    importers: &self.importers,
                    target: &self.platform,
                    inspecting: self.inspection_unknowns.is_some(),
                },
            )
            .map_err(|error| {
                if error.is_cancelled() {
                    DeliveryError::Interrupted
                } else {
                    source.error(error)
                }
            })?;
        if chain.len() > 1 {
            if let Some(last) = chain.last_mut() {
                *last = nara_asset::AssetProductRef::primary(id);
            }
            scene.dependency_chain = chain;
        }
        self.delivery_scene_indices
            .insert(id, self.delivery_scenes.len());
        self.delivery_scenes.push(scene);
        Ok(())
    }

    fn check_baked_scene(&self, id: AssetId) -> Result<(), DeliveryError> {
        let scene = &self.delivery_scenes[self.delivery_scene_indices[&id]];
        DeliveryError::stale_baked_scene(scene, &self.delivery_scenes).map_or(Ok(()), Err)
    }

    fn check_baked_bytes(
        &self,
        id: AssetId,
        path: &AssetSourcePath,
        bytes: &[u8],
    ) -> Result<(), DeliveryError> {
        let index = *self
            .delivery_scene_indices
            .get(&id)
            .ok_or_else(|| DeliveryError::Asset {
                id,
                path: path.to_string(),
                message: "missing baked scene freshness report".into(),
            })?;
        let digest = hash::hash_bytes(bytes).to_hex();
        if self.delivery_scenes[index].baked_digest.as_deref() != Some(digest.as_str()) {
            let mut scenes = self.delivery_scenes.clone();
            scenes[index].baked_digest = Some(digest.to_string());
            scenes[index].freshness = SceneFreshness::Stale {
                first_changed_dependency: path.to_string(),
                reason: "baked output changed during Cook".into(),
            };
            return Err(
                DeliveryError::stale_baked_scene(&scenes[index], &scenes).expect("marked stale")
            );
        }
        Ok(())
    }

    pub(super) fn scene_diagnostics(&self) -> Vec<crate::diagnostics::Diagnostic> {
        let diagnostics = self
            .delivery_scenes
            .iter()
            .filter_map(DeliveryScene::diagnostic)
            .chain(self.tools.diagnostics())
            .chain(self.cache_warnings.iter().cloned());
        #[cfg(feature = "ai")]
        let diagnostics = diagnostics.chain(self.ai_warnings.borrow().clone());
        diagnostics.collect()
    }

    pub(super) fn report(
        self,
        archive: PathBuf,
        archive_kind: nara_asset::image::TexturePackageKind,
        archive_digest: blake3::Hash,
        executable: Option<PathBuf>,
        bytes: u64,
        assets: usize,
    ) -> DeliveryReport {
        let diagnostics = self.scene_diagnostics();
        DeliveryReport {
            pso_manifest: cfg!(feature = "3d").then(|| archive.with_file_name(PSO_MANIFEST)),
            pso_manifest_cooked: cfg!(feature = "3d")
                .then(|| archive.with_file_name(PSO_MANIFEST_COOKED)),
            archive,
            archive_kind,
            archive_digest: archive_digest.to_hex().to_string(),
            segmented: None,
            executable,
            web_wasm: None,
            required_textures: self.required_textures,
            export_profile: self.export_profile,
            build: None,
            assets,
            bytes,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
            delivery_scenes: self.delivery_scenes,
            diagnostics,
        }
    }
}

#[test]
fn unavailable_import_cache_is_reported_without_failing_cook() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='Test'\nversion='1.0.0'\n",
    )
    .unwrap();
    std::fs::create_dir(root.path().join("assets")).unwrap();
    let session = crate::project::AuthoringSession::open(root.path()).unwrap();
    let cache = nara_core::ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(cache, b"occupied").unwrap();
    let cooker = Cooker::open(
        &session,
        None,
        crate::process::ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    assert!(cooker.cache.is_none());
    assert!(
        cooker.scene_diagnostics().iter().any(
            |d| d.code == "nara.delivery.cache_io" && d.severity == DiagnosticSeverity::Warning
        )
    );
}
