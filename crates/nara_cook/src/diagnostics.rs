//! Versioned diagnostic data shared by the CLI and read-only workflow APIs.

use std::{io, path::Path};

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

/// CLI failure classes in increasing exit-code order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum FailureKind {
    Domain = 1,
    Usage = 2,
    Tool = 3,
}

impl FailureKind {
    pub const fn exit_code(self) -> u8 {
        self as u8
    }

    pub fn from_diagnostics(diagnostics: &[Diagnostic]) -> Option<Self> {
        Self::from_diagnostics_with_policy(diagnostics, false)
    }

    pub fn from_diagnostics_with_policy(
        diagnostics: &[Diagnostic],
        deny_warnings: bool,
    ) -> Option<Self> {
        diagnostics
            .iter()
            .filter_map(|diagnostic| diagnostic.failure_kind_with_policy(deny_warnings))
            .max()
    }
}

pub fn import_tool_error(error: &nara_asset::ImportError) -> bool {
    use std::error::Error;

    match error {
        ImportError::UnknownImporter(_)
        | ImportError::NoProjectSource
        | ImportError::NoDependencySource(_) => true,
        ImportError::ResolveDependency { source, .. }
        | ImportError::ReadDependency { source, .. } => is_import_io_failure(source),
        ImportError::Adapter(source) => {
            let mut cause: &dyn Error = source.as_ref();
            loop {
                if let Some(error) = cause.downcast_ref::<io::Error>() {
                    return is_import_io_failure(error);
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

pub(crate) fn is_import_io_failure(error: &io::Error) -> bool {
    // Asset source adapters also use io::Error to report invalid authored data and limits.
    !matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::FileTooLarge
    )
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
    diagnostics_ok_with_policy(diagnostics, false)
}

/// Evaluates pass/fail with optional `--deny-warnings` escalation.
#[must_use]
pub fn diagnostics_ok_with_policy(diagnostics: &[Diagnostic], deny_warnings: bool) -> bool {
    diagnostics.iter().all(|entry| {
        entry.severity != DiagnosticSeverity::Error
            && (!deny_warnings || entry.severity != DiagnosticSeverity::Warning)
    })
}

/// Compiler-grade source span attached to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DiagnosticSpan {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Rustc/Clippy-aligned confidence level for automated `--fix` application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Applicability {
    MachineApplicable,
    MaybeIncorrect,
    HasPlaceholders,
}

/// Deterministically orders diagnostics by `(severity DESC, path, line, col, code)` and deduplicates.
pub fn sort_and_dedup_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.message.cmp(&b.message))
    });
    diagnostics.dedup();
}

/// Truncates a sorted diagnostic list to `max_items` and returns the suppressed count.
pub fn cap_diagnostics(diagnostics: &mut Vec<Diagnostic>, max_items: usize) -> usize {
    if diagnostics.len() <= max_items {
        return 0;
    }
    let suppressed = diagnostics.len() - max_items;
    diagnostics.truncate(max_items);
    suppressed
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_chain: Vec<AssetProductRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<DocumentId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<EntityUuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_id: Option<ComponentTypeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_span: Option<DiagnosticSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary_spans: Vec<DiagnosticSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicability: Option<Applicability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_replacement: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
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
            dependency_chain: Vec::new(),
            document_id: None,
            entity_id: None,
            component_id: None,
            slot: None,
            node_id: None,
            port: None,
            line: None,
            column: None,
            primary_span: None,
            secondary_spans: Vec::new(),
            applicability: None,
            suggested_replacement: None,
            suggested_command: None,
            help: None,
            doc_ref: None,
            notes: Vec::new(),
        }
    }

    pub fn error(code: &str, stage: &str, message: impl Into<String>) -> Self {
        Self::new(code, DiagnosticSeverity::Error, stage, message)
    }

    pub fn warning(code: &str, stage: &str, message: impl Into<String>) -> Self {
        Self::new(code, DiagnosticSeverity::Warning, stage, message)
    }

    pub fn at_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_primary_span(mut self, span: DiagnosticSpan) -> Self {
        if self.path.is_none() {
            self.path = Some(span.path.clone());
        }
        if self.line.is_none() {
            self.line = span.line;
        }
        if self.column.is_none() {
            self.column = span.column;
        }
        self.primary_span = Some(span);
        self
    }

    pub fn with_secondary_span(mut self, span: DiagnosticSpan) -> Self {
        self.secondary_spans.push(span);
        self
    }

    pub fn with_fix(
        mut self,
        applicability: Applicability,
        replacement: impl Into<String>,
    ) -> Self {
        self.applicability = Some(applicability);
        self.suggested_replacement = Some(replacement.into());
        self
    }

    pub fn with_suggested_command(mut self, command: impl Into<String>) -> Self {
        self.suggested_command = Some(command.into());
        self
    }

    pub fn with_doc_ref(mut self, doc_ref: impl Into<String>) -> Self {
        self.doc_ref = Some(doc_ref.into());
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn with_dependency_chain(mut self, chain: &[AssetProductRef]) -> Self {
        if chain.len() > 1 {
            self.dependency_chain = chain.to_vec();
            self.product_ref = self.product_ref.or_else(|| chain.last().copied());
            self.owner_ref = self
                .owner_ref
                .or_else(|| chain.get(chain.len() - 2).copied());
            self.message.push_str(&format!(
                " Delivery dependency chain: {}.",
                crate::delivery::dependency_chain(chain)
            ));
        }
        self
    }

    fn failure_kind_with_policy(&self, deny_warnings: bool) -> Option<FailureKind> {
        if self.severity == DiagnosticSeverity::Warning && deny_warnings {
            return Some(FailureKind::Domain);
        }
        if self.severity != DiagnosticSeverity::Error {
            return None;
        }
        Some(match self.code.as_str() {
            "nara.cli.invalid_arguments"
            | "nara.verify.invalid_arguments"
            | "nara.shot.invalid_arguments" => FailureKind::Usage,
            "nara.verify.gameplay_untrusted"
            | "nara.verify.helper_untrusted"
            | "nara.replay.untrusted_project"
            | "nara.build.untrusted_project"
            | "nara.schema.untrusted_project"
            | "nara.manifest.untrusted_external_tool"
            | "nara.mcp.trust_required"
            | "nara.mcp.editor_ipc_disabled"
            | "nara.probe.resource_limit"
            | "nara.probe.worker_failed"
            | "nara.probe.worker_timeout"
            | "nara.manifest.read"
            | "nara.assets.io"
            | "nara.scene.read"
            | "nara.spatial.navmesh_read"
            | "nara.spatial.navmesh_dependency_read"
            | "nara.spatial.collision_asset_read"
            | "nara.spatial.query_read"
            | "nara.inspect.baozi_unavailable"
            | "nara.import.baozi_unavailable"
            | "nara.import.unknown_importer"
            | "nara.import.dependency_unavailable"
            | "nara.import.dependency_io"
            | "nara.import.read_dependency"
            | "nara.import.read_source"
            | "nara.build.io"
            | "nara.build.interrupted"
            | "nara.build.incomplete"
            | "nara.build.missing_executable"
            | "nara.build.ambiguous_executable"
            | "nara.build.relative_executable"
            | "nara.build.metadata"
            | "nara.build.rustc_version"
            | "nara.build.artifact_outside_directory"
            | "nara.schema.producer_io"
            | "nara.schema.producer_failed"
            | "nara.schema.cache_io"
            | "nara.schema.interrupted"
            | "nara.delivery.interrupted"
            | "nara.delivery.io"
            | "nara.delivery.missing_web_target"
            | "nara.delivery.missing_wasm_bindgen"
            | "nara.delivery.wasm_bindgen_version"
            | "nara.delivery.web_tool_io"
            | "nara.delivery.web_tool_failed"
            | "nara.delivery.invalid_wasm_artifact"
            | "nara.delivery.incomplete_web_bundle"
            | "nara.delivery.invalid_web_bundle"
            | "nara.inspect.cancelled"
            | "nara.bake_lighting.worker"
            | "nara.bake_lighting.interrupted"
            | "nara.bake_lighting.io"
            | "nara.replay.interrupted"
            | "nara.replay.log_read"
            | "nara.replay.invalid_report"
            | "nara.replay.probe_failed"
            | "nara.replay.probe_timeout"
            | "nara.mcp.cancelled"
            | "nara.mcp.timeout"
            | "nara.mcp.cook_timeout"
            | "nara.replay.wasm_runner_failed"
            | "nara.shot.helper_missing"
            | "nara.shot.helper_failed"
            | "nara.shot.helper_version_mismatch"
            | "nara.shot.helper_timeout"
            | "nara.shot.invalid_helper_report"
            | "nara.shot.library_search_failed"
            | "nara.shot.gpu_failed"
            | "nara.shot.interrupted"
            | "nara.verify.archive_read"
            | "nara.verify.budget_config_read"
            | "nara.verify.budget_report_read"
            | "nara.verify.budget_helper_io"
            | "nara.verify.budget_helper_failed"
            | "nara.verify.budget_helper_timeout"
            | "nara.verify.budget_trace_write"
            | "nara.verify.capture_output"
            | "nara.verify.capture_unavailable"
            | "nara.verify.metric_unavailable"
            | "nara.verify.interrupted" => FailureKind::Tool,
            _ => FailureKind::Domain,
        })
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl From<&ProjectCheckError> for Diagnostic {
    fn from(error: &ProjectCheckError) -> Self {
        let message = error.to_string();
        match error {
            ProjectCheckError::Cancelled(_) => Self::error(
                "nara.inspect.cancelled",
                "assets",
                "Inspection was cancelled",
            ),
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
            #[cfg(feature = "delivery")]
            ProjectCheckError::ExternalTool(error) => {
                let code = match error {
                    crate::external_importer::ExternalToolError::UntrustedExternalTool => {
                        "nara.manifest.untrusted_external_tool"
                    }
                    _ => "nara.manifest.external_importers",
                };
                Self::error(code, "manifest", message).at_path("nara.toml")
            }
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
        if code == "duplicate_asset_id" {
            diagnostic.applicability = Some(Applicability::MaybeIncorrect);
            diagnostic.help = Some("Confirm the original and mint a fresh UUID for each copy. Use nara asset cp for future copies.".into());
            diagnostic.suggested_command = Some("nara asset cp <original> <new-path>".into());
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
            BuildError::RustcVersionFailed(_) => ("rustc_version", None),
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
#[cfg(feature = "delivery")]
pub use delivery::extract_delivery_diagnostics;
#[cfg(feature = "baozi-importer")]
mod model;

/// Extracts every structured diagnostic from an [`ImportError`], expanding multi-diagnostic
/// compiler failures (such as Fret single-pass checks) instead of collapsing them to one message.
pub fn extract_import_diagnostics(error: &ImportError) -> Vec<Diagnostic> {
    #[cfg(all(not(target_family = "wasm"), feature = "ai"))]
    if let ImportError::Adapter(source) = error
        && let Some(report) = source.downcast_ref::<crate::ai::AiDiagnostics>()
    {
        return report.0.clone();
    }
    #[cfg(feature = "delivery")]
    if let ImportError::Adapter(source) = error
        && let Some(fret) = source.downcast_ref::<nara_ui::authoring::FretCompileDiagnosticsError>()
        && !fret.diagnostics.is_empty()
    {
        let mut out = Vec::with_capacity(fret.diagnostics.len() + 1);
        if import_tool_error(error) {
            out.push(Diagnostic::from(error));
        }
        out.extend(fret.diagnostics.iter().map(|entry| {
            let severity = match entry.severity {
                nara_ui::authoring::FretDiagnosticSeverity::Error => DiagnosticSeverity::Error,
                nara_ui::authoring::FretDiagnosticSeverity::Warning => DiagnosticSeverity::Warning,
            };
            let mut diag = Diagnostic::new(
                format!("nara.ui.fret.{}", entry.code),
                severity,
                "ui",
                entry.message.clone(),
            )
            .with_primary_span(DiagnosticSpan {
                path: entry.path.clone(),
                line: entry.line,
                column: entry.column,
                end_line: entry.end_line,
                end_column: entry.end_column,
                label: None,
            })
            .with_doc_ref("nara find fret");
            if let Some(suggestion) = &entry.suggestion {
                diag = diag.with_fix(Applicability::MaybeIncorrect, suggestion.clone());
            }
            diag
        }));
        return out;
    }
    vec![Diagnostic::from(error)]
}

#[cfg(feature = "3d")]
impl From<&crate::graphs::GraphDiagnostic> for Diagnostic {
    fn from(graph: &crate::graphs::GraphDiagnostic) -> Self {
        let mut d = Self::error(&graph.code, graph.stage, &graph.message).with_primary_span(
            DiagnosticSpan {
                path: graph.asset.clone(),
                line: None,
                column: None,
                end_line: None,
                end_column: None,
                label: graph
                    .node_id
                    .as_ref()
                    .map(|id| format!("node {id} / {}", graph.port.as_deref().unwrap_or("output"))),
            },
        );
        d.node_id = graph.node_id.clone();
        d.port = graph.port.clone();
        d.help = Some(graph.suggestion.into());
        d
    }
}
impl From<&ImportError> for Diagnostic {
    fn from(error: &ImportError) -> Self {
        #[cfg(feature = "3d")]
        if let ImportError::Adapter(source) = error
            && let Some(graph) = source.downcast_ref::<crate::graphs::GraphDiagnostic>()
        {
            return Self::from(graph);
        }
        let code = match error {
            ImportError::UnknownImporter(_) => "unknown_importer",
            ImportError::SourceTooLarge { .. } => "source_too_large",
            ImportError::ResolveDependency { .. } if import_tool_error(error) => "dependency_io",
            ImportError::ResolveDependency { .. } => "resolve_dependency",
            ImportError::ReadDependency { .. } if import_tool_error(error) => "read_dependency",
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
