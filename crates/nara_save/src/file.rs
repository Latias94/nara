use std::{
    fs::{self, File, Metadata},
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(all(test, unix))]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::{Arc, Condvar, Mutex};

use nara_core::{
    fs::{LinkedEntry, SafeDir, is_link, same_file},
    vfs::{lock_file_exclusive_with_timeout, read_bounded},
};

use super::{
    LoadedSaveSlot, PreparedSaveCommit, SaveBackend, SaveCapabilities, SaveCommitReceipt,
    SaveCommitRequest, SaveDurability, SaveError, SaveFuture, SaveLocation, SaveOperationId,
    SavePersistence, SaveSlotKey, SaveSlotRecord, SaveStore, normalize_app_id,
};

const SLOT_SUFFIX: &str = ".slot.nsav";
mod rolling;
const FILE_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const READ_ATTEMPTS: usize = 3;

/// Stores slots under a BLAKE3 hash of the slot key, prefixed by the role for non-game saves.
/// The separate `{hash}.slot.lock` coordinates writers across processes and remains after deletion.
/// The directory and its ancestors must stay under the caller's control during access.
#[derive(Debug, Clone)]
pub struct FileSaveBackend {
    backup_policy: crate::RollingBackupPolicy,
    limits: crate::SaveLimits,
    last_unconfirmed: std::sync::Arc<std::sync::Mutex<Option<(SaveOperationId, SaveError)>>>,
    directory: PathBuf,
    role: Option<SaveSlotKey>,
    pub(super) app_directory: Option<PathBuf>,
    storage_root: Option<PathBuf>,
    #[cfg(all(test, unix))]
    pub(super) sync_fault: Option<SyncFault>,
    #[cfg(all(test, unix))]
    pub(super) create_pause: Option<FilePause>,
    #[cfg(test)]
    pub(super) read_pause: Option<FilePause>,
    #[cfg(test)]
    pub(super) fault: Option<WriteFault>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteFault {
    Space(Option<u64>),
    BackupPartial(usize),
    BackupPublish,
    Create,
    Partial,
    Sync,
    Publish,
    Directory,
}

#[cfg(all(test, unix))]
#[derive(Debug, Clone)]
pub(super) struct SyncFault {
    pub path: PathBuf,
    pub remaining: Arc<AtomicUsize>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(super) struct FilePause {
    path: PathBuf,
    barrier: Arc<(Mutex<FilePauseState>, Condvar)>,
}

#[cfg(test)]
#[derive(Debug)]
struct FilePauseState {
    remaining: usize,
    paused: bool,
}

#[cfg(test)]
impl FilePause {
    const TIMEOUT: Duration = Duration::from_secs(15);

    pub(super) fn new(path: PathBuf, remaining: usize) -> Self {
        Self {
            path,
            barrier: Arc::new((
                Mutex::new(FilePauseState {
                    remaining,
                    paused: false,
                }),
                Condvar::new(),
            )),
        }
    }

    pub(super) fn wait_until_paused(&self) {
        let (state, changed) = self.barrier.as_ref();
        let (state, _) = changed
            .wait_timeout_while(state.lock().unwrap(), Self::TIMEOUT, |state| !state.paused)
            .unwrap();
        assert!(state.paused, "file operation did not reach the barrier");
    }

    pub(super) fn resume(&self) {
        let (state, changed) = self.barrier.as_ref();
        state.lock().unwrap().paused = false;
        changed.notify_all();
    }

    fn pause_at(&self, path: &Path) {
        if self.path != path {
            return;
        }
        let (state, changed) = self.barrier.as_ref();
        let mut state = state.lock().unwrap();
        if state.remaining == 0 {
            return;
        }
        state.remaining -= 1;
        state.paused = true;
        changed.notify_all();
        let (state, _) = changed
            .wait_timeout_while(state, Self::TIMEOUT, |state| state.paused)
            .unwrap();
        assert!(
            !state.paused,
            "file operation was not released from the barrier"
        );
    }
}

impl SaveStore<FileSaveBackend> {
    /// Uses the desktop platform's existing per-user data directory as the durable
    /// root. The first write can create the application and save directories.
    ///
    /// IDs are case-insensitive and may contain ASCII letters, digits, underscores, hyphens,
    /// and interior dots.
    /// Windows device names are rejected on every platform. On iOS and Android, supply an
    /// app-container path with [`Self::in_dir`].
    pub fn for_app(app_id: &str) -> Result<Self, SaveError> {
        Self::for_app_role(app_id, "game")
    }

    /// Uses the original saves directory for game data and a separate subdirectory per role.
    pub fn for_app_role(app_id: &str, role: &str) -> Result<Self, SaveError> {
        let role = SaveSlotKey::component(role)?;
        let app_id = normalize_app_id(app_id)?;
        let app_directory = nara_core::paths::user_data_dir()
            .ok_or(SaveError::UserDataDirectoryUnavailable)?
            .join(app_id);
        Self::for_app_directory(app_directory, role)
    }

    fn for_app_directory(app_directory: PathBuf, role: SaveSlotKey) -> Result<Self, SaveError> {
        let role = (role.as_str() != "game").then_some(role);
        let mut directory = app_directory.join("saves");
        if let Some(role) = &role {
            directory = directory.join("roles").join(role.as_str());
        }
        let mut backend =
            FileSaveBackend::in_dir_under(parent_directory(&app_directory), directory)?;
        backend.role = role;
        backend.app_directory = Some(app_directory);
        Ok(Self::with_backend(backend))
    }

    /// Uses an existing, durable root shared by all writers. See [`FileSaveBackend::in_dir_under`].
    pub fn in_dir_under(
        storage_root: impl AsRef<Path>,
        directory: impl Into<PathBuf>,
    ) -> Result<Self, SaveError> {
        FileSaveBackend::in_dir_under(storage_root, directory).map(Self::with_backend)
    }

    /// Uses a caller-supplied directory, creating it when the first save is written.
    /// For concurrent creation of ancestors use [`Self::in_dir_under`].
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        Self::with_backend(FileSaveBackend::in_dir(path))
    }
}

impl FileSaveBackend {
    /// All writers creating a nested hierarchy must name the same already-durable root.
    /// Pass the full directory path including the root. Keep the root and ancestors
    /// under caller control for the lifetime of the backend.
    pub fn in_dir_under(
        storage_root: impl AsRef<Path>,
        directory: impl Into<PathBuf>,
    ) -> Result<Self, SaveError> {
        let root = storage_root.as_ref();
        let directory: PathBuf = directory.into().components().collect();
        let relative = directory
            .strip_prefix(root)
            .map_err(|_| SaveError::UnsafePath(directory.clone()))?;
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(SaveError::UnsafePath(directory));
        }
        open_directory(root)?;
        Ok(Self::new(directory, Some(root.to_owned())))
    }

    /// Assumes the nearest existing parent is already durable. When another writer
    /// may be creating those parents, use [`Self::in_dir_under`] with a shared root.
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        let directory: PathBuf = path.into().components().collect();
        Self::new(directory, None)
    }

    fn new(directory: PathBuf, storage_root: Option<PathBuf>) -> Self {
        Self {
            backup_policy: Default::default(),
            #[cfg(unix)]
            storage_root: Some(storage_root.unwrap_or_else(|| assumed_durable_parent(&directory))),
            #[cfg(not(unix))]
            storage_root,
            directory,
            limits: crate::SaveLimits::default(),
            last_unconfirmed: Default::default(),
            app_directory: None,
            role: None,
            #[cfg(all(test, unix))]
            sync_fault: None,
            #[cfg(all(test, unix))]
            create_pause: None,
            #[cfg(test)]
            read_pause: None,
            #[cfg(test)]
            fault: None,
        }
    }

    pub(super) fn path(&self, key: &SaveSlotKey, suffix: &str) -> PathBuf {
        // Case-only role differences may share a directory on case-insensitive filesystems.
        let mut hasher = blake3::Hasher::new();
        if let Some(role) = &self.role {
            hasher.update(role.as_str().as_bytes()).update(&[0]);
        }
        let hash = hasher.update(key.as_str().as_bytes()).finalize();
        self.directory.join(format!("{hash}{suffix}"))
    }

    pub(super) fn ensure_directory(&self) -> Result<(), SaveError> {
        let directory = self.prepare_directory(true)?;
        // Unpublished SafeDir staging entries are removed on drop.
        let _probe = directory
            .stage_file(false)
            .map_err(|error| path_error(&self.directory, error))?;
        Ok(())
    }

    fn prepare_directory(&self, create: bool) -> Result<SafeDir, SaveError> {
        let open = |path: &Path| {
            let path = if path.as_os_str().is_empty() {
                Path::new(".")
            } else {
                path
            };
            if create {
                // Give relative paths an explicit parent. An absolute path replaces
                // this prefix, so an unavailable drive root never falls back to it.
                open_or_create_directory(
                    &Path::new(".").join(path),
                    self.storage_root.as_deref(),
                    #[cfg(all(test, unix))]
                    self.create_pause.as_ref(),
                )
            } else {
                open_directory(path)
            }
        };
        let Some(path) = &self.app_directory else {
            return open(&self.directory);
        };
        let application = open(path)?;
        let child = |parent: &SafeDir, name: &str| {
            if create {
                parent.ensure_durable_dir(name)
            } else {
                parent.open_dir(name)
            }
            .map_err(|error| path_error(&self.directory, error))
        };
        let mut directory = child(&application, "saves")?;
        if let Some(role) = &self.role {
            directory = child(&child(&directory, "roles")?, role.as_str())?;
        }
        verify_opened(path, &application)?;
        Ok(directory)
    }

    #[cfg(unix)]
    /// Flushes ancestor entries even when they were created by another process or a failed write.
    fn sync_ancestors(&self, path: &Path) -> Result<(), SaveError> {
        use nara_core::fs::CanonicalPath;
        let absolute =
            CanonicalPath::resolve_existing(path).map_err(|error| path_error(path, error))?;
        let storage_root = self.storage_root.as_deref().expect("Unix storage root");
        let root = CanonicalPath::resolve_existing(storage_root)
            .map_err(|error| path_error(storage_root, error))?;
        if !root.contains(&absolute) {
            return Err(SaveError::UnsafePath(path.to_owned()));
        }
        if root.same_as(&absolute) {
            return Ok(());
        }
        for parent in absolute.ancestors().skip(1) {
            self.sync_verified_directory(parent, &open_directory(parent)?)?;
            if nara_core::vfs::same_path(parent, &root) {
                break;
            }
        }
        Ok(())
    }

    fn sync_verified_directory(&self, path: &Path, directory: &SafeDir) -> Result<(), SaveError> {
        verify_opened(path, directory)?;
        #[cfg(all(test, unix))]
        if let Some(fault) = &self.sync_fault
            && fault.path == path
            && fault
                .remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    count.checked_sub(1)
                })
                .is_ok()
        {
            return Err(path_error(
                path,
                io::Error::other("injected directory sync failure"),
            ));
        }
        directory
            .sync_entries()
            .map_err(|error| path_error(path, error))
    }

    fn lock(
        &self,
        directory: &SafeDir,
        key: &SaveSlotKey,
        timeout: Duration,
    ) -> Result<File, SaveError> {
        let path = self.path(key, ".slot.lock");
        check_file_entry(&path)?;
        let file = directory
            .lock_file(entry_name(&path)?)
            .map_err(|error| path_error(&path, error))?;
        lock_file_exclusive_with_timeout(&file, timeout, || false)
            .map_err(|error| path_error(&path, error))?;
        if !is_current(directory, &path, &file)? {
            return Err(SaveError::UnsafePath(path));
        }
        Ok(file)
    }

    /// Retrieve the cause of the latest unconfirmed publication across backend clones.
    /// Matching the operation prevents a concurrent caller from taking another failure.
    pub fn take_indeterminate_source(&self, operation: SaveOperationId) -> Option<SaveError> {
        self.last_unconfirmed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|(id, _)| *id == operation)
            .map(|(_, error)| error)
    }

    fn publish(
        &self,
        directory: &SafeDir,
        path: &Path,
        mut record: Option<SaveSlotRecord>,
        request: PreparedSaveCommit,
        verified: Option<crate::VerifiedSavePrimary>,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let incarnation = match &record {
            Some(record) => record.revision().incarnation,
            None => {
                let id = SaveOperationId::generate()?.0;
                id as u64 ^ (id >> 64) as u64
            }
        };
        // Keep the embedded replica and generation one in agreement, including
        // raw imports. The embedded copy becomes visible first on publication.
        let verified = verified.or_else(|| {
            record
                .as_ref()
                .filter(|_| self.backup_policy.max_backups != 0)
                .and_then(|record| request.raw_file_history(record))
        });
        let rotate = request.rotates_file_primary(verified.as_ref());
        let reset = record
            .as_ref()
            .is_none_or(|record| record.copies().0.is_none());
        let receipt = SaveSlotRecord::apply_verified(
            &mut record,
            incarnation,
            request,
            self.capabilities().durability,
            verified,
        )?;
        let record = record.ok_or(SaveError::Aborted)?;
        let parent = parent_directory(path);
        #[cfg(unix)]
        self.sync_ancestors(parent)?;
        verify_opened(parent, directory)?;
        check_file_entry(path)?;
        let failure = |error| path_error(path, error);
        let bytes = record.encode();
        let required = bytes.len() as u64;
        let probe = nara_core::fs::available_space;
        #[cfg(test)]
        let probe = |path: &Path| match self.fault {
            Some(WriteFault::Space(available)) => Ok(available),
            _ => probe(path),
        };
        if let Some(available) = probe(parent).map_err(failure)?
            && available < required
        {
            return Err(SaveError::QuotaExceeded {
                required_bytes: Some(required),
                available_bytes: Some(available),
            });
        }
        #[cfg(test)]
        let fail_at = |point| {
            if self.fault == Some(point) {
                Err(failure(io::ErrorKind::StorageFull.into()))
            } else {
                Ok(())
            }
        };
        #[cfg(test)]
        fail_at(WriteFault::Create)?;
        let mut staged = directory.stage_file(false).map_err(failure)?;
        #[cfg(test)]
        if self.fault == Some(WriteFault::Partial) {
            staged
                .file()
                .write_all(&bytes[..bytes.len() / 2])
                .map_err(failure)?;
            return Err(failure(io::ErrorKind::StorageFull.into()));
        }
        staged.file().write_all(&bytes).map_err(failure)?;
        #[cfg(test)]
        fail_at(WriteFault::Sync)?;
        staged.file().sync_all().map_err(failure)?;
        drop(bytes);
        let indeterminate = |source| {
            let operation_id = receipt.operation_id;
            // An IO error may own an arbitrary payload. Release it after unlocking.
            let previous = self
                .last_unconfirmed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replace((operation_id, source));
            drop(previous);
            SaveError::Indeterminate { operation_id }
        };
        let (primary, backup) = record.copies();
        let backups = self.stage_backups(
            directory,
            path,
            reset || primary.is_none(),
            backup.filter(|_| rotate),
        )?;
        verify_opened(parent, directory)?;
        #[cfg(test)]
        fail_at(WriteFault::Publish)?;
        staged.publish(entry_name(path)?, true).map_err(|error| {
            use nara_core::vfs::CommitPhase;
            if CommitPhase::from_error(&error) == CommitPhase::PublishedDurabilityUnconfirmed {
                indeterminate(SaveError::Io {
                    path: path.to_owned(),
                    source: error,
                })
            } else {
                failure(error)
            }
        })?;
        self.commit_backups(directory, path, backups)
            .map_err(indeterminate)?;
        #[cfg(test)]
        fail_at(WriteFault::Directory).map_err(indeterminate)?;
        Ok(receipt)
    }
}

impl SaveBackend for FileSaveBackend {
    fn rolling_backup_policy(&self) -> crate::RollingBackupPolicy {
        self.backup_policy
    }

    fn load_backup<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        index: usize,
    ) -> SaveFuture<'a, Result<Option<Vec<u8>>, SaveError>> {
        let backend = self.clone();
        let path = self.path(key, SLOT_SUFFIX);
        Box::pin(async move {
            nara_app::tasks::io_pool()
                .spawn(async move { backend.read_backup(&path, index) })
                .await
        })
    }
    fn supports_direct_blocking(&self) -> bool {
        true
    }
    fn storage_coordinates(&self) -> Option<(&str, &str)> {
        Some((
            self.app_directory.as_ref()?.file_name()?.to_str()?,
            self.role.as_ref().map_or("game", SaveSlotKey::as_str),
        ))
    }

    fn verify_access(&self) -> Result<(), SaveError> {
        self.ensure_directory()
    }

    fn set_limits(&mut self, limits: crate::SaveLimits) {
        self.limits = limits.bounded();
    }
    fn backend_name(&self) -> &'static str {
        "desktop-file"
    }

    fn capabilities(&self) -> SaveCapabilities {
        SaveCapabilities {
            writable: true,
            durability: if SafeDir::CAN_SYNC_ENTRIES {
                SaveDurability::Strict
            } else {
                SaveDurability::Unknown
            },
            cross_session_persistence: SavePersistence::Persistent,
        }
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        Box::pin(async move {
            let backend = self.clone();
            let key = key.clone();
            nara_app::tasks::io_pool()
                .spawn(async move { backend.load_slot_sync(&key) })
                .await
        })
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            let backend = self.clone();
            nara_app::tasks::io_pool()
                .spawn(async move { backend.commit_sync(request) })
                .await
        })
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        Box::pin(async move {
            let backend = self.clone();
            let key = key.clone();
            nara_app::tasks::io_pool()
                .spawn(async move { backend.inspect_operation_sync(&key, operation_id) })
                .await
        })
    }

    fn load_slot_blocking(&self, key: &SaveSlotKey) -> Result<Option<LoadedSaveSlot>, SaveError> {
        self.load_slot_sync(key)
    }

    fn commit_blocking(&self, request: SaveCommitRequest) -> Result<SaveCommitReceipt, SaveError> {
        self.commit_sync(request)
    }

    fn inspect_operation_blocking(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        self.inspect_operation_sync(key, operation_id)
    }
}

impl FileSaveBackend {
    pub(super) fn load_slot_sync(
        &self,
        key: &SaveSlotKey,
    ) -> Result<Option<LoadedSaveSlot>, SaveError> {
        let path = self.path(key, SLOT_SUFFIX);
        let record = self.read_existing(&path)?;
        Ok(record.map(|record| {
            record
                .into_loaded(self.capabilities(), SaveLocation::File(path))
                .with_limits(self.limits)
        }))
    }

    pub(super) fn commit_sync(
        &self,
        request: SaveCommitRequest,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let request = request.prepare_for(self.limits)?;
        let directory = self.prepare_directory(true)?;
        let path = self.path(request.key(), SLOT_SUFFIX);
        // Atomic replacement gives readers a stable snapshot. Re-read under the writer
        // lock so a concurrent publication fails CAS instead of rotating stale bytes.
        let verified = if request.may_rotate_primary()
            && let Some(snapshot) = self.read_record(&directory, &path)?
        {
            request.verify_previous(&snapshot)?
        } else {
            None
        };
        let _lock = self.lock(&directory, request.key(), FILE_LOCK_TIMEOUT)?;
        let record = self.read_record(&directory, &path)?;
        self.publish(&directory, &path, record, request, verified)
    }

    pub(super) fn inspect_operation_sync(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        let path = self.path(key, SLOT_SUFFIX);
        let directory = match self.prepare_directory(false) {
            Err(SaveError::NotFound(_)) => return Ok(None),
            result => result?,
        };
        let _lock = self.lock(&directory, key, FILE_LOCK_TIMEOUT)?;
        let receipt = self
            .read_record(&directory, &path)?
            .and_then(|record| record.inspect_operation(operation_id));
        verify_opened(parent_directory(&path), &directory)?;
        if receipt.is_some_and(|receipt| receipt.durability == SaveDurability::Strict) {
            if !SafeDir::CAN_SYNC_ENTRIES {
                return Err(SaveError::ReceiptPresentButUnconfirmed { operation_id });
            }
            #[cfg(unix)]
            {
                let parent = parent_directory(&path);
                self.sync_ancestors(parent)
                    .and_then(|()| self.sync_verified_directory(parent, &directory))
                    .map_err(|_| SaveError::ReceiptPresentButUnconfirmed { operation_id })?;
            }
        }
        drop(directory);
        Ok(receipt)
    }

    fn read_record(
        &self,
        directory: &SafeDir,
        path: &Path,
    ) -> Result<Option<SaveSlotRecord>, SaveError> {
        self.read_bytes(
            directory,
            path,
            SaveSlotRecord::max_encoded_bytes(self.limits),
        )?
        .map(|bytes| {
            SaveSlotRecord::decode_with_limits(
                &bytes,
                SaveLocation::File(path.to_owned()),
                self.limits,
            )
        })
        .transpose()
    }

    fn read_bytes(
        &self,
        directory: &SafeDir,
        path: &Path,
        max: usize,
    ) -> Result<Option<Vec<u8>>, SaveError> {
        for _ in 0..READ_ATTEMPTS {
            check_file_entry(path)?;
            let file = match directory.open_file(entry_name(path)?) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(path_error(path, error)),
            };
            #[cfg(test)]
            if let Some(pause) = &self.read_pause {
                pause.pause_at(path);
            }
            if is_current(directory, path, &file)? {
                return read_regular_file(path, file, max).map(Some);
            }
        }
        Err(path_error(
            path,
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "save file was repeatedly replaced",
            ),
        ))
    }

    fn read_existing(&self, path: &Path) -> Result<Option<SaveSlotRecord>, SaveError> {
        match self.prepare_directory(false) {
            Err(SaveError::NotFound(_)) => Ok(None),
            result => {
                let directory = result?;
                let record = self.read_record(&directory, path)?;
                verify_opened(parent_directory(path), &directory)?;
                Ok(record)
            }
        }
    }
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_regular_file(path: &Path, mut file: File, max: usize) -> Result<Vec<u8>, SaveError> {
    let corrupt = |reason| SaveError::Corrupt {
        path: SaveLocation::File(path.to_owned()),
        reason,
    };
    let size = file
        .metadata()
        .map_err(|error| path_error(path, error))?
        .len();
    if size > max as u64 {
        return Err(SaveError::ContainerTooLarge(SaveLocation::File(
            path.to_owned(),
        )));
    }
    let bytes = read_bounded(&mut file, max).map_err(|error| {
        if error.kind() == io::ErrorKind::FileTooLarge {
            SaveError::ContainerTooLarge(SaveLocation::File(path.to_owned()))
        } else {
            path_error(path, error)
        }
    })?;
    if bytes.len() as u64 != size {
        return Err(corrupt("file size changed during the read"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn assumed_durable_parent(directory: &Path) -> PathBuf {
    directory
        .parent()
        .unwrap_or(directory)
        .ancestors()
        .find(|path| path.is_dir())
        .unwrap_or_else(|| Path::new("."))
        .to_owned()
}

fn open_or_create_directory(
    path: &Path,
    storage_root: Option<&Path>,
    #[cfg(all(test, unix))] pause: Option<&FilePause>,
) -> Result<SafeDir, SaveError> {
    match open_directory(path) {
        Err(error @ SaveError::NotFound(_)) => {
            if storage_root.is_some_and(|root| path == Path::new(".").join(root)) {
                return Err(error);
            }
            let Some(parent) = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty() && *p != path)
            else {
                return Err(error);
            };
            let parent_dir = open_or_create_directory(
                parent,
                storage_root,
                #[cfg(all(test, unix))]
                pause,
            )?;
            verify_opened(parent, &parent_dir)?;
            let directory = parent_dir
                .ensure_dir(entry_name(path)?)
                .map_err(|error| path_error(path, error))?;
            #[cfg(all(test, unix))]
            if let Some(pause) = pause {
                pause.pause_at(path);
            }
            // Flush the entry before descending. A racing opener can already see
            // this child, so it must still sync through its own declared root.
            parent_dir
                .sync_entries()
                .map_err(|error| path_error(parent, error))?;
            verify_opened(path, &directory)?;
            Ok(directory)
        }
        result => result,
    }
}

fn open_directory(path: &Path) -> Result<SafeDir, SaveError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| path_error(path, error))?;
    check_entry(path, &metadata, true)?;
    SafeDir::open_root(path).map_err(|error| path_error(path, error))
}

fn verify_opened(path: &Path, directory: &SafeDir) -> Result<(), SaveError> {
    if !directory
        .is_same_directory(&open_directory(path)?)
        .map_err(|error| path_error(path, error))?
    {
        return Err(SaveError::UnsafePath(path.to_owned()));
    }
    Ok(())
}

fn entry_name(path: &Path) -> Result<&str, SaveError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| SaveError::UnsafePath(path.to_owned()))
}

fn is_current(directory: &SafeDir, path: &Path, file: &File) -> Result<bool, SaveError> {
    check_file_entry(path)?;
    directory
        .open_file(entry_name(path)?)
        .and_then(|current| same_file(file, &current))
        .map_err(|error| path_error(path, error))
}

fn check_file_entry(path: &Path) -> Result<(), SaveError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => check_entry(path, &metadata, false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(path_error(path, error)),
    }
}

fn check_entry(path: &Path, metadata: &Metadata, directory: bool) -> Result<(), SaveError> {
    if !(if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    }) || is_link(metadata)
    {
        return Err(SaveError::UnsafePath(path.to_owned()));
    }
    Ok(())
}

fn path_error(path: &Path, source: io::Error) -> SaveError {
    if source
        .get_ref()
        .is_some_and(|error| error.is::<LinkedEntry>())
    {
        return SaveError::UnsafePath(path.to_owned());
    }
    match source.kind() {
        io::ErrorKind::NotFound => SaveError::NotFound(SaveLocation::File(path.to_owned())),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            SaveError::PermissionDenied
        }
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => SaveError::QuotaExceeded {
            required_bytes: None,
            available_bytes: None,
        },
        _ => SaveError::Io {
            path: path.to_owned(),
            source,
        },
    }
}

#[cfg(all(test, windows))]
#[test]
fn missing_drive_root_preserves_not_found() {
    for drive in ('D'..='Z').rev() {
        let root = PathBuf::from(format!("{drive}:\\"));
        if matches!(open_directory(&root), Err(SaveError::NotFound(_))) {
            assert!(matches!(
                open_or_create_directory(&root, None),
                Err(SaveError::NotFound(_))
            ));
            return;
        }
    }
}

#[test]
fn contended_slot_lock_reports_timeout_and_can_be_reacquired() {
    let root = tempfile::tempdir().unwrap();
    let backend = FileSaveBackend::in_dir(root.path());
    let directory = backend.prepare_directory(true).unwrap();
    let key = SaveSlotKey::new("progress").unwrap();
    let acquire = || backend.lock(&directory, &key, Duration::from_millis(5));
    let holder = acquire().unwrap();
    assert!(matches!(acquire(), Err(SaveError::Io { path, source })
        if path == backend.path(&key, ".slot.lock") && source.kind() == io::ErrorKind::TimedOut));
    drop(holder);
    drop(acquire().unwrap());
}

#[test]
fn desktop_roles_isolate_slot_files_and_report_storage_identity() {
    use crate::memory_tests::Progress;
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("demo");
    let key = SaveSlotKey::new("main").unwrap();
    let stores = ["game", "settings", "Settings"].map(|role| {
        let store =
            SaveStore::for_app_directory(app.clone(), SaveSlotKey::new(role).unwrap()).unwrap();
        assert_eq!(store.backend().storage_coordinates(), Some(("demo", role)));
        let expected = if role == "game" {
            app.join("saves")
        } else {
            app.join("saves/roles").join(role)
        };
        assert_eq!(store.backend().directory, expected);
        store
    });
    assert_eq!(
        stores[0].backend().path(&key, ".slot.nsav"),
        FileSaveBackend::in_dir(app.join("saves")).path(&key, ".slot.nsav")
    );
    for (store, checkpoint) in stores.iter().zip(1..) {
        store.save("main", &Progress { checkpoint }).unwrap();
    }
    for (store, checkpoint) in stores.iter().zip(1..) {
        assert_eq!(
            store.load::<Progress>("main").unwrap().checkpoint,
            checkpoint
        );
    }
    assert!(matches!(
        SaveStore::for_app_role("demo", "../bad"),
        Err(SaveError::InvalidSlot(_))
    ));
}

#[test]
fn blocked_service_polls_charge_save_backoff_once_per_host_sample() {
    use crate::{
        MemorySaveBackend, MemorySaveFault,
        manager::{DesktopSaveSlot, SaveManager, SaveManagerConfig, SavePlugin, SaveRequestState},
    };
    use nara_reflect::Schema;
    #[derive(Clone, Schema)]
    #[schema(crate = "nara_reflect", id = "test.BlockedSave", version = 1)]
    struct Progress {
        level: u32,
    }
    type Manager = SaveManager<Progress, MemorySaveBackend>;
    let backend = MemorySaveBackend::default();
    let mut slot = DesktopSaveSlot::with_store_blocking(
        SaveManagerConfig::for_app("test", "progress").unwrap(),
        SaveStore::with_backend(backend.clone()),
    );
    backend.fail_next_commit(MemorySaveFault::Blocked).unwrap();
    slot.checkpoint(Progress { level: 1 }).unwrap();
    let start = std::time::Instant::now();
    while !matches!(slot.request_state(), SaveRequestState::Retrying { .. }) {
        slot.poll(Duration::ZERO);
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    let mut app = nara_app::App::new();
    app.add_plugin(SavePlugin::default().with_backend_slots::<Progress, MemorySaveBackend>())
        .unwrap();
    app.add_fixed_tick_gate(|_| false);
    app.world_mut()
        .unwrap()
        .resource_mut::<Manager>()
        .try_insert(slot)
        .unwrap();
    for ms in [400, 300, 299] {
        assert_eq!(
            app.update_with_delta(Duration::from_millis(ms))
                .unwrap()
                .status
                .fixed_steps,
            0
        );
        assert!(matches!(
            app.world()
                .resource::<Manager>()
                .get("progress")
                .unwrap()
                .request_state(),
            SaveRequestState::Retrying { .. }
        ));
    }
    app.update_with_delta(Duration::from_millis(20)).unwrap();
    let start = std::time::Instant::now();
    let mut manager = app.world_mut().unwrap().resource_mut::<Manager>();
    while manager.get("progress").unwrap().last_receipt().is_none() {
        manager.poll(Duration::ZERO);
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert_eq!(
        manager
            .get("progress")
            .unwrap()
            .last_receipt()
            .unwrap()
            .revision
            .revision,
        1
    );
}
