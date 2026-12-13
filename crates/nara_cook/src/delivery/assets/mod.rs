use std::path::{Path, PathBuf};

use nara_asset::{
    AssetPathScope, AssetScanError, AssetSourcePath, BAKED_SCENE_IMPORTER, ImporterRegistry,
    ProjectAssetDatabase, SCENE_IMPORTER, cook::ImportCache,
};
use nara_core::{AssetId, vfs::DirAssetSource};
use nara_manifest::{DeliveryAsset, ProjectDelivery, ProjectPaths};
use nara_reflect::ComponentSchemaCatalog;

use super::{
    CookPolicy, DeliveryError, DeliveryReport, ExportTarget, PSO_MANIFEST, PSO_MANIFEST_COOKED,
};
use crate::{project::resolve_delivery_asset, schema::scene_schemas};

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
        // Unindexed files outside the delivery closure need no sidecars. A referenced source
        // must still resolve through the asset database. Collisions and bad sidecars are errors.
        for error in scan.errors {
            if !matches!(
                error,
                AssetScanError::MissingSidecar { .. }
                    | AssetScanError::AmbiguousImporter { .. }
                    | AssetScanError::UnsupportedDiscovery { .. }
            ) {
                return Err(error.into());
            }
        }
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
        })
    }

    pub(super) fn resolve_roots(
        &self,
        profile: &ProjectDelivery,
    ) -> Result<DeliveryRoots, DeliveryError> {
        let resolve = |field, assets: &[DeliveryAsset]| {
            assets
                .iter()
                .map(|asset| resolve_delivery_asset(&self.database, &self.scope, field, asset))
                .collect::<Result<Vec<_>, _>>()
        };
        let scenes = resolve("scenes", &profile.scenes)?
            .into_iter()
            .map(|id| {
                let source = self.asset(id)?;
                // Custom importers select their product kind when they run.
                if !matches!(
                    source.meta.importer(),
                    SCENE_IMPORTER | BAKED_SCENE_IMPORTER
                ) {
                    return Ok(id);
                }
                let asset = crate::source::IndexedAsset::new(source.record)
                    .ok_or(DeliveryError::MissingAsset(id))?;
                crate::source::resolve_scene_selection(&self.database, asset)
                    .map(|selection| selection.delivery_product.source_id())
                    .map_err(|error| source.error(error))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let boot_assets = resolve("boot_assets", &profile.boot_assets)?;
        let mut assets = resolve("assets", &profile.assets)?;
        assets.extend(&boot_assets);
        Ok(DeliveryRoots {
            scenes,
            assets,
            boot_assets,
        })
    }

    pub(super) fn report(
        &self,
        archive: PathBuf,
        executable: Option<PathBuf>,
        bytes: u64,
        assets: usize,
    ) -> DeliveryReport {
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
        }
    }
}
