//! Baked scene provenance and the delivery freshness report shared by Cook and inspection.

mod fingerprint;

use std::fmt;

use nara_asset::{
    AssetRecord, AssetSourcePath, BAKED_SCENE_IMPORTER, ProjectAssetDatabase, SCENE_IMPORTER,
    cooked::MAX_NPAK_ENTRY_BYTES, source::ProjectAssetSource,
};
use nara_core::{AssetId, DocumentId, vfs::DirAssetSource};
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
        Some(diagnostic)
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
            "Baked scene {} for '{}' is stale. First changed dependency '{}' ({}). Re-cook the authored scene and re-bake, or explicitly pin an intact snapshot in [delivery].pinned_baked_scenes.",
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
    pub(crate) catalog: Option<&'a nara_reflect::ComponentSchemaCatalog>,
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
        #[cfg(feature = "delivery")] live: BakeValidation<'_>,
    ) -> Result<DeliveryScene, InspectError> {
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
        let output = self.digest(asset.id());
        let manifest = settings.freshness.then(|| {
            BakedSceneFreshness::read(self.directory.root(), asset.record().path(), asset.id())
        });
        if !settings.freshness && authored.is_none() {
            return Err(invalid(format!(
                "baked scene refers to missing or invalid authored scene {id}"
            ))
            .into());
        }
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
            baked_digest: output.as_ref().ok().cloned(),
            freshness: SceneFreshness::Unverified {
                reason: "re-bake to record input and output digests".into(),
            },
        };
        report.freshness = match (output, manifest) {
            (Err(error), _) => SceneFreshness::stale(asset.path(), error.to_string()),
            (Ok(_), None) => return Ok(report),
            (Ok(digest), Some(Ok(manifest))) if manifest.authored_scene_id == id => {
                if manifest.baked_output_digest != digest {
                    SceneFreshness::stale(asset.path(), "baked output bytes changed")
                } else if pinned || manifest.pinned {
                    SceneFreshness::Pinned
                } else {
                    manifest
                        .changed_input(self, authored, report.source_digest.as_deref())
                        .unwrap_or_else(|| {
                            #[cfg(feature = "delivery")]
                            {
                                manifest.verify_environment(self, live)
                            }
                            #[cfg(not(feature = "delivery"))]
                            {
                                SceneFreshness::Unverified {
                                    reason: "Cook importers and Postcard schemas are unavailable"
                                        .into(),
                                }
                            }
                        })
                }
            }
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
        Ok(report)
    }

    fn digest(&self, id: AssetId) -> std::io::Result<String> {
        use std::io::{self, Read as _};

        let mut file = self.source.open_verified_asset(id)?;
        let limit = MAX_NPAK_ENTRY_BYTES as u64;
        let mut hash = blake3::Hasher::new();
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
