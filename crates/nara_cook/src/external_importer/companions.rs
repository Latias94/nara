//! Snapshot and verify project companion reads across the process boundary.
use super::*;
use nara_asset::{AssetMeta, ImportDependencyIo, MAX_META_BYTES};
use nara_core::fs::FileIdentity;
use std::io::Read;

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
    if dependencies.is_empty() {
        return Ok(());
    }
    let dep_io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
    let root = SafeDir::open_for_lookup(project_root.as_path())?;
    let mut companion_bytes = MAX_BUNDLE;
    let mut seen_companions = BTreeSet::new();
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
        let project_rel = resolve_companion_project_path(&dep_io, dep_str)
            .ok_or_else(|| invalid("companion path escapes project asset root"))?;
        if !seen_companions.insert(project_rel.clone()) {
            continue;
        }
        let id = ctx.resolve_relative_path(dep_str)?;
        let (bytes, observed_meta) = ctx.read_dependency_source_with_meta(id, companion_bytes)?;
        companion_bytes -= bytes.len();
        verify_companion_stability(
            &root,
            &project_rel,
            &bytes,
            &observed_meta,
            pre_snapshot.get(&project_rel),
            exec_started,
            &dep_io,
        )?;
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

struct FileSnapshot {
    identity: FileIdentity,
    modified: SystemTime,
    len: u64,
    content: Option<hash::Hash>,
}

impl FileSnapshot {
    fn matches_observation(&self, observed: &Self) -> bool {
        self.identity == observed.identity
            && self.modified == observed.modified
            && self.len == observed.len
            && self
                .content
                .is_none_or(|digest| Some(digest) == observed.content)
    }
}

pub(super) struct PreSpawnCompanionSnapshot {
    source: FileSnapshot,
    sidecar: FileSnapshot,
}

fn fingerprint(file: fs::File, limit: u64, remaining: &mut u64) -> io::Result<FileSnapshot> {
    let meta = file.metadata()?;
    let len = meta.len();
    let mut snapshot = FileSnapshot {
        identity: FileIdentity::of(&file)?,
        modified: meta.modified()?,
        len,
        content: None,
    };
    if len > limit || len > *remaining {
        return Ok(snapshot);
    }
    // Charge attempted reads too. A short read must never refund a speculative scan.
    *remaining -= len;
    let mut hash = hash::Hasher::new();
    if io::copy(&mut file.take(len + 1), &mut hash)? != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "companion length changed during read",
        ));
    }
    snapshot.content = Some(hash.finalize());
    Ok(snapshot)
}

fn snapshot(
    root: &SafeDir,
    relative: &str,
    source_limit: u64,
    remaining: &mut u64,
) -> io::Result<PreSpawnCompanionSnapshot> {
    let path = VfsPath::new(relative)?;
    let (parent, name) = relative_parent(root, &path)?;
    // Both regular files must come from the same open directory, even across a rename.
    let parent = parent.as_ref().unwrap_or(root);
    let source = parent.open_file(name)?;
    let sidecar = parent.open_file(&format!("{name}.meta"))?;
    Ok(PreSpawnCompanionSnapshot {
        source: fingerprint(source, source_limit, remaining)?,
        sidecar: fingerprint(sidecar, MAX_META_BYTES as u64, remaining)?,
    })
}

pub(super) fn capture_pre_spawn_companions(
    project_root: &CanonicalPath,
    dep_io: &ImportDependencyIo,
) -> BTreeMap<String, PreSpawnCompanionSnapshot> {
    // Bound speculative opens as well as hashing. Within the file budget, keep
    // metadata even when source or sidecar bytes exceed the remaining hash budget.
    let mut snapshots = BTreeMap::new();
    let Ok(root) = SafeDir::open_for_lookup(project_root.as_path()) else {
        return snapshots;
    };
    let mut remaining = MAX_PRE_SNAPSHOT_TOTAL_BYTES;
    // The catalogue iterates in deterministic project-relative path order.
    for path in dep_io.catalog_paths().take(MAX_PRE_SNAPSHOT_FILES) {
        if let Ok(pair) = snapshot(
            &root,
            path.as_str(),
            MAX_PRE_SNAPSHOT_FILE_BYTES,
            &mut remaining,
        ) {
            snapshots.insert(path.as_str().to_owned(), pair);
        }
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
    // Stream the second read rather than duplicating a potentially 256 MiB buffer.
    let limit = observed_bytes.len() as u64;
    let mut remaining = limit + MAX_META_BYTES as u64;
    let current = snapshot(root, project_rel, limit, &mut remaining)?;
    if current.source.content != Some(hash::hash_bytes(observed_bytes)) {
        return Err(ExternalToolError::Invalid(
            "companion dependency changed during import".into(),
        ));
    }
    if current.sidecar.content != Some(hash::hash_bytes(observed_meta.as_ron().as_bytes())) {
        return Err(ExternalToolError::Invalid(
            "companion sidecar changed during import".into(),
        ));
    }
    // The declared reads above are always hashed. Beyond the speculative scan,
    // require both timestamps to predate execution, even on coarse filesystems.
    if pre_snapshot.is_some_and(|pre| {
        !pre.source.matches_observation(&current.source)
            || !pre.sidecar.matches_observation(&current.sidecar)
    }) || current.source.modified >= exec_started
        || current.sidecar.modified >= exec_started
    {
        dep_io.invalidate_observations();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::{AssetPathScope, AssetSourcePath};

    #[test]
    fn budget_misses_require_old_timestamps_and_all_available_evidence_to_match() {
        let dir = tempfile::tempdir().unwrap();
        let meta = AssetMeta::from_ron(
            r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000002",importer:"nara.raw",settings:())"#,
        ).unwrap();
        fs::write(dir.path().join("words.bin"), b"alpha").unwrap();
        fs::write(dir.path().join("words.bin.meta"), meta.as_ron()).unwrap();
        let root = SafeDir::open_for_lookup(dir.path()).unwrap();
        let io = ImportDependencyIo::new(
            Default::default(),
            AssetPathScope::ROOT,
            &AssetSourcePath::new("entry.txt").unwrap(),
            |_| unreachable!(),
        )
        .unwrap();
        let mut budget = 5;
        let partial = snapshot(&root, "words.bin", 5, &mut budget).unwrap();
        assert!(partial.source.content.is_some());
        assert!(partial.sidecar.content.is_none());
        assert_eq!(budget, 0);
        let mut budget = 5 + meta.as_ron().len() as u64;
        let pre = snapshot(&root, "words.bin", 5, &mut budget).unwrap();
        assert_eq!(budget, 0);
        let mut metadata_only = snapshot(&root, "words.bin", 0, &mut 0).unwrap();
        assert!(metadata_only.source.content.is_none());
        metadata_only.source.len += 1;
        let started = pre.source.modified.max(pre.sidecar.modified) + Duration::from_secs(1);
        for (evidence, start, valid) in [
            (Some(&pre), started, true),
            (Some(&partial), started, true),
            (Some(&metadata_only), started, false),
            (None, started, true),
            (None, pre.source.modified, false),
            (None, pre.sidecar.modified, false),
        ] {
            let (result, manifest) = io.observe_dependencies(|source| {
                verify_companion_stability(
                    &root,
                    "words.bin",
                    b"alpha",
                    &meta,
                    evidence,
                    start,
                    &source,
                )
            });
            result.unwrap();
            assert_eq!(manifest.is_some(), valid);
        }
        fs::write(dir.path().join("words.bin"), b"bravo").unwrap();
        // Same length, identity and timestamp still require a captured hash to agree.
        fs::File::options()
            .write(true)
            .open(dir.path().join("words.bin"))
            .unwrap()
            .set_modified(pre.source.modified)
            .unwrap();
        let (result, manifest) = io.observe_dependencies(|source| {
            verify_companion_stability(
                &root,
                "words.bin",
                b"bravo",
                &meta,
                Some(&pre),
                started,
                &source,
            )
        });
        result.unwrap();
        assert!(manifest.is_none());
    }
}
