//! Trusted, process-isolated custom importers. Tools run with the user's privileges.
//! They must declare every companion read for verified NIC1 reuse.
//!
//! `[plugins.external_importers]` contains `tools = [{ tool_id = ..., ... }]`.
//! Executables resolve relative to the project, are hashed and frozen into a private
//! host-managed snapshot before registration, and execute from that snapshot in a private
//! per-import directory.
use crate::{
    diagnostics::Diagnostic,
    process::{ProjectTrust, ToolWaitError, exchange_tool_frame, private_tempdir_in},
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
    #[cfg(any(feature = "ai", feature = "gameplay"))]
    use super::response::read_product_file;
    use super::response::{admit_payload, resolve_product_kind, validate_bundle_internal_graph};
    use super::*;
    #[cfg(feature = "baozi-importer")]
    use nara_asset::AssetMeta;
    use nara_asset::{ImportedProduct, image::ImageAsset, model::ModelAsset};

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
            admit_payload(product, NpakEntryKind::VfxEffect3d, &[], &[]),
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
        let validate = |kind, data: &[u8]| admit_payload(product, kind, data, &[]);
        assert!(
            validate(NpakEntryKind::NavMesh2d, &bytes)
                .unwrap()
                .refs
                .all()
                .next()
                .is_none()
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
            admit_payload(product, NpakEntryKind::AiBundle, &bytes, &[])
        };
        assert!(
            validate(AiCookMode::Shipping)
                .unwrap()
                .refs
                .all()
                .next()
                .is_none()
        );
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
            admit_payload(product, kind, b"invalid", &[]),
            Err(ExternalToolError::InvalidProductKind { .. }
                | ExternalToolError::InvalidProductPayload { .. })
        ));
    }

    #[test]
    fn builtin_payload_validation_rejects_corrupt_nimg() {
        let product =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
        assert!(matches!(
            admit_payload(product, NpakEntryKind::Image, b"not-a-valid-nimg", &[]),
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
        admit_payload(product, NpakEntryKind::Image, &valid_nimg, &[]).unwrap();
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
        let embedded = admit_payload(primary, NpakEntryKind::DataTable, &self_table, &[]).unwrap();
        assert!(embedded.refs.deferred.contains(&primary));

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
            admit_payload(primary, NpakEntryKind::Model, &model_bytes, &[]).unwrap();
        assert!(
            model_embedded
                .refs
                .required_typed
                .contains(&(sub, NpakEntryKind::Mesh))
        );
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
    fn admission_checks_pose_database_clip_count_and_hot_clips() {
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
            admit_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[]),
            Err(ExternalToolError::InvalidProductPayload {
                kind: NpakEntryKind::PoseDatabase,
                ..
            })
        ));
        // Bare PDB0 with matching hot clip dependency succeeds and returns it.
        assert_eq!(
            admit_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[hot_a])
                .unwrap()
                .refs
                .required_typed,
            vec![(hot_a, NpakEntryKind::SkeletalClip)]
        );
        // NPDB with conflicting product_dependencies is rejected before NIC1.
        assert!(matches!(
            admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_b]),
            Err(ExternalToolError::InvalidProductPayload {
                kind: NpakEntryKind::PoseDatabase,
                ..
            })
        ));
        // NPDB with empty or matching product_dependencies succeeds and extracts hot_clips.
        assert_eq!(
            admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[])
                .unwrap()
                .refs
                .required_typed,
            vec![(hot_a, NpakEntryKind::SkeletalClip)]
        );
        assert_eq!(
            admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_a])
                .unwrap()
                .refs
                .required_typed,
            vec![(hot_a, NpakEntryKind::SkeletalClip)]
        );
    }
}
