//! Read-only project, scene, and asset reports. Inspection never starts a build or writes state.

#[cfg(feature = "baozi-importer")]
pub(super) mod model;
mod scene;

use std::{
    collections::BTreeMap,
    io::{self, Read as _},
    path::Path,
};

use nara_asset::{
    AssetMeta, AssetProductRef, AssetRecord, AssetScanError, AssetScanReport, AssetSourcePath,
    MODEL_IMPORTER, NpakEntryKind, ProjectAssetDatabase, StableAssetId, source::ProjectAssetSource,
};
use nara_core::{AssetId, EntityUuid, vfs::DirAssetSource};
use nara_reflect::ComponentSchemaCatalog;
use serde::{Serialize, Serializer};
use thiserror::Error;

#[cfg(not(feature = "baozi-importer"))]
use super::diagnostics::DiagnosticSeverity;
use super::{
    CargoPackage, ProjectCheckError, SCHEMA_CACHE_PATH, diagnostics::Diagnostic,
    read_project_manifest, read_schema_cache,
};
use crate::{ProjectDelivery, ProjectEditor, ProjectManifest};

pub use scene::{
    ComponentInspection, DeclaredAssetInspection, EntityInspection, PrefabExpansion,
    SceneInspection, inspect_scene,
};

pub const INSPECT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
#[error("{}", .diagnostics[0].message)]
pub struct InspectError {
    diagnostics: Vec<Diagnostic>,
}

impl InspectError {
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub(super) fn with_context(mut self, extra: Vec<Diagnostic>) -> Self {
        self.diagnostics.extend(extra);
        self
    }
}

impl From<Diagnostic> for InspectError {
    fn from(diagnostic: Diagnostic) -> Self {
        Self {
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ProjectInspection {
    pub schema_version: u32,
    pub name: String,
    pub version: String,
    pub cargo_package: String,
    pub assets_root: String,
    pub default_binary: String,
    pub editor: ProjectEditor,
    #[serde(serialize_with = "serialize_delivery")]
    pub delivery: Option<ProjectDelivery>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_ids: Vec<String>,
    pub schema_cache: SchemaCacheInspection,
    pub assets: Vec<AssetSummary>,
    pub diagnostics: Vec<Diagnostic>,
}

fn serialize_delivery<S: Serializer>(
    delivery: &Option<ProjectDelivery>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct DeliveryInspection<'a> {
        scenes: &'a [AssetId],
        assets: &'a [AssetId],
        features: &'a [String],
        web_features: Option<&'a [String]>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_static_dir: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        web_boot_module: Option<&'a str>,
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        extra_files: &'a [String],
    }

    delivery
        .as_ref()
        .map(|profile| DeliveryInspection {
            scenes: &profile.scenes,
            assets: &profile.assets,
            features: &profile.features,
            web_features: profile.web_features.as_deref(),
            web_static_dir: profile.web_static_dir.as_deref(),
            web_boot_module: profile.web_boot_module.as_deref(),
            extra_files: &profile.extra_files,
        })
        .serialize(serializer)
}

#[derive(Debug, Serialize)]
pub struct SchemaCacheInspection {
    pub available: bool,
    pub component_count: usize,
    pub path: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AssetSummary {
    pub path: String,
    pub asset_id: AssetId,
    pub importer: String,
    pub source_kind: String,
    pub byte_size: u64,
}

#[derive(Debug, Serialize)]
pub struct AssetInspection {
    pub schema_version: u32,
    pub asset_id: AssetId,
    pub path: String,
    pub sidecar_path: String,
    pub importer: String,
    pub source_kind: String,
    pub byte_size: u64,
    pub settings_ron: String,
    pub products: Vec<ProductInspection>,
    pub model: Option<ModelInspection>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct ProductInspection {
    pub reference: AssetProductRef,
    pub kind: NpakEntryKind,
    pub byte_size: usize,
    pub dependencies: Vec<AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct ModelInspection {
    pub nodes: Vec<ModelNodeInspection>,
    pub animations: Vec<ModelAnimationInspection>,
    /// Exact `material_overrides` keys and their effective product references.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub material_slots: BTreeMap<String, AssetProductRef>,
    /// Exact `texture_overrides` keys and their effective product references.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub texture_slots: BTreeMap<String, AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct ModelNodeInspection {
    pub id: EntityUuid,
    pub name: String,
    pub parent: Option<EntityUuid>,
    pub primitives: Vec<ModelPrimitiveInspection>,
    pub skin: Option<ModelSkinInspection>,
    pub has_camera: bool,
    pub has_light: bool,
}

#[derive(Debug, Serialize)]
pub struct ModelPrimitiveInspection {
    pub mesh: AssetProductRef,
    pub material: Option<AssetProductRef>,
}

#[derive(Debug, Serialize)]
pub struct ModelSkinInspection {
    pub skeleton: AssetProductRef,
    pub joints: Vec<EntityUuid>,
}

#[derive(Debug, Serialize)]
pub struct ModelAnimationInspection {
    pub name: Option<String>,
    pub clip: AssetProductRef,
}

/// Reads project metadata and inventories all admissible assets, with diagnostics for rejected entries.
pub fn inspect_project(project_dir: &Path) -> Result<ProjectInspection, InspectError> {
    let manifest = read_project_manifest(project_dir).map_err(|error| Diagnostic::from(&error))?;
    let cargo = CargoPackage::read(project_dir).map_err(|error| Diagnostic::from(&error))?;
    let index = Inspection::scan(project_dir, &manifest)?;
    let mut diagnostics = index.diagnostics();
    let schema = cached_schema(project_dir, &mut diagnostics);
    Ok(ProjectInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        name: manifest.project.name,
        version: manifest.project.version,
        cargo_package: cargo.name().into(),
        assets_root: manifest.paths.assets,
        default_binary: cargo.default_binary().into(),
        editor: manifest.editor,
        delivery: manifest.delivery,
        plugin_ids: manifest.plugins.into_keys().collect(),
        schema_cache: SchemaCacheInspection {
            available: schema.is_some(),
            component_count: schema
                .as_ref()
                .map_or(0, |schema| schema.components().len()),
            path: SCHEMA_CACHE_PATH,
        },
        assets: index
            .scan
            .database
            .records()
            .filter_map(|record| {
                let asset = IndexedAsset::new(record)?;
                Some(AssetSummary {
                    path: asset.path().into(),
                    asset_id: asset.id,
                    importer: asset.meta.importer().into(),
                    source_kind: asset.record.source_kind().to_string(),
                    byte_size: index.scan.byte_size(record.path())?,
                })
            })
            .collect(),
        diagnostics,
    })
}

/// Resolves an asset by UUID, project-relative path, or asset-root-relative path.
/// Model products, when supported, are imported in memory.
pub fn inspect_asset(project_dir: &Path, target: &str) -> Result<AssetInspection, InspectError> {
    let index = Inspection::open(project_dir)?;
    let asset = index.resolve(target)?;
    let mut report = AssetInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        asset_id: asset.id,
        path: asset.path().into(),
        sidecar_path: asset.record.path().meta_path(),
        importer: asset.meta.importer().into(),
        source_kind: asset.record.source_kind().to_string(),
        byte_size: index
            .scan
            .byte_size(asset.record.path())
            .unwrap_or_default(),
        settings_ron: asset.meta.settings_ron().into(),
        products: Vec::new(),
        model: None,
        diagnostics: index.diagnostics(),
    };
    if report.importer == MODEL_IMPORTER {
        #[cfg(feature = "baozi-importer")]
        if let Err(error) = model::inspect(&index, asset, &mut report) {
            return Err(error.with_context(report.diagnostics));
        }
        #[cfg(not(feature = "baozi-importer"))]
        {
            let mut diagnostic = Diagnostic::new(
                "nara.inspect.baozi_unavailable",
                DiagnosticSeverity::Info,
                "import",
                "Build nara with --features baozi-importer to inspect 3D model products.",
            )
            .at_path(asset.path());
            diagnostic.asset_id = Some(asset.id);
            report.diagnostics.push(diagnostic);
        }
    }
    Ok(report)
}

struct Inspection {
    directory: DirAssetSource,
    scan: AssetScanReport,
    asset_root: AssetSourcePath,
}

#[cfg(feature = "delivery")]
pub(super) fn resolve_shot_scene(
    project_dir: &Path,
    manifest: &ProjectManifest,
    selector: Option<&str>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<AssetId, InspectError> {
    let inspection = Inspection::scan(project_dir, manifest)?;
    diagnostics.extend(inspection.diagnostics());
    if let Some(selector) = selector {
        if let Ok(id) = selector.parse() {
            return Ok(id);
        }
        let asset = inspection.resolve(selector)?;
        if asset.meta.importer() == "nara.scene" {
            return Ok(asset.id);
        }
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.wrong_importer",
                "scene",
                "The selected asset is not a scene",
            ))
            .into());
    }
    manifest
        .delivery
        .as_ref()
        .and_then(|profile| profile.scenes.first())
        .copied()
        .ok_or_else(|| {
            Diagnostic::error(
                "nara.shot.scene_selection",
                "shot",
                "No entry scene is configured in nara.toml. Provide --scene <path|uuid>",
            )
            .into()
        })
}

impl Inspection {
    fn open(project_dir: &Path) -> Result<Self, InspectError> {
        let manifest =
            read_project_manifest(project_dir).map_err(|error| Diagnostic::from(&error))?;
        Self::scan(project_dir, &manifest)
    }

    fn scan(project_dir: &Path, manifest: &ProjectManifest) -> Result<Self, InspectError> {
        let asset_root = AssetSourcePath::new(manifest.paths.assets.as_str()).map_err(|_| {
            Diagnostic::from(&ProjectCheckError::AssetDirectory(
                manifest.paths.assets.clone(),
            ))
        })?;
        let directory = DirAssetSource::new(project_dir).map_err(|source| {
            Diagnostic::from(&AssetScanError::Io {
                operation: "open project directory",
                path: project_dir.to_owned(),
                source,
            })
        })?;
        let scan =
            ProjectAssetDatabase::scan_read_only(&directory, std::slice::from_ref(&asset_root))
                .map_err(|error| Diagnostic::from(&error))?;
        Ok(Self {
            directory,
            scan,
            asset_root,
        })
    }

    fn record_for_id(&self, id: AssetId) -> Option<&AssetRecord> {
        self.scan
            .database
            .record_for_stable_id(StableAssetId::from_uuid(id.as_uuid()))
    }

    fn indexed_asset<'a>(&self, record: &'a AssetRecord) -> Option<IndexedAsset<'a>> {
        self.scan.byte_size(record.path())?;
        IndexedAsset::new(record)
    }

    fn resolve(&self, target: &str) -> Result<IndexedAsset<'_>, InspectError> {
        let id = target.parse::<AssetId>().ok();
        let record = if let Some(id) = id {
            self.record_for_id(id)
        } else {
            let target_path = AssetSourcePath::new(target).map_err(|error| {
                Diagnostic::error("nara.inspect.invalid_target", "assets", error.to_string())
                    .at_path(target)
            })?;
            self.scan
                .database
                .record_for_path(&target_path)
                .or_else(|| {
                    let relative = self.asset_root.joined(&target_path);
                    self.scan.database.record_for_path(&relative)
                })
        };
        record
            .and_then(|record| self.indexed_asset(record))
            .ok_or_else(|| {
                let mut diagnostic = Diagnostic::error(
                    "nara.inspect.asset_not_found",
                    "assets",
                    format!("no unambiguous asset matches {target:?}"),
                );
                diagnostic.asset_id = id;
                if id.is_none() {
                    diagnostic.path = Some(target.into());
                }
                let mut error = InspectError::from(diagnostic);
                error.diagnostics.extend(self.diagnostics());
                error
            })
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        self.scan.errors.iter().map(Diagnostic::from).collect()
    }

    fn source(&self) -> ProjectAssetSource<'_> {
        ProjectAssetSource::new(&self.directory, &self.scan.database)
    }
}

#[derive(Clone, Copy)]
struct IndexedAsset<'a> {
    record: &'a AssetRecord,
    meta: &'a AssetMeta,
    id: AssetId,
}

impl<'a> IndexedAsset<'a> {
    fn new(record: &'a AssetRecord) -> Option<Self> {
        Some(Self {
            record,
            meta: record.meta()?,
            id: AssetId::try_from(record.stable_id()).ok()?,
        })
    }

    fn path(&self) -> &str {
        self.record.path().as_str()
    }

    fn locate(&self, mut diagnostic: Diagnostic) -> Diagnostic {
        diagnostic.asset_id.get_or_insert(self.id);
        diagnostic
            .path
            .get_or_insert_with(|| self.path().to_owned());
        diagnostic
    }

    fn read(&self, source: &ProjectAssetSource<'_>, limit: u64) -> io::Result<Vec<u8>> {
        let file = source.open_verified_asset(self.id)?;
        let too_large = || {
            io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("asset exceeds {limit} bytes"),
            )
        };
        if file.metadata()?.len() > limit {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(too_large());
        }
        Ok(bytes)
    }
}

fn cached_schema(
    project_dir: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ComponentSchemaCatalog> {
    match read_schema_cache(project_dir) {
        Ok(catalog) => catalog,
        Err(error) => {
            diagnostics.push(Diagnostic::from(&error).at_path(SCHEMA_CACHE_PATH));
            None
        }
    }
}
