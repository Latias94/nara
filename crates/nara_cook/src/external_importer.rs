//! Trusted, process-isolated custom importers. Tools run with the user's privileges.
//! They must declare every companion read for verified NIC1 reuse.
//!
//! `[plugins.external_importers]` contains `tools = [{ tool_id = ..., ... }]`.
//! Executables resolve relative to the project. The tool runs in a private directory,
//! receives a snapshot of the exact cache input, and writes under `output_dir`.
use crate::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    process::{ProjectTrust, ToolWaitError, exchange_tool_frame, private_tempdir_in},
};
use nara_asset::cook::hash;
use nara_asset::{
    AssetImporter, AssetProductRef, ImportContext, ImportError, ImportedBundle, ImportedProduct,
    ImporterRegistry, NpakEntryKind,
};
use nara_core::{
    fs::{SafeDir, single_link},
    vfs::{VfsPath, read_bounded},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_STREAM: usize = 64 * 1024 * 1024;
const MAX_BUNDLE: usize = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ExternalToolError {
    #[error("external importers require explicit project trust (--trusted)")]
    UntrustedExternalTool,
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

// Cook has no development transport dependency. The native projection accepts the
// public nara_dev_protocol spec through serde, also used by the TOML loader.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandSpec {
    tool_id: String,
    executable: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    extensions: Vec<String>,
    version: String,
    content_digest: Option<String>,
    timeout_ms: u64,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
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

impl CommandSpec {
    fn validate(&self) -> Result<(), ExternalToolError> {
        if !valid(&self.tool_id, 128)
            || self.tool_id.chars().any(char::is_whitespace)
            || !self.executable.to_str().is_some_and(|s| valid(s, 4096))
            || !valid(&self.version, 128)
            || self.content_digest.as_ref().is_some_and(|s| !valid(s, 256))
            || !(100..=300_000).contains(&self.timeout_ms)
            || ![self.max_stdout_bytes, self.max_stderr_bytes]
                .into_iter()
                .all(|n| (1..=MAX_STREAM).contains(&n))
            || self.args.len() > 128
            || self
                .args
                .iter()
                .any(|s| s.len() > 4096 || s.chars().any(char::is_control))
            || !(1..=64).contains(&self.extensions.len())
            || self.extensions.iter().any(|s| {
                let suffix = s.strip_prefix('.').unwrap_or(s);
                suffix.len() > 128 || NpakEntryKind::custom(suffix).is_err()
            })
        {
            return Err(ExternalToolError::Invalid(
                "check tool ID, executable, arguments, extensions, version and limits".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    protocol_version: u32,
    status: String,
    products: Vec<Product>,
    dependencies: Vec<String>,
    diagnostics: Vec<Message>,
    tool_fingerprint: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Product {
    path: String,
    name: Option<String>,
    kind: String,
    #[serde(default)]
    #[allow(dead_code)]
    product_dependencies: Vec<nara_asset::AssetProductRef>,
    #[serde(default)]
    #[allow(dead_code)]
    compression: nara_dev_protocol::external_tool::ExternalProductCompression,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    level: DiagnosticSeverity,
    code: String,
    message: String,
}

#[derive(Clone, Default)]
pub(crate) struct ToolRun {
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) ids: BTreeSet<String>,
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
    spec: CommandSpec,
    scratch_dir: Option<PathBuf>,
    fingerprint: String,
    extensions: Vec<&'static str>,
    run: ToolRun,
}

impl ExternalImporterBridge {
    /// Accepts `nara_dev_protocol::external_tool::ExternalToolSpec`. Trust must come
    /// from the caller, never from a project manifest or child response.
    pub fn new(
        project: &Path,
        spec: impl Serialize,
        trust: ProjectTrust,
    ) -> Result<Self, ExternalToolError> {
        if trust != ProjectTrust::Trusted {
            return Err(ExternalToolError::UntrustedExternalTool);
        }
        Self::prepare(
            project,
            serde_json::from_value(serde_json::to_value(spec)?)?,
            ToolRun::default(),
        )
    }

    fn prepare(
        project: &Path,
        mut spec: CommandSpec,
        run: ToolRun,
    ) -> Result<Self, ExternalToolError> {
        spec.validate()?;
        let mut hash = hash::Hasher::new();
        hash.update(b"nara.external-importer\0")
            .update(&PROTOCOL.to_le_bytes());
        hash.update(&serde_json::to_vec(&spec)?);
        // Hash the declared command before resolving a checkout-relative executable.
        spec.executable = project.join(&spec.executable).canonicalize()?;
        if spec.content_digest.is_none() {
            let mut tool = nara_core::vfs::open_regular(&spec.executable)?;
            io::copy(&mut tool, &mut hash)?;
        }
        let fingerprint = hash.finalize().to_hex().to_string();
        let extensions = intern_extensions(std::mem::take(&mut spec.extensions))?;
        Ok(Self {
            spec,
            scratch_dir: None,
            fingerprint,
            extensions,
            run,
        })
    }

    /// Selects the parent for private per-import directories. Without an override,
    /// Cook uses NARA_COOK_SCRATCH_DIR, then the system temporary directory.
    #[must_use]
    pub fn with_scratch_dir(mut self, directory: impl Into<PathBuf>) -> Self {
        self.scratch_dir = Some(directory.into());
        self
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
        let mut request = serde_json::to_vec(&serde_json::json!({
            "protocol_version": PROTOCOL,
            "tool_id": spec.tool_id,
            "asset_id": ctx.source_id().to_string(),
            "source_path": source
                .to_str()
                .ok_or_else(|| ExternalToolError::Invalid("non-UTF-8 source path".into()))?,
            "meta_ron": ctx.meta().as_ron(),
            "output_dir": output
                .to_str()
                .ok_or_else(|| ExternalToolError::Invalid("non-UTF-8 output directory".into()))?,
            "target_profile": ctx.target()
        }))?;
        request.push(b'\n');
        if request.len() > MAX_FRAME {
            return Err(ExternalToolError::Invalid("request frame too large".into()));
        }
        let args = spec.args.iter().map(OsString::from).collect::<Vec<_>>();
        let (status, stdout, stderr) = exchange_tool_frame(
            work.path(),
            &spec.executable,
            &args,
            &request,
            [spec.max_stdout_bytes.min(MAX_FRAME), spec.max_stderr_bytes],
            Duration::from_millis(spec.timeout_ms),
            cancelled,
        )?;
        if !status.success() {
            return Err(ExternalToolError::Exit {
                status,
                stderr: String::from_utf8_lossy(&stderr[..stderr.len().min(8192)]).into_owned(),
            });
        }
        let response: Response = serde_json::from_slice(&stdout)?;
        self.collect(ctx, root, response)
    }

    fn collect(
        &self,
        ctx: &ImportContext<'_>,
        root: SafeDir,
        response: Response,
    ) -> Result<ImportedBundle, ExternalToolError> {
        let invalid = |message: &str| ExternalToolError::Invalid(message.into());
        if response.protocol_version != PROTOCOL
            || response.products.len() > 1024
            || response.dependencies.len() > 4096
            || response.diagnostics.len() > 256
        {
            return Err(invalid("unsupported version or response limits exceeded"));
        }
        // The tool reports its own build identity. The host's NIC1 key also
        // covers invocation settings and cannot be derived from a v1 request.
        let expected = self
            .spec
            .content_digest
            .as_deref()
            .unwrap_or(&self.spec.version);
        if !valid(&response.tool_fingerprint, 256) || response.tool_fingerprint != expected {
            return Err(invalid("invalid or mismatched tool_fingerprint"));
        }
        let mut messages = Vec::new();
        for message in response.diagnostics {
            if !valid(&message.code, 128)
                || message.code.chars().any(char::is_whitespace)
                || !valid(&message.message, 8192)
            {
                return Err(invalid("invalid diagnostic"));
            }
            let mut diagnostic =
                Diagnostic::new(message.code, message.level, "import", message.message);
            diagnostic.asset_id = Some(ctx.source_id());
            diagnostic.path = ctx.source_path().map(ToString::to_string);
            messages.push(diagnostic);
        }
        if response.status != "ok" || !crate::diagnostics::diagnostics_ok(&messages) {
            return Err(ExternalToolError::Rejected(messages));
        }
        let mut companion_bytes = MAX_BUNDLE;
        for dependency in response.dependencies {
            if !valid(&dependency, 4096) {
                return Err(invalid("invalid companion path"));
            }
            let id = ctx.resolve_relative_path(&dependency)?;
            let bytes = ctx.read_dependency_source(id, companion_bytes)?;
            companion_bytes = companion_bytes.saturating_sub(bytes.len());
        }
        let mut primary = None;
        let mut others = Vec::new();
        let mut remaining = MAX_BUNDLE;
        for product in response.products {
            if !valid(&product.path, 4096) || !valid(&product.kind, 128) {
                return Err(invalid("invalid product"));
            }
            let path = VfsPath::new(product.path)?;
            let mut parts = path.as_str().rsplitn(2, '/');
            let filename = parts.next().ok_or_else(|| invalid("missing filename"))?;
            let mut parent = None;
            if let Some(prefix) = parts.next() {
                for part in prefix.split('/') {
                    parent = Some(parent.as_ref().unwrap_or(&root).open_dir(part)?);
                }
            }
            let mut file = parent.as_ref().unwrap_or(&root).open_file(filename)?;
            if !single_link(&file)? {
                return Err(invalid("hard-linked output"));
            }
            let bytes = read_bounded(&mut file, remaining)?;
            remaining = remaining.saturating_sub(bytes.len());
            let kind = if product.kind == "raw" {
                NpakEntryKind::Raw
            } else {
                NpakEntryKind::custom(&product.kind).map_err(|_| invalid("invalid product kind"))?
            };
            match product.name {
                Some(name) if valid(&name, 256) => {
                    let reference = AssetProductRef::named(ctx.source_id(), &name)
                        .ok_or_else(|| invalid("empty name"))?;
                    others.push(ImportedProduct::new(reference, kind, bytes, vec![]));
                }
                None if primary.is_none() => {
                    primary = Some(ImportedProduct::new(
                        AssetProductRef::primary(ctx.source_id()),
                        kind,
                        bytes,
                        vec![],
                    ))
                }
                _ => return Err(invalid("invalid product name or duplicate primary")),
            }
        }
        let bundle =
            ImportedBundle::new(primary.ok_or_else(|| invalid("missing primary"))?, others)?;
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

pub(crate) fn register(
    project: &Path,
    table: &toml::Table,
    trust: ProjectTrust,
    registry: &mut ImporterRegistry,
) -> Result<ToolRun, ExternalToolError> {
    if trust != ProjectTrust::Trusted {
        return Err(ExternalToolError::UntrustedExternalTool);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        tools: Vec<CommandSpec>,
    }
    let config: Config = table
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| ExternalToolError::Invalid(e.to_string()))?;
    if config.tools.len() > 64 {
        return Err(ExternalToolError::Invalid("too many tools".into()));
    }
    let mut run = ToolRun::default();
    for spec in config.tools {
        run.ids.insert(spec.tool_id.clone());
        registry.register(ExternalImporterBridge::prepare(project, spec, run.clone())?)?;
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

    #[test]
    fn explicit_scratch_directory_contains_the_snapshot_until_drop() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("tool"), b"tool").unwrap();
        let spec = serde_json::json!({
            "tool_id": "vendor.text", "version": "v1", "executable": "tool",
            "extensions": ["txt"], "max_stdout_bytes": 128, "max_stderr_bytes": 128,
            "timeout_ms": 1000
        });
        let scratch = root.path().join("staging");
        let bridge = ExternalImporterBridge::new(root.path(), spec, ProjectTrust::Trusted)
            .unwrap()
            .with_scratch_dir(&scratch);
        let work = bridge.stage("story.txt", b"hello").unwrap();
        let path = work.path().to_owned();
        assert_eq!(path.parent(), Some(scratch.as_path()));
        assert_eq!(fs::read(path.join("in/story.txt")).unwrap(), b"hello");
        assert!(path.join("out").is_dir());
        drop(work);
        assert!(!path.exists());
        assert!(scratch.is_dir());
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
        let mut spec = serde_json::json!({
            "tool_id": "vendor.text", "version": "v1", "args": [], "executable": "text",
            "extensions": ["txt"], "max_stdout_bytes": 128,
            "max_stderr_bytes": 128, "timeout_ms": 1000
        });
        let fingerprint = |s: &serde_json::Value| {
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
        spec["args"] = serde_json::json!(["--optimize"]);
        let optimized = fingerprint(&spec);
        assert_ne!(changed, optimized);
        spec["tool_id"] = "vendor.other".into();
        assert_ne!(optimized, fingerprint(&spec));
        spec["extensions"] = serde_json::json!(["bad..extension"]);
        assert!(matches!(
            ExternalImporterBridge::new(root.path(), spec, ProjectTrust::Trusted),
            Err(ExternalToolError::Invalid(_))
        ));
    }
}
