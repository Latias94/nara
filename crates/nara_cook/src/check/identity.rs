//! Advisory identity evidence for read-only checks and automatic sidecar repairs.
use super::*;
#[cfg(feature = "delivery")]
use crate::diagnostics::Applicability;
use nara_asset::AssetDatabaseError;
use nara_core::vfs::read_bounded;
use std::collections::{BTreeMap, BTreeSet};
use std::{
    ffi::OsStr,
    time::{Duration, Instant},
};

#[cfg(feature = "delivery")]
struct Rename {
    old: AssetSourcePath,
    new: AssetSourcePath,
    id: AssetId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Matched,
    ConfirmedMismatch,
    Unknown,
}

pub(super) fn analyze(
    project: &Path,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    importers: &ImporterRegistry,
    diagnostics: &mut Vec<Diagnostic>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), ProjectCheckError> {
    // A process timeout or a cache read may observe a one-shot cancellation first.
    let mut cancelled = false;
    let stop = &mut || {
        cancelled = cancelled || stop();
        cancelled
    };
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut groups = BTreeMap::<AssetId, BTreeSet<&str>>::new();
    for error in &scan.errors {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        if let AssetScanError::Database(AssetDatabaseError::DuplicateStableId {
            stable_id,
            existing_path,
            new_path,
        }) = error
        {
            groups
                .entry(*stable_id)
                .or_default()
                .extend([existing_path.as_str(), new_path.as_str()]);
        }
    }
    let mut history = BTreeMap::new();
    let mut seen = BTreeSet::new();
    diagnostics.retain(|d| d.code != "nara.assets.duplicate_asset_id" || seen.insert(d.asset_id));
    for diag in diagnostics
        .iter_mut()
        .filter(|d| d.code == "nara.assets.duplicate_asset_id")
    {
        let Some(id) = diag.asset_id else { continue };
        let Some(paths) = groups.get(&id) else {
            continue;
        };
        let mut matched = vec![];
        let mut unknown = false;
        for &path in paths {
            let evidence = history.entry(path).or_insert_with(|| {
                head_id(project, path, id, deadline, stop).unwrap_or(Head::Unknown)
            });
            match evidence {
                Head::Matched => matched.push(path),
                Head::Unknown => unknown = true,
                Head::ConfirmedMismatch => {}
            }
            if stop() {
                return Err(crate::source::Cancelled.into());
            }
        }
        let uuid = id.to_string();
        let needles: Vec<_> = std::iter::once(uuid.as_str())
            .chain(paths.iter().copied())
            .collect();
        let counts = references(project, root, scan, &needles, stop)?;
        let refs = paths
            .iter()
            .zip(&counts[1..])
            .map(|(path, n)| format!("'{path}': {n}"))
            .collect::<Vec<_>>()
            .join(", ");
        diag.notes.push(format!(
            "Scene/prefab text references to UUID {id}: {}, {refs}.",
            counts[0]
        ));
        let owner = match matched.as_slice() {
            [only] if !unknown => Some((*only, "Git HEAD")),
            [] => {
                let max = counts[1..].iter().copied().max().unwrap_or(0);
                let mut leaders = paths.iter().zip(&counts[1..]).filter(|(_, n)| **n == max);
                leaders
                    .next()
                    .filter(|_| max > 0 && leaders.next().is_none())
                    .map(|(path, _)| (*path, "path references only"))
            }
            _ => None,
        };
        let names = paths.iter().copied().collect::<Vec<_>>().join(", ");
        diag.owner_path = owner.map(|(path, _)| path.into());
        diag.path = paths
            .iter()
            .find(|p| Some(**p) != diag.owner_path.as_deref())
            .map(|p| p.to_string());
        diag.message = match owner {
            Some((original, evidence)) => format!(
                "Assets {names} share UUID {id}. The likely original is '{original}' ({evidence})."
            ),
            None => format!("Assets {names} share UUID {id}. The original owner is uncertain."),
        };
        if unknown {
            diag.notes.push("Git HEAD evidence is incomplete.".into());
        }
    }
    #[cfg(not(feature = "delivery"))]
    let _ = importers;
    #[cfg(feature = "delivery")]
    {
        let pairs = rename_candidates(project, root, scan, importers, stop)?;
        for r in &pairs {
            let message = format!(
                "'{}' matches historical NIC1 data for '{}' (UUID {}). The last source version is unknown.",
                r.new, r.old, r.id
            );
            let mut diag = Diagnostic::warning("nara.assets.rename_detected", "assets", message)
                .at_path(r.new.to_string());
            diag.asset_id = Some(r.id);
            diag.owner_path = Some(r.old.to_string());
            diag.applicability = Some(Applicability::MaybeIncorrect);
            diag.help = Some(format!(
                "Inspect the source history. If this was a rename, move '{}.meta' to '{}.meta' manually. Use nara asset mv for future renames.",
                r.old, r.new
            ));
            diagnostics.push(diag);
        }
    }
    Ok(())
}

fn head_id(
    project: &Path,
    path: &str,
    id: AssetId,
    deadline: Instant,
    stop: &mut dyn FnMut() -> bool,
) -> Option<Head> {
    use crate::process::{ProcessLimits, exchange_isolated};
    if nara_core::fs::is_link_at(&project.join(".git")).ok()? {
        return None;
    }
    let git = crate::cargo::program_path(OsStr::new("git")).ok()?;
    let mut run = |args: &[&str]| {
        let time = deadline
            .checked_duration_since(Instant::now())?
            .min(Duration::from_secs(3));
        let limits = ProcessLimits {
            memory_bytes: None,
            cpu_time_secs: None,
            wall_time: time,
            max_active_processes: None,
            read_only_fs: false,
            max_stdout_bytes: 64 * 1024,
            max_stderr_bytes: 4096,
        };
        let args = ["--no-pager", "--no-replace-objects"]
            .into_iter()
            .chain(args.iter().copied())
            .map(Into::into)
            .collect::<Vec<_>>();
        let out = exchange_isolated(
            project,
            &git,
            &args,
            &[
                ("GIT_LITERAL_PATHSPECS", OsStr::new("1")),
                ("GIT_TERMINAL_PROMPT", OsStr::new("0")),
                ("GIT_OPTIONAL_LOCKS", OsStr::new("0")),
                ("GIT_NO_LAZY_FETCH", OsStr::new("1")),
                ("GIT_ALLOW_PROTOCOL", OsStr::new("")),
            ],
            &[],
            &limits,
            &mut *stop,
        )
        .ok()?;
        if out.breach.is_some() || !out.status?.success() {
            return None;
        }
        Some(out.stdout)
    };
    let meta = format!("{path}.meta");
    // An empty successful tree lookup confirms absence. A failed show is inconclusive.
    if run(&["ls-tree", "-z", "--name-only", "HEAD", "--", &meta])?.is_empty() {
        return Some(Head::ConfirmedMismatch);
    }
    let bytes = run(&[
        "show",
        "--no-textconv",
        "--no-ext-diff",
        &format!("HEAD:{meta}"),
    ])?;
    let found = AssetMeta::from_ron(String::from_utf8(bytes).ok()?)
        .ok()?
        .id();
    Some(if found == id {
        Head::Matched
    } else {
        Head::ConfirmedMismatch
    })
}

fn references(
    project: &Path,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    needles: &[&str],
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<usize>, ProjectCheckError> {
    let mut counts = vec![0; needles.len()];
    let Ok(tx) = AuthoringTransaction::new(project) else {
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
        let Some(bytes) = tx
            .open_input(path.as_str())
            .ok()
            .flatten()
            .and_then(|mut f| read_bounded(&mut f, 16 * 1024 * 1024).ok())
        else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (count, &needle) in counts.iter_mut().zip(needles) {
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
    let mut candidates = BTreeMap::<String, Vec<_>>::new();
    for path in orphans {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let Some(old) = path
            .as_str()
            .strip_suffix(".meta")
            .and_then(|s| AssetSourcePath::new(s).ok())
        else {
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
            continue;
        };

        let mut db = ProjectAssetDatabase::default();
        db.insert(AssetRecord::from_meta(old.clone(), meta.clone()))
            .map_err(AssetScanError::from)?;
        candidates
            .entry(meta.importer().to_owned())
            .or_default()
            .push((old, meta, db));
    }
    // The source itself has moved, so verify the receipt and archive generation only.
    let host = host_import_target();
    let verified =
        match crate::delivery::open_bake_archive(project, Path::new(root.as_str()), &mut *stop) {
            Ok(archive) => Some(archive),
            Err(e) if e.is_interrupted() => return Err(crate::source::Cancelled.into()),
            Err(_) => None,
        };
    let mut pairs = vec![];
    // Cap context lookups and diagnostics even for a Cartesian product of identical assets.
    const MAX_COMPARISONS: usize = 16_384;
    let mut remaining = MAX_COMPARISONS;
    for new in missing {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let importer = importers
            .importer_for_path(new)
            .unwrap_or(nara_asset::RAW_IMPORTER);
        let Some(compatible) = candidates.get(importer) else {
            continue;
        };
        if remaining == 0 {
            break;
        }
        let Some(bytes) = tx
            .open_input(new.as_str())
            .ok()
            .flatten()
            .and_then(|mut f| read_bounded(&mut f, 256 * 1024 * 1024).ok())
        else {
            continue;
        };
        let digest = blake3::hash(&bytes);
        let prefix = RenameEvidence::source_prefix(&bytes);
        for (old, meta, db) in compatible.iter().take(remaining) {
            remaining -= 1;
            if stop() {
                return Err(crate::source::Cancelled.into());
            }
            let source = ProjectAssetSource::new(&directory, db);
            // At most one published target in addition to local preview.
            let published = verified
                .as_ref()
                .map(|archive| archive.import_context(meta));
            if !std::iter::once(ImportContext::new(meta, &host))
                .chain(published)
                .any(|context| {
                    let context =
                        context.with_project_source(&source, AssetPathScope::under(root.clone()));
                    evidence.matches_prefix(old, &prefix, digest, &context, importers)
                })
            {
                continue;
            }
            pairs.push(Rename {
                old: old.clone(),
                new: new.clone(),
                id: meta.id(),
            });
        }
    }
    Ok(pairs)
}
