use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetPathScope, AssetScanError, AssetSourcePath, ImporterRegistry, ProjectAssetDatabase,
    cook::ImportCache,
};
use nara_core::{AssetId, vfs::DirAssetSource};
use nara_manifest::{ProjectDelivery, ProjectPaths};
use nara_reflect::ComponentSchemaCatalog;

use super::{
    CookPolicy, DeliveryError, DeliveryReport, ExportTarget, PSO_MANIFEST, PSO_MANIFEST_COOKED,
};
use crate::{
    baked_scene::{BakeValidation, DeliveryScene, SceneFiles, SceneFreshness},
    project::{DeliveryField, delivery_entries, resolve_delivery_asset},
    schema::scene_schemas,
    source::IndexedAsset,
};

pub(super) use nara_asset::cook::host_import_target as host_platform;
pub(super) use pack::Pack;
#[cfg(any(test, feature = "3d"))]
pub(super) use pack::Payload;

pub(super) mod importers;
mod links;
mod pack;
mod products;
#[cfg(feature = "3d")]
pub(super) mod pso;
mod scene;
mod source;

pub(super) struct Cooker {
    source: DirAssetSource,
    database: ProjectAssetDatabase,
    scope: AssetPathScope,
    catalog: ComponentSchemaCatalog,
    catalog_fingerprint: nara_reflect::CatalogFingerprint,
    cache: Option<ImportCache>,
    importers: ImporterRegistry,
    platform: String,
    cache_hits: usize,
    cache_misses: usize,
    scan_errors: Vec<AssetScanError>,
    delivery_scenes: Vec<DeliveryScene>,
    delivery_scene_indices: BTreeMap<AssetId, usize>,
    pinned_baked_scenes: BTreeSet<AssetId>,
}

pub(super) struct DeliveryRoots {
    pub(super) scenes: Vec<AssetId>,
    pub(super) assets: Vec<AssetId>,
    pub(super) boot_assets: Vec<AssetId>,
}

impl Cooker {
    pub(super) fn open(
        project: &Path,
        paths: &ProjectPaths,
        target: ExportTarget,
        policy: CookPolicy,
        project_schemas: ComponentSchemaCatalog,
        importers: ImporterRegistry,
    ) -> Result<Self, DeliveryError> {
        let root = AssetSourcePath::new(paths.assets.as_str())
            .map_err(|_| super::ProjectCheckError::AssetDirectory(paths.assets.clone()))?;
        let source = DirAssetSource::new(project)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &source,
            std::slice::from_ref(&root),
            &paths.into(),
        )?;
        // A selected bake can give a more specific diagnostic than the inventory scan.
        let scan_errors = scan.errors;
        let catalog = ComponentSchemaCatalog::from_components(scene_schemas(&project_schemas)?)?;
        let cache = policy
            .use_import_cache
            .then(|| ImportCache::new(source.root()).ok())
            .flatten()
            .map(ImportCache::best_effort);
        Ok(Self {
            source,
            database: scan.database,
            scope: AssetPathScope::under(root),
            catalog_fingerprint: catalog.fingerprint(),
            catalog,
            cache,
            importers,
            platform: target.platform(),
            cache_hits: 0,
            cache_misses: 0,
            scan_errors,
            delivery_scenes: Vec::new(),
            delivery_scene_indices: BTreeMap::new(),
            pinned_baked_scenes: BTreeSet::new(),
        })
    }

    pub(super) fn resolve_roots(
        &mut self,
        profile: &ProjectDelivery,
    ) -> Result<DeliveryRoots, DeliveryError> {
        let mut scenes = Vec::new();
        let mut assets = Vec::new();
        let mut boot_assets = Vec::new();
        let mut freshness = Vec::new();
        for (field, entry) in delivery_entries(profile) {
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
        self.pinned_baked_scenes = profile.pinned_baked_scenes.iter().copied().collect();
        for id in freshness {
            self.record_delivery_scene(id)?;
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

    fn record_delivery_scene(&mut self, id: AssetId) -> Result<(), DeliveryError> {
        if self.delivery_scene_indices.contains_key(&id) {
            return Ok(());
        }
        let source = self.asset(id)?;
        let asset = IndexedAsset::new(source.record).ok_or(DeliveryError::MissingAsset(id))?;
        let scene = SceneFiles::new(&self.source, &self.database)
            .delivery_scene(
                asset,
                self.pinned_baked_scenes.contains(&id),
                BakeValidation {
                    catalog: Some(&self.catalog),
                    importers: &self.importers,
                    target: &self.platform,
                    inspecting: false,
                },
            )
            .map_err(|error| source.error(error))?;
        self.delivery_scene_indices
            .insert(id, self.delivery_scenes.len());
        self.delivery_scenes.push(scene);
        Ok(())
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
        let digest = blake3::hash(bytes).to_hex();
        if self.delivery_scenes[index].baked_digest.as_deref() != Some(digest.as_str()) {
            let mut scenes = self.delivery_scenes.clone();
            scenes[index].baked_digest = Some(digest.to_string());
            scenes[index].freshness = SceneFreshness::Stale {
                first_changed_dependency: path.to_string(),
                reason: "baked output changed during Cook".into(),
            };
            return DeliveryError::check_baked_scenes(&scenes);
        }
        Ok(())
    }

    pub(super) fn scene_diagnostics(&self) -> Vec<crate::diagnostics::Diagnostic> {
        self.delivery_scenes
            .iter()
            .filter_map(DeliveryScene::diagnostic)
            .collect()
    }

    pub(super) fn report(
        self,
        archive: PathBuf,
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
            segmented: None,
            executable,
            web_wasm: None,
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
