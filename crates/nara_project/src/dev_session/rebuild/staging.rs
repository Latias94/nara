use super::DevSessionError;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::{CanonicalPath, SafeDir, is_link_at},
};

/// Cross-process exclusion for rebuild generations and MCP play directories.
/// Cleaners must hold this guard from before enumeration through deletion (including
/// closing Windows handles), and skip slots whose .active lease cannot be acquired.
/// The lock lives outside both disposable trees and must never be unlinked.
#[must_use]
pub struct CleanupGuard {
    _file: fs::File,
}

impl CleanupGuard {
    pub fn acquire(project: &Path) -> io::Result<Self> {
        Self::acquire_until_cancelled(project, &|| false)
    }

    fn acquire_until_cancelled(project: &Path, cancel: &dyn Fn() -> bool) -> io::Result<Self> {
        let state =
            SafeDir::open_canonical_root(project)?.ensure_dir(ProjectWorkspaceLayout::STATE_DIR)?;
        Self::in_state(&state, cancel)
    }

    /// A missing lock permits only a non-atomic, read-only estimate.
    pub fn try_acquire_existing(project: &Path) -> io::Result<Option<Self>> {
        let root = SafeDir::open_canonical_root(project)?;
        let file = match root
            .open_dir(ProjectWorkspaceLayout::STATE_DIR)
            .and_then(|state| state.open_file("session-cleanup.lock"))
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        file.try_lock()?;
        Ok(Some(Self { _file: file }))
    }

    #[cfg(feature = "replay")]
    pub(crate) fn for_state_child(child: &Path) -> io::Result<Self> {
        Self::lock_parent(child, &|| false)
    }

    fn lock_parent(child: &Path, cancel: &dyn Fn() -> bool) -> io::Result<Self> {
        Self::in_state(
            &SafeDir::open_canonical_root(
                child
                    .parent()
                    .ok_or_else(|| io::Error::other("missing state directory"))?,
            )?,
            cancel,
        )
    }

    fn in_state(state: &SafeDir, cancel: &dyn Fn() -> bool) -> io::Result<Self> {
        let file = state.lock_file("session-cleanup.lock")?;
        nara_core::vfs::lock_file_exclusive_with_timeout(
            &file,
            std::time::Duration::from_secs(2),
            cancel,
        )?;
        Ok(Self { _file: file })
    }

    fn for_rebuild(dir: &Path, cancel: &dyn Fn() -> bool) -> io::Result<Self> {
        Self::lock_parent(
            dir.parent()
                .ok_or_else(|| io::Error::other("missing derived directory"))?,
            cancel,
        )
    }
}

fn plain_dir(path: &Path) -> io::Result<()> {
    if is_link_at(path)? || CanonicalPath::resolve_existing(path)?.as_path() != path {
        return Err(io::Error::other("unsafe rebuild directory"));
    }
    SafeDir::open_root(path).map(drop)
}
fn root(project: &Path, _guard: &CleanupGuard) -> io::Result<PathBuf> {
    let mut path = CanonicalPath::resolve_existing(project)?.into_path_buf();
    for component in ProjectWorkspaceLayout::REBUILD_COMPONENTS {
        path.push(component);
        if let Err(e) = fs::create_dir(&path)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        plain_dir(&path)?;
    }
    Ok(path)
}
fn generations(dir: &Path) -> io::Result<impl Iterator<Item = (u64, PathBuf)>> {
    Ok(fs::read_dir(dir)?.filter_map(|entry| {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        let n = name.strip_prefix("gen-")?.parse::<u64>().ok()?;
        (name == format!("gen-{n}")).then(|| (n, entry.path()))
    }))
}
fn check_cancel(cancel: &dyn Fn() -> bool) -> Result<(), DevSessionError> {
    if cancel() {
        Err(DevSessionError::Cancelled)
    } else {
        Ok(())
    }
}

fn next(dir: &Path, cancel: &dyn Fn() -> bool) -> Result<u64, DevSessionError> {
    let mut latest = 0;
    for (n, _) in generations(dir)? {
        check_cancel(cancel)?;
        latest = latest.max(n);
    }
    Ok(latest
        .checked_add(1)
        .ok_or_else(|| io::Error::other("generation exhausted"))?)
}

// Bound cancellation latency even for large debug binaries and symbol files.
fn transfer(
    path: &Path,
    output: &mut impl Write,
    cancel: &dyn Fn() -> bool,
) -> Result<(), DevSessionError> {
    check_cancel(cancel)?;
    let mut input = fs::File::open(path)?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        check_cancel(cancel)?;
        let len = input.read(&mut buffer)?;
        if len == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..len])?;
    }
}

fn hash(path: &Path, cancel: &dyn Fn() -> bool) -> Result<String, DevSessionError> {
    let mut digest = blake3::Hasher::new();
    transfer(path, &mut digest, cancel)?;
    Ok(digest.finalize().to_hex().to_string())
}
pub(in crate::dev_session) struct Generation {
    pub path: PathBuf,
    pub digest: String,
    _lease: fs::File,
}
fn verified_copy(
    source: &Path,
    temp: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<String, DevSessionError> {
    check_cancel(cancel)?;
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || is_link_at(source)? {
        return Err(io::Error::other("expected regular build artifact").into());
    }
    let mut output = fs::File::create_new(temp)?;
    transfer(source, &mut output, cancel)?;
    #[cfg(unix)]
    output.set_permissions(metadata.permissions())?;
    check_cancel(cancel)?;
    output.sync_all()?;
    drop(output);
    let digest = hash(temp, cancel)?;
    if digest != hash(source, cancel)? {
        return Err(io::Error::other("build artifact changed during staging").into());
    }
    Ok(digest)
}
// The generation is exclusively reserved. Publish the executable last, and never
// overwrite an existing generation even on filesystems where rename replaces files.
pub(super) fn stage(
    project: &Path,
    minimum: u64,
    source: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<(PathBuf, u64, Generation), DevSessionError> {
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("missing executable name"))?;
    let guard = CleanupGuard::acquire_until_cancelled(project, cancel).map_err(|error| {
        if error.kind() == io::ErrorKind::Interrupted {
            DevSessionError::Cancelled
        } else {
            error.into()
        }
    })?;
    check_cancel(cancel)?;
    let dir = root(project, &guard)?;
    let n = next(&dir, cancel)?.max(minimum);
    check_cancel(cancel)?;
    let slot = dir.join(format!("gen-{n}"));
    fs::create_dir(&slot)?;
    let lease = (|| -> io::Result<_> {
        plain_dir(&slot)?;
        let lease = fs::File::create_new(slot.join(".active"))?;
        lease.try_lock()?;
        Ok(lease)
    })();
    if lease.is_err() {
        let _ = fs::remove_dir_all(&slot);
    }
    let lease = lease?;
    drop(guard);
    let result = (|| -> Result<_, DevSessionError> {
        let path = slot.join(name);
        let temp = slot.join(".binary.partial");
        let digest = verified_copy(source, &temp, cancel)?;
        check_cancel(cancel)?;
        let pdb = source.with_extension("pdb");
        if pdb != source && pdb.try_exists()? {
            let symbols = slot.join(".symbols.partial");
            verified_copy(&pdb, &symbols, cancel)?;
            if digest != hash(source, cancel)? {
                return Err(io::Error::other("executable changed during symbol staging").into());
            }
            fs::rename(symbols, path.with_extension("pdb"))?;
        }
        check_cancel(cancel)?;
        fs::rename(temp, &path)?;
        Ok(Generation {
            path,
            digest,
            _lease: lease,
        })
    })();
    if result.is_err() {
        remove(&dir, n, cancel)
    }
    result.map(|slot| (dir, n, slot))
}
pub(super) fn remove(dir: &Path, n: u64, cancel: &dyn Fn() -> bool) {
    // Always try immediate cleanup. On cancellation, leave a busy slot for pruning.
    let first = std::cell::Cell::new(true);
    let Ok(guard) = CleanupGuard::for_rebuild(dir, &|| !first.replace(false) && cancel()) else {
        return;
    };
    remove_locked(dir, n, &guard);
}

fn remove_locked(dir: &Path, n: u64, _guard: &CleanupGuard) {
    let path = dir.join(format!("gen-{n}"));
    if plain_dir(dir).is_err() || plain_dir(&path).is_err() {
        return;
    }
    let Ok(slot) = SafeDir::open_root(&path) else {
        return;
    };
    let lease = match slot.open_file(".active") {
        Ok(file) if file.try_lock().is_ok() => Some(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        _ => return,
    };
    // Drop both the `.active` lock handle and directory handle before removing `gen-{n}` so
    // Windows does not leave the directory delete-pending/non-empty due to open handles.
    drop(lease);
    drop(slot);
    let _ = fs::remove_dir_all(path);
}
pub(super) fn prune(dir: &Path, previous: u64, cancel: &dyn Fn() -> bool) {
    let Ok(guard) = CleanupGuard::for_rebuild(dir, cancel) else {
        return;
    };
    if let Ok(entries) = generations(dir) {
        for (n, _) in entries
            .take_while(|_| !cancel())
            .filter(|(n, _)| *n < previous)
            .take(32)
        {
            remove_locked(dir, n, &guard);
        }
    }
}

// Windows can display a blocking bad-image dialog even for a hidden process.
#[cfg(windows)]
pub(super) fn check_image(path: &Path) -> io::Result<()> {
    use io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    let offset = u32::from_le_bytes([header[60], header[61], header[62], header[63]]);
    file.seek(SeekFrom::Start(offset.into()))?;
    let mut signature = [0; 4];
    file.read_exact(&mut signature)?;
    if &header[..2] != b"MZ" || signature != [b'P', b'E', 0, 0] {
        return Err(io::Error::other("not a Windows executable"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_interrupts_lock_wait_and_partial_copy() {
        let project = tempfile::tempdir().unwrap();
        let source = project.path().join("game.bin");
        fs::write(&source, vec![1; 512 * 1024]).unwrap();
        let guard = CleanupGuard::acquire(project.path()).unwrap();
        let polled = std::cell::Cell::new(false);
        assert!(matches!(
            stage(project.path(), 1, &source, &|| polled.replace(true)),
            Err(DevSessionError::Cancelled)
        ));
        drop(guard);
        let slot = project
            .path()
            .join(ProjectWorkspaceLayout::REBUILD_DIR_REL)
            .join("gen-1");
        let partial = slot.join(".binary.partial");
        assert!(matches!(
            stage(project.path(), 1, &source, &|| partial
                .metadata()
                .is_ok_and(|m| m.len() > 0)),
            Err(DevSessionError::Cancelled)
        ));
        assert!(!slot.exists());
    }

    #[test]
    fn concurrent_reservations_choose_distinct_leased_generations() {
        let project = tempfile::tempdir().unwrap();
        let source = project.path().join("game.bin");
        fs::write(&source, b"game").unwrap();
        let gate = std::sync::Barrier::new(2);
        let reserve = || {
            gate.wait();
            stage(project.path(), 7, &source, &|| false).unwrap()
        };
        let mut slots = std::thread::scope(|scope| {
            let other = scope.spawn(reserve);
            [reserve(), other.join().unwrap()]
        });
        slots.sort_by_key(|(_, n, _)| *n);
        let _cleaner = CleanupGuard::acquire(project.path()).unwrap();
        for ((root, n, slot), expected) in slots.iter().zip([7, 8]) {
            assert_eq!(*n, expected);
            assert_eq!(slot.path, root.join(format!("gen-{n}/game.bin")));
            let probe = fs::File::open(slot.path.with_file_name(".active")).unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
        }
    }

    #[test]
    fn remove_and_prune_delete_entire_generation_directory_after_lease_drop() {
        let project = tempfile::tempdir().unwrap();
        let source = project.path().join("dummy-game.bin");
        fs::write(&source, b"fake binary payload").unwrap();

        let (rebuild_root, first, gen1) = stage(project.path(), 1, &source, &|| false).unwrap();
        let (_, second, gen2) = stage(project.path(), 1, &source, &|| false).unwrap();
        assert_eq!((first, second), (1, 2));
        let gen1_dir = rebuild_root.join("gen-1");
        let gen2_dir = rebuild_root.join("gen-2");
        assert!(gen1_dir.is_dir());
        assert!(gen2_dir.is_dir());

        // Active lease protects `gen-1` from removal.
        remove(&rebuild_root, 1, &|| false);
        assert!(gen1_dir.is_dir());
        assert!(gen1.path.is_file());

        // Dropping the lease allows `prune(&rebuild_root, 2)` to delete the entire `gen-1`
        // directory (including `.active`), while leaving active `gen-2` intact.
        drop(gen1);
        prune(&rebuild_root, 2, &|| false);
        assert!(
            !gen1_dir.exists(),
            "gen-1 directory leaked after prune: {}",
            gen1_dir.display()
        );
        assert!(gen2_dir.is_dir());
        assert!(gen2.path.is_file());

        // Dropping `gen-2` lease allows direct `remove` to delete the entire `gen-2` directory.
        drop(gen2);
        remove(&rebuild_root, 2, &|| false);
        assert!(
            !gen2_dir.exists(),
            "gen-2 directory leaked after remove: {}",
            gen2_dir.display()
        );
    }
}
