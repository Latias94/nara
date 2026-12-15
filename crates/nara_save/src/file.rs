use std::{
    env,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read as _},
    path::{Path, PathBuf},
};

#[cfg(all(test, unix))]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use std::{
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use nara_core::vfs::write_atomic_ephemeral;

use super::{
    LoadedSaveSlot, PreparedSaveCommit, SaveBackend, SaveCapabilities, SaveCommitReceipt,
    SaveCommitRequest, SaveDurability, SaveError, SaveFuture, SaveLocation, SaveOperationId,
    SavePersistence, SaveSlotKey, SaveSlotRecord, SaveStore, normalize_app_id,
};

const SLOT_SUFFIX: &str = ".slot.nsav";
pub(super) const READ_ATTEMPTS: usize = 3;

/// Stores each slot in `{hash}.slot.nsav`, where `hash` is the BLAKE3 hash of the slot key.
/// The separate `{hash}.slot.lock` coordinates writers across processes and remains after deletion.
/// The directory and its ancestors must stay under the caller's control during access.
#[derive(Debug, Clone)]
pub struct FileSaveBackend {
    directory: PathBuf,
    pub(super) app_directory: Option<PathBuf>,
    #[cfg(unix)]
    storage_root: PathBuf,
    #[cfg(all(test, unix))]
    pub(super) sync_fault: Option<SyncFault>,
    #[cfg(all(test, unix))]
    pub(super) create_pause: Option<FilePause>,
    #[cfg(test)]
    pub(super) read_pause: Option<FilePause>,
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
    /// Uses the desktop platform's per-user data directory for the given application ID.
    ///
    /// IDs are case-insensitive and may contain ASCII letters, digits, underscores, hyphens,
    /// and interior dots.
    /// Windows device names are rejected on every platform. On iOS and Android, supply an
    /// app-container path with [`Self::in_dir`].
    pub fn for_app(app_id: &str) -> Result<Self, SaveError> {
        let app_id = normalize_app_id(app_id)?;
        let app_directory = user_data_directory()
            .ok_or(SaveError::UserDataDirectoryUnavailable)?
            .join(app_id);
        Ok(Self::with_backend(FileSaveBackend {
            directory: app_directory.join("saves"),
            #[cfg(unix)]
            storage_root: storage_root(parent_directory(&app_directory)),
            app_directory: Some(app_directory),
            #[cfg(all(test, unix))]
            sync_fault: None,
            #[cfg(all(test, unix))]
            create_pause: None,
            #[cfg(test)]
            read_pause: None,
        }))
    }

    /// Uses a caller-supplied directory, creating it when the first save is written.
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        Self::with_backend(FileSaveBackend::in_dir(path))
    }
}

impl FileSaveBackend {
    #[must_use]
    pub fn in_dir(path: impl Into<PathBuf>) -> Self {
        let directory: PathBuf = path.into().components().collect();
        Self {
            #[cfg(unix)]
            storage_root: storage_root(&directory),
            directory,
            app_directory: None,
            #[cfg(all(test, unix))]
            sync_fault: None,
            #[cfg(all(test, unix))]
            create_pause: None,
            #[cfg(test)]
            read_pause: None,
        }
    }

    pub(super) fn path(&self, key: &SaveSlotKey, suffix: &str) -> PathBuf {
        let hash = blake3::hash(key.as_str().as_bytes());
        self.directory.join(format!("{hash}{suffix}"))
    }

    fn prepare_directory(&self, create: bool) -> Result<File, SaveError> {
        let open = |path: &Path| {
            let path = if path.as_os_str().is_empty() {
                Path::new(".")
            } else {
                path
            };
            if create {
                open_or_create_directory(
                    path,
                    #[cfg(all(test, unix))]
                    self.create_pause.as_ref(),
                )
            } else {
                open_directory(path)
            }
        };
        let application = self.app_directory.as_deref().map(open).transpose()?;
        let directory = open(&self.directory)?;
        if let (Some(path), Some(application)) = (&self.app_directory, application) {
            verify_opened(path, &application, true)?;
        }
        Ok(directory)
    }

    #[cfg(unix)]
    /// Flushes ancestor entries even when they were created by another process or a failed write.
    fn sync_ancestors(&self, path: &Path) -> Result<(), SaveError> {
        let absolute = fs::canonicalize(path).map_err(|error| path_error(path, error))?;
        let root = fs::canonicalize(&self.storage_root)
            .map_err(|error| path_error(&self.storage_root, error))?;
        for parent in absolute
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(&root))
        {
            self.sync_directory(parent, &open_directory(parent)?)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn sync_directory(&self, path: &Path, directory: &File) -> Result<(), SaveError> {
        verify_opened(path, directory, true)?;
        #[cfg(test)]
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
            .sync_all()
            .map_err(|error| path_error(path, error))
    }

    fn lock(&self, key: &SaveSlotKey) -> Result<File, SaveError> {
        let path = self.path(key, ".slot.lock");
        check_file_entry(&path)?;
        let file = safe_options(false)
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| path_error(&path, error))?;
        verify_opened(&path, &file, false)?;
        file.lock().map_err(|error| path_error(&path, error))?;
        verify_opened(&path, &file, false)?;
        Ok(file)
    }

    fn publish(
        &self,
        directory: &File,
        path: &Path,
        mut record: Option<SaveSlotRecord>,
        request: PreparedSaveCommit,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let incarnation = match &record {
            Some(record) => record.revision().incarnation,
            None => {
                let id = SaveOperationId::generate()?.0;
                id as u64 ^ (id >> 64) as u64
            }
        };
        let receipt = SaveSlotRecord::apply(
            &mut record,
            incarnation,
            request,
            self.capabilities().durability,
        )?;
        let record = record.ok_or(SaveError::Aborted)?;
        let parent = parent_directory(path);
        #[cfg(unix)]
        self.sync_ancestors(parent)?;
        verify_opened(parent, directory, true)?;
        check_file_entry(path)?;
        write_atomic_ephemeral(path, &record.encode()).map_err(|error| path_error(path, error))?;
        let indeterminate = |_| SaveError::Indeterminate {
            operation_id: receipt.operation_id,
        };
        verify_opened(parent, directory, true).map_err(indeterminate)?;
        #[cfg(unix)]
        self.sync_directory(parent, directory)
            .map_err(indeterminate)?;
        Ok(receipt)
    }
}

impl SaveBackend for FileSaveBackend {
    fn backend_name(&self) -> &'static str {
        "desktop-file"
    }

    fn capabilities(&self) -> SaveCapabilities {
        SaveCapabilities {
            writable: true,
            durability: if cfg!(unix) {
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
        Ok(record.map(|record| record.into_loaded(self.capabilities(), SaveLocation::File(path))))
    }

    pub(super) fn commit_sync(
        &self,
        request: SaveCommitRequest,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let request = request.prepare()?;
        let directory = self.prepare_directory(true)?;
        let _lock = self.lock(request.key())?;
        let path = self.path(request.key(), SLOT_SUFFIX);
        let record = self.read_record(&path)?;
        self.publish(&directory, &path, record, request)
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
        let _lock = self.lock(key)?;
        let receipt = self
            .read_record(&path)?
            .and_then(|record| record.inspect_operation(operation_id));
        verify_opened(parent_directory(&path), &directory, true)?;
        if receipt.is_some_and(|receipt| receipt.durability == SaveDurability::Strict) {
            #[cfg(unix)]
            {
                let parent = parent_directory(&path);
                self.sync_ancestors(parent)
                    .and_then(|()| self.sync_directory(parent, &directory))
                    .map_err(|_| SaveError::ReceiptPresentButUnconfirmed { operation_id })?;
            }
            #[cfg(windows)]
            return Err(SaveError::ReceiptPresentButUnconfirmed { operation_id });
        }
        drop(directory);
        Ok(receipt)
    }

    fn read_record(&self, path: &Path) -> Result<Option<SaveSlotRecord>, SaveError> {
        for _ in 0..READ_ATTEMPTS {
            check_file_entry(path)?;
            let file = match safe_options(false).read(true).open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(path_error(path, error)),
            };
            #[cfg(test)]
            if let Some(pause) = &self.read_pause {
                pause.pause_at(path);
            }
            if let Some(metadata) = opened_if_current(path, &file, false)? {
                let bytes = read_regular_file(path, file, &metadata)?;
                return SaveSlotRecord::decode(&bytes, SaveLocation::File(path.to_owned()))
                    .map(Some);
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
                let record = self.read_record(path)?;
                verify_opened(parent_directory(path), &directory, true)?;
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

fn read_regular_file(path: &Path, file: File, metadata: &Metadata) -> Result<Vec<u8>, SaveError> {
    let corrupt = |reason| SaveError::Corrupt {
        path: SaveLocation::File(path.to_owned()),
        reason,
    };
    let max = SaveSlotRecord::MAX_ENCODED_BYTES as u64;
    if metadata.len() > max {
        return Err(corrupt("file size exceeds the save limit"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| path_error(path, error))?;
    if bytes.len() as u64 != metadata.len() {
        return Err(corrupt("file size changed during the read"));
    }
    Ok(bytes)
}

fn user_data_directory() -> Option<PathBuf> {
    if cfg!(windows) {
        absolute_env_path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        absolute_env_path("HOME").map(|home| home.join("Library/Application Support"))
    } else if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        absolute_env_path("XDG_DATA_HOME")
            .or_else(|| absolute_env_path("HOME").map(|home| home.join(".local/share")))
    } else {
        None
    }
}

fn absolute_env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(unix)]
fn storage_root(directory: &Path) -> PathBuf {
    // If `directory` already exists at construction time, a concurrent creator may have just
    // created it without syncing its parent directory yet, so step up to its parent to guarantee
    // the directory entry making `directory` reachable is flushed before Strict receipts.
    let start = if directory.is_dir() {
        parent_directory(directory)
    } else {
        directory
    };
    start
        .ancestors()
        .find(|path| path.is_dir())
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_owned()
}

fn open_or_create_directory(
    path: &Path,
    #[cfg(all(test, unix))] pause: Option<&FilePause>,
) -> Result<File, SaveError> {
    match open_directory(path) {
        Err(SaveError::NotFound(_)) if path != Path::new(".") => {
            let parent = parent_directory(path);
            let parent_dir = open_or_create_directory(
                parent,
                #[cfg(all(test, unix))]
                pause,
            )?;
            verify_opened(parent, &parent_dir, true)?;
            match fs::create_dir(path) {
                Ok(()) => {
                    #[cfg(all(test, unix))]
                    if let Some(pause) = pause {
                        pause.pause_at(path);
                    }
                    #[cfg(unix)]
                    parent_dir
                        .sync_all()
                        .map_err(|error| path_error(parent, error))?;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(path_error(path, error)),
            }
            open_directory(path)
        }
        result => result,
    }
}

fn open_directory(path: &Path) -> Result<File, SaveError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| path_error(path, error))?;
    check_entry(path, &metadata, true)?;
    let directory = safe_options(true)
        .read(true)
        .open(path)
        .map_err(|error| path_error(path, error))?;
    verify_opened(path, &directory, true)?;
    Ok(directory)
}

fn safe_options(directory: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const SHARE_READ_WRITE: u32 = 0x03;
        options.custom_flags(OPEN_REPARSE_POINT);
        if directory {
            options
                .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
                .share_mode(SHARE_READ_WRITE);
        }
    }
    #[cfg(unix)]
    {
        let _ = directory;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(0x100 | 0x04);
        }
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            any(target_arch = "x86", target_arch = "x86_64", target_arch = "riscv64")
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(0x2_0000 | 0x800);
        }
        #[cfg(all(
            any(target_os = "linux", target_os = "android"),
            any(target_arch = "arm", target_arch = "aarch64")
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(0x8000 | 0x800);
        }
    }
    options
}

fn verify_opened(path: &Path, file: &File, directory: bool) -> Result<Metadata, SaveError> {
    opened_if_current(path, file, directory)?.ok_or_else(|| SaveError::UnsafePath(path.to_owned()))
}

fn opened_if_current(
    path: &Path,
    file: &File,
    directory: bool,
) -> Result<Option<Metadata>, SaveError> {
    let opened = file.metadata().map_err(|error| path_error(path, error))?;
    check_entry(path, &opened, directory)?;
    let entry = fs::symlink_metadata(path).map_err(|error| path_error(path, error))?;
    check_entry(path, &entry, directory)?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt as _;
        (opened.dev(), opened.ino()) == (entry.dev(), entry.ino())
    };
    #[cfg(windows)]
    let same = {
        let current = safe_options(directory)
            .read(true)
            .open(path)
            .map_err(|error| path_error(path, error))?;
        let metadata = current
            .metadata()
            .map_err(|error| path_error(path, error))?;
        check_entry(path, &metadata, directory)?;
        file_identity(file)
            .and_then(|identity| Ok(identity == file_identity(&current)?))
            .map_err(|error| path_error(path, error))?
    };
    Ok(same.then_some(opened))
}

#[cfg(windows)]
fn file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut info = FILE_ID_INFO::default();
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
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

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn path_error(path: &Path, source: io::Error) -> SaveError {
    match source.kind() {
        io::ErrorKind::NotFound => SaveError::NotFound(SaveLocation::File(path.to_owned())),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            SaveError::PermissionDenied
        }
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => SaveError::QuotaExceeded,
        _ => SaveError::Io {
            path: path.to_owned(),
            source,
        },
    }
}
