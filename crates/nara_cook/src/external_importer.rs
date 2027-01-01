//! Trusted, process-isolated custom importers. Tools run with the user's privileges.
//! They must declare every companion read for verified NIC1 reuse.
//!
//! `[plugins.external_importers]` contains `tools = [{ tool_id = ..., ... }]`.
//! Executables resolve relative to the project, are hashed and frozen into a private
//! host-managed snapshot before registration, and execute from that snapshot in a private
//! per-import directory.
use crate::{
    diagnostics::Diagnostic,
    process::{ProjectTrust, ToolWaitError, exchange_tool_frame},
};
use nara_asset::{
    AssetImporter, AssetProductRef, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    NpakEntryKind, cook::hash,
};
use nara_core::{
    fs::{CanonicalPath, SafeDir},
    vfs::{VfsPath, read_bounded},
};
use nara_dev_protocol::external_tool::{
    EXTERNAL_IMPORTER_PROTOCOL_VERSION, ExternalImporterRequest, ExternalImporterResponse,
    ExternalToolSpec, MAX_EXTERNAL_FRAME_BYTES,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

mod companions;
mod executable;
pub(crate) mod response;
mod staging;
use companions::capture_pre_spawn_companions;
use executable::{VerifiedExecutableSnapshot, compute_cache_fingerprint};
pub(crate) use executable::{fingerprint_manifest_specs, fingerprint_selected_specs};

const MAX_BUNDLE: usize = 256 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalImporterFingerprint {
    pub(crate) cache_fingerprint: String,
    pub(crate) binary_blake3: String,
    pub(crate) spec: ExternalToolSpec,
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalToolError {
    #[error("external importers require explicit project trust (--trusted)")]
    UntrustedExternalTool,
    #[error(
        "external importer '{tool_id}' binary BLAKE3 mismatch: expected {expected}, found {actual}"
    )]
    BinaryDigestMismatch {
        tool_id: String,
        expected: String,
        actual: String,
    },
    #[error("invalid external importer product kind '{kind}': {reason}")]
    InvalidProductKind { kind: String, reason: &'static str },
    #[error("external importer emitted invalid {kind} payload for product {product}: {reason}")]
    InvalidProductPayload {
        kind: NpakEntryKind,
        product: AssetProductRef,
        reason: String,
    },
    #[error("invalid external importer: {0}")]
    Invalid(String),
    #[error("external tool failed ({status}): {stderr}")]
    Exit {
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error("external importer reported failure: {0:?}")]
    Rejected(Vec<Diagnostic>),
    #[error(transparent)]
    Process(#[from] ToolWaitError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("external importer JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Import(#[from] ImportError),
}

/// Walk validated components beneath an open root without reopening any path by name.
fn relative_parent<'a>(
    root: &SafeDir,
    path: &'a VfsPath,
) -> io::Result<(Option<SafeDir>, &'a str)> {
    let (parents, name) = path
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", path.as_str()));
    let mut dir = None;
    for part in parents.split_terminator('/') {
        dir = Some(dir.as_ref().unwrap_or(root).open_dir(part)?);
    }
    Ok((dir, name))
}

fn valid(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

#[derive(Clone, Default)]
pub(crate) struct ToolRun {
    pub(crate) bridges: BTreeMap<String, Arc<ExternalImporterBridge>>,
    pub(crate) fingerprints: BTreeMap<String, ExternalImporterFingerprint>,
    diagnostics: ToolDiagnostics,
}
impl ToolRun {
    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics.snapshot()
    }
}

#[derive(Clone, Default)]
struct ToolDiagnostics(Arc<Mutex<Vec<Diagnostic>>>);

impl ToolDiagnostics {
    fn append(&self, messages: Vec<Diagnostic>) -> Result<(), ExternalToolError> {
        let mut diagnostics = self
            .0
            .lock()
            .map_err(|_| ExternalToolError::Invalid("tool diagnostics lock poisoned".into()))?;
        if diagnostics.len() + messages.len() > 4096 {
            return Err(ExternalToolError::Invalid(
                "too many tool diagnostics in one session".into(),
            ));
        }
        diagnostics.extend(messages);
        Ok(())
    }

    fn snapshot(&self) -> Vec<Diagnostic> {
        // A panic may have left a partial batch. Keep the session poisoned so that
        // later writes fail and every reader sees the same explicit failure.
        let mut messages = match self.0.lock() {
            Ok(messages) => messages.clone(),
            Err(_) => {
                return vec![Diagnostic::error(
                    "external_importer.diagnostics_poisoned",
                    "import",
                    "tool diagnostics lock poisoned, discarded incomplete diagnostics",
                )];
            }
        };
        // Cloned bridges can finish in any order. Sort only the returned snapshot.
        messages.sort_unstable();
        messages
    }
}

#[derive(Clone)]
pub struct ExternalImporterBridge {
    project_root: CanonicalPath,
    spec: ExternalToolSpec,
    snapshot: Arc<VerifiedExecutableSnapshot>,
    scratch_dir: Option<PathBuf>,
    fingerprint: String,
    extensions: Vec<&'static str>,
    cancel: Arc<AtomicBool>,
    diagnostics: ToolDiagnostics,
}

impl ExternalImporterBridge {
    /// Creates a verified, snapshot-pinned external importer bridge from a canonical
    /// [`ExternalToolSpec`]. Trust must come from the caller, never from a project manifest
    /// or child response.
    pub fn new(
        project: &Path,
        spec: &ExternalToolSpec,
        trust: ProjectTrust,
    ) -> Result<Self, ExternalToolError> {
        Self::new_with_scratch_dir(project, spec, trust, None)
    }

    /// Creates a verified, snapshot-pinned external importer bridge, placing both the frozen
    /// executable snapshot and per-import staging directories under `scratch_dir` when set.
    pub fn new_with_scratch_dir(
        project: &Path,
        spec: &ExternalToolSpec,
        trust: ProjectTrust,
        scratch_dir: Option<&Path>,
    ) -> Result<Self, ExternalToolError> {
        if trust != ProjectTrust::Trusted {
            return Err(ExternalToolError::UntrustedExternalTool);
        }
        Self::prepare(project, spec, &ToolRun::default(), scratch_dir)
    }

    fn prepare(
        project: &Path,
        spec: &ExternalToolSpec,
        run: &ToolRun,
        scratch_dir: Option<&Path>,
    ) -> Result<Self, ExternalToolError> {
        spec.validate()
            .map_err(|e| ExternalToolError::Invalid(format!("{}: {e}", spec.tool_id)))?;
        let project_root = CanonicalPath::resolve_existing(project)?;
        let snapshot = VerifiedExecutableSnapshot::create(&project_root, spec, scratch_dir)?;
        let fingerprint = compute_cache_fingerprint(spec, &snapshot.binary_blake3);
        let extensions = intern_extensions(spec.extensions.clone())?;
        Ok(Self {
            project_root,
            spec: spec.clone(),
            snapshot: Arc::new(snapshot),
            scratch_dir: scratch_dir.map(Path::to_path_buf),
            fingerprint,
            extensions,
            cancel: Arc::default(),
            diagnostics: run.diagnostics.clone(),
        })
    }

    /// Selects the parent for private per-import directories. Without an override,
    /// Cook uses NARA_COOK_SCRATCH_DIR, then the system temporary directory.
    /// Use [`Self::new_with_scratch_dir`] to place the executable snapshot there as well.
    #[must_use]
    pub fn with_scratch_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.scratch_dir = Some(directory.into());
        self
    }

    /// Returns the host-computed 64-hex BLAKE3 digest of the frozen executable snapshot.
    #[must_use]
    pub fn binary_blake3(&self) -> &str {
        &self.snapshot.binary_blake3
    }

    /// Returns the path of the host-managed executable snapshot executed during imports.
    #[must_use]
    pub fn snapshot_executable(&self) -> &Path {
        &self.snapshot.executable
    }

    /// Bind the pinned executable to this cook or validation without modifying the session.
    pub(crate) fn for_operation(&self, cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel,
            ..self.clone()
        }
    }

    pub fn cancellation(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics.snapshot()
    }

    pub fn import_checked(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ExternalToolError> {
        let cancelled = || self.cancel.load(Ordering::Acquire);
        if cancelled() {
            return Err(ToolWaitError::Cancelled.into());
        }
        let spec = &self.spec;
        if ctx.meta().as_ron().len() > 1024 * 1024
            || !valid(ctx.target(), 256)
            || bytes.len() > self.source_limit()
        {
            return Err(ExternalToolError::Invalid(
                "request exceeds input limits".into(),
            ));
        }
        let name = ctx
            .source_path()
            .and_then(|p| p.as_str().rsplit('/').next())
            .unwrap_or_default();
        let work = self.stage(name, bytes)?;
        let output = work.path().join("out");
        let request = ExternalImporterRequest {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            tool_id: spec.tool_id.clone(),
            asset_id: ctx.source_id().to_string(),
            source_path: nara_core::vfs::strip_verbatim_prefix(&work.source).into_owned(),
            meta_ron: Some(ctx.meta().as_ron().to_owned()),
            output_dir: nara_core::vfs::strip_verbatim_prefix(&output).into_owned(),
            target_profile: ctx.target().to_owned(),
        };
        let mut request_frame = request
            .to_json()
            .map_err(|e| ExternalToolError::Invalid(format!("invalid request: {e}")))?;
        request_frame.push(b'\n');
        if request_frame.len() > MAX_EXTERNAL_FRAME_BYTES {
            return Err(ExternalToolError::Invalid("request frame too large".into()));
        }
        let args = spec.args.iter().map(OsString::from).collect::<Vec<_>>();
        let pre_snapshot = ctx
            .dependency_io()
            .map(|dep_io| capture_pre_spawn_companions(&self.project_root, &dep_io))
            .unwrap_or_default();
        let exec_started = SystemTime::now();
        let (status, stdout, stderr) = exchange_tool_frame(
            work.path(),
            &self.snapshot.executable,
            &args,
            &request_frame,
            [
                spec.max_stdout_bytes.min(MAX_EXTERNAL_FRAME_BYTES),
                spec.max_stderr_bytes,
            ],
            Duration::from_millis(spec.timeout_ms),
            cancelled,
        )?;
        if !status.success() {
            return Err(ExternalToolError::Exit {
                status,
                stderr: String::from_utf8_lossy(&stderr[..stderr.len().min(8192)]).into_owned(),
            });
        }
        let response: ExternalImporterResponse = serde_json::from_slice(&stdout)?;
        self.collect(ctx, work.output, response, exec_started, &pre_snapshot)
    }
}

impl AssetImporter for ExternalImporterBridge {
    fn id(&self) -> &str {
        &self.spec.tool_id
    }
    fn version(&self) -> &str {
        &self.fingerprint
    }
    fn extensions(&self) -> &[&str] {
        &self.extensions
    }
    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        self.import_checked(bytes, ctx)
            .map_err(ImportError::adapter)
    }
}

/// Parses and validates `[plugins.external_importers]` into canonical [`ExternalToolSpec`]s.
pub fn parse_manifest_specs(
    table: &toml::Table,
) -> Result<Vec<ExternalToolSpec>, ExternalToolError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        tools: Vec<ExternalToolSpec>,
    }
    let config: Config = table
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| ExternalToolError::Invalid(e.to_string()))?;
    if config.tools.len() > 64 {
        return Err(ExternalToolError::Invalid("too many tools".into()));
    }
    let mut seen_ids = BTreeSet::new();
    for spec in &config.tools {
        spec.validate()
            .map_err(|e| ExternalToolError::Invalid(format!("{}: {e}", spec.tool_id)))?;
        if !seen_ids.insert(spec.tool_id.as_str()) {
            return Err(ExternalToolError::Invalid(format!(
                "duplicate external importer tool_id '{}'",
                spec.tool_id
            )));
        }
    }
    Ok(config.tools)
}

pub(crate) fn register(
    project: &Path,
    table: &toml::Table,
    trust: ProjectTrust,
    registry: &mut ImporterRegistry,
) -> Result<ToolRun, ExternalToolError> {
    if trust != ProjectTrust::Trusted {
        return Err(ExternalToolError::UntrustedExternalTool);
    }
    let specs = parse_manifest_specs(table)?;
    let mut run = ToolRun::default();
    for spec in specs {
        let tool_id = spec.tool_id.clone();
        let bridge = ExternalImporterBridge::prepare(project, &spec, &run, None)?;
        run.fingerprints.insert(
            tool_id,
            ExternalImporterFingerprint {
                cache_fingerprint: bridge.fingerprint.clone(),
                binary_blake3: bridge.snapshot.binary_blake3.clone(),
                spec,
            },
        );
        run.bridges
            .insert(bridge.id().to_owned(), Arc::new(bridge.clone()));
        registry.register(bridge)?;
    }
    Ok(run)
}

// AssetImporter::extensions borrows a slice of string references. Bound both
// the number of process-lifetime entries and their combined text allocation.
#[derive(Default)]
struct ExtensionTable {
    names: BTreeSet<&'static str>,
    bytes: usize,
}

fn intern_extensions(mut extensions: Vec<String>) -> Result<Vec<&'static str>, ExternalToolError> {
    static INTERN: OnceLock<Mutex<ExtensionTable>> = OnceLock::new();
    for ext in &mut extensions {
        if ext.starts_with('.') {
            ext.remove(0);
        }
        ext.make_ascii_lowercase();
    }
    INTERN
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| ExternalToolError::Invalid("extension table lock poisoned".into()))?
        .intern(extensions)
}

impl ExtensionTable {
    const MAX_NAMES: usize = 4096;
    const MAX_BYTES: usize = 64 * 1024;

    fn intern(&mut self, extensions: Vec<String>) -> Result<Vec<&'static str>, ExternalToolError> {
        // Preflight the entire validated spec before retaining any new strings.
        let new: BTreeSet<_> = extensions
            .iter()
            .map(String::as_str)
            .filter(|ext| !self.names.contains(ext))
            .collect();
        let bytes = new.iter().map(|ext| ext.len()).sum::<usize>();
        if self.names.len() + new.len() > Self::MAX_NAMES || self.bytes + bytes > Self::MAX_BYTES {
            return Err(ExternalToolError::Invalid(
                "extension intern table full".into(),
            ));
        }
        self.bytes += bytes;
        Ok(extensions
            .into_iter()
            .map(|ext| {
                if let Some(&name) = self.names.get(ext.as_str()) {
                    return name;
                }
                let name: &'static str = Box::leak(ext.into_boxed_str());
                self.names.insert(name);
                name
            })
            .collect())
    }
}

#[cfg(test)]
mod tests;
