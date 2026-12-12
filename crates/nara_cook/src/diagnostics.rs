//! Versioned diagnostic data shared by the CLI and read-only workflow APIs.

use std::path::Path;

use nara_asset::{
    AssetDatabaseError, AssetMetaError, AssetProductRef, AssetScanError, ImportError,
};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::ComponentTypeId;
use nara_scene::authoring::{SceneDocumentError, prefab::PrefabError};
use serde::{Deserialize, Serialize};

use crate::cargo::{BuildDiagnostic, BuildError};
use crate::{project::ProjectCheckError, schema::SchemaCacheError};

pub const DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;

pub fn import_tool_error(error: &nara_asset::ImportError) -> bool {
    use nara_asset::ImportError;
    use std::{error::Error, io};

    match error {
        ImportError::UnknownImporter(_)
        | ImportError::NoProjectSource
        | ImportError::NoDependencySource(_)
        | ImportError::ReadDependency { .. } => true,
        ImportError::ResolveDependency { source, .. } => {
            source.kind() != io::ErrorKind::InvalidInput
        }
        ImportError::Adapter(source) => {
            let mut cause: &dyn Error = source.as_ref();
            loop {
                if cause.is::<io::Error>() {
                    return true;
                }
                let Some(next) = cause.source() else {
                    return false;
                };
                cause = next;
            }
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

/// A report succeeds only when its complete diagnostic list contains no errors.
#[must_use]
pub fn diagnostics_ok(diagnostics: &[Diagnostic]) -> bool {
    diagnostics
        .iter()
        .all(|entry| entry.severity != DiagnosticSeverity::Error)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub stage: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_ref: Option<AssetProductRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_ref: Option<AssetProductRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<DocumentId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<EntityUuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_id: Option<ComponentTypeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}

impl Diagnostic {
    pub fn new(
        code: impl Into<String>,
        severity: DiagnosticSeverity,
        stage: &str,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            severity,
            stage: stage.into(),
            message: message.into(),
            path: None,
            asset_id: None,
            product_ref: None,
            owner_ref: None,
            owner_path: None,
            document_id: None,
            entity_id: None,
            component_id: None,
            slot: None,
            line: None,
            column: None,
        }
    }

    pub fn error(code: &str, stage: &str, message: impl Into<String>) -> Self {
        Self::new(code, DiagnosticSeverity::Error, stage, message)
    }

    pub fn at_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl From<&ProjectCheckError> for Diagnostic {
    fn from(error: &ProjectCheckError) -> Self {
        let message = error.to_string();
        match error {
            ProjectCheckError::Read { path, .. } => {
                Self::error("nara.manifest.read", "manifest", message).at_path(path_text(path))
            }
            ProjectCheckError::Parse {
                path, line_column, ..
            } => {
                let mut diagnostic = Self::error("nara.manifest.parse", "manifest", message)
                    .at_path(path_text(path));
                if let Some((line, column)) = line_column {
                    diagnostic.line = Some(*line);
                    diagnostic.column = Some(*column);
                }
                diagnostic
            }
            ProjectCheckError::AssetDirectory(path) => {
                Self::error("nara.manifest.asset_directory", "manifest", message).at_path(path)
            }
            ProjectCheckError::UnknownDeliveryAsset { .. } => {
                Self::error("nara.manifest.unknown_delivery_asset", "manifest", message)
                    .at_path("nara.toml")
            }
            ProjectCheckError::AmbiguousDeliveryPath { .. } => {
                Self::error("nara.manifest.ambiguous_delivery_path", "manifest", message)
                    .at_path("nara.toml")
            }
            ProjectCheckError::Assets(error) => Self::from(error),
            ProjectCheckError::Import(error) => Self::from(error),
        }
    }
}

impl From<&AssetScanError> for Diagnostic {
    fn from(error: &AssetScanError) -> Self {
        let mut asset_id = None;
        let mut owner_path = None;
        let mut position = None;
        let (code, path) = match error {
            AssetScanError::Io { path, .. } => ("io", Some(path_text(path))),
            AssetScanError::InvalidEntry { path, .. } => ("invalid_entry", Some(path_text(path))),
            AssetScanError::MissingSidecar { path } => ("missing_sidecar", Some(path.to_string())),
            AssetScanError::AmbiguousImporter { path, .. } => {
                ("ambiguous_importer", Some(path.to_string()))
            }
            AssetScanError::UnsupportedDiscovery { path, .. } => {
                ("unsupported_discovery", Some(path.to_string()))
            }
            AssetScanError::OrphanSidecar { path } => ("orphan_sidecar", Some(path.to_string())),
            AssetScanError::InvalidSidecar { path, source } => {
                if let AssetMetaError::Ron(source) = source {
                    position = Some((source.span.start.line, source.span.start.col));
                }
                ("invalid_sidecar", Some(path.to_string()))
            }
            AssetScanError::Database(error) => match error {
                AssetDatabaseError::DuplicateStableId {
                    stable_id,
                    existing_path,
                    new_path,
                } => {
                    asset_id = Some(*stable_id);
                    owner_path = Some(existing_path.to_string());
                    ("duplicate_asset_id", Some(new_path.to_string()))
                }
                AssetDatabaseError::CaseInsensitivePathCollision {
                    existing_path,
                    new_path,
                } => {
                    owner_path = Some(existing_path.to_string());
                    ("case_collision", Some(new_path.to_string()))
                }
                AssetDatabaseError::DuplicatePath { path } => {
                    ("duplicate_path", Some(path.to_string()))
                }
                AssetDatabaseError::UnknownPath(path) => ("unknown_path", Some(path.to_string())),
                AssetDatabaseError::UnknownStableId(id) => {
                    asset_id = Some(*id);
                    ("unknown_asset_id", None)
                }
            },
            _ => ("scan_failed", None),
        };
        let mut diagnostic = Self::new(
            format!("nara.assets.{code}"),
            DiagnosticSeverity::Error,
            "assets",
            error.to_string(),
        );
        if let AssetScanError::AmbiguousImporter { suffix, .. } = error {
            diagnostic
                .message
                .push_str(&crate::tabular::missing_sidecar_examples(suffix));
        }
        diagnostic.path = path;
        diagnostic.asset_id = asset_id;
        diagnostic.owner_path = owner_path;
        if let Some((line, column)) = position {
            diagnostic.line = Some(line);
            diagnostic.column = Some(column);
        }
        diagnostic
    }
}

impl From<&SchemaCacheError> for Diagnostic {
    fn from(error: &SchemaCacheError) -> Self {
        let code = match error {
            SchemaCacheError::UntrustedProject => "untrusted_project",
            SchemaCacheError::WrongBinary => "wrong_binary",
            SchemaCacheError::Build(error) => return Self::from(error),
            SchemaCacheError::ProducerIo(_) => "producer_io",
            SchemaCacheError::ProducerFailed(_) => "producer_failed",
            SchemaCacheError::Interrupted => "interrupted",
            SchemaCacheError::TooLarge { .. } => "catalog_too_large",
            SchemaCacheError::InvalidCatalog(_) => "invalid_catalog",
            SchemaCacheError::Project(error) => return Self::from(error),
            SchemaCacheError::Schema(_) => "schema",
            SchemaCacheError::BitmaskLabels(_) => "bitmask_labels",
            SchemaCacheError::CacheIo(_) => "cache_io",
        };
        let mut diagnostic = Self::new(
            format!("nara.schema.{code}"),
            DiagnosticSeverity::Error,
            "schema",
            error.to_string(),
        );
        if matches!(error, SchemaCacheError::BitmaskLabels(_)) {
            diagnostic.path = Some("nara.toml".into());
        }
        if let SchemaCacheError::InvalidCatalog(nara_reflect::ComponentCatalogFileError::Json(
            source,
        )) = error
        {
            diagnostic.line = Some(source.line()).filter(|&line| line != 0);
            diagnostic.column = Some(source.column()).filter(|&column| column != 0);
        }
        diagnostic
    }
}

impl From<&BuildDiagnostic> for Diagnostic {
    fn from(diagnostic: &BuildDiagnostic) -> Self {
        let nara_core::Diagnostic {
            severity,
            code,
            message,
            location,
        } = diagnostic.diagnostic();
        let (severity, stable_code) = match severity {
            nara_core::DiagnosticSeverity::Error => {
                (DiagnosticSeverity::Error, "nara.build.compiler_error")
            }
            nara_core::DiagnosticSeverity::Warning => {
                (DiagnosticSeverity::Warning, "nara.build.compiler_warning")
            }
            nara_core::DiagnosticSeverity::Info => {
                (DiagnosticSeverity::Info, "nara.build.compiler_note")
            }
        };
        let message = match code {
            Some(code) => format!("[{code}] {message}"),
            None => message,
        };
        let mut diagnostic = Self::new(stable_code, severity, "build", message);
        if let Some(location) = location {
            diagnostic.path = Some(path_text(&location.path));
            if let Some((line, column)) = location.line_column {
                diagnostic.line = Some(line.get() as usize);
                diagnostic.column = Some(column.get() as usize);
            }
        }
        diagnostic
    }
}

pub fn collect_build_diagnostics(diagnostic: &BuildDiagnostic, diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.push(Diagnostic::from(diagnostic));
    for child in &diagnostic.children {
        collect_build_diagnostics(child, diagnostics);
    }
}

impl From<&BuildError> for Diagnostic {
    fn from(error: &BuildError) -> Self {
        let (code, path) = match error {
            BuildError::UntrustedProject => ("untrusted_project", None),
            BuildError::ManifestOutsideProject => ("manifest_outside_project", None),
            BuildError::Io(_) => ("io", None),
            BuildError::Failed(_) => ("failed", None),
            BuildError::Interrupted => ("interrupted", None),
            BuildError::Incomplete => ("incomplete", None),
            BuildError::MissingExecutable(_) => ("missing_executable", None),
            BuildError::AmbiguousExecutable(_) => ("ambiguous_executable", None),
            BuildError::RelativeExecutable(path) => ("relative_executable", Some(path)),
            BuildError::MetadataFailed(_) | BuildError::Metadata(_) => ("metadata", None),
            BuildError::ArtifactOutsideDirectory(path) => {
                ("artifact_outside_directory", Some(path))
            }
        };
        let mut diagnostic = Self::new(
            format!("nara.build.{code}"),
            DiagnosticSeverity::Error,
            "build",
            error.to_string(),
        );
        diagnostic.path = path.map(|path| path_text(path));
        diagnostic
    }
}

impl From<&SceneDocumentError> for Diagnostic {
    fn from(error: &SceneDocumentError) -> Self {
        use SceneDocumentError as Scene;

        let mut diagnostic = Self::error("nara.scene.invalid_document", "scene", error.to_string());
        match error {
            Scene::Io { path, .. } => {
                diagnostic.code = "nara.scene.read".into();
                diagnostic.path = Some(path_text(path));
            }
            Scene::Parse(source) => {
                diagnostic.code = "nara.scene.parse".into();
                diagnostic.line = Some(source.span.start.line);
                diagnostic.column = Some(source.span.start.col);
            }
            Scene::InvalidComponentVersion { entity, component }
            | Scene::OrphanComponentVersion { entity, component }
            | Scene::DuplicateRemovedComponent { entity, component }
            | Scene::UnknownComponentIdMismatch {
                entity, component, ..
            }
            | Scene::MissingComponentSchema {
                entity, component, ..
            }
            | Scene::InvalidComponentValue {
                entity, component, ..
            } => {
                diagnostic.entity_id = Some(*entity);
                diagnostic.component_id = Some(component.clone());
            }
            Scene::DuplicateEntity { entity }
            | Scene::MissingParent { entity, .. }
            | Scene::HierarchyCycle { entity }
            | Scene::OrphanPrefabEdits { entity }
            | Scene::InvalidPrefabReference { entity, .. }
            | Scene::InvalidComponentId { entity, .. } => diagnostic.entity_id = Some(*entity),
            Scene::DuplicateSchema { component } => {
                diagnostic.component_id = Some(component.clone())
            }
            _ => {}
        }
        diagnostic
    }
}

impl From<&PrefabError> for Diagnostic {
    fn from(error: &PrefabError) -> Self {
        let (code, asset_id) = match error {
            PrefabError::Load { asset, .. } => ("nara.scene.prefab_load", Some(*asset)),
            PrefabError::Cycle { chain } => ("nara.scene.prefab_cycle", chain.last().copied()),
            PrefabError::InvalidRootCount { asset, .. }
            | PrefabError::FlattenedPrefab { asset }
            | PrefabError::DepthLimit { asset, .. } => {
                ("nara.scene.prefab_expansion", Some(*asset))
            }
            PrefabError::InvalidDocument(error) => {
                let mut diagnostic = Self::from(&error.source);
                diagnostic.document_id = Some(error.document);
                return diagnostic;
            }
            _ => ("nara.scene.prefab_expansion", None),
        };
        let mut diagnostic = Self::error(code, "scene", error.to_string());
        diagnostic.asset_id = asset_id;
        match error {
            PrefabError::EntityCollision { entity } => diagnostic.entity_id = Some(*entity),
            PrefabError::InvalidDerivedId { instance, .. }
            | PrefabError::Override { instance, .. } => {
                diagnostic.entity_id = Some(*instance);
            }
            PrefabError::DuplicateComponent {
                instance,
                component,
            }
            | PrefabError::AddRemoveConflict {
                instance,
                component,
            } => {
                diagnostic.entity_id = Some(*instance);
                diagnostic.component_id = Some(component.clone());
            }
            _ => {}
        }
        diagnostic
    }
}

#[cfg(feature = "delivery")]
mod delivery;
#[cfg(feature = "baozi-importer")]
mod model;

impl From<&ImportError> for Diagnostic {
    fn from(error: &ImportError) -> Self {
        let code = match error {
            ImportError::UnknownImporter(_) => "unknown_importer",
            ImportError::SourceTooLarge { .. } => "source_too_large",
            ImportError::ResolveDependency { .. } if import_tool_error(error) => "dependency_io",
            ImportError::ResolveDependency { .. } => "resolve_dependency",
            ImportError::ReadDependency { .. } => "read_dependency",
            ImportError::NoProjectSource | ImportError::NoDependencySource(_) => {
                "dependency_unavailable"
            }
            ImportError::Adapter(_) if import_tool_error(error) => "dependency_io",
            _ => "failed",
        };
        let mut diagnostic = Self::new(
            format!("nara.import.{code}"),
            DiagnosticSeverity::Error,
            "import",
            error.to_string(),
        );
        match error {
            ImportError::ResolveDependency { path, .. } => diagnostic.path = Some(path.clone()),
            ImportError::ReadDependency { id, .. } => diagnostic.asset_id = Some(*id),
            _ => {}
        }
        diagnostic
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compiler_errors_keep_positions_and_omit_unknown_identities() {
        let compiler: BuildDiagnostic = serde_json::from_value(json!({
            "level": "error",
            "code": {"code": "E0308"},
            "message": "mismatched types",
            "spans": [{
                "file_name": "src/main.rs", "line_start": 4, "line_end": 4,
                "column_start": 5, "column_end": 6, "is_primary": true,
            }],
            "children": [],
        }))
        .unwrap();
        let diagnostic = Diagnostic::from(&compiler);
        let payload = json!({
            "code": "nara.build.compiler_error", "severity": "error", "stage": "build",
            "message": "[E0308] mismatched types", "path": "src/main.rs", "line": 4, "column": 5,
        });
        assert_eq!(serde_json::to_value(&diagnostic).unwrap(), payload);
        assert_eq!(
            serde_json::from_value::<Diagnostic>(payload).unwrap(),
            diagnostic
        );
    }
}
