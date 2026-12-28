//! Snapshot and verify project companion reads across the process boundary.
use super::*;
use nara_asset::{AssetMeta, ImportDependencyIo, MAX_META_BYTES};
use nara_core::fs::{FileIdentity, is_link};
const MAX_PRE_SNAPSHOT_FILES: usize = 256;
const MAX_PRE_SNAPSHOT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PRE_SNAPSHOT_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn record(
    project_root: &CanonicalPath,
    ctx: &ImportContext<'_>,
    dependencies: Vec<PathBuf>,
    pre_snapshot: &BTreeMap<String, PreSpawnCompanionSnapshot>,
    exec_started: SystemTime,
) -> Result<(), ExternalToolError> {
    let invalid = |message: &str| ExternalToolError::Invalid(message.into());
    // Honest companion caching (ADR-005): validate every declared companion is confined to the
    // project asset root without links, hash it into the dependency manifest, and refuse to
    // cache runs where any companion or sidecar was modified after tool execution began.
    let mut companion_bytes = MAX_BUNDLE;
    let mut seen_companions = BTreeSet::new();
    let project_safe_root = (!dependencies.is_empty())
        .then(|| SafeDir::open_for_lookup(project_root.as_path()))
        .transpose()?;
    for dependency in dependencies {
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
        let (bytes, observed_meta) = ctx.read_dependency_source_with_meta(id, companion_bytes)?;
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

    Ok(())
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

pub(super) struct PreSpawnCompanionSnapshot {
    identity: FileIdentity,
    len: u64,
    mtime: Option<SystemTime>,
    content_hash: Option<hash::Hash>,
    sidecar_identity: FileIdentity,
    sidecar_mtime: Option<SystemTime>,
    sidecar_hash: hash::Hash,
}

pub(super) fn capture_pre_spawn_companions(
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
