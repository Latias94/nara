use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use super::{AssetSource, VfsPath, is_portable_component};
use crate::fs::{CanonicalPath, sync_directory_path};

/// A native byte source for a trusted development directory.
///
/// Resolved paths must stay under the root. Lookups use the host filesystem's case rules.
/// The project must control the directory during lookups and reads.
#[derive(Debug, Clone)]
pub struct DirAssetSource {
    root: CanonicalPath,
}

impl DirAssetSource {
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = CanonicalPath::resolve_existing(root.as_ref())?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self { root })
    }

    /// Returns the canonical directory used by this source.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Opens a regular file for streaming or a caller-bounded read.
    pub fn open(&self, path: &VfsPath) -> io::Result<fs::File> {
        open_regular(&self.resolve_file(path)?)
    }

    fn resolve(&self, path: &VfsPath) -> io::Result<(PathBuf, fs::FileType)> {
        let candidate = self.root.join_portable(path.as_str());
        let resolved = CanonicalPath::resolve_existing(&candidate)?;
        if !self.root.contains(&resolved) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let kind = fs::metadata(&resolved)?.file_type();
        Ok((resolved.into_path_buf(), kind))
    }

    fn resolve_file(&self, path: &VfsPath) -> io::Result<PathBuf> {
        let (resolved, kind) = self.resolve(path)?;
        if kind.is_dir() {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if !kind.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(resolved)
    }
}

impl AssetSource for DirAssetSource {
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.open(path)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn exists(&self, path: &VfsPath) -> bool {
        self.resolve(path)
            .is_ok_and(|(_, kind)| kind.is_file() || kind.is_dir())
    }

    fn list_dir(&self, dir: &VfsPath) -> io::Result<Vec<VfsPath>> {
        let (resolved, kind) = self.resolve(dir)?;
        if !kind.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let mut children = Vec::new();
        for entry in fs::read_dir(resolved)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| is_portable_component(name)) else {
                continue;
            };
            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let child = dir.child(name);
            if super::is_link(&meta) {
                if self.exists(&child) {
                    children.push(child);
                }
            } else if meta.is_dir() || meta.is_file() {
                children.push(child);
            }
        }
        children.sort_unstable();
        Ok(children)
    }
}

/// Reject device namespaces and reserved DOS names before asking Windows to open a handle.
#[cfg(windows)]
pub fn verify_filesystem_path(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};
    for component in path.components() {
        let valid = match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) => true,
                Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share) => {
                    let share = share.to_string_lossy();
                    let share = share.trim_end_matches([' ', '.']);
                    !share.eq_ignore_ascii_case("pipe") && !share.eq_ignore_ascii_case("IPC$")
                }
                _ => false,
            },
            Component::Normal(name) => is_portable_component(&name.to_string_lossy()),
            _ => true,
        };
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular filesystem path",
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn is_disk_file(file: &fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    #[cfg(feature = "native-fs")]
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
    // The standalone VFS must also work without the optional native-fs bindings.
    #[cfg(not(feature = "native-fs"))]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(handle: std::os::windows::io::RawHandle) -> u32;
    }
    #[cfg(not(feature = "native-fs"))]
    const FILE_TYPE_DISK: u32 = 1;
    // SAFETY: The borrowed file handle is live for the duration of the call.
    unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK }
}

/// Opens an existing regular file without following a final symlink or reparse point,
/// and without blocking on Unix FIFOs or Windows named pipes.
pub fn open_regular(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        verify_filesystem_path(path)?;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|error| {
        #[cfg(unix)]
        {
            let is_link_loop = error.raw_os_error() == Some(libc::ELOOP);
            #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
            let is_link_loop = is_link_loop || error.raw_os_error() == Some(libc::EMLINK);
            #[cfg(target_os = "netbsd")]
            let is_link_loop = is_link_loop || error.raw_os_error() == Some(libc::EFTYPE);
            if is_link_loop {
                return io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file");
            }
        }
        error
    })?;
    #[cfg(windows)]
    if !is_disk_file(&file) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() || super::is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

/// Checks both the initial size and the bytes actually read, including concurrent growth.
pub fn read_bounded(file: &mut fs::File, limit: usize) -> io::Result<Vec<u8>> {
    let size = file.metadata()?.len();
    super::read_sized_stream(file, limit, size)
}

/// Opens a regular file and reads at most `limit` bytes, rejecting larger inputs.
pub fn open_and_read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    read_bounded(&mut open_regular(path)?, limit)
}

/// Creates or replaces a file in a trusted directory using a same-directory rename.
///
/// The parent must already exist. The new file is synced before publication, receives the
/// temporary file's metadata, and the parent directory entry is synced on Unix for crash
/// durability. Use [`write_atomic_ephemeral`] for disposable caches that opt out of parent
/// directory sync. Sharing violations and other rename failures are returned.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, true)
}

/// Like [`write_atomic`], but skips the parent-directory `fsync` after publication for
/// disposable caches where losing the directory entry on power loss is acceptable.
pub fn write_atomic_ephemeral(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, false)
}

/// Flushes `path`'s data and metadata to durable storage.
///
/// Opens with write access so Windows `FlushFileBuffers` succeeds without `ERROR_ACCESS_DENIED`.
pub fn sync_file_path(path: &Path) -> io::Result<()> {
    fs::File::options().write(true).open(path)?.sync_all()
}

/// Flushes the parent directory entry of `path` to durable storage on Unix (no-op on Windows).
///
/// Tolerates `Unsupported` / `InvalidInput` from filesystems that do not support directory `fsync`.
pub fn sync_parent_directory(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = CanonicalPath::resolve_existing(parent)?;
    sync_directory_path(&parent)
}

/// Waits for a non-blocking file lock while honoring `stop`, using short bounded backoff.
///
/// Returns `Ok(true)` once acquired, `Ok(false)` if `stop()` returned `true` first, or any
/// underlying OS locking error.
pub fn wait_for_lock(
    try_lock: impl FnMut() -> Result<(), fs::TryLockError>,
    stop: impl FnMut() -> bool,
) -> io::Result<bool> {
    wait_for_lock_until(try_lock, stop, None)
}

fn wait_for_lock_until(
    mut try_lock: impl FnMut() -> Result<(), fs::TryLockError>,
    mut stop: impl FnMut() -> bool,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    const MAX_BACKOFF: Duration = Duration::from_millis(10);
    let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for file lock");
    let mut delay = Duration::from_millis(1);
    while !stop() {
        match try_lock() {
            Ok(()) => return Ok(true),
            Err(fs::TryLockError::WouldBlock) => {
                if let Some(deadline) = deadline {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(timed_out());
                    }
                    thread::sleep(delay.min(remaining));
                    if Instant::now() >= deadline {
                        return Err(timed_out());
                    }
                } else {
                    thread::sleep(delay);
                }
                delay = (delay * 2).min(MAX_BACKOFF);
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(false)
}

/// Acquires an exclusive lock, returning `Interrupted` on cancellation or `TimedOut`
/// on contention past the deadline. A zero timeout allows one non-blocking attempt.
pub fn lock_file_exclusive_with_timeout(
    file: &fs::File,
    timeout: Duration,
    cancel: impl FnMut() -> bool,
) -> io::Result<()> {
    lock_with_timeout(|| file.try_lock(), timeout, cancel)
}

/// Acquires a shared lock with the same deadline and cancellation semantics as
/// [`lock_file_exclusive_with_timeout`].
pub fn lock_file_shared_with_timeout(
    file: &fs::File,
    timeout: Duration,
    cancel: impl FnMut() -> bool,
) -> io::Result<()> {
    lock_with_timeout(|| file.try_lock_shared(), timeout, cancel)
}

fn lock_with_timeout(
    try_lock: impl FnMut() -> Result<(), fs::TryLockError>,
    timeout: Duration,
    cancel: impl FnMut() -> bool,
) -> io::Result<()> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(io::ErrorKind::InvalidInput)?;
    if wait_for_lock_until(try_lock, cancel, Some(deadline))? {
        Ok(())
    } else {
        Err(io::ErrorKind::Interrupted.into())
    }
}

/// Visibility and durability of an atomic publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPhase {
    Unpublished,
    PublishedDurabilityUnconfirmed,
    Durable,
    CleanupPending,
}
#[derive(Debug)]
struct PublishedError(io::Error);
impl std::fmt::Display for PublishedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "published, durability unconfirmed ({})", self.0)
    }
}
impl std::error::Error for PublishedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}
impl CommitPhase {
    pub(crate) fn published(error: io::Error) -> io::Error {
        io::Error::new(error.kind(), PublishedError(error))
    }
    #[must_use]
    pub fn from_error(error: &io::Error) -> Self {
        if error.get_ref().is_some_and(|e| e.is::<PublishedError>()) {
            Self::PublishedDurabilityUnconfirmed
        } else {
            Self::Unpublished
        }
    }
}
fn write_atomic_inner(path: &Path, bytes: &[u8], sync_parent: bool) -> io::Result<()> {
    write_with_sync(
        path,
        bytes,
        sync_parent,
        fs::File::sync_all,
        sync_directory_path,
    )
}
fn write_with_sync(
    path: &Path,
    bytes: &[u8],
    sync_parent: bool,
    sync_file: impl FnOnce(&fs::File) -> io::Result<()>,
    sync_dir: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let spelling = path.as_os_str().as_encoded_bytes();
    let name = path
        .file_name()
        .filter(|name| !spelling.contains(&0) && spelling.ends_with(name.as_encoded_bytes()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a file path"))?;
    #[cfg(windows)]
    if !name.to_str().is_some_and(is_portable_component) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a portable filename",
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = CanonicalPath::resolve_existing(parent)?;
    let target = parent.join(name);
    let staging_suffix = if target
        .extension()
        .is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"tmp"))
    {
        ".new"
    } else {
        ".tmp"
    };
    let (temporary, mut file) = TempFileGuard::create(&parent, staging_suffix)?;
    file.write_all(bytes)?;
    sync_file(&file)?;
    drop(file);
    temporary.persist(&target)?;
    if sync_parent {
        sync_dir(&parent).map_err(CommitPhase::published)?;
    }
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
    published: bool,
}

impl TempFileGuard {
    fn create(parent: &Path, suffix: &str) -> io::Result<(Self, fs::File)> {
        const MAX_ATTEMPTS: usize = 64;
        static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);

        let mut salt = [0; 4];
        getrandom::fill(&mut salt).map_err(io::Error::other)?;
        let salt = u32::from_ne_bytes(salt);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        for _ in 0..MAX_ATTEMPTS {
            let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let id = salt.wrapping_add(sequence as u32);
            let path = parent.join(format!("{id:08x}{suffix}"));
            match options.open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            published: false,
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a unique staging file after 64 attempts",
        ))
    }

    fn persist(mut self, target: &Path) -> io::Result<()> {
        fs::rename(&self.path, target)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_lock_times_out_under_contention() {
        let holder = tempfile::NamedTempFile::new().unwrap();
        let contender = holder.reopen().unwrap();
        holder.as_file().try_lock().unwrap();
        let error =
            lock_file_exclusive_with_timeout(&contender, Duration::from_millis(5), || false)
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn lock_wait_observes_cancellation_on_the_next_retry() {
        let holder = tempfile::NamedTempFile::new().unwrap();
        let contender = holder.reopen().unwrap();
        holder.as_file().try_lock().unwrap();
        let mut checks = 0;
        let error = lock_file_shared_with_timeout(&contender, Duration::from_secs(5), || {
            checks += 1;
            checks == 2
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(checks, 2);
    }

    #[test]
    fn shared_readers_coexist_but_wait_for_an_exclusive_writer() {
        let holder = tempfile::NamedTempFile::new().unwrap();
        let reader = holder.reopen().unwrap();
        let writer = holder.reopen().unwrap();
        lock_file_shared_with_timeout(holder.as_file(), Duration::ZERO, || false).unwrap();
        lock_file_shared_with_timeout(&reader, Duration::ZERO, || false).unwrap();
        reader.unlock().unwrap();
        holder.as_file().unlock().unwrap();
        lock_file_exclusive_with_timeout(&writer, Duration::ZERO, || false).unwrap();
        let error =
            lock_file_shared_with_timeout(&reader, Duration::from_millis(5), || false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn wait_for_lock_succeeds_without_retry() {
        let mut attempts = 0;
        assert!(
            wait_for_lock(
                || {
                    attempts += 1;
                    Ok(())
                },
                || false,
            )
            .unwrap()
        );
        assert_eq!(attempts, 1);
    }

    #[test]
    fn wait_for_lock_retries_would_block_then_succeeds() {
        let mut attempts = 0;
        assert!(
            wait_for_lock(
                || {
                    attempts += 1;
                    if attempts <= 2 {
                        Err(fs::TryLockError::WouldBlock)
                    } else {
                        Ok(())
                    }
                },
                || false,
            )
            .unwrap()
        );
        assert_eq!(attempts, 3);
    }

    #[test]
    fn wait_for_lock_stops_before_trying() {
        assert!(
            !wait_for_lock(|| panic!("lock attempt must not run after stop"), || true).unwrap()
        );
    }

    #[test]
    fn wait_for_lock_stops_after_would_block() {
        let mut attempts = 0;
        let mut stop_checks = 0;
        assert!(
            !wait_for_lock(
                || {
                    attempts += 1;
                    Err(fs::TryLockError::WouldBlock)
                },
                || {
                    stop_checks += 1;
                    stop_checks > 1
                },
            )
            .unwrap()
        );
        assert_eq!(attempts, 1);
        assert_eq!(stop_checks, 2);
    }

    #[test]
    fn wait_for_lock_propagates_errors() {
        let error = wait_for_lock(
            || {
                Err(fs::TryLockError::Error(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "lock failed",
                )))
            },
            || false,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "lock failed");
    }
}

#[test]
fn sync_errors_report_visibility() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("out");
    for before in [true, false] {
        let fail = || Err(io::Error::from(io::ErrorKind::StorageFull));
        let error = write_with_sync(
            &path,
            b"new",
            true,
            |f| if before { fail() } else { f.sync_all() },
            |_| fail(),
        )
        .unwrap_err();
        assert_eq!(
            CommitPhase::from_error(&error),
            if before {
                CommitPhase::Unpublished
            } else {
                CommitPhase::PublishedDurabilityUnconfirmed
            }
        );
        assert_eq!(path.exists(), !before);
    }
}
