use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

use crate::dev_session::rebuild::CleanupGuard;
use nara_core::{
    ProjectWorkspaceLayout,
    fs::{LinkedEntry, SafeDir, is_link, is_link_at},
    paths::{pipeline_cache_dir, shared_ddc_dir},
};
use serde::Serialize;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CleanOptions {
    pub cache: bool,
    pub cook: bool,
    pub rebuild: bool,
    pub run: bool,
    pub trash: bool,
    pub local: bool,
    pub all: bool,
    pub shared_cache: bool,
    pub gpu_cache: bool,
    pub dry_run: bool,
}

const MAX_WALK_DEPTH: usize = 64;

#[derive(Debug, Default, Serialize)]
pub struct CleanEntry {
    pub scope: &'static str,
    pub path: String,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Serialize)]
pub struct SkippedEntry {
    pub scope: &'static str,
    pub path: String,
    pub reason: &'static str,
    pub detail: String,
}

#[derive(Debug, Default)]
pub struct CleanSummary {
    pub scopes: Vec<&'static str>,
    pub uncoordinated_estimate: bool,
    pub reclaimed_bytes: u64,
    pub reclaimed_files: u64,
    pub removed_any: bool,
    pub cleaned: Vec<CleanEntry>,
    pub skipped: Vec<SkippedEntry>,
}

impl CleanSummary {
    fn remove_dir_if_empty(&mut self, path: &Path) -> io::Result<()> {
        match fs::remove_dir(path) {
            Ok(()) => {
                self.removed_any = true;
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn remove_file_checked(&mut self, path: &Path, allow_busy: bool) -> io::Result<bool> {
        match fs::remove_file(path) {
            Ok(()) => {
                self.removed_any = true;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) if allow_busy && is_busy_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn record_cleaned(&mut self, scope: &'static str, path: String, bytes: u64, files: u64) {
        self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
        self.reclaimed_files = self.reclaimed_files.saturating_add(files);
        self.cleaned.push(CleanEntry {
            scope,
            path,
            bytes,
            files,
        });
    }

    fn record_skipped(
        &mut self,
        scope: &'static str,
        path: String,
        reason: &'static str,
        detail: impl Into<String>,
    ) {
        self.skipped.push(SkippedEntry {
            scope,
            path,
            reason,
            detail: detail.into(),
        });
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct WalkStats {
    bytes: u64,
    files: u64,
    had_skipped: bool,
}

enum OpenChild {
    Present(SafeDir),
    Missing,
    Symlink,
    NotDir,
}

enum LockProbe {
    Absent,
    Acquired(File),
    Busy,
    Symlink,
}

fn is_link_io_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LinkedEntry>())
}

fn open_child_safe(parent: &SafeDir, name: &str) -> io::Result<OpenChild> {
    match parent.open_dir(name) {
        Ok(dir) => Ok(OpenChild::Present(dir)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(OpenChild::Missing),
        Err(error) if is_link_io_error(&error) => Ok(OpenChild::Symlink),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(OpenChild::NotDir),
        Err(error) => Err(error),
    }
}

fn probe_lock(dir: &SafeDir, name: &str) -> io::Result<LockProbe> {
    let file = match dir.open_file(name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LockProbe::Absent),
        Err(error) if is_link_io_error(&error) => return Ok(LockProbe::Symlink),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => Ok(LockProbe::Acquired(file)),
        Err(TryLockError::WouldBlock) => Ok(LockProbe::Busy),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn is_busy_error(error: &io::Error) -> bool {
    let common = matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::ResourceBusy
            | io::ErrorKind::ExecutableFileBusy
    );
    #[cfg(windows)]
    {
        common || matches!(error.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        common
    }
}

#[derive(Clone, Copy)]
struct WalkPolicy {
    scope: &'static str,
    dry_run: bool,
    allow_busy_skip: bool,
}

fn clean_dir_entries(
    dir: &mut SafeDir,
    dir_path: &Path,
    display_prefix: &str,
    policy: WalkPolicy,
    skip_names: &[&str],
    depth: usize,
    summary: &mut CleanSummary,
) -> io::Result<WalkStats> {
    let WalkPolicy {
        scope,
        dry_run,
        allow_busy_skip,
    } = policy;
    if depth >= MAX_WALK_DEPTH {
        summary.record_skipped(
            scope,
            display_prefix.to_owned(),
            "depth_limit",
            "directory nesting exceeded safe clean depth limit",
        );
        return Ok(WalkStats {
            had_skipped: true,
            ..Default::default()
        });
    }
    let mut stats = WalkStats::default();
    for entry in dir.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            let child_display = format!("{display_prefix}/{}", entry.name.to_string_lossy());
            summary.record_skipped(
                scope,
                child_display,
                "invalid_name",
                "skipped non-UTF-8 entry name",
            );
            stats.had_skipped = true;
            continue;
        };
        if skip_names.contains(&name) {
            continue;
        }
        let child_path = dir_path.join(name);
        let child_display = format!("{display_prefix}/{name}");
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "symlink",
                    "refusing to follow or remove symbolic link or junction",
                );
                stats.had_skipped = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }
        if entry.is_dir {
            let child_stats = match open_child_safe(dir, name)? {
                OpenChild::Present(mut child_dir) => {
                    let result = clean_dir_entries(
                        &mut child_dir,
                        &child_path,
                        &child_display,
                        policy,
                        &[],
                        depth + 1,
                        summary,
                    )?;
                    drop(child_dir);
                    if !dry_run && !result.had_skipped {
                        let _ = summary.remove_dir_if_empty(&child_path);
                    }
                    result
                }
                OpenChild::Missing => WalkStats::default(),
                OpenChild::Symlink => {
                    summary.record_skipped(
                        scope,
                        child_display,
                        "symlink",
                        "refusing to traverse symlinked directory",
                    );
                    WalkStats {
                        had_skipped: true,
                        ..Default::default()
                    }
                }
                OpenChild::NotDir => WalkStats {
                    had_skipped: true,
                    ..Default::default()
                },
            };
            stats.bytes = stats.bytes.saturating_add(child_stats.bytes);
            stats.files = stats.files.saturating_add(child_stats.files);
            stats.had_skipped |= child_stats.had_skipped;
        } else {
            let meta = match fs::symlink_metadata(&child_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if is_link(&meta) {
                summary.record_skipped(
                    scope,
                    child_display,
                    "symlink",
                    "refusing to follow or remove symbolic link",
                );
                stats.had_skipped = true;
                continue;
            }
            if !meta.is_file() {
                stats.had_skipped = true;
                continue;
            }
            let len = meta.len();
            if dry_run || summary.remove_file_checked(&child_path, allow_busy_skip)? {
                stats.bytes = stats.bytes.saturating_add(len);
                stats.files = stats.files.saturating_add(1);
            } else {
                summary.record_skipped(
                    scope,
                    child_display,
                    "active_lock",
                    "file is currently held open by another process",
                );
                stats.had_skipped = true;
            }
        }
    }
    Ok(stats)
}

fn clean_locked_subdir(
    parent: &SafeDir,
    parent_path: &Path,
    child_name: &str,
    display_path: &str,
    lock_files: &[&str],
    policy: WalkPolicy,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let WalkPolicy { scope, dry_run, .. } = policy;
    let mut dir = match open_child_safe(parent, child_name)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                scope,
                display_path.to_owned(),
                "symlink",
                "refusing to traverse symlinked directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => {
            summary.record_skipped(
                scope,
                display_path.to_owned(),
                "not_a_directory",
                "expected a directory",
            );
            return Ok(true);
        }
    };
    // Keep the lock outside the tree being removed. Create it even for older
    // trash directories so the first editor operation cannot race this walk.
    let _trash_guard = if scope == "trash" {
        let probe = if dry_run {
            probe_lock(parent, "trash.lock")?
        } else {
            match parent.lock_file("trash.lock") {
                Ok(lock) => match lock.try_lock() {
                    Ok(()) => LockProbe::Acquired(lock),
                    Err(TryLockError::WouldBlock) => LockProbe::Busy,
                    Err(TryLockError::Error(error)) => return Err(error),
                },
                Err(error) if is_link_io_error(&error) => LockProbe::Symlink,
                Err(error) => return Err(error),
            }
        };
        match probe {
            LockProbe::Acquired(lock) => Some(lock),
            LockProbe::Absent => None,
            LockProbe::Busy | LockProbe::Symlink => {
                let (reason, detail) = if matches!(probe, LockProbe::Busy) {
                    ("active_lock", "editor trash operation is active")
                } else {
                    ("symlink", "refusing to follow trash.lock")
                };
                summary.record_skipped(scope, display_path.to_owned(), reason, detail);
                return Ok(true);
            }
        }
    } else {
        None
    };
    let child_path = parent_path.join(child_name);
    let mut guards = Vec::with_capacity(lock_files.len());
    let mut has_preserved_lock = false;
    for &lock_name in lock_files {
        match probe_lock(&dir, lock_name)? {
            LockProbe::Absent => {}
            LockProbe::Acquired(file) => {
                guards.push(file);
                has_preserved_lock = true;
            }
            LockProbe::Busy => {
                summary.record_skipped(
                    scope,
                    display_path.to_owned(),
                    "active_lock",
                    format!("{lock_name} is held by another process"),
                );
                return Ok(true);
            }
            LockProbe::Symlink => {
                summary.record_skipped(
                    scope,
                    format!("{display_path}/{lock_name}"),
                    "symlink",
                    "refusing to follow symlinked lockfile",
                );
                return Ok(true);
            }
        }
    }

    let stats = clean_dir_entries(
        &mut dir,
        &child_path,
        display_path,
        policy,
        lock_files,
        0,
        summary,
    )?;
    // Keep long-lived coordination lockfiles and their enclosing directory in place so
    // cooperating processes waiting on the same path never serialize against an unlinked inode.
    drop(guards);
    drop(dir);
    if !dry_run && !has_preserved_lock && !stats.had_skipped {
        summary.remove_dir_if_empty(&child_path)?;
    }
    if stats.files > 0 || (!has_preserved_lock && !stats.had_skipped) {
        summary.record_cleaned(scope, display_path.to_owned(), stats.bytes, stats.files);
    }
    Ok(stats.had_skipped)
}

fn clean_leased_dir(
    parent: &SafeDir,
    child_name: &str,
    child_path: &Path,
    child_display: &str,
    lease_busy_detail: &str,
    policy: WalkPolicy,
    summary: &mut CleanSummary,
) -> io::Result<WalkStats> {
    let WalkPolicy { scope, dry_run, .. } = policy;
    let mut slot = match open_child_safe(parent, child_name)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(WalkStats::default()),
        OpenChild::Symlink => {
            summary.record_skipped(
                scope,
                child_display.to_owned(),
                "symlink",
                format!("refusing to traverse symlinked {scope} directory"),
            );
            return Ok(WalkStats {
                had_skipped: true,
                ..Default::default()
            });
        }
        OpenChild::NotDir => {
            return Ok(WalkStats {
                had_skipped: true,
                ..Default::default()
            });
        }
    };
    let lease = match probe_lock(&slot, ".active")? {
        LockProbe::Absent => None,
        LockProbe::Acquired(file) => Some(file),
        LockProbe::Busy => {
            summary.record_skipped(
                scope,
                child_display.to_owned(),
                "active_lock",
                lease_busy_detail,
            );
            return Ok(WalkStats {
                had_skipped: true,
                ..Default::default()
            });
        }
        LockProbe::Symlink => {
            summary.record_skipped(
                scope,
                format!("{child_display}/.active"),
                "symlink",
                "refusing to follow symlinked .active lease",
            );
            return Ok(WalkStats {
                had_skipped: true,
                ..Default::default()
            });
        }
    };
    let mut stats = clean_dir_entries(
        &mut slot,
        child_path,
        child_display,
        policy,
        &[".active"],
        0,
        summary,
    )?;
    let had_lease = lease.is_some();
    drop(lease);
    if had_lease && !stats.had_skipped {
        let lease_path = child_path.join(".active");
        if let Ok(meta) = fs::symlink_metadata(&lease_path)
            && !is_link(&meta)
            && meta.is_file()
        {
            let len = meta.len();
            if dry_run || summary.remove_file_checked(&lease_path, true)? {
                stats.bytes = stats.bytes.saturating_add(len);
                stats.files = stats.files.saturating_add(1);
            } else {
                summary.record_skipped(
                    scope,
                    format!("{child_display}/.active"),
                    "active_lock",
                    format!("{lease_busy_detail} (became busy during cleanup)"),
                );
                stats.had_skipped = true;
            }
        }
    }
    drop(slot);
    if !dry_run && !stats.had_skipped {
        summary.remove_dir_if_empty(child_path)?;
    }
    Ok(stats)
}

fn clean_rebuild_dir(
    derived_dir: &SafeDir,
    derived_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let mut rebuild_dir = match open_child_safe(derived_dir, ProjectWorkspaceLayout::REBUILD_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                "rebuild",
                ProjectWorkspaceLayout::REBUILD_DIR_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked rebuild directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => return Ok(true),
    };
    let rebuild_path = derived_path.join(ProjectWorkspaceLayout::REBUILD_DIR);
    let mut any_skipped = false;
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    let mut cleaned_any_gen = false;

    for entry in rebuild_dir.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            summary.record_skipped(
                "rebuild",
                format!(
                    "{}/{}",
                    ProjectWorkspaceLayout::REBUILD_DIR_REL,
                    entry.name.to_string_lossy()
                ),
                "invalid_name",
                "skipped non-UTF-8 rebuild entry",
            );
            any_skipped = true;
            continue;
        };
        let child_path = rebuild_path.join(name);
        let child_display = format!("{}/{name}", ProjectWorkspaceLayout::REBUILD_DIR_REL);
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    "rebuild",
                    child_display,
                    "symlink",
                    "refusing to follow symlinked rebuild entry",
                );
                any_skipped = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }
        if entry.is_dir {
            let stats = clean_leased_dir(
                &rebuild_dir,
                name,
                &child_path,
                &child_display,
                "rebuild generation has an active .active lease",
                WalkPolicy {
                    scope: "rebuild",
                    dry_run,
                    allow_busy_skip: false,
                },
                summary,
            )?;
            any_skipped |= stats.had_skipped;
            if stats.files > 0 || !stats.had_skipped {
                total_bytes = total_bytes.saturating_add(stats.bytes);
                total_files = total_files.saturating_add(stats.files);
                cleaned_any_gen = true;
            }
        } else if let Ok(meta) = fs::symlink_metadata(&child_path)
            && meta.is_file()
        {
            let len = meta.len();
            if dry_run || summary.remove_file_checked(&child_path, true)? {
                total_bytes = total_bytes.saturating_add(len);
                total_files = total_files.saturating_add(1);
                cleaned_any_gen = true;
            } else {
                summary.record_skipped(
                    "rebuild",
                    child_display,
                    "active_lock",
                    "file is currently held open by another process",
                );
                any_skipped = true;
            }
        }
    }
    drop(rebuild_dir);
    if !dry_run && !any_skipped {
        summary.remove_dir_if_empty(&rebuild_path)?;
    }
    if cleaned_any_gen || !any_skipped {
        summary.record_cleaned(
            "rebuild",
            ProjectWorkspaceLayout::REBUILD_DIR_REL.to_owned(),
            total_bytes,
            total_files,
        );
    }
    Ok(any_skipped)
}

fn clean_tools_dir(
    state_dir: &SafeDir,
    derived_dir: &SafeDir,
    derived_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    // Check `.nara/run/locks/tools.lock` if present so we never delete tool cache under a live worker.
    let _tools_lock = match open_child_safe(state_dir, ProjectWorkspaceLayout::RUN_DIR)? {
        OpenChild::Present(run_dir) => {
            match open_child_safe(&run_dir, ProjectWorkspaceLayout::LOCKS_DIR)? {
                OpenChild::Present(locks_dir) => {
                    match probe_lock(&locks_dir, ProjectWorkspaceLayout::TOOLS_LOCK_FILE)? {
                        LockProbe::Absent => None,
                        LockProbe::Acquired(file) => Some(file),
                        LockProbe::Busy => {
                            if matches!(
                                open_child_safe(derived_dir, ProjectWorkspaceLayout::TOOLS_DIR)?,
                                OpenChild::Present(_)
                            ) {
                                summary.record_skipped(
                                    "tools",
                                    ProjectWorkspaceLayout::TOOLS_DIR_REL.to_owned(),
                                    "active_lock",
                                    "tools.lock is held by an active project tools worker",
                                );
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                        LockProbe::Symlink => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    };
    clean_locked_subdir(
        derived_dir,
        derived_path,
        ProjectWorkspaceLayout::TOOLS_DIR,
        ProjectWorkspaceLayout::TOOLS_DIR_REL,
        &[],
        WalkPolicy {
            scope: "tools",
            dry_run,
            allow_busy_skip: false,
        },
        summary,
    )
}

fn clean_run_tier(
    state_dir: &SafeDir,
    state_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<()> {
    let mut run_dir = match open_child_safe(state_dir, ProjectWorkspaceLayout::RUN_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(()),
        OpenChild::Symlink => {
            summary.record_skipped(
                "run",
                ProjectWorkspaceLayout::RUN_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked .nara/run directory",
            );
            return Ok(());
        }
        OpenChild::NotDir => return Ok(()),
    };
    let run_path = state_path.join(ProjectWorkspaceLayout::RUN_DIR);
    let mut any_skipped = false;

    for entry in run_dir.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            summary.record_skipped(
                "run",
                format!(
                    "{}/{}",
                    ProjectWorkspaceLayout::RUN_REL,
                    entry.name.to_string_lossy()
                ),
                "invalid_name",
                "skipped non-UTF-8 entry in .nara/run",
            );
            any_skipped = true;
            continue;
        };
        let child_path = run_path.join(name);
        let child_display = format!("{}/{name}", ProjectWorkspaceLayout::RUN_REL);
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    "run",
                    child_display,
                    "symlink",
                    "refusing to follow symlinked entry in .nara/run",
                );
                any_skipped = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }

        if name == ProjectWorkspaceLayout::LOCKS_DIR && entry.is_dir {
            any_skipped |= clean_run_locks(&run_dir, &run_path, dry_run, summary)?;
        } else if name == ProjectWorkspaceLayout::SESSION_DIR && entry.is_dir {
            any_skipped |= clean_run_session(&run_dir, &run_path, dry_run, summary)?;
        } else if name.starts_with(ProjectWorkspaceLayout::MCP_PLAY_DIR_PREFIX) && entry.is_dir {
            let stats = clean_leased_dir(
                &run_dir,
                name,
                &child_path,
                &child_display,
                "MCP play staging directory has an active .active lease",
                WalkPolicy {
                    scope: "run",
                    dry_run,
                    allow_busy_skip: true,
                },
                summary,
            )?;
            any_skipped |= stats.had_skipped;
            if stats.files > 0 || !stats.had_skipped {
                summary.record_cleaned("run", child_display, stats.bytes, stats.files);
            }
        } else if entry.is_dir {
            match open_child_safe(&run_dir, name)? {
                OpenChild::Present(mut sub) => {
                    let stats = clean_dir_entries(
                        &mut sub,
                        &child_path,
                        &child_display,
                        WalkPolicy {
                            scope: "run",
                            dry_run,
                            allow_busy_skip: true,
                        },
                        &[],
                        0,
                        summary,
                    )?;
                    drop(sub);
                    if !dry_run && !stats.had_skipped {
                        summary.remove_dir_if_empty(&child_path)?;
                    }
                    any_skipped |= stats.had_skipped;
                    if stats.files > 0 || !stats.had_skipped {
                        summary.record_cleaned("run", child_display, stats.bytes, stats.files);
                    }
                }
                OpenChild::Missing => {}
                OpenChild::Symlink => {
                    summary.record_skipped(
                        "run",
                        child_display,
                        "symlink",
                        "refusing to traverse symlinked directory",
                    );
                    any_skipped = true;
                }
                OpenChild::NotDir => any_skipped = true,
            }
        } else if let Ok(meta) = fs::symlink_metadata(&child_path)
            && meta.is_file()
        {
            let len = meta.len();
            if dry_run || summary.remove_file_checked(&child_path, true)? {
                summary.record_cleaned("run", child_display, len, 1);
            } else {
                summary.record_skipped(
                    "run",
                    child_display,
                    "active_lock",
                    "runtime file is currently held open",
                );
                any_skipped = true;
            }
        }
    }

    drop(run_dir);
    if !dry_run && !any_skipped {
        summary.remove_dir_if_empty(&run_path)?;
    }
    Ok(())
}

fn clean_run_locks(
    run_dir: &SafeDir,
    run_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let mut locks_dir = match open_child_safe(run_dir, ProjectWorkspaceLayout::LOCKS_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                "run",
                ProjectWorkspaceLayout::LOCKS_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked locks directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => return Ok(true),
    };
    let locks_path = run_path.join(ProjectWorkspaceLayout::LOCKS_DIR);
    let mut any_skipped = false;
    let mut preserved_locks = false;
    let mut bytes = 0u64;
    let mut files = 0u64;

    for entry in locks_dir.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            any_skipped = true;
            continue;
        };
        let child_path = locks_path.join(name);
        let child_display = format!("{}/{name}", ProjectWorkspaceLayout::LOCKS_REL);
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    "run",
                    child_display,
                    "symlink",
                    "refusing to follow symlinked lockfile",
                );
                any_skipped = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }
        if entry.is_dir {
            any_skipped = true;
            continue;
        }
        match probe_lock(&locks_dir, name)? {
            LockProbe::Absent => continue,
            LockProbe::Busy => {
                summary.record_skipped(
                    "run",
                    child_display,
                    "active_lock",
                    format!("{name} is held by another process"),
                );
                any_skipped = true;
                continue;
            }
            LockProbe::Symlink => {
                summary.record_skipped(
                    "run",
                    child_display,
                    "symlink",
                    "refusing to follow symlinked lockfile",
                );
                any_skipped = true;
                continue;
            }
            LockProbe::Acquired(file) => {
                if name.ends_with(".lock") {
                    // Long-lived coordination lockfiles (tools.lock, bake-lighting.lock,
                    // doc-*.lock) must stay in place to preserve cross-process inode locking.
                    drop(file);
                    preserved_locks = true;
                } else {
                    let len = file.metadata()?.len();
                    drop(file);
                    if dry_run || summary.remove_file_checked(&child_path, true)? {
                        bytes = bytes.saturating_add(len);
                        files = files.saturating_add(1);
                    } else {
                        summary.record_skipped(
                            "run",
                            child_display,
                            "active_lock",
                            format!("{name} became busy during cleanup"),
                        );
                        any_skipped = true;
                    }
                }
            }
        }
    }
    drop(locks_dir);
    if !dry_run && !preserved_locks && !any_skipped {
        summary.remove_dir_if_empty(&locks_path)?;
    }
    if files > 0 || (!preserved_locks && !any_skipped) {
        summary.record_cleaned(
            "run",
            ProjectWorkspaceLayout::LOCKS_REL.to_owned(),
            bytes,
            files,
        );
    }
    Ok(any_skipped)
}

fn clean_run_session(
    run_dir: &SafeDir,
    run_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let mut session_dir = match open_child_safe(run_dir, ProjectWorkspaceLayout::SESSION_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                "run",
                ProjectWorkspaceLayout::SESSION_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked session directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => return Ok(true),
    };
    let mut lock_names: Vec<String> = vec![
        ProjectWorkspaceLayout::SESSION_LOCK_FILE.to_owned(),
        ProjectWorkspaceLayout::SESSION_CLIENT_LOCK_FILE.to_owned(),
    ];
    for entry in session_dir.read_dir()? {
        if let Some(name) = entry.name.to_str()
            && name.ends_with(".lock")
            && !lock_names.iter().any(|existing| existing == name)
        {
            lock_names.push(name.to_owned());
        }
    }
    let lock_refs: Vec<&str> = lock_names.iter().map(String::as_str).collect();
    drop(session_dir);
    clean_locked_subdir(
        run_dir,
        run_path,
        ProjectWorkspaceLayout::SESSION_DIR,
        ProjectWorkspaceLayout::SESSION_REL,
        &lock_refs,
        WalkPolicy {
            scope: "run",
            dry_run,
            allow_busy_skip: false,
        },
        summary,
    )
}

fn clean_save_journal_dir(
    local_dir: &SafeDir,
    local_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let mut dir = match open_child_safe(local_dir, ProjectWorkspaceLayout::SAVE_JOURNAL_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                "local",
                ProjectWorkspaceLayout::SAVE_JOURNAL_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked save-journal directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => return Ok(true),
    };
    let journal_path = local_path.join(ProjectWorkspaceLayout::SAVE_JOURNAL_DIR);
    let lock = match probe_lock(&dir, "transaction.lock")? {
        LockProbe::Absent => None,
        LockProbe::Acquired(file) => Some(file),
        LockProbe::Busy => {
            summary.record_skipped(
                "local",
                ProjectWorkspaceLayout::SAVE_JOURNAL_REL.to_owned(),
                "active_lock",
                "save-journal transaction.lock is held by an active editor save",
            );
            return Ok(true);
        }
        LockProbe::Symlink => {
            summary.record_skipped(
                "local",
                format!(
                    "{}/transaction.lock",
                    ProjectWorkspaceLayout::SAVE_JOURNAL_REL
                ),
                "symlink",
                "refusing to follow symlinked save-journal lockfile",
            );
            return Ok(true);
        }
    };
    let entries = dir.read_dir()?;
    let has_pending = entries
        .iter()
        .any(|entry| entry.name == ProjectWorkspaceLayout::SAVE_JOURNAL_PENDING_FILE);
    if has_pending {
        summary.record_skipped(
            "local",
            ProjectWorkspaceLayout::SAVE_JOURNAL_REL.to_owned(),
            "pending_wal",
            "protected non-empty save-journal containing pending.ron",
        );
        return Ok(true);
    }
    let stats = clean_dir_entries(
        &mut dir,
        &journal_path,
        ProjectWorkspaceLayout::SAVE_JOURNAL_REL,
        WalkPolicy {
            scope: "local",
            dry_run,
            allow_busy_skip: false,
        },
        &["transaction.lock"],
        0,
        summary,
    )?;
    // Keep transaction.lock in place to preserve cross-process inode locking.
    let has_lock = lock.is_some();
    drop(lock);
    drop(dir);
    if !dry_run && !has_lock && !stats.had_skipped {
        summary.remove_dir_if_empty(&journal_path)?;
    }
    if stats.files > 0 || (!has_lock && !stats.had_skipped) {
        summary.record_cleaned(
            "local",
            ProjectWorkspaceLayout::SAVE_JOURNAL_REL.to_owned(),
            stats.bytes,
            stats.files,
        );
    }
    Ok(stats.had_skipped)
}

fn clean_tx_dir(
    local_dir: &SafeDir,
    local_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<bool> {
    let mut dir = match open_child_safe(local_dir, ProjectWorkspaceLayout::TX_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(false),
        OpenChild::Symlink => {
            summary.record_skipped(
                "local",
                ProjectWorkspaceLayout::TX_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked tx directory",
            );
            return Ok(true);
        }
        OpenChild::NotDir => return Ok(true),
    };
    let tx_path = local_path.join(ProjectWorkspaceLayout::TX_DIR);
    let lock = match probe_lock(&dir, ProjectWorkspaceLayout::TX_LOCK_FILE)? {
        LockProbe::Absent => None,
        LockProbe::Acquired(file) => Some(file),
        LockProbe::Busy => {
            summary.record_skipped(
                "local",
                ProjectWorkspaceLayout::TX_REL.to_owned(),
                "active_lock",
                "tx.lock is held by an active authoring transaction",
            );
            return Ok(true);
        }
        LockProbe::Symlink => {
            summary.record_skipped(
                "local",
                format!(
                    "{}/{}",
                    ProjectWorkspaceLayout::TX_REL,
                    ProjectWorkspaceLayout::TX_LOCK_FILE
                ),
                "symlink",
                "refusing to follow symlinked tx.lock",
            );
            return Ok(true);
        }
    };
    let has_pending_wal = dir
        .read_dir()?
        .iter()
        .any(|entry| entry.name != ProjectWorkspaceLayout::TX_LOCK_FILE);
    if has_pending_wal {
        summary.record_skipped(
            "local",
            ProjectWorkspaceLayout::TX_REL.to_owned(),
            "pending_wal",
            "protected non-empty tx WAL directory; run `nara asset recover` first",
        );
        return Ok(true);
    }
    // Keep tx.lock in place to preserve cross-process authoring transaction locking.
    let has_lock = lock.is_some();
    drop(lock);
    drop(dir);
    if !dry_run && !has_lock {
        summary.remove_dir_if_empty(&tx_path)?;
    }
    if !has_lock {
        summary.record_cleaned("local", ProjectWorkspaceLayout::TX_REL.to_owned(), 0, 0);
    }
    Ok(false)
}

fn clean_local_tier(
    state_dir: &SafeDir,
    state_path: &Path,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<()> {
    let mut local_dir = match open_child_safe(state_dir, ProjectWorkspaceLayout::LOCAL_DIR)? {
        OpenChild::Present(dir) => dir,
        OpenChild::Missing => return Ok(()),
        OpenChild::Symlink => {
            summary.record_skipped(
                "local",
                ProjectWorkspaceLayout::LOCAL_REL.to_owned(),
                "symlink",
                "refusing to traverse symlinked .nara/local directory",
            );
            return Ok(());
        }
        OpenChild::NotDir => return Ok(()),
    };
    let local_path = state_path.join(ProjectWorkspaceLayout::LOCAL_DIR);
    let mut any_skipped = false;

    for entry in local_dir.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            summary.record_skipped(
                "local",
                format!(
                    "{}/{}",
                    ProjectWorkspaceLayout::LOCAL_REL,
                    entry.name.to_string_lossy()
                ),
                "invalid_name",
                "skipped non-UTF-8 entry in .nara/local",
            );
            any_skipped = true;
            continue;
        };
        let child_path = local_path.join(name);
        let child_display = format!("{}/{name}", ProjectWorkspaceLayout::LOCAL_REL);
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    "local",
                    child_display,
                    "symlink",
                    "refusing to follow symlinked entry in .nara/local",
                );
                any_skipped = true;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }

        if name.eq_ignore_ascii_case("trash.lock") {
            continue;
        }
        if name == ProjectWorkspaceLayout::SAVE_JOURNAL_DIR && entry.is_dir {
            any_skipped |= clean_save_journal_dir(&local_dir, &local_path, dry_run, summary)?;
        } else if name == ProjectWorkspaceLayout::TX_DIR && entry.is_dir {
            any_skipped |= clean_tx_dir(&local_dir, &local_path, dry_run, summary)?;
        } else if entry.is_dir {
            let scope = if name == ProjectWorkspaceLayout::TRASH_DIR {
                "trash"
            } else {
                "local"
            };
            any_skipped |= clean_locked_subdir(
                &local_dir,
                &local_path,
                name,
                &child_display,
                &[],
                WalkPolicy {
                    scope,
                    dry_run,
                    allow_busy_skip: false,
                },
                summary,
            )?;
        } else if let Ok(meta) = fs::symlink_metadata(&child_path)
            && meta.is_file()
        {
            let len = meta.len();
            if dry_run || summary.remove_file_checked(&child_path, true)? {
                summary.record_cleaned("local", child_display, len, 1);
            } else {
                summary.record_skipped(
                    "local",
                    child_display,
                    "active_lock",
                    "local file is currently held open",
                );
                any_skipped = true;
            }
        }
    }

    drop(local_dir);
    if !dry_run && !any_skipped {
        summary.remove_dir_if_empty(&local_path)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OsCacheKind {
    SharedNic1,
    GpuNplc,
}

enum OsCacheFileMatch {
    Owned,
    OwnedStaging,
    Unowned,
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn is_nic1_bundle_filename(name: &str) -> bool {
    name.strip_prefix("bundle-")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .is_some_and(|hex| hex.len() == 64 && is_lower_hex(hex))
}

fn is_nic1_staging_filename(name: &str) -> bool {
    name.strip_prefix(".nara-cache-")
        .is_some_and(|suffix| suffix.len() == 32 && is_lower_hex(suffix))
}

fn is_safe_dir_staging_filename(name: &str) -> bool {
    name.strip_prefix(".stage-")
        .is_some_and(|suffix| suffix.len() == 32 && is_lower_hex(suffix))
}

fn is_ephemeral_tmp_filename(name: &str) -> bool {
    name.strip_suffix(".tmp")
        .is_some_and(|stem| stem.len() == 8 && is_lower_hex(stem))
}

fn has_magic(file: &mut File, magic: &[u8; 4]) -> io::Result<bool> {
    use std::io::Read as _;
    let mut header = [0u8; 4];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(&header == magic),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn classify_os_cache_file(
    kind: OsCacheKind,
    name: &str,
    file: &mut File,
) -> io::Result<OsCacheFileMatch> {
    match kind {
        OsCacheKind::SharedNic1 => {
            if is_nic1_bundle_filename(name) && has_magic(file, b"NIC1")? {
                Ok(OsCacheFileMatch::Owned)
            } else if is_nic1_staging_filename(name) {
                Ok(OsCacheFileMatch::OwnedStaging)
            } else {
                Ok(OsCacheFileMatch::Unowned)
            }
        }
        OsCacheKind::GpuNplc => {
            if name.ends_with(".nplc") && has_magic(file, b"NPLC")? {
                Ok(OsCacheFileMatch::Owned)
            } else if name.contains(".nplc.tmp")
                || is_safe_dir_staging_filename(name)
                || ((name.starts_with(".stage-") || is_ephemeral_tmp_filename(name))
                    && has_magic(file, b"NPLC")?)
            {
                Ok(OsCacheFileMatch::OwnedStaging)
            } else {
                Ok(OsCacheFileMatch::Unowned)
            }
        }
    }
}

fn clean_os_cache(
    dir_opt: Option<PathBuf>,
    scope: &'static str,
    kind: OsCacheKind,
    dry_run: bool,
    summary: &mut CleanSummary,
) -> io::Result<()> {
    let Some(dir_path) = dir_opt else {
        summary.record_skipped(
            scope,
            String::new(),
            "unavailable",
            format!("{scope} directory is not configured on this platform"),
        );
        return Ok(());
    };
    let display = dir_path.display().to_string();
    match is_link_at(&dir_path) {
        Ok(true) => {
            summary.record_skipped(
                scope,
                display,
                "symlink",
                format!("refusing to traverse symlinked {scope} root"),
            );
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(false) => {}
    }
    let mut root = match SafeDir::open_canonical_root(&dir_path) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if is_link_io_error(&error) => {
            summary.record_skipped(
                scope,
                display,
                "symlink",
                format!("refusing to traverse symlinked {scope} root"),
            );
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let lock_file = match kind {
        OsCacheKind::SharedNic1 => Some(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE),
        OsCacheKind::GpuNplc => None,
    };
    // Hold `.gc.lock` across cleanup and keep it in place so concurrent workers never lock an
    // unlinked inode.
    let _lock_guard = if let Some(lock_name) = lock_file {
        match probe_lock(&root, lock_name)? {
            LockProbe::Absent => None,
            LockProbe::Acquired(file) => Some(file),
            LockProbe::Busy => {
                summary.record_skipped(
                    scope,
                    display,
                    "active_lock",
                    format!("{lock_name} is held by another process"),
                );
                return Ok(());
            }
            LockProbe::Symlink => {
                summary.record_skipped(
                    scope,
                    format!("{display}/{lock_name}"),
                    "symlink",
                    "refusing to follow symlinked lockfile",
                );
                return Ok(());
            }
        }
    } else {
        None
    };

    let mut bytes = 0u64;
    let mut files = 0u64;
    for entry in root.read_dir()? {
        let Some(name) = entry.name.to_str() else {
            summary.record_skipped(
                scope,
                format!("{display}/{}", entry.name.to_string_lossy()),
                "unowned",
                format!("preserved non-UTF-8 entry in {scope} directory"),
            );
            continue;
        };
        if lock_file == Some(name) {
            continue;
        }
        let child_path = dir_path.join(name);
        let child_display = format!("{display}/{name}");
        match is_link_at(&child_path) {
            Ok(true) => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "symlink",
                    "refusing to follow or remove symbolic link or junction",
                );
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
            Ok(false) => {}
        }
        if entry.is_dir {
            // Never recurse into or delete subdirectories inside a shared OS cache directory.
            summary.record_skipped(
                scope,
                child_display,
                "unowned",
                format!("preserved subdirectory not owned by {scope}"),
            );
            continue;
        }
        let mut file = match root.open_file(name) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) if is_link_io_error(&error) => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "symlink",
                    "refusing to follow or remove symbolic link",
                );
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "unowned",
                    format!("preserved non-regular entry in {scope} directory"),
                );
                continue;
            }
            Err(error) if is_busy_error(&error) => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "active_lock",
                    "file is currently held open by another process",
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        let classification = classify_os_cache_file(kind, name, &mut file)?;
        match classification {
            OsCacheFileMatch::Unowned => {
                summary.record_skipped(
                    scope,
                    child_display,
                    "unowned",
                    format!("preserved file not owned by {scope}"),
                );
                continue;
            }
            OsCacheFileMatch::OwnedStaging => match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    summary.record_skipped(
                        scope,
                        child_display,
                        "active_lock",
                        "staging file is currently held by another process",
                    );
                    continue;
                }
                Err(TryLockError::Error(error)) => return Err(error),
            },
            OsCacheFileMatch::Owned => {}
        }
        let len = file.metadata()?.len();
        drop(file);
        if dry_run || summary.remove_file_checked(&child_path, true)? {
            bytes = bytes.saturating_add(len);
            files = files.saturating_add(1);
        } else {
            summary.record_skipped(
                scope,
                child_display,
                "active_lock",
                "file is currently held open by another process",
            );
        }
    }
    drop(_lock_guard);
    drop(root);
    if files > 0 {
        summary.record_cleaned(scope, display, bytes, files);
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct CleanError {
    pub summary: Box<CleanSummary>,
    pub source: io::Error,
}
pub fn run(project: &Path, options: CleanOptions) -> Result<CleanSummary, CleanError> {
    let mut summary = CleanSummary::default();
    match run_into(project, options, &mut summary) {
        Ok(()) => Ok(summary),
        Err(source) => Err(CleanError {
            summary: Box::new(summary),
            source,
        }),
    }
}
fn run_into(project: &Path, options: CleanOptions, summary: &mut CleanSummary) -> io::Result<()> {
    let explicit = options.cache
        || options.cook
        || options.rebuild
        || options.run
        || options.trash
        || options.local
        || options.all
        || options.shared_cache
        || options.gpu_cache;

    let clean_derived = !explicit || options.all;
    let clean_cache = clean_derived || options.cache;
    let clean_cook = clean_derived || options.cook;
    let clean_rebuild = clean_derived || options.rebuild;
    let clean_schema = clean_derived;
    let clean_tools = clean_derived;
    let clean_run = options.all || options.run;
    let clean_local = options.local;
    let clean_trash = !clean_local && (options.all || options.trash);
    let has_project_scopes = clean_derived
        || clean_cache
        || clean_cook
        || clean_rebuild
        || clean_run
        || clean_trash
        || clean_local;

    let mut scopes = Vec::new();
    if !explicit {
        scopes.push("derived");
    } else {
        for (enabled, name) in [
            (options.all, "all"),
            (options.cache, "cache"),
            (options.cook, "cook"),
            (options.rebuild, "rebuild"),
            (options.run, "run"),
            (options.trash, "trash"),
            (options.local, "local"),
            (options.shared_cache, "shared-cache"),
            (options.gpu_cache, "gpu-cache"),
        ] {
            if enabled {
                scopes.push(name);
            }
        }
    }

    summary.scopes = scopes;
    let mut uncoordinated_estimate = false;

    if has_project_scopes {
        let layout = ProjectWorkspaceLayout::new(project);
        let state_path = layout.state_dir();
        match is_link_at(&state_path) {
            Ok(true) => {
                summary.record_skipped(
                    "project",
                    ProjectWorkspaceLayout::STATE_DIR.to_owned(),
                    "symlink",
                    "refusing to traverse symlinked .nara directory",
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(false) => {
                let project_dir = SafeDir::open_canonical_root(project)?;
                let state_dir =
                    match open_child_safe(&project_dir, ProjectWorkspaceLayout::STATE_DIR)? {
                        OpenChild::Present(dir) => Some(dir),
                        OpenChild::Missing => None,
                        OpenChild::Symlink => {
                            summary.record_skipped(
                                "project",
                                ProjectWorkspaceLayout::STATE_DIR.to_owned(),
                                "symlink",
                                "refusing to traverse symlinked .nara directory",
                            );
                            None
                        }
                        OpenChild::NotDir => {
                            summary.record_skipped(
                                "project",
                                ProjectWorkspaceLayout::STATE_DIR.to_owned(),
                                "not_a_directory",
                                ".nara is not a directory",
                            );
                            None
                        }
                    };

                if let Some(state_dir) = state_dir {
                    // Serialize enumeration, .active probes and removal with staging and
                    // retirement. Keep .nara/session-cleanup.lock and its parent in place.
                    let cleanup_guard = if !(clean_rebuild || clean_run) {
                        None
                    } else if options.dry_run {
                        let guard = CleanupGuard::try_acquire_existing(project)?;
                        uncoordinated_estimate = guard.is_none();
                        guard
                    } else {
                        Some(CleanupGuard::acquire(project)?)
                    };
                    if clean_derived || clean_cache || clean_cook || clean_rebuild {
                        match open_child_safe(&state_dir, ProjectWorkspaceLayout::DERIVED_DIR)? {
                            OpenChild::Present(mut derived_dir) => {
                                let derived_path = layout.derived_dir();
                                let mut derived_skipped = false;
                                if clean_cache {
                                    derived_skipped |= clean_locked_subdir(
                                        &derived_dir,
                                        &derived_path,
                                        ProjectWorkspaceLayout::IMPORT_CACHE_DIR,
                                        ProjectWorkspaceLayout::IMPORT_CACHE_REL,
                                        &[ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE],
                                        WalkPolicy {
                                            scope: "cache",
                                            dry_run: options.dry_run,
                                            allow_busy_skip: false,
                                        },
                                        summary,
                                    )?;
                                }
                                if clean_cook {
                                    derived_skipped |= clean_locked_subdir(
                                        &derived_dir,
                                        &derived_path,
                                        ProjectWorkspaceLayout::COOK_DIR,
                                        ProjectWorkspaceLayout::COOK_DIR_REL,
                                        &[ProjectWorkspaceLayout::COOK_LOCK_FILE],
                                        WalkPolicy {
                                            scope: "cook",
                                            dry_run: options.dry_run,
                                            allow_busy_skip: false,
                                        },
                                        summary,
                                    )?;
                                }
                                if clean_schema {
                                    derived_skipped |= clean_locked_subdir(
                                        &derived_dir,
                                        &derived_path,
                                        ProjectWorkspaceLayout::SCHEMA_DIR,
                                        ProjectWorkspaceLayout::SCHEMA_DIR_REL,
                                        &[],
                                        WalkPolicy {
                                            scope: "schema",
                                            dry_run: options.dry_run,
                                            allow_busy_skip: false,
                                        },
                                        summary,
                                    )?;
                                }
                                if clean_tools {
                                    derived_skipped |= clean_tools_dir(
                                        &state_dir,
                                        &derived_dir,
                                        &derived_path,
                                        options.dry_run,
                                        summary,
                                    )?;
                                }
                                if clean_rebuild {
                                    derived_skipped |= clean_rebuild_dir(
                                        &derived_dir,
                                        &derived_path,
                                        options.dry_run,
                                        summary,
                                    )?;
                                }
                                if clean_derived {
                                    let known = [
                                        ProjectWorkspaceLayout::IMPORT_CACHE_DIR,
                                        ProjectWorkspaceLayout::COOK_DIR,
                                        ProjectWorkspaceLayout::SCHEMA_DIR,
                                        ProjectWorkspaceLayout::TOOLS_DIR,
                                        ProjectWorkspaceLayout::REBUILD_DIR,
                                    ];
                                    let stray = clean_dir_entries(
                                        &mut derived_dir,
                                        &derived_path,
                                        ProjectWorkspaceLayout::DERIVED_REL,
                                        WalkPolicy {
                                            scope: "derived",
                                            dry_run: options.dry_run,
                                            allow_busy_skip: false,
                                        },
                                        &known,
                                        0,
                                        summary,
                                    )?;
                                    derived_skipped |= stray.had_skipped;
                                    if stray.files > 0 {
                                        summary.record_cleaned(
                                            "derived",
                                            ProjectWorkspaceLayout::DERIVED_REL.to_owned(),
                                            stray.bytes,
                                            stray.files,
                                        );
                                    }
                                }
                                drop(derived_dir);
                                if !options.dry_run && !derived_skipped {
                                    summary.remove_dir_if_empty(&derived_path)?;
                                }
                            }
                            OpenChild::Missing => {}
                            OpenChild::Symlink => {
                                summary.record_skipped(
                                    "derived",
                                    ProjectWorkspaceLayout::DERIVED_REL.to_owned(),
                                    "symlink",
                                    "refusing to traverse symlinked .nara/derived directory",
                                );
                            }
                            OpenChild::NotDir => {}
                        }
                    }

                    if clean_trash {
                        match open_child_safe(&state_dir, ProjectWorkspaceLayout::LOCAL_DIR)? {
                            OpenChild::Present(local_dir) => {
                                let local_path = layout.local_dir();
                                clean_locked_subdir(
                                    &local_dir,
                                    &local_path,
                                    ProjectWorkspaceLayout::TRASH_DIR,
                                    ProjectWorkspaceLayout::TRASH_REL,
                                    &[],
                                    WalkPolicy {
                                        scope: "trash",
                                        dry_run: options.dry_run,
                                        allow_busy_skip: false,
                                    },
                                    summary,
                                )?;
                                drop(local_dir);
                                if !options.dry_run {
                                    summary.remove_dir_if_empty(&local_path)?;
                                }
                            }
                            OpenChild::Missing => {}
                            OpenChild::Symlink => {
                                summary.record_skipped(
                                    "trash",
                                    ProjectWorkspaceLayout::LOCAL_REL.to_owned(),
                                    "symlink",
                                    "refusing to traverse symlinked .nara/local directory",
                                );
                            }
                            OpenChild::NotDir => {}
                        }
                    }

                    if clean_local {
                        clean_local_tier(&state_dir, &state_path, options.dry_run, summary)?;
                    }

                    if clean_run {
                        clean_run_tier(&state_dir, &state_path, options.dry_run, summary)?;
                    }

                    drop(state_dir);
                    drop(project_dir);
                    if !options.dry_run && cleanup_guard.is_none() {
                        summary.remove_dir_if_empty(&state_path)?;
                    }
                }
            }
        }
    }

    if options.shared_cache {
        clean_os_cache(
            shared_ddc_dir(),
            "shared-cache",
            OsCacheKind::SharedNic1,
            options.dry_run,
            summary,
        )?;
    }

    if options.gpu_cache {
        clean_os_cache(
            pipeline_cache_dir(),
            "gpu-cache",
            OsCacheKind::GpuNplc,
            options.dry_run,
            summary,
        )?;
    }

    summary.uncoordinated_estimate = uncoordinated_estimate;
    Ok(())
}

#[test]
fn trash_backups_survive_cleanup_until_editor_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let local = SafeDir::open_root(project)
        .unwrap()
        .ensure_durable_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS)
        .unwrap();
    let guard = local.lock_file("trash.lock").unwrap();
    guard.lock().unwrap();
    let backup = project.join(".nara/local/trash/operation/asset");
    fs::create_dir_all(backup.parent().unwrap()).unwrap();
    fs::write(&backup, b"asset").unwrap();
    for flags in [
        CleanOptions {
            trash: true,
            ..Default::default()
        },
        CleanOptions {
            local: true,
            ..Default::default()
        },
        CleanOptions {
            all: true,
            ..Default::default()
        },
    ] {
        let summary = run(project, flags).unwrap();
        assert!(
            summary
                .skipped
                .iter()
                .any(|s| s.scope == "trash" && s.reason == "active_lock")
        );
        assert!(backup.exists());
    }
    drop(guard);
    run(
        project,
        CleanOptions {
            trash: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!backup.exists());
}
