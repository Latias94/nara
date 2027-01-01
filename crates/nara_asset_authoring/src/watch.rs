//! Native source notifications and opt-in refresh of loaded development assets.

use std::{
    collections::BTreeSet,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use nara_core::{
    fs::CanonicalPath,
    vfs::{contains_path, join_native_path, same_path},
};
use nara_ecs::Resource;
pub use notify::Error as WatchError;
use notify::{
    Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind, RenameMode},
};

const QUIET_INTERVAL: Duration = Duration::from_millis(20);
const MAX_BATCH_INTERVAL: Duration = Duration::from_millis(100);
const REMOUNT_RETRY_INTERVAL: Duration = Duration::from_millis(200);

/// Backoff for a single revision blocked by a sharing error or an incomplete asset pair.
pub const RELOAD_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
];

/// Reports filesystem failures that may resolve without another source notification.
pub fn is_transient_reload_error(mut error: &(dyn Error + 'static)) -> bool {
    loop {
        #[cfg(feature = "authoring")]
        if matches!(
            error.downcast_ref::<crate::AssetScanError>(),
            Some(
                crate::AssetScanError::MissingSidecar { .. }
                    | crate::AssetScanError::OrphanSidecar { .. }
            )
        ) {
            return true;
        }
        #[cfg(windows)]
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| matches!(error.raw_os_error(), Some(32 | 33)))
        {
            return true;
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

/// Watches a native asset directory and coalesces changes until it is quiet or the batch expires.
/// Dropping the watcher stops observation.
#[derive(Resource)]
pub struct AssetWatcher {
    root: PathBuf,
    changes: Arc<Mutex<PendingChange>>,
    watches: Mutex<DirectoryWatches>,
}

impl AssetWatcher {
    pub fn new(directory: impl AsRef<Path>) -> notify::Result<Self> {
        let directory = std::path::absolute(directory).map_err(notify::Error::io)?;
        let mut anchor = directory.parent().unwrap_or(&directory);
        loop {
            match CanonicalPath::resolve_existing(anchor) {
                Ok(canonical) => {
                    let suffix = directory_suffix(&directory, anchor)?;
                    return Self::start(canonical.into_path_buf(), &suffix, false, |_, _| false);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    anchor = anchor.parent().ok_or_else(|| notify::Error::io(error))?;
                }
                Err(error) => return Err(notify::Error::io(error).add_path(anchor.to_owned())),
            }
        }
    }

    /// Watches a configured asset directory below a project root, even before it exists.
    /// Only the asset directory is watched recursively. The directories leading to it are
    /// watched shallowly so that creating or replacing any part of the path is observed.
    pub fn under(project_root: &Path, directory: &Path) -> notify::Result<Self> {
        Self::under_with_filter(project_root, directory, |_, _| false)
    }

    pub fn under_with_filter(
        project_root: &Path,
        directory: &Path,
        ignored: impl Fn(&Path, bool) -> bool + Send + 'static,
    ) -> notify::Result<Self> {
        let suffix = directory_suffix(directory, project_root)?;
        if suffix.as_os_str().is_empty() {
            return Err(notify::Error::generic(
                "the asset directory must be below the project root",
            )
            .add_path(directory.to_owned()));
        }
        let anchor = CanonicalPath::resolve_existing(project_root)
            .map_err(|error| notify::Error::io(error).add_path(project_root.to_owned()))?;
        Self::start(anchor.into_path_buf(), &suffix, true, ignored)
    }

    fn start(
        anchor: PathBuf,
        suffix: &Path,
        watch_ignore_files: bool,
        ignored: impl Fn(&Path, bool) -> bool + Send + 'static,
    ) -> notify::Result<Self> {
        let root = join_native_path(&anchor, suffix);
        let changes = Arc::new(Mutex::new(PendingChange::default()));
        let signal = Arc::clone(&changes);
        let target = root.clone();
        let project = watch_ignore_files.then(|| anchor.clone());
        let ignored = Arc::new(Mutex::new(ignored));
        let mut ignored_directories = BTreeSet::new();
        let mut handle = move |event| {
            let ignored = ignored.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(change) = relevant_change(
                event,
                &target,
                project.as_deref(),
                &mut ignored_directories,
                &*ignored,
            ) {
                if change.kind == ChangeKind::Remount {
                    ignored_directories.clear();
                }
                signal
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .record(Instant::now(), change);
            }
        };
        let config = Config::default().with_follow_symlinks(false);
        let mode = if same_path(&root, &anchor) {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        let mount = |mut watcher: Box<dyn Watcher + Send>| -> notify::Result<_> {
            watcher.watch(&anchor, mode)?;
            let mut watches = DirectoryWatches {
                anchor: anchor.clone(),
                mounted: Vec::new(),
                watcher,
            };
            watches.remount(&root)?;
            Ok(watches)
        };
        let native = RecommendedWatcher::new(handle.clone(), config.clone())
            .and_then(|watcher| mount(Box::new(watcher)));
        let watches = match native {
            // FSEvents can be unavailable in a sandbox even for readable projects.
            // Compare bytes so same-size edits within one timestamp tick still fire.
            Err(error) if matches!(error.kind, notify::ErrorKind::WatchStartFailed) => {
                let polling = config
                    .with_poll_interval(Duration::from_millis(250))
                    .with_compare_contents(true);
                // Polling rounds directory mtimes to seconds. A rename followed by
                // immediate replacement can appear as only a new sibling directory.
                let directory = root.clone();
                let mut previous = directory_identity(&directory);
                let poll = move |event: notify::Result<notify::Event>| {
                    if let Ok(event) = &event
                        && matches!(
                            event.kind,
                            EventKind::Create(_)
                                | EventKind::Remove(_)
                                | EventKind::Modify(ModifyKind::Name(_))
                                | EventKind::Modify(ModifyKind::Metadata(_))
                        )
                    {
                        let current = directory_identity(&directory);
                        if previous != current {
                            previous = current;
                            return handle(Ok(notify::Event::new(EventKind::Any)
                                .set_flag(notify::event::Flag::Rescan)));
                        }
                    }
                    handle(event);
                };
                mount(Box::new(notify::PollWatcher::new(poll, polling)?))?
            }
            result => result?,
        };
        Ok(Self {
            root,
            changes,
            watches: Mutex::new(watches),
        })
    }

    /// Checks for a ready batch without consuming it or touching the filesystem.
    pub fn change_is_ready(&self) -> bool {
        self.changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ready(Instant::now())
    }

    /// Takes one ready batch. Notifications received after the take form the next batch.
    /// A directory creation or replacement may reconfigure native watches here. A failed
    /// remount leaves a batch pending for retry.
    pub fn take_image_change(&self) -> notify::Result<bool> {
        match self.take_changed() {
            Err(error) if matches!(error.kind, notify::ErrorKind::PathNotFound) => Ok(false),
            Err(error) if matches!(&error.kind, notify::ErrorKind::Io(source) if is_transient_reload_error(source)) => {
                Ok(false)
            }
            result => result,
        }
    }

    pub fn take_changed(&self) -> notify::Result<bool> {
        Ok(self.take_change()?.is_some())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn record_change(&self, at: Instant, change: AssetChange) {
        self.changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(at, change);
    }

    pub fn pending_matches(&self, matches: impl FnOnce(&AssetChange) -> bool) -> bool {
        let batch = self
            .changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .batch
            .clone();
        batch.is_some_and(|batch| matches(&batch.change))
    }

    pub fn take_change(&self) -> notify::Result<Option<AssetChange>> {
        let mut watches = self.watches.lock().unwrap_or_else(PoisonError::into_inner);
        let change = self
            .changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(Instant::now());
        if change
            .as_ref()
            .is_some_and(|change| change.kind == ChangeKind::Remount)
            && let Err(error) = watches.remount(&self.root)
        {
            self.changes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retry_remount(Instant::now());
            return Err(error);
        }
        Ok(change)
    }
}

#[derive(Default)]
struct PendingChange {
    batch: Option<Arc<ChangeBatch>>,
    retry_at: Option<Instant>,
}

#[derive(Clone)]
struct ChangeBatch {
    started: Instant,
    deadline: Instant,
    change: AssetChange,
}

#[derive(Clone)]
pub struct AssetChange {
    pub kind: ChangeKind,
    pub paths: BTreeSet<PathBuf>,
}

impl From<ChangeKind> for AssetChange {
    fn from(kind: ChangeKind) -> Self {
        Self {
            kind,
            paths: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Content,
    Catalogue,
    Remount,
}

impl PendingChange {
    fn record(&mut self, now: Instant, change: impl Into<AssetChange>) {
        let mut change = change.into();
        if change.kind == ChangeKind::Remount {
            change.paths.clear();
        }
        let batch = match &mut self.batch {
            Some(batch) => {
                let batch = Arc::make_mut(batch);
                batch.change.kind = batch.change.kind.max(change.kind);
                // An empty path set requests a full scan. Once requested, a full scan
                // supersedes every partial path list in this batch.
                if batch.change.paths.is_empty() || change.paths.is_empty() {
                    batch.change.paths.clear();
                } else {
                    batch.change.paths.extend(change.paths);
                }
                batch
            }
            None => Arc::make_mut(self.batch.insert(Arc::new(ChangeBatch {
                started: now,
                deadline: now,
                change,
            }))),
        };
        batch.deadline = (now + QUIET_INTERVAL).min(batch.started + MAX_BATCH_INTERVAL);
        if batch.change.paths.len() > 4096 {
            batch.change = ChangeKind::Remount.into();
        }
    }

    fn retry_remount(&mut self, now: Instant) {
        self.record(now, ChangeKind::Remount);
        self.retry_at = Some(now + REMOUNT_RETRY_INTERVAL);
    }

    fn ready(&self, now: Instant) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|batch| now >= batch.deadline)
            && self.retry_at.is_none_or(|retry_at| now >= retry_at)
    }

    fn take(&mut self, now: Instant) -> Option<AssetChange> {
        if !self.ready(now) {
            return None;
        }
        self.retry_at = None;
        self.batch
            .take()
            .map(|batch| Arc::unwrap_or_clone(batch).change)
    }
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.is_dir() && !nara_core::fs::is_link(&metadata))
        .then_some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn directory_identity(path: &Path) -> Option<std::time::SystemTime> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_dir() || nara_core::fs::is_link(&metadata) {
        return None;
    }
    metadata.created().ok()
}

fn relevant_change(
    event: notify::Result<notify::Event>,
    root: &Path,
    project: Option<&Path>,
    ignored_directories: &mut BTreeSet<PathBuf>,
    ignored: impl Fn(&Path, bool) -> bool,
) -> Option<AssetChange> {
    let (paths, topology, uncertain, kind) = match event {
        Ok(event) if event.need_rescan() => return Some(ChangeKind::Remount.into()),
        Ok(event) => {
            if event.kind.is_access()
                && event.kind != EventKind::Access(AccessKind::Close(AccessMode::Write))
            {
                return None;
            }
            let topology = matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(_))
            );
            let uncertain = matches!(
                event.kind,
                EventKind::Any | EventKind::Other | EventKind::Modify(ModifyKind::Other)
            );
            (event.paths, topology, uncertain, event.kind)
        }
        Err(error) if error.paths.is_empty() => return Some(ChangeKind::Remount.into()),
        Err(error) => (error.paths, true, true, EventKind::Other),
    };
    // A paired rename reports the old path first. The destination still has a type
    // even when the source has disappeared or already been replaced.
    let is_real_dir = |p: &Path| {
        fs::symlink_metadata(p)
            .ok()
            .map(|m| m.is_dir() && !nara_core::fs::is_link(&m))
    };
    let folder = match kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => Some(true),
        EventKind::Create(CreateKind::File)
        | EventKind::Remove(RemoveKind::File)
        | EventKind::Modify(ModifyKind::Data(_))
        | EventKind::Access(_) => Some(false),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if paths.len() == 2 => {
            is_real_dir(&paths[1])
        }
        _ => None,
    };
    let mut change = AssetChange::from(ChangeKind::Content);
    let mut ignore_changed = false;
    for (index, path) in paths.into_iter().enumerate() {
        if topology && contains_path(&path, root) {
            return Some(ChangeKind::Remount.into());
        }
        if let Some(project) = project
            && path
                .file_name()
                .is_some_and(|name| name == crate::ASSET_IGNORE_FILENAME)
            && path
                .parent()
                .is_some_and(|parent| same_path(parent, project) || same_path(parent, root))
        {
            ignore_changed = true;
        }
        if let Some(relative) = nara_core::vfs::strip_prefix_under(root, &path)
            && !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| !part.as_os_str().as_encoded_bytes().starts_with(b"."))
        {
            // Some backends omit the type on removal. Only reuse a directory hint
            // when the path has disappeared, so a same-named file stays visible.
            let was_directory = topology && ignored_directories.remove(&path);
            let directory = folder.or_else(|| is_real_dir(&path));
            if directory == Some(false) {
                ignored_directories.remove(&path);
            }
            if ignored(&path, directory.unwrap_or(was_directory)) {
                let removed = matches!(
                    kind,
                    EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
                ) || (index == 0
                    && kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)));
                // A missed removal must not grow the hint set indefinitely.
                if directory == Some(true) && !removed && ignored_directories.len() < 4096 {
                    ignored_directories.insert(path);
                }
                continue;
            }
            if topology
                || uncertain
                || path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("meta"))
            {
                change.kind = ChangeKind::Catalogue;
            }
            change.paths.insert(path);
        }
    }
    if ignore_changed {
        return Some(ChangeKind::Catalogue.into());
    }
    (!change.paths.is_empty()).then_some(change)
}

struct DirectoryWatches {
    anchor: PathBuf,
    mounted: Vec<PathBuf>,
    watcher: Box<dyn Watcher + Send>,
}

impl DirectoryWatches {
    fn remount(&mut self, root: &Path) -> notify::Result<()> {
        for path in self.mounted.drain(..).rev() {
            let _ = self.watcher.unwatch(&path);
        }
        let mut path = self.anchor.clone();
        for component in directory_suffix(root, &self.anchor)?.components() {
            path.push(component);
            if !watchable_directory(&path)? {
                break;
            }
            let mode = if same_path(&path, root) {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            if let Err(error) = self.watcher.watch(&path, mode) {
                if !watchable_directory(&path)? {
                    break;
                }
                return Err(error.add_path(path));
            }
            self.mounted.push(path.clone());
        }
        Ok(())
    }
}

fn directory_suffix(directory: &Path, anchor: &Path) -> notify::Result<PathBuf> {
    nara_core::vfs::strip_prefix_under(anchor, directory)
        .filter(|suffix| {
            suffix
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        })
        .ok_or_else(|| {
            notify::Error::generic("the asset directory must be within its watch root")
                .add_path(directory.to_owned())
        })
}

fn watchable_directory(path: &Path) -> notify::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && !nara_core::fs::is_link(&metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(notify::Error::io(error).add_path(path.to_owned())),
    }
}

#[cfg(test)]
#[path = "../tests/unit/asset_watch.rs"]
mod tests;
