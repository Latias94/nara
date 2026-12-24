//! Baked scene provenance and the delivery freshness report shared by Cook and inspection.

mod fingerprint;

use nara_asset::cook::hash;
use std::fmt;

use nara_asset::{
    AssetProductRef, AssetRecord, AssetSourcePath, BAKED_SCENE_IMPORTER, ProjectAssetDatabase,
    SCENE_IMPORTER, cooked::MAX_NPAK_ENTRY_BYTES, source::ProjectAssetSource,
};
use nara_core::{AssetId, DocumentId, vfs::DirAssetSource};
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::cooked::{CookedScene, CookedSceneError};
use serde::Serialize;

use crate::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    source::{IndexedAsset, InspectError, baked_scene_settings},
};

pub use fingerprint::{BakeDependencies, BakeLightingMode, BakeRecipe, BakedSceneFreshness};
#[cfg(feature = "delivery")]
pub(crate) use fingerprint::{BakeDependency, BakeInput, StemResolution};

pub(crate) const BAKED_SCENE_IMPORT_VERSION: &str = "nara.baked-scene.nscn.v1";

/// The companion filename is hidden from ordinary asset discovery.
pub fn freshness_filename(baked: AssetId) -> String {
    format!(".{baked}.freshness.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "freshness", rename_all = "snake_case")]
pub enum SceneFreshness {
    Fresh,
    Stale {
        first_changed_dependency: String,
        reason: String,
    },
    Pinned,
    Unverified {
        reason: String,
    },
}

impl SceneFreshness {
    fn stale(path: impl ToString, reason: impl Into<String>) -> Self {
        Self::Stale {
            first_changed_dependency: path.to_string(),
            reason: reason.into(),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale { .. } => "stale",
            Self::Pinned => "pinned",
            Self::Unverified { .. } => "unverified",
        }
    }
}

/// Current source and baked file digests for one effective delivery entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeliveryScene {
    pub entry_uuid: AssetId,
    pub authored_scene_id: AssetId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authored_document_id: Option<DocumentId>,
    pub authored_scene_path: String,
    pub source_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baked_asset_id: Option<AssetId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baked_digest: Option<String>,
    /// Path from a delivery root to this transitive scene, including both endpoints.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dependency_chain: Vec<AssetProductRef>,
    #[serde(flatten)]
    pub freshness: SceneFreshness,
}

impl DeliveryScene {
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        let id = self.baked_asset_id?;
        let source = &self.authored_scene_path;
        let (code, severity, path, message) = match &self.freshness {
            SceneFreshness::Fresh => return None,
            SceneFreshness::Stale {
                first_changed_dependency,
                reason,
            } => (
                "nara.delivery.stale_baked_scene",
                DiagnosticSeverity::Error,
                first_changed_dependency,
                StaleBakedScene {
                    id,
                    authored_scene_path: source,
                    first_changed_dependency,
                    reason,
                }
                .to_string(),
            ),
            SceneFreshness::Pinned => (
                "nara.delivery.pinned_baked_scene",
                DiagnosticSeverity::Info,
                source,
                format!("Baked scene {id} for '{source}' is explicitly pinned."),
            ),
            SceneFreshness::Unverified { reason } => (
                "nara.delivery.unverified_baked_scene",
                DiagnosticSeverity::Warning,
                source,
                format!("Baked scene {id} for '{source}' is unverified ({reason})."),
            ),
        };
        let mut diagnostic = Diagnostic::new(code, severity, "scene", message).at_path(path);
        diagnostic.asset_id = Some(id);
        diagnostic.owner_path = Some(source.clone());
        #[cfg(feature = "delivery")]
        let diagnostic = diagnostic.with_dependency_chain(&self.dependency_chain);
        Some(diagnostic)
    }
}

enum BinaryAbiCompatibility {
    Compatible,
    CatalogUnavailable,
    Incompatible(FreshnessChange),
}

enum InputFreshness {
    Fresh,
    Changed(FreshnessChange),
    Unverified(String),
}

impl From<InputFreshness> for SceneFreshness {
    fn from(freshness: InputFreshness) -> Self {
        match freshness {
            InputFreshness::Fresh => Self::Fresh,
            InputFreshness::Changed(change) => change.into(),
            InputFreshness::Unverified(reason) => Self::Unverified { reason },
        }
    }
}

struct FreshnessChange {
    dependency: String,
    reason: String,
}

impl FreshnessChange {
    fn new(dependency: impl ToString, reason: impl Into<String>) -> Self {
        Self {
            dependency: dependency.to_string(),
            reason: reason.into(),
        }
    }
}

impl From<FreshnessChange> for SceneFreshness {
    fn from(change: FreshnessChange) -> Self {
        Self::Stale {
            first_changed_dependency: change.dependency,
            reason: change.reason,
        }
    }
}

pub(crate) struct StaleBakedScene<'a> {
    pub(crate) id: AssetId,
    pub(crate) authored_scene_path: &'a str,
    pub(crate) first_changed_dependency: &'a str,
    pub(crate) reason: &'a str,
}

impl fmt::Display for StaleBakedScene<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Baked scene {} for '{}' is stale. First changed dependency '{}' ({}). Re-cook the authored scene and re-bake.",
            self.id, self.authored_scene_path, self.first_changed_dependency, self.reason,
        )
    }
}

pub(crate) struct SceneFiles<'a> {
    directory: &'a DirAssetSource,
    database: &'a ProjectAssetDatabase,
    source: ProjectAssetSource<'a>,
}

#[cfg(feature = "delivery")]
pub(crate) struct BakeValidation<'a> {
    pub(crate) importers: &'a nara_asset::ImporterRegistry,
    pub(crate) target: &'a str,
    pub(crate) inspecting: bool,
}

impl<'a> SceneFiles<'a> {
    pub(crate) fn new(directory: &'a DirAssetSource, database: &'a ProjectAssetDatabase) -> Self {
        Self {
            directory,
            database,
            source: ProjectAssetSource::new(directory, database),
        }
    }

    pub(crate) fn delivery_scene(
        &self,
        asset: IndexedAsset<'_>,
        pinned: bool,
        catalog: Option<&ComponentSchemaCatalog>,
        stop: &mut dyn FnMut() -> bool,
        #[cfg(feature = "delivery")] live: BakeValidation<'_>,
    ) -> Result<DeliveryScene, InspectError> {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        if asset.meta().importer() != BAKED_SCENE_IMPORTER {
            let digest = self.digest(asset.id()).map_err(|error| {
                asset.locate(Diagnostic::error(
                    "nara.scene.read",
                    "scene",
                    error.to_string(),
                ))
            })?;
            return Ok(DeliveryScene {
                entry_uuid: asset.id(),
                authored_scene_id: asset.id(),
                authored_document_id: None,
                authored_scene_path: asset.path().into(),
                source_digest: Some(digest),
                baked_asset_id: None,
                baked_digest: None,
                dependency_chain: Vec::new(),
                freshness: SceneFreshness::Fresh,
            });
        }

        let invalid = |message| {
            asset.locate(Diagnostic::error(
                "nara.scene.baked_provenance",
                "scene",
                message,
            ))
        };
        let settings = baked_scene_settings(asset.meta(), asset.id()).map_err(invalid)?;
        let id = settings.authored_scene;
        let authored = self.database.record_for_stable_id(id).filter(|record| {
            record
                .meta()
                .is_some_and(|meta| meta.importer() == SCENE_IMPORTER)
        });
        let output = asset.read(&self.source, MAX_NPAK_ENTRY_BYTES as u64);
        let manifest = settings.freshness.then(|| {
            BakedSceneFreshness::read(self.directory.root(), asset.record().path(), asset.id())
        });
        let provenance = manifest.as_ref().and_then(|value| value.as_ref().ok());
        let mut report = DeliveryScene {
            entry_uuid: asset.id(),
            authored_scene_id: id,
            authored_document_id: provenance.map(|value| value.authored_document_id),
            authored_scene_path: provenance
                .map(|value| value.authored_scene_path.as_str())
                .or_else(|| authored.map(|record| record.path().as_str()))
                .unwrap_or(asset.path())
                .into(),
            source_digest: authored.and_then(|_| self.digest(id).ok()),
            baked_asset_id: Some(asset.id()),
            baked_digest: output
                .as_ref()
                .ok()
                .map(|bytes| hash::hash_bytes(bytes).to_hex().to_string()),
            dependency_chain: Vec::new(),
            freshness: SceneFreshness::Unverified {
                reason: "re-bake to record input and output digests".into(),
            },
        };
        report.freshness = match (output, manifest) {
            (Err(error), _) => SceneFreshness::stale(asset.path(), error.to_string()),
            (Ok(bytes), Some(Ok(manifest))) if manifest.authored_scene_id == id => {
                match check_binary_abi(
                    asset.path(),
                    &bytes,
                    report.baked_digest.as_deref(),
                    &manifest,
                    catalog,
                ) {
                    BinaryAbiCompatibility::Incompatible(issue) => issue.into(),
                    BinaryAbiCompatibility::CatalogUnavailable => SceneFreshness::Unverified {
                        reason: "the component schema catalog is unavailable".into(),
                    },
                    BinaryAbiCompatibility::Compatible if pinned || manifest.pinned => {
                        SceneFreshness::Pinned
                    }
                    BinaryAbiCompatibility::Compatible => manifest
                        .input_freshness(
                            self,
                            authored,
                            report.source_digest.as_deref(),
                            stop,
                            #[cfg(feature = "delivery")]
                            live,
                        )?
                        .into(),
                }
            }
            (Ok(_), None) => SceneFreshness::stale(
                asset.path(),
                "the sidecar declares no freshness manifest for the baked output",
            ),
            (Ok(_), Some(manifest)) => {
                let reason = manifest.err().map_or_else(
                    || "freshness manifest refers to another authored scene".into(),
                    |error| error.to_string(),
                );
                SceneFreshness::stale(
                    fingerprint::manifest_path(asset.record().path(), asset.id()),
                    reason,
                )
            }
        };
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        Ok(report)
    }

    fn digest(&self, id: AssetId) -> std::io::Result<String> {
        use std::io::{self, Read as _};

        let mut file = self.source.open_verified_asset(id)?;
        let limit = MAX_NPAK_ENTRY_BYTES as u64;
        let mut hash = hash::Hasher::new();
        if file.metadata()?.len() > limit
            || io::copy(&mut file.by_ref().take(limit + 1), &mut hash)? > limit
        {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "freshness input exceeds the product byte limit",
            ));
        }
        Ok(hash.finalize().to_hex().to_string())
    }

    fn record(&self, path: &AssetSourcePath) -> Option<&AssetRecord> {
        self.database.record_for_path(path)
    }
}

fn check_binary_abi(
    path: &str,
    bytes: &[u8],
    digest: Option<&str>,
    manifest: &BakedSceneFreshness,
    catalog: Option<&ComponentSchemaCatalog>,
) -> BinaryAbiCompatibility {
    if digest != Some(&manifest.baked_output_digest) {
        return BinaryAbiCompatibility::Incompatible(FreshnessChange::new(
            path,
            "baked output bytes changed",
        ));
    }
    let scene = match CookedScene::parse(bytes) {
        Ok(scene) => scene,
        Err(error) => {
            return BinaryAbiCompatibility::Incompatible(FreshnessChange::new(
                path,
                error.to_string(),
            ));
        }
    };
    let Some(catalog) = catalog else {
        return BinaryAbiCompatibility::CatalogUnavailable;
    };
    if let Some(component) = manifest.changed_component_schema(catalog) {
        return BinaryAbiCompatibility::Incompatible(FreshnessChange::new(
            component,
            "component Postcard schema changed or is missing from the catalog",
        ));
    }
    match scene.validate_component_schemas(catalog) {
        Ok(()) => BinaryAbiCompatibility::Compatible,
        Err(error) => {
            let location = match &error {
                CookedSceneError::CatalogSchemaMismatch { component } => component.as_str(),
                _ => path,
            };
            BinaryAbiCompatibility::Incompatible(FreshnessChange::new(location, error.to_string()))
        }
    }
}
