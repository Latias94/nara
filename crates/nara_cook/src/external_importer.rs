//! Trusted, process-isolated custom importers. Tools run with the user's privileges.
//! They must declare every companion read for verified NIC1 reuse.
//!
//! `[plugins.external_importers]` contains `tools = [{ tool_id = ..., ... }]`.
//! Executables resolve relative to the project, are hashed and frozen into a private
//! host-managed snapshot before registration, and execute from that snapshot in a private
//! per-import directory.
use crate::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    process::{ProjectTrust, ToolWaitError, exchange_tool_frame, private_tempdir_in},
    spatial_migration::{has_retired_timeline_tracks, is_retired_track},
};
use nara_animation::{PropertyAnimationClip, graph::CookedAnimationGraph, timeline::TimelineAsset};
use nara_asset::{
    AssetImporter, AssetMeta, AssetProductRef, Heightfield3dAsset, ImportContext,
    ImportDependencyIo, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
    MAX_META_BYTES, NpakEntryKind, ProductCompression,
    convex_hull::{ConvexHullSetAsset, convex_collision_kind},
    cook::hash,
    fret::{FretAtlasAsset, FretDocumentAsset},
    image::ImageAsset,
    model::{CharacterRigAsset, Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
    tilemap::TileSetAsset,
};
use nara_audio::{AudioMixAsset, validate_cooked_audio};
use nara_content::{loc::LocalizationCatalog, table::DataTableAsset};
use nara_core::{
    fs::{CanonicalPath, FileIdentity, LinkedEntry, SafeDir, is_link, single_link},
    vfs::{VfsPath, read_bounded},
};
use nara_dev_protocol::external_tool::{
    EXTERNAL_IMPORTER_PROTOCOL_VERSION, ExternalDiagnosticLevel, ExternalImporterRequest,
    ExternalImporterResponse, ExternalProductCompression, ExternalToolSpec, ExternalToolStatus,
    MAX_EXTERNAL_FRAME_BYTES,
};
use nara_render_data::{Material2dData, mesh2d::Mesh2dAsset};
use nara_render_frame::shader::PostProcessShaderAsset;
use nara_scene::cooked::{CookedPrefab, CookedScene};
use nara_sprite_anim::SpriteAnimationSet;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

const MAX_BUNDLE: usize = 256 * 1024 * 1024;
const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PRE_SNAPSHOT_FILES: usize = 256;
const MAX_PRE_SNAPSHOT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PRE_SNAPSHOT_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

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

fn valid(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

fn source_basename(name: &str) -> String {
    // VfsPath checks portable components including Windows device stems, but also
    // accepts multiple components. The snapshot must be a direct child of `in`.
    if !name.contains('/') && !name.chars().any(char::is_control) && VfsPath::new(name).is_ok() {
        return name.to_owned();
    }
    if let Some((_, ext)) = name.rsplit_once('.')
        && ext.len() <= 128
        && NpakEntryKind::custom(ext).is_ok()
    {
        return format!("source.{}", ext.to_ascii_lowercase());
    }
    "source".into()
}

fn hash_len_field(hasher: &mut hash::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn compute_cache_fingerprint(spec: &ExternalToolSpec, actual_binary_blake3: &str) -> String {
    let mut hasher = hash::Hasher::new();
    hasher.update(b"nara.external-importer.nic1\0");
    hasher.update(&EXTERNAL_IMPORTER_PROTOCOL_VERSION.to_le_bytes());
    hash_len_field(&mut hasher, spec.tool_id.as_bytes());
    hash_len_field(&mut hasher, spec.version.as_bytes());
    hash_len_field(&mut hasher, actual_binary_blake3.as_bytes());
    match &spec.content_digest {
        Some(digest) => {
            hasher.update(&[1]);
            hash_len_field(&mut hasher, digest.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
    hasher.update(&(spec.args.len() as u64).to_le_bytes());
    for arg in &spec.args {
        hash_len_field(&mut hasher, arg.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn snapshot_executable_name(configured: &Path) -> String {
    if let Some(ext) = configured
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        format!("tool.{}", ext.to_ascii_lowercase())
    } else {
        "tool".into()
    }
}

fn map_link_io_error(error: io::Error) -> ExternalToolError {
    if error.kind() == io::ErrorKind::PermissionDenied
        && error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<LinkedEntry>())
            .is_some()
    {
        return ExternalToolError::Invalid(
            "external importer executable path traverses a link".into(),
        );
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return ExternalToolError::Invalid(
            "external importer executable path traverses a link".into(),
        );
    }
    ExternalToolError::Io(error)
}

fn open_dir_step(stack: &mut Vec<SafeDir>, name: &str) -> Result<(), ExternalToolError> {
    #[cfg(target_os = "macos")]
    if stack.len() == 1 && matches!(name, "var" | "tmp" | "etc") {
        let root_link = Path::new("/").join(name);
        if nara_core::vfs::is_verified_macos_system_symlink(&root_link) {
            let private = stack[0].open_dir("private").map_err(map_link_io_error)?;
            let target = private.open_dir(name).map_err(map_link_io_error)?;
            stack.push(private);
            stack.push(target);
            return Ok(());
        }
    }
    let next = stack
        .last()
        .expect("root SafeDir always on stack")
        .open_dir(name)
        .map_err(map_link_io_error)?;
    stack.push(next);
    Ok(())
}

fn open_dir_chain_from_root(path: &Path) -> Result<Vec<SafeDir>, ExternalToolError> {
    let mut root_path = PathBuf::new();
    let mut normals = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => root_path.push(prefix.as_os_str()),
            Component::RootDir => root_path.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normals.push(part),
            Component::ParentDir => {
                return Err(ExternalToolError::Invalid(
                    "canonical project root unexpectedly contained parent traversal".into(),
                ));
            }
        }
    }
    if root_path.as_os_str().is_empty() {
        return Err(ExternalToolError::Invalid(
            "external importer executable root path is empty".into(),
        ));
    }
    let mut stack = vec![SafeDir::open_for_lookup(&root_path).map_err(map_link_io_error)?];
    for part in normals {
        let name = part.to_str().ok_or_else(|| {
            ExternalToolError::Invalid("non-UTF-8 executable path component".into())
        })?;
        open_dir_step(&mut stack, name)?;
    }
    Ok(stack)
}

/// Opens the configured executable as a regular file by walking every directory component through
/// chained [`SafeDir`] handles without following any symlink, NTFS junction, or reparse point.
fn open_verified_executable(
    project_root: &CanonicalPath,
    configured: &Path,
) -> Result<fs::File, ExternalToolError> {
    // Fast confined path: relative portable path strictly beneath `project_root` without `..`.
    if !configured.is_absolute() {
        let mut portable_parts = Vec::new();
        let mut all_portable = true;
        for component in configured.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(part) => {
                    if let Some(name) = part.to_str()
                        && !name.contains('/')
                        && VfsPath::new(name).is_ok()
                    {
                        portable_parts.push(name);
                    } else {
                        all_portable = false;
                        break;
                    }
                }
                _ => {
                    all_portable = false;
                    break;
                }
            }
        }
        if all_portable {
            let Some((&filename, parents)) = portable_parts.split_last() else {
                return Err(ExternalToolError::Invalid(
                    "external importer executable path has no filename".into(),
                ));
            };
            let root =
                SafeDir::open_for_lookup(project_root.as_path()).map_err(map_link_io_error)?;
            let mut dir = None;
            for &part in parents {
                dir = Some(
                    dir.as_ref()
                        .unwrap_or(&root)
                        .open_dir(part)
                        .map_err(map_link_io_error)?,
                );
            }
            return dir
                .as_ref()
                .unwrap_or(&root)
                .open_file(filename)
                .map_err(map_link_io_error);
        }
    }

    // General path (absolute or containing `..`): walk raw components through chained `SafeDir`
    // handles BEFORE collapsing `..` so every intermediate link/junction is rejected with zero
    // path-string re-resolution TOCTOU window.
    let (mut stack, tail) = if configured.is_absolute() {
        let mut root_path = PathBuf::new();
        let mut tail = Vec::new();
        for component in configured.components() {
            match component {
                Component::Prefix(prefix) if tail.is_empty() => {
                    root_path.push(prefix.as_os_str());
                }
                Component::RootDir if tail.is_empty() => {
                    root_path.push(component.as_os_str());
                }
                Component::CurDir => {}
                other => tail.push(other),
            }
        }
        if root_path.as_os_str().is_empty() {
            return Err(ExternalToolError::Invalid(
                "external importer executable path has no root".into(),
            ));
        }
        let root = SafeDir::open_for_lookup(&root_path).map_err(map_link_io_error)?;
        (vec![root], tail)
    } else {
        let mut tail = Vec::new();
        for component in configured.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    return Err(ExternalToolError::Invalid(
                        "external importer executable path must be absolute or project-relative"
                            .into(),
                    ));
                }
                Component::CurDir => {}
                other => tail.push(other),
            }
        }
        (open_dir_chain_from_root(project_root.as_path())?, tail)
    };

    let Some((Component::Normal(final_part), parents)) = tail.split_last() else {
        return Err(ExternalToolError::Invalid(
            "external importer executable path has no filename".into(),
        ));
    };
    let final_name = final_part
        .to_str()
        .ok_or_else(|| ExternalToolError::Invalid("non-UTF-8 executable filename".into()))?;

    for component in parents {
        match component {
            Component::Normal(part) => {
                let name = part.to_str().ok_or_else(|| {
                    ExternalToolError::Invalid("non-UTF-8 executable path component".into())
                })?;
                open_dir_step(&mut stack, name)?;
            }
            Component::ParentDir => {
                if stack.len() <= 1 {
                    return Err(ExternalToolError::Invalid(
                        "external importer executable path is invalid".into(),
                    ));
                }
                stack.pop();
            }
            _ => {
                return Err(ExternalToolError::Invalid(
                    "external importer executable path is invalid".into(),
                ));
            }
        }
    }

    stack
        .last()
        .expect("root SafeDir always on stack")
        .open_file(final_name)
        .map_err(map_link_io_error)
}

/// Computes the BLAKE3 digest of a configured external importer executable read-only without
/// creating any snapshot or spawning any subprocess.
fn hash_verified_executable(
    project_root: &CanonicalPath,
    spec: &ExternalToolSpec,
) -> Result<String, ExternalToolError> {
    let mut src = open_verified_executable(project_root, &spec.executable)?;
    let metadata = src.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(ExternalToolError::Invalid(
            "external importer executable must be a regular file".into(),
        ));
    }
    if metadata.len() > MAX_EXECUTABLE_BYTES {
        return Err(ExternalToolError::Invalid(
            "external importer executable exceeds maximum snapshot size".into(),
        ));
    }
    let mut hasher = hash::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut read_total = 0u64;
    loop {
        let count = src.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        read_total = read_total.saturating_add(count as u64);
        if read_total > MAX_EXECUTABLE_BYTES {
            return Err(ExternalToolError::Invalid(
                "external importer executable exceeds maximum snapshot size".into(),
            ));
        }
        hasher.update(&buffer[..count]);
    }
    let actual_binary_blake3 = hasher.finalize().to_hex().to_string();
    if let Some(expected) = &spec.content_digest
        && actual_binary_blake3 != *expected
    {
        return Err(ExternalToolError::BinaryDigestMismatch {
            tool_id: spec.tool_id.clone(),
            expected: expected.clone(),
            actual: actual_binary_blake3,
        });
    }
    Ok(actual_binary_blake3)
}

pub(crate) fn fingerprint_manifest_specs(
    project: &Path,
    table: &toml::Table,
) -> Result<BTreeMap<String, ExternalImporterFingerprint>, ExternalToolError> {
    let specs = parse_manifest_specs(table)?;
    let project_root = CanonicalPath::resolve_existing(project)?;
    let mut fingerprints = BTreeMap::new();
    for spec in specs {
        let binary_blake3 = hash_verified_executable(&project_root, &spec)?;
        let cache_fingerprint = compute_cache_fingerprint(&spec, &binary_blake3);
        fingerprints.insert(
            spec.tool_id.clone(),
            ExternalImporterFingerprint {
                cache_fingerprint,
                binary_blake3,
                spec,
            },
        );
    }
    Ok(fingerprints)
}

/// Host-managed private snapshot of an external importer's verified executable bytes.
///
/// Both Windows and Unix guarantees:
/// - The configured executable handle is opened once without following symlinks or NTFS reparse
///   points, then streamed in a single pass into both a BLAKE3 hasher and this private host-owned
///   snapshot file (`0o700` directory and executable on Unix; private per-session directory with
///   preserved `.exe` extension on Windows).
/// - All invocations during this `ExternalImporterBridge` session execute the frozen snapshot,
///   eliminating executable-swap TOCTOU between registration, NIC1 cache keying, and spawning.
/// - Dropping the last clone of `ExternalImporterBridge` removes the snapshot via RAII.
struct VerifiedExecutableSnapshot {
    _dir: tempfile::TempDir,
    executable: PathBuf,
    binary_blake3: String,
}

impl VerifiedExecutableSnapshot {
    fn create(
        project_root: &CanonicalPath,
        spec: &ExternalToolSpec,
        scratch_dir: Option<&Path>,
    ) -> Result<Self, ExternalToolError> {
        let mut src = open_verified_executable(project_root, &spec.executable)?;
        let metadata = src.metadata()?;
        if !metadata.is_file() || is_link(&metadata) {
            return Err(ExternalToolError::Invalid(
                "external importer executable must be a regular file".into(),
            ));
        }
        if metadata.len() > MAX_EXECUTABLE_BYTES {
            return Err(ExternalToolError::Invalid(
                "external importer executable exceeds maximum snapshot size".into(),
            ));
        }

        let parent = scratch_dir
            .map(Path::to_path_buf)
            .or_else(|| {
                std::env::var_os("NARA_COOK_SCRATCH_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(std::env::temp_dir);
        let parent = std::path::absolute(parent)?;
        fs::create_dir_all(&parent)?;
        let dir = private_tempdir_in(&parent, "nara-tool-bin-")?;
        let executable = dir.path().join(snapshot_executable_name(&spec.executable));

        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o700);
        }
        let mut dst = options.open(&executable)?;

        let mut hasher = hash::Hasher::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut copied = 0u64;
        loop {
            let count = src.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            copied = copied.saturating_add(count as u64);
            if copied > MAX_EXECUTABLE_BYTES {
                return Err(ExternalToolError::Invalid(
                    "external importer executable exceeds maximum snapshot size".into(),
                ));
            }
            let chunk = &buffer[..count];
            hasher.update(chunk);
            dst.write_all(chunk)?;
        }
        dst.flush()?;
        // Release the write handle before any process can execute this snapshot (avoids Linux
        // ETXTBSY and Windows sharing violations).
        drop(dst);
        drop(src);

        let actual_binary_blake3 = hasher.finalize().to_hex().to_string();
        if let Some(expected) = &spec.content_digest
            && actual_binary_blake3 != *expected
        {
            return Err(ExternalToolError::BinaryDigestMismatch {
                tool_id: spec.tool_id.clone(),
                expected: expected.clone(),
                actual: actual_binary_blake3,
            });
        }

        Ok(Self {
            _dir: dir,
            executable,
            binary_blake3: actual_binary_blake3,
        })
    }
}

#[derive(Clone, Default)]
pub(crate) struct ToolRun {
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) ids: BTreeSet<String>,
    pub(crate) fingerprints: BTreeMap<String, ExternalImporterFingerprint>,
    diagnostics: Arc<Mutex<Vec<Diagnostic>>>,
}
impl ToolRun {
    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
    run: ToolRun,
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
        Self::prepare(project, spec.clone(), ToolRun::default(), scratch_dir)
    }

    fn prepare(
        project: &Path,
        spec: ExternalToolSpec,
        run: ToolRun,
        scratch_dir: Option<&Path>,
    ) -> Result<Self, ExternalToolError> {
        spec.validate()
            .map_err(|e| ExternalToolError::Invalid(format!("{}: {e}", spec.tool_id)))?;
        let project_root = CanonicalPath::resolve_existing(project)?;
        let snapshot = VerifiedExecutableSnapshot::create(&project_root, &spec, scratch_dir)?;
        let fingerprint = compute_cache_fingerprint(&spec, &snapshot.binary_blake3);
        let extensions = intern_extensions(spec.extensions.clone())?;
        Ok(Self {
            project_root,
            spec,
            snapshot: Arc::new(snapshot),
            scratch_dir: scratch_dir.map(Path::to_path_buf),
            fingerprint,
            extensions,
            run,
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

    fn stage(&self, name: &str, bytes: &[u8]) -> io::Result<tempfile::TempDir> {
        let parent = self
            .scratch_dir
            .clone()
            .or_else(|| {
                std::env::var_os("NARA_COOK_SCRATCH_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(std::env::temp_dir);
        // The tool changes its working directory, so request paths must be absolute.
        let parent = std::path::absolute(parent)?;
        fs::create_dir_all(&parent)?;
        let work = private_tempdir_in(&parent, "nara-import-")?;
        fs::create_dir(work.path().join("out"))?;
        let input = work.path().join("in");
        fs::create_dir(&input)?;
        fs::write(input.join(source_basename(name)), bytes)?;
        Ok(work)
    }

    pub fn cancellation(&self) -> Arc<AtomicBool> {
        self.run.cancel.clone()
    }
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.run.diagnostics()
    }

    pub fn import_checked(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ExternalToolError> {
        let cancelled = || self.run.cancel.load(Ordering::Acquire);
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
        let root = SafeDir::open_for_lookup(&output)?;
        let source = work.path().join("in").join(source_basename(name));
        let request = ExternalImporterRequest {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            tool_id: spec.tool_id.clone(),
            asset_id: ctx.source_id().to_string(),
            source_path: nara_core::vfs::strip_verbatim_prefix(&source).into_owned(),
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
        self.collect(ctx, root, response, exec_started, &pre_snapshot)
    }

    fn collect(
        &self,
        ctx: &ImportContext<'_>,
        root: SafeDir,
        response: ExternalImporterResponse,
        exec_started: SystemTime,
        pre_snapshot: &BTreeMap<String, PreSpawnCompanionSnapshot>,
    ) -> Result<ImportedBundle, ExternalToolError> {
        let invalid = |message: &str| ExternalToolError::Invalid(message.into());
        if response.protocol_version != EXTERNAL_IMPORTER_PROTOCOL_VERSION {
            return Err(invalid("unsupported protocol_version"));
        }
        // The tool reports its own build identity. When `content_digest` is configured,
        // `VerifiedExecutableSnapshot` already proved it equals `actual_binary_blake3`.
        let expected_fingerprint = self
            .spec
            .content_digest
            .as_deref()
            .unwrap_or(&self.spec.version);
        if response.tool_fingerprint != expected_fingerprint {
            return Err(invalid("invalid or mismatched tool_fingerprint"));
        }
        response
            .validate()
            .map_err(|e| ExternalToolError::Invalid(format!("invalid response: {e}")))?;

        let mut messages = Vec::new();
        for message in response.diagnostics {
            let severity = match message.level {
                ExternalDiagnosticLevel::Info => DiagnosticSeverity::Info,
                ExternalDiagnosticLevel::Warning => DiagnosticSeverity::Warning,
                ExternalDiagnosticLevel::Error => DiagnosticSeverity::Error,
            };
            let mut diagnostic = Diagnostic::new(message.code, severity, "import", message.message);
            diagnostic.asset_id = Some(ctx.source_id());
            diagnostic.path = ctx.source_path().map(ToString::to_string);
            messages.push(diagnostic);
        }
        if response.status != ExternalToolStatus::Ok
            || !crate::diagnostics::diagnostics_ok(&messages)
        {
            return Err(ExternalToolError::Rejected(messages));
        }

        // Honest companion caching (ADR-005): validate every declared companion is confined to the
        // project asset root without links, hash it into the dependency manifest, and refuse to
        // cache runs where any companion or sidecar was modified after tool execution began.
        let mut companion_bytes = MAX_BUNDLE;
        let mut seen_companions = BTreeSet::new();
        let project_safe_root = (!response.dependencies.is_empty())
            .then(|| SafeDir::open_for_lookup(self.project_root.as_path()))
            .transpose()?;
        for dependency in response.dependencies {
            let dep_str = dependency
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 companion path"))?;
            if dep_str.is_empty()
                || dep_str.len() > 4096
                || dep_str.chars().any(char::is_control)
                || dep_str.contains('\\')
                || dependency.is_absolute()
                || dep_str.starts_with('/')
            {
                return Err(invalid(
                    "companion path must be a relative portable path inside the project asset root",
                ));
            }
            if !seen_companions.insert(dep_str.to_owned()) {
                continue;
            }
            let id = ctx.resolve_relative_path(dep_str)?;
            let (bytes, observed_meta) =
                ctx.read_dependency_source_with_meta(id, companion_bytes)?;
            companion_bytes = companion_bytes.saturating_sub(bytes.len());
            if let (Some(safe_root), Some(dep_io)) = (&project_safe_root, ctx.dependency_io()) {
                let project_rel = resolve_companion_project_path(&dep_io, dep_str)
                    .ok_or_else(|| invalid("companion path escapes project asset root"))?;
                verify_companion_stability(
                    safe_root,
                    &project_rel,
                    &bytes,
                    &observed_meta,
                    pre_snapshot.get(project_rel.as_str()),
                    exec_started,
                    &dep_io,
                )?;
            }
        }

        let mut primary = None;
        let mut others = Vec::new();
        let mut embedded_deps_by_product: BTreeMap<AssetProductRef, Vec<AssetProductRef>> =
            BTreeMap::new();
        let mut remaining = MAX_BUNDLE;
        for product in response.products {
            let path_str = product
                .path
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 product path"))?;
            if path_str.contains('\\') {
                return Err(invalid("product path must use '/' separators"));
            }
            let path = VfsPath::new(path_str)?;
            let mut parts = path.as_str().rsplitn(2, '/');
            let filename = parts.next().ok_or_else(|| invalid("missing filename"))?;
            let mut parent = None;
            if let Some(prefix) = parts.next() {
                for part in prefix.split('/') {
                    parent = Some(parent.as_ref().unwrap_or(&root).open_dir(part)?);
                }
            }
            let kind = resolve_product_kind(&product.kind)?;
            let mut file = parent.as_ref().unwrap_or(&root).open_file(filename)?;
            if !single_link(&file)? {
                return Err(invalid("hard-linked output"));
            }
            let bytes = read_product_file(&mut file, kind, remaining)?;
            remaining = remaining.saturating_sub(bytes.len());
            let reference = match product.name {
                Some(name) => AssetProductRef::named(ctx.source_id(), &name)
                    .ok_or_else(|| invalid("empty product name"))?,
                None => {
                    if primary.is_some() {
                        return Err(invalid("duplicate primary product"));
                    }
                    AssetProductRef::primary(ctx.source_id())
                }
            };

            // Validate built-in payloads BEFORE returning `ImportedBundle` so corrupt products
            // from external helpers can never poison NIC1 caches.
            let embedded_deps =
                validate_product_payload(reference, kind, &bytes, &product.product_dependencies)?;

            if product.product_dependencies.contains(&reference)
                || embedded_deps.contains(&reference)
            {
                return Err(ExternalToolError::Invalid(format!(
                    "product {reference} cannot depend on itself"
                )));
            }
            embedded_deps_by_product.insert(reference, embedded_deps);
            let imported =
                ImportedProduct::new(reference, kind, bytes, product.product_dependencies)
                    .with_compression(map_compression(product.compression));
            if reference.is_primary() {
                primary = Some(imported);
            } else {
                others.push(imported);
            }
        }

        let bundle =
            ImportedBundle::new(primary.ok_or_else(|| invalid("missing primary"))?, others)?;
        validate_bundle_internal_graph(&bundle, &embedded_deps_by_product)?;

        let mut diagnostics = self
            .run
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if diagnostics.len() + messages.len() > 4096 {
            return Err(invalid("too many tool diagnostics in one session"));
        }
        diagnostics.extend(messages);
        Ok(bundle)
    }
}

fn resolve_companion_project_path(dep_io: &ImportDependencyIo, relative: &str) -> Option<String> {
    let (parent, _) = dep_io.entry_path().rsplit_once('/').unwrap_or(("", ""));
    let mut parts: Vec<&str> = parent.split_terminator('/').collect();
    for part in relative.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => {
                VfsPath::new(part).ok()?;
                parts.push(part);
            }
        }
    }
    let rel = parts.join("/");
    VfsPath::new(&rel).ok()?;
    let prefix = dep_io.scope_prefix();
    Some(if prefix.is_empty() {
        rel
    } else {
        format!("{prefix}/{rel}")
    })
}

fn open_safe_project_file(root: &SafeDir, rel: &str) -> io::Result<fs::File> {
    let path = VfsPath::new(rel)?;
    let (parents, name) = path
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", path.as_str()));
    let mut dir = None;
    for part in parents.split_terminator('/') {
        dir = Some(dir.as_ref().unwrap_or(root).open_dir(part)?);
    }
    dir.as_ref().unwrap_or(root).open_file(name)
}

struct PreSpawnCompanionSnapshot {
    identity: FileIdentity,
    len: u64,
    mtime: Option<SystemTime>,
    content_hash: Option<hash::Hash>,
    sidecar_identity: FileIdentity,
    sidecar_mtime: Option<SystemTime>,
    sidecar_hash: hash::Hash,
}

fn capture_pre_spawn_companions(
    project_root: &CanonicalPath,
    dep_io: &ImportDependencyIo,
) -> BTreeMap<String, PreSpawnCompanionSnapshot> {
    let Ok(safe_root) = SafeDir::open_for_lookup(project_root.as_path()) else {
        return BTreeMap::new();
    };
    let mut snapshots = BTreeMap::new();
    let mut remaining_bytes = MAX_PRE_SNAPSHOT_TOTAL_BYTES;
    for path in dep_io.catalog_paths().take(MAX_PRE_SNAPSHOT_FILES) {
        let rel = path.as_str();
        let Ok(mut file) = open_safe_project_file(&safe_root, rel) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || is_link(&meta) {
            continue;
        }
        let Ok(identity) = FileIdentity::of(&file) else {
            continue;
        };
        let Ok(mut sidecar) = open_safe_project_file(&safe_root, &format!("{rel}.meta")) else {
            continue;
        };
        let Ok(sidecar_meta) = sidecar.metadata() else {
            continue;
        };
        if !sidecar_meta.is_file() || is_link(&sidecar_meta) {
            continue;
        }
        let Ok(sidecar_identity) = FileIdentity::of(&sidecar) else {
            continue;
        };
        let Ok(sidecar_bytes) = read_bounded(&mut sidecar, MAX_META_BYTES) else {
            continue;
        };
        let len = meta.len();
        let content_hash = if len <= MAX_PRE_SNAPSHOT_FILE_BYTES && len <= remaining_bytes {
            read_bounded(&mut file, len as usize).ok().map(|bytes| {
                remaining_bytes = remaining_bytes.saturating_sub(bytes.len() as u64);
                hash::hash_bytes(&bytes)
            })
        } else {
            None
        };
        snapshots.insert(
            rel.to_owned(),
            PreSpawnCompanionSnapshot {
                identity,
                len,
                mtime: meta.modified().ok(),
                content_hash,
                sidecar_identity,
                sidecar_mtime: sidecar_meta.modified().ok(),
                sidecar_hash: hash::hash_bytes(&sidecar_bytes),
            },
        );
    }
    snapshots
}

fn verify_companion_stability(
    root: &SafeDir,
    project_rel: &str,
    observed_bytes: &[u8],
    observed_meta: &AssetMeta,
    pre_snapshot: Option<&PreSpawnCompanionSnapshot>,
    exec_started: SystemTime,
    dep_io: &ImportDependencyIo,
) -> Result<(), ExternalToolError> {
    let mut file = open_safe_project_file(root, project_rel)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_link(&meta) {
        return Err(ExternalToolError::Invalid(
            "companion dependency must be a regular file".into(),
        ));
    }
    if meta.len() != observed_bytes.len() as u64 {
        return Err(ExternalToolError::Invalid(
            "companion dependency changed during import".into(),
        ));
    }
    let mut sidecar = open_safe_project_file(root, &format!("{project_rel}.meta"))?;
    let sidecar_meta = sidecar.metadata()?;
    if !sidecar_meta.is_file() || is_link(&sidecar_meta) {
        return Err(ExternalToolError::Invalid(
            "companion sidecar must be a regular file".into(),
        ));
    }
    let rechecked = read_bounded(&mut file, observed_bytes.len())?;
    let observed_hash = hash::hash_bytes(observed_bytes);
    if hash::hash_bytes(&rechecked) != observed_hash {
        return Err(ExternalToolError::Invalid(
            "companion dependency changed during import".into(),
        ));
    }
    let sidecar_bytes = read_bounded(&mut sidecar, MAX_META_BYTES)?;
    let observed_meta_hash = hash::hash_bytes(observed_meta.as_ron().as_bytes());
    if hash::hash_bytes(&sidecar_bytes) != observed_meta_hash {
        return Err(ExternalToolError::Invalid(
            "companion sidecar changed during import".into(),
        ));
    }
    // Fail closed if the filesystem cannot report mtime, and treat `mtime >= exec_started`
    // (inclusive) as potentially concurrent with tool execution under coarse mtime ticks.
    let companion_mtime = meta.modified().ok();
    let sidecar_mtime = sidecar_meta.modified().ok();
    let companion_modified = companion_mtime.is_none_or(|mtime| mtime >= exec_started);
    let sidecar_modified = sidecar_mtime.is_none_or(|mtime| mtime >= exec_started);
    let pre_snapshot_changed = match pre_snapshot {
        Some(pre) => {
            let file_id = FileIdentity::of(&file).ok();
            let sidecar_id = FileIdentity::of(&sidecar).ok();
            file_id != Some(pre.identity)
                || meta.len() != pre.len
                || companion_mtime != pre.mtime
                || pre.content_hash.is_some_and(|prev| prev != observed_hash)
                || sidecar_id != Some(pre.sidecar_identity)
                || sidecar_mtime != pre.sidecar_mtime
                || observed_meta_hash != pre.sidecar_hash
        }
        None => false,
    };
    if companion_modified || sidecar_modified || pre_snapshot_changed {
        // The companion or its sidecar changed (or cannot be proven unchanged) during tool
        // execution, so the helper may have observed different bytes than the host hashed
        // afterward. Refuse NIC1 cache publication for this run (ADR-005).
        dep_io.invalidate_observations();
    }
    Ok(())
}

fn map_compression(compression: ExternalProductCompression) -> ProductCompression {
    match compression {
        ExternalProductCompression::Auto => ProductCompression::Auto,
        ExternalProductCompression::None => ProductCompression::None,
        ExternalProductCompression::Lz4 => ProductCompression::Lz4,
        ExternalProductCompression::Zstd => ProductCompression::Zstd,
    }
}

fn read_product_file(
    file: &mut fs::File,
    kind: NpakEntryKind,
    remaining: usize,
) -> io::Result<Vec<u8>> {
    let limit = match kind {
        NpakEntryKind::AiBundle => remaining.min(crate::AI_BUNDLE_MAX_BYTES),
        #[cfg(feature = "gameplay")]
        NpakEntryKind::Gameplay => {
            remaining.min(nara_gameplay::GameplayLimits::MAX.max_cooked_bytes)
        }
        _ => remaining,
    };
    read_bounded(file, limit)
}

fn resolve_product_kind(raw: &str) -> Result<NpakEntryKind, ExternalToolError> {
    if let Some(kind) = NpakEntryKind::from_builtin_name(raw) {
        ensure_builtin_kind_supported(raw, kind)?;
        return Ok(kind);
    }
    if !raw.contains('.') {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "unknown built-in kind; custom kinds must be namespaced with '.' (for example 'vendor.asset.v1')",
        });
    }
    NpakEntryKind::custom(raw).map_err(|_| ExternalToolError::InvalidProductKind {
        kind: raw.to_owned(),
        reason: "custom kind must have nonempty dot-separated ASCII alphanumeric, hyphen, or underscore segments",
    })
}

fn ensure_builtin_kind_supported(raw: &str, kind: NpakEntryKind) -> Result<(), ExternalToolError> {
    #[cfg(not(feature = "gameplay"))]
    if kind == NpakEntryKind::Gameplay {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "Gameplay catalogs require the gameplay Cook feature",
        });
    }
    #[cfg(not(feature = "ai"))]
    if kind == NpakEntryKind::AiBundle {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "built-in AI product kind requires the `ai` Cook feature",
        });
    }
    #[cfg(not(feature = "2d"))]
    if matches!(kind, NpakEntryKind::Shader2d | NpakEntryKind::NavMesh2d) {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "built-in 2D product kind requires the `2d` Cook feature",
        });
    }
    #[cfg(not(feature = "3d"))]
    if matches!(
        kind,
        NpakEntryKind::Shader3d
            | NpakEntryKind::VfxEffect3d
            | NpakEntryKind::NavMesh3d
            | NpakEntryKind::SkeletalClip
            | NpakEntryKind::PoseDatabase
    ) {
        return Err(ExternalToolError::InvalidProductKind {
            kind: raw.to_owned(),
            reason: "built-in 3D product kind requires the `3d` Cook feature",
        });
    }
    let _ = (raw, kind);
    Ok(())
}

pub(crate) fn validate_product_payload(
    product: AssetProductRef,
    kind: NpakEntryKind,
    bytes: &[u8],
    product_dependencies: &[AssetProductRef],
) -> Result<Vec<AssetProductRef>, ExternalToolError> {
    let invalid = |error: &dyn std::fmt::Display| ExternalToolError::InvalidProductPayload {
        kind,
        product,
        reason: error.to_string(),
    };
    let mut embedded = Vec::new();
    match kind {
        NpakEntryKind::Raw => {}
        NpakEntryKind::Video => {
            let v = nara_asset::video::CookedVideoLayout::inspect_prefix(bytes, bytes.len() as u64)
                .map_err(|e| invalid(&e))?;
            embedded.extend(v.poster);
            embedded.extend(v.audio);
            embedded.extend(v.segments.iter().map(|s| s.reference));
        }
        NpakEntryKind::Scene => {
            let scene = CookedScene::parse(bytes).map_err(|e| invalid(&e))?;
            embedded.extend_from_slice(scene.asset_dependencies());
            embedded.extend_from_slice(scene.deferred_asset_dependencies());
        }
        NpakEntryKind::Prefab => {
            let prefab = CookedPrefab::parse(bytes).map_err(|e| invalid(&e))?;
            embedded.extend_from_slice(prefab.asset_dependencies());
            embedded.extend_from_slice(prefab.deferred_asset_dependencies());
        }
        NpakEntryKind::Image => {
            ImageAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(feature = "2d")]
        NpakEntryKind::Shader2d => {
            let hook = nara_render_2d::material::Shader2dAsset::from_cooked(bytes)
                .map_err(|e| invalid(&e))?;
            nara_render_frame::shader::wgsl::validate_hook_syntax(hook.wgsl(), "material_fragment")
                .map_err(|e| invalid(&e))?;
        }
        #[cfg(not(feature = "2d"))]
        NpakEntryKind::Shader2d => {
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 2D product kind requires the `2d` Cook feature",
            });
        }
        NpakEntryKind::Material2d => {
            let material = Material2dData::decode_descriptor(bytes).map_err(|e| invalid(&e))?;
            embedded.push(AssetProductRef::primary(material.shader()));
            embedded.extend(
                material
                    .textures()
                    .values()
                    .map(|&id| AssetProductRef::primary(id)),
            );
        }
        NpakEntryKind::Audio => {
            validate_cooked_audio(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Font => {
            nara_ui::FontFace::validate_bytes(bytes, 0).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::TileSet => {
            let tileset = TileSetAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend(
                tileset
                    .image_dependencies()
                    .into_iter()
                    .map(AssetProductRef::primary),
            );
        }
        NpakEntryKind::SpriteAnimation => {
            SpriteAnimationSet::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::PropertyAnimation => {
            let clip = PropertyAnimationClip::from_cooked(bytes).map_err(|e| invalid(&e))?;
            if let Some(track) = clip
                .tracks()
                .iter()
                .find(|track| is_retired_track(&track.component, &track.path))
            {
                return Err(ExternalToolError::InvalidProductPayload {
                    kind,
                    product,
                    reason: format!(
                        "property animation targets retired binding {}.{}",
                        track.component, track.path
                    ),
                });
            }
        }
        NpakEntryKind::Mesh => {
            MeshAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Skeleton => {
            SkeletonAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Material3d => {
            let material = Material3dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend(material.dependencies().map(|(target, _)| target));
        }
        NpakEntryKind::Model => {
            let model = ModelAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend(model.dependencies().map(|(target, _)| target));
            for node in model.nodes() {
                for primitive in &node.primitives {
                    for lod in primitive.lods(&model) {
                        if lod.mesh != primitive.mesh {
                            embedded.push(lod.mesh);
                        }
                    }
                }
            }
        }
        NpakEntryKind::PostProcessShader => {
            let wgsl = std::str::from_utf8(bytes).map_err(|e| invalid(&e))?;
            PostProcessShaderAsset::cook_wgsl(wgsl).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::FretBundle => {
            let document = FretDocumentAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            nara_ui::load_fret_bundle(&document).map_err(|e| invalid(&e))?;
            embedded.extend(document.dependencies().map(|(target, _)| target));
        }
        NpakEntryKind::FretAtlas => {
            let atlas = FretAtlasAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend(atlas.dependencies().map(|(target, _)| target));
        }
        NpakEntryKind::FretShader => {
            let wgsl = std::str::from_utf8(bytes).map_err(|e| invalid(&e))?;
            nara_ui::authoring::validate_fret_shader(wgsl).map_err(|e| invalid(&e))?;
        }
        #[cfg(feature = "3d")]
        NpakEntryKind::NavMesh3d => {
            nara_nav::NavMesh3dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(not(feature = "3d"))]
        NpakEntryKind::NavMesh3d => {
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 3D product kind requires the `3d` Cook feature",
            });
        }
        NpakEntryKind::AnimationGraph => {
            let graph = CookedAnimationGraph::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend_from_slice(graph.clip_dependencies());
        }
        #[cfg(feature = "3d")]
        NpakEntryKind::Shader3d => {
            nara_pbr_shader::Shader3dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(feature = "3d")]
        NpakEntryKind::VfxEffect3d => {
            let effect =
                nara_asset::VfxEffect3dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            crate::graphs::validate_effect(&effect).map_err(ExternalToolError::Invalid)?;
            embedded.extend(effect.dependencies().map(|(target, _)| target));
        }
        #[cfg(not(feature = "3d"))]
        NpakEntryKind::Shader3d | NpakEntryKind::VfxEffect3d => {
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 3D product kind requires the `3d` Cook feature",
            });
        }
        NpakEntryKind::LocalizationCatalog => {
            LocalizationCatalog::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::DataTable => {
            let table = DataTableAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            embedded.extend_from_slice(table.asset_dependencies());
        }
        NpakEntryKind::Timeline => {
            let timeline = TimelineAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            if has_retired_timeline_tracks(timeline.tracks()).map_err(|e| invalid(&e))? {
                return Err(ExternalToolError::InvalidProductPayload {
                    kind,
                    product,
                    reason: "timeline targets a retired spatial field or camera binding".into(),
                });
            }
            embedded.extend_from_slice(timeline.asset_dependencies());
        }
        NpakEntryKind::Mesh2d => {
            Mesh2dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::AudioMix => {
            let mix = AudioMixAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            for target in mix.audio_dependencies() {
                if target == product {
                    return Err(invalid(&"audio mix links to itself"));
                }
                if !product_dependencies.contains(&target) {
                    return Err(invalid(&format!("missing audio mix dependency {target}")));
                }
                embedded.push(target);
            }
        }
        NpakEntryKind::Heightfield => {
            Heightfield3dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(feature = "2d")]
        NpakEntryKind::NavMesh2d => {
            nara_nav::NavMesh2dAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(not(feature = "2d"))]
        NpakEntryKind::NavMesh2d => {
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 2D product kind requires the `2d` Cook feature",
            });
        }
        #[cfg(feature = "3d")]
        NpakEntryKind::SkeletalClip => {
            nara_animation::SkeletalClipAsset::validate_bytes(bytes).map_err(|e| invalid(&e))?;
        }
        #[cfg(not(feature = "3d"))]
        NpakEntryKind::SkeletalClip => {
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 3D product kind requires the `3d` Cook feature",
            });
        }
        #[cfg(feature = "3d")]
        NpakEntryKind::PoseDatabase => {
            let parsed = if bytes.starts_with(b"NPDB") {
                nara_animation::PoseDatabaseAsset::from_cooked(bytes)
            } else {
                nara_animation::PoseDatabaseAsset::from_bytes(bytes.to_vec())
            }
            .map_err(|e| invalid(&e))?;
            let expected_clips = parsed.clip_count() as usize;
            let hot_clips: Vec<AssetProductRef> = if !parsed.hot_clips().is_empty() {
                if !product_dependencies.is_empty() && product_dependencies != parsed.hot_clips() {
                    return Err(ExternalToolError::InvalidProductPayload {
                        kind,
                        product,
                        reason: format!(
                            "pose database {product} product dependencies do not match embedded NPDB hot clip table"
                        ),
                    });
                }
                parsed.hot_clips().to_vec()
            } else {
                if product_dependencies.len() != expected_clips {
                    return Err(ExternalToolError::InvalidProductPayload {
                        kind,
                        product,
                        reason: format!(
                            "pose database {product} declares {expected_clips} clips but lists {} hot clip dependencies",
                            product_dependencies.len()
                        ),
                    });
                }
                product_dependencies.to_vec()
            };
            if hot_clips.len() != expected_clips {
                return Err(ExternalToolError::InvalidProductPayload {
                    kind,
                    product,
                    reason: format!(
                        "pose database {product} declares {expected_clips} clips but binds {} hot clips",
                        hot_clips.len()
                    ),
                });
            }
            embedded.extend(hot_clips);
        }
        #[cfg(not(feature = "3d"))]
        NpakEntryKind::PoseDatabase => {
            let _ = product_dependencies;
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "built-in 3D product kind requires the `3d` Cook feature",
            });
        }
        NpakEntryKind::CharacterRig => {
            CharacterRigAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Dialogue => {
            nara_narrative::validate_cooked_dialogue(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Gameplay => {
            #[cfg(feature = "gameplay")]
            {
                if !product_dependencies.is_empty() {
                    return Err(invalid(&"NGLY v1 forbids product dependencies"));
                }
                nara_gameplay::wire::validate_cooked(bytes).map_err(|e| invalid(&e))?;
            }
            #[cfg(not(feature = "gameplay"))]
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "Gameplay catalogs require the gameplay Cook feature",
            });
        }
        NpakEntryKind::AiBundle => {
            #[cfg(feature = "ai")]
            crate::ai::validate_shipping(bytes).map_err(|e| invalid(&e))?;
            #[cfg(not(feature = "ai"))]
            return Err(ExternalToolError::InvalidProductKind {
                kind: kind.to_string(),
                reason: "AI bundles require the ai Cook feature",
            });
        }
        NpakEntryKind::Quest => {
            nara_narrative::validate_cooked_quest(bytes).map_err(|e| invalid(&e))?;
        }
        NpakEntryKind::Custom(_) => {
            if kind == convex_collision_kind() {
                ConvexHullSetAsset::from_cooked(bytes).map_err(|e| invalid(&e))?;
            }
        }
    }
    Ok(embedded)
}

/// Rejects same-bundle product dependency cycles (including embedded payload links) before the
/// bundle can enter NIC1.
fn validate_bundle_internal_graph(
    bundle: &ImportedBundle,
    embedded_deps: &BTreeMap<AssetProductRef, Vec<AssetProductRef>>,
) -> Result<(), ExternalToolError> {
    #[cfg(feature = "3d")]
    for product in bundle.products() {
        let invalid = |reason: String| ExternalToolError::InvalidProductPayload {
            kind: product.kind,
            product: product.reference,
            reason,
        };
        let check = |target, expected| {
            if let Some(dep) = bundle.get(target)
                && dep.kind != expected
            {
                return Err(invalid(format!(
                    "{target} requires {expected:?}, got {:?}",
                    dep.kind
                )));
            }
            Ok(())
        };
        match product.kind {
            NpakEntryKind::Material3d => {
                let mat = Material3dAsset::from_cooked(&product.bytes)
                    .map_err(|e| invalid(e.to_string()))?;
                for (target, kind) in mat.dependencies() {
                    check(target, kind)?;
                }
                if let Some(shader) = mat.custom_shader().and_then(|r| bundle.get(r)) {
                    crate::delivery::prove_material_3d(&mat, &shader.bytes).map_err(invalid)?;
                }
            }
            NpakEntryKind::VfxEffect3d => {
                let effect = nara_asset::VfxEffect3dAsset::from_cooked(&product.bytes)
                    .map_err(|e| invalid(e.to_string()))?;
                for (target, kind) in effect.dependencies() {
                    check(target, kind)?;
                }
            }
            _ => {}
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit {
        Visiting,
        Visited,
    }
    let graph: BTreeMap<AssetProductRef, Vec<AssetProductRef>> = bundle
        .products()
        .map(|product| {
            let mut edges = product.dependencies.clone();
            if let Some(embedded) = embedded_deps.get(&product.reference) {
                edges.extend_from_slice(embedded);
            }
            (product.reference, edges)
        })
        .collect();
    let mut state: BTreeMap<AssetProductRef, Visit> = BTreeMap::new();
    let mut path = Vec::new();
    let mut stack = Vec::new();
    for &start in graph.keys() {
        if state.contains_key(&start) {
            continue;
        }
        state.insert(start, Visit::Visiting);
        path.push(start);
        stack.push((start, 0usize));
        while let Some((node, next_index)) = stack.last_mut() {
            let neighbors = &graph[node];
            if *next_index < neighbors.len() {
                let target = neighbors[*next_index];
                *next_index += 1;
                match state.get(&target) {
                    Some(Visit::Visited) => {}
                    Some(Visit::Visiting) => {
                        let start_pos = path
                            .iter()
                            .position(|&item| item == target)
                            .expect("visiting node is on active path");
                        let mut cycle = path[start_pos..].to_vec();
                        cycle.push(target);
                        return Err(ExternalToolError::Invalid(format!(
                            "product dependency cycle: {}",
                            crate::delivery::dependency_chain(&cycle)
                        )));
                    }
                    None => {
                        if graph.contains_key(&target) {
                            state.insert(target, Visit::Visiting);
                            path.push(target);
                            stack.push((target, 0));
                        }
                    }
                }
            } else {
                let (finished, _) = stack.pop().expect("non-empty DFS stack");
                path.pop();
                state.insert(finished, Visit::Visited);
            }
        }
    }
    Ok(())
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
        run.ids.insert(tool_id.clone());
        let bridge = ExternalImporterBridge::prepare(project, spec.clone(), run.clone(), None)?;
        run.fingerprints.insert(
            tool_id,
            ExternalImporterFingerprint {
                cache_fingerprint: bridge.fingerprint.clone(),
                binary_blake3: bridge.snapshot.binary_blake3.clone(),
                spec,
            },
        );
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
        .unwrap_or_else(|e| e.into_inner())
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
mod tests {
    use super::*;

    fn test_spec(executable: &str) -> ExternalToolSpec {
        ExternalToolSpec {
            tool_id: "vendor.text".into(),
            executable: PathBuf::from(executable),
            args: vec![],
            extensions: vec!["txt".into()],
            version: "v1".into(),
            content_digest: None,
            timeout_ms: 1000,
            max_stdout_bytes: 128,
            max_stderr_bytes: 128,
        }
    }

    #[test]
    fn explicit_scratch_directory_contains_the_snapshot_until_drop() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("tool"), b"tool").unwrap();
        let spec = test_spec("tool");
        let scratch = root.path().join("staging");
        let bridge = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted)
            .unwrap()
            .with_scratch_dir(&scratch);
        let bin_snapshot = bridge.snapshot_executable().to_path_buf();
        assert!(bin_snapshot.is_file());
        let work = bridge.stage("story.txt", b"hello").unwrap();
        let path = work.path().to_owned();
        assert_eq!(path.parent(), Some(scratch.as_path()));
        assert_eq!(fs::read(path.join("in/story.txt")).unwrap(), b"hello");
        assert!(path.join("out").is_dir());
        drop(work);
        assert!(!path.exists());
        assert!(scratch.is_dir());
        drop(bridge);
        assert!(!bin_snapshot.exists());
    }

    #[test]
    fn snapshot_name_is_one_portable_component() {
        for name in [
            "",
            ".",
            "..",
            r"..\evil",
            "a/b",
            "a:b",
            "a\0b",
            "a\u{85}b",
            "CON",
            "aux",
            "PRN",
            "COM1",
            "lpt9",
            "NUL.bad:ext",
        ] {
            assert_eq!(source_basename(name), "source", "{name:?}");
        }
        for name in [
            "NUL.dialogue",
            "Com9.DIALOGUE",
            r"..\evil.dialogue",
            "a/b.dialogue",
            "lpt1 .dialogue",
        ] {
            assert_eq!(source_basename(name), "source.dialogue", "{name:?}");
        }
        for name in ["Story.DIALOGUE", "story.en.dialogue", "com10.txt"] {
            assert_eq!(source_basename(name), name);
        }
    }

    #[test]
    fn normalized_extensions_are_shared_across_bridges() {
        fn assert_traits<T: Send + Sync + Clone>() {}
        assert_traits::<ExternalImporterBridge>();
        let first = intern_extensions(vec![".Story.EN".into(), "story.en".into()]).unwrap();
        let second = intern_extensions(vec!["STORY.en".into()]).unwrap();
        assert_eq!(first, ["story.en", "story.en"]);
        assert!(std::ptr::eq(first[0], first[1]));
        assert!(std::ptr::eq(first[0], second[0]));
    }

    #[test]
    fn extension_limits_are_atomic_and_allow_reuse_at_capacity() {
        for (count, width) in [
            (ExtensionTable::MAX_NAMES, 4),
            (ExtensionTable::MAX_BYTES / 128, 128),
        ] {
            let mut table = ExtensionTable::default();
            for i in 0..count - 1 {
                table.intern(vec![format!("{i:0width$}")]).unwrap();
            }
            let last = "x".repeat(width);
            assert!(matches!(
                table.intern(vec![last.clone(), "extra".into()]),
                Err(ExternalToolError::Invalid(_))
            ));
            assert_eq!(table.names.len(), count - 1);
            assert_eq!(table.bytes, (count - 1) * width);
            let pair = table.intern(vec![last.clone(), last.clone()]).unwrap();
            assert!(std::ptr::eq(pair[0], table.intern(vec![last]).unwrap()[0]));
            assert!(matches!(
                table.intern(vec!["extra".into()]),
                Err(ExternalToolError::Invalid(_))
            ));
        }
    }

    #[test]
    fn command_identity_and_executable_bytes_are_cache_inputs() {
        let root = tempfile::tempdir().unwrap();
        let command = root.path().join("text");
        fs::write(&command, b"one").unwrap();
        let mut spec = test_spec("text");
        let fingerprint = |s: &ExternalToolSpec| {
            ExternalImporterBridge::new(root.path(), s, ProjectTrust::Trusted)
                .unwrap()
                .version()
                .to_owned()
        };
        let original = fingerprint(&spec);
        assert_eq!(original, fingerprint(&spec));
        fs::write(&command, b"two").unwrap();
        let changed = fingerprint(&spec);
        assert_ne!(original, changed);
        spec.args = vec!["--optimize".into()];
        let optimized = fingerprint(&spec);
        assert_ne!(changed, optimized);
        spec.tool_id = "vendor.other".into();
        assert_ne!(optimized, fingerprint(&spec));
        spec.extensions = vec!["bad..extension".into()];
        assert!(matches!(
            ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted),
            Err(ExternalToolError::Invalid(_))
        ));
    }

    #[test]
    fn mandatory_binary_blake3_rejects_digest_mismatch_before_registration() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("tool"), b"actual-bytes").unwrap();
        let actual = blake3::hash(b"actual-bytes").to_hex().to_string();
        let wrong = blake3::hash(b"other-bytes").to_hex().to_string();

        let mut spec = test_spec("tool");
        spec.content_digest = Some(wrong.clone());
        let err = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted)
            .err()
            .unwrap();
        assert!(
            matches!(
                err,
                ExternalToolError::BinaryDigestMismatch {
                    ref tool_id,
                    ref expected,
                    actual: ref found,
                } if tool_id == "vendor.text" && expected == &wrong && found == &actual
            ),
            "unexpected error: {err:?}"
        );

        spec.content_digest = Some(actual.clone());
        let bridge =
            ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted).unwrap();
        assert_eq!(bridge.binary_blake3(), actual);
    }

    #[test]
    fn product_kind_resolution_accepts_builtins_and_namespaced_customs_only() {
        assert_eq!(resolve_product_kind("raw").unwrap(), NpakEntryKind::Raw);
        assert_eq!(resolve_product_kind("image").unwrap(), NpakEntryKind::Image);
        assert_eq!(
            resolve_product_kind("dialogue").unwrap(),
            NpakEntryKind::Dialogue
        );
        assert_eq!(
            resolve_product_kind("studio.dialogue.v1").unwrap(),
            NpakEntryKind::custom("studio.dialogue.v1").unwrap()
        );
        for invalid in ["imge", "raw2", "msh", "custom", "Raw", "studio..bad"] {
            assert!(
                matches!(
                    resolve_product_kind(invalid),
                    Err(ExternalToolError::InvalidProductKind { .. })
                ),
                "expected InvalidProductKind for {invalid:?}"
            );
        }
    }

    #[cfg(all(feature = "2d", not(feature = "3d")))]
    #[test]
    fn flat_registry_excludes_graph_importers_and_external_vfx() {
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        assert!(matches!(
            resolve_product_kind("vfx_effect3d"),
            Err(ExternalToolError::InvalidProductKind { .. })
        ));
        assert!(matches!(
            validate_product_payload(product, NpakEntryKind::VfxEffect3d, &[], &[]),
            Err(ExternalToolError::InvalidProductKind { .. })
        ));
    }

    #[cfg(all(feature = "2d", feature = "3d"))]
    #[test]
    fn external_navigation_requires_a_complete_hodxbn_frame_of_the_declared_dimension() {
        use nara_core::Vec2;
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        let mesh =
            nara_nav::NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]])
                .unwrap();
        let mut bytes = mesh.to_cooked();
        let validate = |kind, data: &[u8]| validate_product_payload(product, kind, data, &[]);
        assert!(
            validate(NpakEntryKind::NavMesh2d, &bytes)
                .unwrap()
                .is_empty()
        );
        assert!(validate(NpakEntryKind::NavMesh3d, &bytes).is_err());
        assert!(validate(NpakEntryKind::NavMesh2d, &bytes[..bytes.len() - 1]).is_err());
        bytes.push(0);
        assert!(validate(NpakEntryKind::NavMesh2d, &bytes).is_err());
    }

    #[cfg(feature = "ai")]
    #[test]
    fn external_ai_products_never_admit_dev_symbols() {
        use crate::ai::{AiCookMode, FIXTURE, compile};
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        let validate = |mode| {
            let (bytes, _) = compile(FIXTURE, mode).unwrap();
            validate_product_payload(product, NpakEntryKind::AiBundle, &bytes, &[])
        };
        assert!(validate(AiCookMode::Shipping).unwrap().is_empty());
        assert!(
            matches!(validate(AiCookMode::DevelopmentWithSymbols),Err(ExternalToolError::InvalidProductPayload{reason,..}) if reason.contains("DEBUG_SYMBOLS"))
        );
    }

    #[test]
    fn external_gameplay_requires_feature_and_bounded_product_files() {
        #[cfg(not(feature = "gameplay"))]
        assert!(matches!(
            resolve_product_kind("gameplay"),
            Err(ExternalToolError::InvalidProductKind { .. })
        ));
        #[cfg(feature = "gameplay")]
        {
            use std::io::Seek;
            let kind = resolve_product_kind("gameplay").unwrap();
            let limit = nara_gameplay::GameplayLimits::MAX.max_cooked_bytes;
            for (len, remaining) in [(limit + 1, MAX_BUNDLE), (513, 512)] {
                let mut file = tempfile::tempfile().unwrap();
                file.set_len(len as u64).unwrap();
                let error = read_product_file(&mut file, kind, remaining).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
                assert_eq!(file.stream_position().unwrap(), 0);
            }
        }
    }

    #[cfg(feature = "ai")]
    #[test]
    fn oversized_ai_product_is_rejected_before_reading() {
        use std::io::Seek;
        let kind = resolve_product_kind("ai_bundle").unwrap();
        for (len, remaining) in [(crate::AI_BUNDLE_MAX_BYTES + 1, MAX_BUNDLE), (513, 512)] {
            let mut file = tempfile::tempfile().unwrap();
            file.set_len(len as u64).unwrap();
            let err = read_product_file(&mut file, kind, remaining).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
            assert_eq!(file.stream_position().unwrap(), 0);
        }
    }

    #[test]
    fn ai_bundle_requires_validation_before_external_delivery() {
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        let kind = NpakEntryKind::AiBundle;
        #[cfg(feature = "ai")]
        assert_eq!(resolve_product_kind("ai_bundle").unwrap(), kind);
        #[cfg(not(feature = "ai"))]
        assert!(matches!(
            resolve_product_kind("ai_bundle"),
            Err(ExternalToolError::InvalidProductKind { .. })
        ));
        assert!(matches!(
            validate_product_payload(product, kind, b"invalid", &[]),
            Err(ExternalToolError::InvalidProductKind { .. }
                | ExternalToolError::InvalidProductPayload { .. })
        ));
    }

    #[test]
    fn builtin_payload_validation_rejects_corrupt_nimg() {
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        assert!(matches!(
            validate_product_payload(product, NpakEntryKind::Image, b"not-a-valid-nimg", &[]),
            Err(ExternalToolError::InvalidProductPayload {
                kind: NpakEntryKind::Image,
                ..
            })
        ));
        let valid_nimg = ImageAsset::new(
            nara_asset::image::ImageExtent {
                width: 1,
                height: 1,
            },
            nara_asset::image::ImageFormat::Rgba8,
            nara_asset::image::ImageColorSpace::Srgb,
            vec![255, 0, 0, 255],
        )
        .unwrap()
        .encode_cooked()
        .unwrap();
        validate_product_payload(product, NpakEntryKind::Image, &valid_nimg, &[]).unwrap();
    }

    #[test]
    fn new_with_scratch_dir_places_executable_snapshot_inside_scratch_dir() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("tool"), b"tool-bytes").unwrap();
        let spec = test_spec("tool");
        let scratch = root.path().join("custom-scratch");
        let bridge = ExternalImporterBridge::new_with_scratch_dir(
            root.path(),
            &spec,
            ProjectTrust::Trusted,
            Some(&scratch),
        )
        .unwrap();
        let bin_snapshot = bridge.snapshot_executable().to_path_buf();
        assert!(bin_snapshot.is_file());
        assert_eq!(
            bin_snapshot
                .parent()
                .and_then(Path::parent)
                .and_then(|p| p.canonicalize().ok()),
            scratch.canonicalize().ok(),
            "executable snapshot must live inside scratch_dir: {}",
            bin_snapshot.display()
        );
        let work = bridge.stage("story.txt", b"hello").unwrap();
        assert_eq!(
            work.path().parent().and_then(|p| p.canonicalize().ok()),
            scratch.canonicalize().ok()
        );
        drop(work);
        drop(bridge);
        assert!(!bin_snapshot.exists());
    }

    #[test]
    fn open_verified_executable_walks_absolute_and_parent_relative_paths_via_safedir() {
        let outer = tempfile::tempdir().unwrap();
        let project = outer.path().join("proj");
        let sibling = outer.path().join("tools");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let tool_path = sibling.join("helper.bin");
        fs::write(&tool_path, b"verified-tool-body").unwrap();
        let expected_hash = blake3::hash(b"verified-tool-body").to_hex().to_string();

        // Parent-relative path (`../tools/helper.bin`).
        let rel_spec = test_spec("../tools/helper.bin");
        let rel_bridge =
            ExternalImporterBridge::new(&project, &rel_spec, ProjectTrust::Trusted).unwrap();
        assert_eq!(rel_bridge.binary_blake3(), expected_hash);

        // Absolute non-canonical path.
        let mut abs_spec = test_spec("unused");
        abs_spec.executable = tool_path.clone();
        let abs_bridge =
            ExternalImporterBridge::new(&project, &abs_spec, ProjectTrust::Trusted).unwrap();
        assert_eq!(abs_bridge.binary_blake3(), expected_hash);

        // Absolute canonical/verbatim path.
        let mut canon_spec = test_spec("unused");
        canon_spec.executable = tool_path.canonicalize().unwrap();
        let canon_bridge =
            ExternalImporterBridge::new(&project, &canon_spec, ProjectTrust::Trusted).unwrap();
        assert_eq!(canon_bridge.binary_blake3(), expected_hash);
    }

    #[test]
    fn embedded_dependencies_reject_self_loop_and_intra_bundle_cycle_before_nic1() {
        use nara_content::table::DataTableSource;

        let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000051".parse().unwrap();
        let primary = AssetProductRef::primary(id);
        let sub = AssetProductRef::named(id, "sub").unwrap();

        // Embedded self-loop: DataTable referencing its own primary UUID.
        let self_table = DataTableSource::from_ron(&format!(
            r#"(
                version: 1,
                table_id: "self_loop",
                primary_key: "id",
                columns: [(name: "id", kind: String), (name: "target", kind: AssetRef)],
                rows: [{{"id": "r1", "target": "{id}"}}],
            )"#
        ))
        .unwrap()
        .into_table()
        .encode_cooked()
        .unwrap();
        let embedded =
            validate_product_payload(primary, NpakEntryKind::DataTable, &self_table, &[]).unwrap();
        assert!(embedded.contains(&primary));

        // Intra-bundle cycle via embedded Material2d -> A#sub (wait: Material2d uses primary IDs,
        // so test with Model -> A#sub (embedded mesh) and A#sub -> A (explicit product_dependencies)).
        let model_bytes = ModelAsset::new(vec![nara_asset::model::ModelNode {
            id: "0193a100-1111-7000-8000-000000000052".parse().unwrap(),
            name: "root".into(),
            parent: None,
            local_transform: nara_core::Affine3A::IDENTITY,
            primitives: vec![nara_asset::model::ModelPrimitive {
                mesh: sub,
                material: None,
            }],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .encode_cooked()
        .unwrap();
        let model_embedded =
            validate_product_payload(primary, NpakEntryKind::Model, &model_bytes, &[]).unwrap();
        assert!(model_embedded.contains(&sub));
        let bundle = ImportedBundle::new(
            ImportedProduct::new(primary, NpakEntryKind::Model, model_bytes, vec![]),
            vec![ImportedProduct::new(
                sub,
                NpakEntryKind::Raw,
                b"sub".to_vec(),
                vec![primary],
            )],
        )
        .unwrap();
        let mut embedded_map = BTreeMap::new();
        embedded_map.insert(primary, model_embedded);
        let err = validate_bundle_internal_graph(&bundle, &embedded_map).unwrap_err();
        assert!(
            matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("product dependency cycle")),
            "expected intra-bundle embedded cycle error, got {err:?}"
        );
    }

    #[cfg(feature = "baozi-importer")]
    #[test]
    fn validate_product_payload_checks_pose_database_clip_count_and_hot_clips() {
        let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000061".parse().unwrap();
        let db_ref = AssetProductRef::primary(id);
        let hot_a = AssetProductRef::named(id, "hot_a").unwrap();
        let hot_b = AssetProductRef::named(id, "hot_b").unwrap();

        let glb = include_bytes!("../tests/fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
        let meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id: "{id}", importer: "nara.baozi", settings: ())"#
        ))
        .unwrap();
        let path = nara_asset::AssetSourcePath::new("assets/rigged.glb").unwrap();
        let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
        let cooked_pose = nara_import_baozi::cook_pose_database(glb, &ctx, None).unwrap();
        let raw_pdb0 = cooked_pose.database_product.bytes;
        let npdb = nara_animation::PoseDatabaseAsset::from_bytes(raw_pdb0.clone())
            .unwrap()
            .with_hot_clips(vec![hot_a])
            .unwrap()
            .encode_cooked()
            .unwrap();

        // Bare PDB0 with missing hot clip dependency is rejected before NIC1.
        assert!(matches!(
            validate_product_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[]),
            Err(ExternalToolError::InvalidProductPayload {
                kind: NpakEntryKind::PoseDatabase,
                ..
            })
        ));
        // Bare PDB0 with matching hot clip dependency succeeds and returns it.
        assert_eq!(
            validate_product_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[hot_a])
                .unwrap(),
            vec![hot_a]
        );
        // NPDB with conflicting product_dependencies is rejected before NIC1.
        assert!(matches!(
            validate_product_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_b]),
            Err(ExternalToolError::InvalidProductPayload {
                kind: NpakEntryKind::PoseDatabase,
                ..
            })
        ));
        // NPDB with empty or matching product_dependencies succeeds and extracts hot_clips.
        assert_eq!(
            validate_product_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[]).unwrap(),
            vec![hot_a]
        );
        assert_eq!(
            validate_product_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_a]).unwrap(),
            vec![hot_a]
        );
    }
}
