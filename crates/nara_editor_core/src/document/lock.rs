//! Advisory locks shared by scene and animation document writers.

use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use nara_asset::source::content_digest;
use nara_core::{
    fs::{CanonicalPath, is_link, open_nofollow_options},
    vfs::lock_file_exclusive_with_timeout,
};

#[derive(Debug, thiserror::Error)]
pub enum DocumentLockError {
    #[error("document or lock path is a link or reparse point")]
    Link,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The canonical destination and its stable advisory lock. The lock file stays in place so all
/// cooperating editor processes serialize saves and reload publication across atomic replacement.
/// An external writer can still change the destination between final validation and rename.
#[derive(Clone)]
pub struct DocumentLock {
    target: PathBuf,
    _lock: Arc<File>,
}

impl DocumentLock {
    /// Serializes cooperating writers across atomic replacements until the guard is dropped.
    pub fn lock_exclusive(path: &Path) -> Result<Self, DocumentLockError> {
        let (key, target) = lock_identity(path)?;
        Ok(Self {
            target,
            _lock: Arc::new(acquire(&key, Self::deadline())?),
        })
    }

    pub fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    /// The original filename under the canonical parent used to acquire the lock.
    pub fn target(&self) -> &Path {
        &self.target
    }
}

fn lock_identity(path: &Path) -> Result<(PathBuf, PathBuf), DocumentLockError> {
    let name = document_name(path)?;
    let parent = CanonicalPath::resolve_existing(document_parent(path))?;
    let target = parent.join_portable(name);
    let exists = regular_file_exists(&target)?;
    #[cfg(any(windows, target_os = "macos"))]
    let hash = {
        // Normalize existing 8.3 spellings for the lock key only. Keep I/O on the
        // original final component under the canonical parent.
        let canonical;
        let name = if exists {
            canonical = CanonicalPath::resolve_existing(&target)?;
            document_name(&canonical)?
        } else {
            name
        };
        content_digest(name.to_string_lossy().to_uppercase().as_bytes())
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let hash = {
        let _ = exists;
        content_digest(name.as_encoded_bytes())
    };
    let key = u128::from_le_bytes(*hash.first_chunk().expect("document digest is 32 bytes"));
    let lock_path = parent.join(format!(".nara-save-{key:032x}.lock"));
    Ok((lock_path, target))
}

fn acquire(lock_path: &Path, deadline: Instant) -> Result<File, DocumentLockError> {
    regular_file_exists(lock_path)?;
    let lock = open_nofollow_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    check_regular(&lock.metadata()?)?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
    lock_file_exclusive_with_timeout(&lock, remaining, || false)?;
    Ok(lock)
}

/// Each spelling keeps its own I/O target, but aliases share a single lock handle.
pub struct DocumentLockSet(BTreeMap<PathBuf, DocumentLock>);

impl DocumentLockSet {
    pub fn acquire_until<'a>(
        paths: impl IntoIterator<Item = &'a Path>,
        deadline: Instant,
    ) -> Result<Self, (&'a Path, DocumentLockError)> {
        let plan = lock_plan(paths)?;
        let mut guards = BTreeMap::new();
        for (key, targets) in plan {
            let lock = Arc::new(acquire(&key, deadline).map_err(|error| (targets[0].0, error))?);
            for (path, target) in targets {
                guards.insert(
                    path.to_owned(),
                    DocumentLock {
                        target,
                        _lock: lock.clone(),
                    },
                );
            }
        }
        Ok(Self(guards))
    }

    pub fn get(&self, path: &Path) -> Option<&DocumentLock> {
        self.0.get(path)
    }
}

type LockPlan<'a> = BTreeMap<PathBuf, Vec<(&'a Path, PathBuf)>>;

fn lock_plan<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<LockPlan<'a>, (&'a Path, DocumentLockError)> {
    let mut plan = BTreeMap::new();
    for path in paths {
        let (key, target) = lock_identity(path).map_err(|error| (path, error))?;
        plan.entry(key)
            .or_insert_with(Vec::new)
            .push((path, target));
    }
    Ok(plan)
}

fn regular_file_exists(path: &Path) -> Result<bool, DocumentLockError> {
    match path.symlink_metadata() {
        Ok(metadata) => {
            check_regular(&metadata)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Reject final-component symlinks and Windows reparse points before document I/O.
pub fn check_regular(metadata: &Metadata) -> Result<(), DocumentLockError> {
    if is_link(metadata) {
        return Err(DocumentLockError::Link);
    }
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into());
    }
    Ok(())
}

/// Resolves the parent of a bare filename to the current directory.
pub fn document_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Validates a document's final path component before staging or locking it.
pub fn document_name(path: &Path) -> io::Result<&std::ffi::OsStr> {
    let spelling = path.as_os_str().as_encoded_bytes();
    let name = path
        .file_name()
        .filter(|name| !spelling.contains(&0) && spelling.ends_with(name.as_encoded_bytes()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a file path"))?;
    #[cfg(windows)]
    if !name
        .to_str()
        .is_some_and(|name| nara_core::vfs::VfsPath::new(name).is_ok())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a portable filename",
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::fs::FileIdentity;

    #[test]
    fn case_aliases_use_platform_lock_policy() {
        let dir = tempfile::tempdir().unwrap();
        let lower = dir.path().join("walk.anim.ron");
        let upper = dir.path().join("Walk.anim.ron");
        for exists in [false, true] {
            if exists {
                std::fs::write(&lower, b"clip").unwrap();
            }
            assert_eq!(
                lock_identity(&lower).unwrap().0 == lock_identity(&upper).unwrap().0,
                cfg!(any(windows, target_os = "macos"))
            );
        }
    }

    #[test]
    fn first_save_and_reopen_share_the_same_advisory_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walk.anim.ron");
        let first = DocumentLock::lock_exclusive(&path).unwrap();
        let identity = FileIdentity::of(&first._lock).unwrap();
        std::fs::write(first.target(), b"clip").unwrap();
        drop(first);

        let reopened = DocumentLock::lock_exclusive(&path).unwrap();
        assert_eq!(FileIdentity::of(&reopened._lock).unwrap(), identity);
        assert_eq!(std::fs::read(reopened.target()).unwrap(), b"clip");
    }
}

#[cfg(test)]
#[test]
fn reversed_sets_share_order_aliases_and_one_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.ron");
    let b = dir.path().join("b.ron");
    let alias = dir.path().join(".").join("a.ron");
    let forward = lock_plan([a.as_path(), b.as_path(), &alias]).unwrap();
    let reverse = lock_plan([b.as_path(), a.as_path()]).unwrap();
    assert_eq!(forward.len(), 2);
    assert!(forward.keys().eq(reverse.keys()));
    let paths = [a.as_path(), b.as_path(), &alias];
    drop(DocumentLockSet::acquire_until(paths, DocumentLock::deadline()).unwrap());
    let last = reverse.last_key_value().unwrap().1[0].0;
    let _held = DocumentLock::lock_exclusive(last).unwrap();
    let deadline = Instant::now() + Duration::from_millis(100);
    assert!(
        matches!(DocumentLockSet::acquire_until(paths, deadline), Err((path, DocumentLockError::Io(e))) if path == last && e.kind() == io::ErrorKind::TimedOut)
    );
    assert!(Instant::now() >= deadline);
    assert!(
        matches!(DocumentLockSet::acquire_until([reverse.first_key_value().unwrap().1[0].0], deadline), Err((_, DocumentLockError::Io(e))) if e.kind() == io::ErrorKind::TimedOut)
    );
}
