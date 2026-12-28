//! Resolve, fingerprint and freeze the executable before invoking the tool.
use super::*;
use nara_core::fs::{LinkedEntry, is_link};
use std::{
    io::{Read as _, Write as _},
    path::Component,
};
const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
fn hash_len_field(hasher: &mut hash::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(super) fn compute_cache_fingerprint(
    spec: &ExternalToolSpec,
    actual_binary_blake3: &str,
) -> String {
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
    fingerprint_selected_specs(project, table, |_| true)
}

pub(crate) fn fingerprint_selected_specs(
    project: &Path,
    table: &toml::Table,
    include: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, ExternalImporterFingerprint>, ExternalToolError> {
    let specs = parse_manifest_specs(table)?;
    let project_root = CanonicalPath::resolve_existing(project)?;
    let mut fingerprints = BTreeMap::new();
    for spec in specs.into_iter().filter(|spec| include(&spec.tool_id)) {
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
pub(super) struct VerifiedExecutableSnapshot {
    _dir: tempfile::TempDir,
    pub(super) executable: PathBuf,
    pub(super) binary_blake3: String,
}

impl VerifiedExecutableSnapshot {
    pub(super) fn create(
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
