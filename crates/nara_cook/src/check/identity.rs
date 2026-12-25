//! Advisory identity evidence for read-only checks and automatic sidecar repairs.
use super::*;
use crate::diagnostics::Applicability;
use nara_asset::AssetDatabaseError;
use nara_core::vfs::{VfsPath, read_bounded};
use std::{
    ffi::OsStr,
    time::{Duration, Instant},
};

pub(super) struct Rename {
    pub old: AssetSourcePath,
    pub new: AssetSourcePath,
    pub id: AssetId,
    pub digest: [u8; 32],
    pub meta_digest: [u8; 32],
    pub safe: bool,
}

pub(super) fn analyze(
    project: &Path,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    importers: &ImporterRegistry,
    diagnostics: &mut Vec<Diagnostic>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Rename>, ProjectCheckError> {
    // A process timeout or a cache read may observe a one-shot cancellation first.
    let mut cancelled = false;
    let stop = &mut || {
        cancelled = cancelled || stop();
        cancelled
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    for (error, diag) in scan.errors.iter().zip(diagnostics.iter_mut()) {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        if let AssetScanError::Database(AssetDatabaseError::DuplicateStableId {
            stable_id,
            existing_path,
            new_path,
        }) = error
        {
            let id = *stable_id;
            let first = existing_path.as_str();
            let second = new_path.as_str();
            let mut head = |path| head_id(project, path, deadline, stop) == Some(id);
            let history = [head(first), head(second)];
            if stop() {
                return Err(crate::source::Cancelled.into());
            }
            let [ids, a, b] =
                references(project, root, scan, [&id.to_string(), first, second], stop)?;
            diag.code = "nara.assets.duplicate_id".into();
            diag.notes.push(format!(
                "Scene/prefab text references to UUID {id}: {ids}, '{first}': {a}, '{second}': {b}."
            ));
            let owner = match history {
                [true, false] => Some((first, second, "Git HEAD")),
                [false, true] => Some((second, first, "Git HEAD")),
                _ if a > b => Some((first, second, "path references only")),
                _ if b > a => Some((second, first, "path references only")),
                _ => None,
            };
            if let Some((original, copy, evidence)) = owner {
                diag.path = Some(copy.into());
                diag.owner_path = Some(original.into());
                diag.message = format!(
                    "UUID {id} has likely original owner '{original}' ({evidence}) and duplicate '{copy}'."
                );
            } else {
                diag.owner_path = None;
                diag.message = format!(
                    "'{first}' and '{second}' share UUID {id}. The original owner is uncertain."
                );
            }
            diag.applicability = Some(Applicability::MaybeIncorrect);
            diag.help = Some(
                "Confirm the original and mint a fresh UUID only on the copy. Use nara asset cp for future copies.".into(),
            );
            diag.suggested_command = Some("nara asset cp <original> <new-path>".into());
        }
    }
    #[cfg(not(feature = "delivery"))]
    {
        let _ = importers;
        Ok(vec![])
    }
    #[cfg(feature = "delivery")]
    {
        let pairs = rename_candidates(project, root, scan, importers, stop)?;
        for r in &pairs {
            let message = format!(
                "'{}' appears to have been externally renamed to '{}'. NIC1 matches the source bytes for UUID {}.",
                r.old, r.new, r.id
            );
            let mut diag = Diagnostic::warning("nara.assets.rename_detected", "assets", message)
                .at_path(r.new.to_string());
            diag.asset_id = Some(r.id);
            diag.owner_path = Some(r.old.to_string());
            diag.applicability = Some(if r.safe {
                Applicability::MachineApplicable
            } else {
                Applicability::MaybeIncorrect
            });
            if r.safe {
                diag.suggested_command = Some("nara check --fix --dry-run".into());
            } else {
                diag.notes.push(
                    "Ambiguous identity. Confirm the matching source before moving its sidecar."
                        .into(),
                );
            }
            diag.help = Some(format!(
                "Recover '{}.meta' as '{}.meta' to preserve the UUID. Use nara asset mv for future renames.",
                r.old, r.new
            ));
            diagnostics.push(diag);
        }
        Ok(pairs)
    }
}

fn head_id(
    project: &Path,
    path: &str,
    deadline: Instant,
    stop: &mut dyn FnMut() -> bool,
) -> Option<AssetId> {
    use crate::process::{ProcessLimits, exchange_isolated};
    if nara_core::fs::is_link_at(&project.join(".git")).ok()? {
        return None;
    }
    let git = crate::cargo::program_path(OsStr::new("git")).ok()?;
    let time = deadline
        .checked_duration_since(Instant::now())?
        .min(Duration::from_secs(1));
    let limits = ProcessLimits {
        memory_bytes: None,
        cpu_time_secs: None,
        wall_time: time,
        max_active_processes: None,
        read_only_fs: false,
        max_stdout_bytes: 64 * 1024,
        max_stderr_bytes: 4096,
    };
    let out = exchange_isolated(
        project,
        &git,
        &[
            "--no-pager".into(),
            "--no-replace-objects".into(),
            "show".into(),
            "--no-textconv".into(),
            "--no-ext-diff".into(),
            format!("HEAD:{path}.meta").into(),
        ],
        &[
            ("GIT_TERMINAL_PROMPT", OsStr::new("0")),
            ("GIT_OPTIONAL_LOCKS", OsStr::new("0")),
            ("GIT_NO_LAZY_FETCH", OsStr::new("1")),
            ("GIT_ALLOW_PROTOCOL", OsStr::new("")),
        ],
        &[],
        &limits,
        stop,
    )
    .ok()?;
    if out.breach.is_some() || !out.status?.success() {
        return None;
    }
    Some(
        AssetMeta::from_ron(String::from_utf8(out.stdout).ok()?)
            .ok()?
            .id(),
    )
}

fn references(
    project: &Path,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    needles: [&str; 3],
    stop: &mut dyn FnMut() -> bool,
) -> Result<[usize; 3], ProjectCheckError> {
    let mut counts = [0; 3];
    let Ok(directory) = DirAssetSource::new(project) else {
        return Ok(counts);
    };
    let missing = scan.errors.iter().filter_map(|e| {
        if let AssetScanError::MissingSidecar { path } = e {
            Some(path)
        } else {
            None
        }
    });
    for path in scan
        .database
        .records()
        .map(|r| r.path())
        .chain(missing)
        .filter(|p| is_scene_or_prefab_path(p.as_str()))
    {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let Ok(bytes) = VfsPath::new(path.as_str())
            .and_then(|p| directory.open(&p))
            .and_then(|mut f| read_bounded(&mut f, 16 * 1024 * 1024))
        else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (count, needle) in counts.iter_mut().zip(needles) {
            *count += text.matches(needle).count();
            if let Some(rel) = needle
                .strip_prefix(root.as_str())
                .and_then(|p| p.strip_prefix('/'))
            {
                *count += text.matches(&format!("\"{rel}\"")).count();
            }
        }
    }
    Ok(counts)
}

#[cfg(feature = "delivery")]
fn rename_candidates(
    project: &Path,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    importers: &ImporterRegistry,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Rename>, ProjectCheckError> {
    use nara_asset::{
        AssetRecord, ImportContext,
        cook::{RenameEvidence, host_import_target},
    };
    use std::collections::BTreeMap;
    let mut missing = vec![];
    let mut orphans = vec![];
    for error in &scan.errors {
        match error {
            AssetScanError::MissingSidecar { path } => missing.push(path),
            AssetScanError::OrphanSidecar { path } => orphans.push(path),
            _ => {}
        }
    }
    if missing.is_empty() || orphans.is_empty() {
        return Ok(vec![]);
    }
    let evidence = match RenameEvidence::read(project, stop) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::Interrupted && stop() => {
            return Err(crate::source::Cancelled.into());
        }
        Err(_) => return Ok(vec![]),
    };
    let tx = AuthoringTransaction::new(project).map_err(|e| tx_project_error(project, e))?;
    let directory =
        DirAssetSource::new(project).map_err(|e| tx_project_error(project, e.into()))?;
    let mut complete = scan.errors.iter().all(|e| {
        matches!(
            e,
            AssetScanError::MissingSidecar { .. }
                | AssetScanError::OrphanSidecar { .. }
                | AssetScanError::AmbiguousImporter { .. }
                | AssetScanError::UnsupportedDiscovery { .. }
        )
    });
    let mut candidates = vec![];
    let mut owners = BTreeMap::new();
    for path in orphans {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let Some(old) = path
            .as_str()
            .strip_suffix(".meta")
            .and_then(|s| AssetSourcePath::new(s).ok())
        else {
            complete = false;
            continue;
        };
        let Some(meta) = tx
            .open_input(path.as_str())
            .ok()
            .flatten()
            .and_then(|mut f| read_bounded(&mut f, 64 * 1024).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| AssetMeta::from_ron(s).ok())
        else {
            complete = false;
            continue;
        };
        *owners.entry(meta.id()).or_insert(0) += 1;
        let mut db = ProjectAssetDatabase::default();
        db.insert(AssetRecord::from_meta(old.clone(), meta.clone()))
            .map_err(AssetScanError::from)?;
        candidates.push((old, meta, db));
    }
    let target = host_import_target();
    let mut pairs = vec![];
    let mut old_counts = BTreeMap::new();
    let mut new_counts = BTreeMap::new();
    for new in missing {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let Some(bytes) = tx
            .open_input(new.as_str())
            .ok()
            .flatten()
            .and_then(|mut f| read_bounded(&mut f, 256 * 1024 * 1024).ok())
        else {
            complete = false;
            continue;
        };
        let digest = blake3::hash(&bytes);
        for (old, meta, db) in &candidates {
            if stop() {
                return Err(crate::source::Cancelled.into());
            }
            let source = ProjectAssetSource::new(&directory, db);
            let context = ImportContext::new(meta, &target)
                .with_project_source(&source, AssetPathScope::under(root.clone()));
            if !evidence.matches(old, &bytes, digest, &context, importers) {
                continue;
            }
            *old_counts.entry(old.clone()).or_insert(0) += 1;
            *new_counts.entry(new.clone()).or_insert(0) += 1;
            let id = meta.id();
            let safe = owners[&id] == 1
                && scan.database.record_for_stable_id(id).is_none()
                && old.as_str().to_lowercase() != new.as_str().to_lowercase()
                && importers
                    .importer_for_path(new)
                    .unwrap_or(nara_asset::RAW_IMPORTER)
                    == meta.importer();
            pairs.push(Rename {
                old: old.clone(),
                new: new.clone(),
                id,
                digest: digest.into(),
                meta_digest: blake3::hash(meta.as_ron().as_bytes()).into(),
                safe,
            });
        }
    }
    for pair in &mut pairs {
        pair.safe &= complete && old_counts[&pair.old] == 1 && new_counts[&pair.new] == 1;
    }
    Ok(pairs)
}
