use super::DevSessionError;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::{
        CanonicalPath, FileAccess, SafeDir, is_link_at,
        journal::{create_authored_directory, optional_not_found, remove_empty_directory},
    },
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

fn plain_dir(path: &Path) -> io::Result<SafeDir> {
    if is_link_at(path)? || CanonicalPath::resolve_existing(path)?.as_path() != path {
        return Err(io::Error::other("unsafe rebuild directory"));
    }
    SafeDir::open_root(path)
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

pub(in crate::dev_session) struct Generation {
    pub path: PathBuf,
    pub digest: String,
    _lease: fs::File,
}
fn file_name(path: &Path) -> io::Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("invalid build artifact name"))
}

fn changed() -> io::Error {
    io::Error::other("build artifact changed during staging")
}

// Keep the original handle alive through symbol staging so its identity cannot be recycled.
struct Artifact {
    file: fs::File,
    before: fs::Metadata,
}

impl Artifact {
    fn open(dir: &SafeDir, name: &str) -> io::Result<Self> {
        let file = dir.open_file(name)?;
        let before = file.metadata()?;
        Ok(Self { file, before })
    }

    fn verify(&self, source: &Path) -> io::Result<()> {
        let after = self.file.metadata()?;
        if after.len() != self.before.len() || after.modified()? != self.before.modified()? {
            return Err(changed());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let named = fs::symlink_metadata(source)?;
            if (named.dev(), named.ino()) != (after.dev(), after.ino())
                || (after.ctime(), after.ctime_nsec())
                    != (self.before.ctime(), self.before.ctime_nsec())
            {
                return Err(changed());
            }
        }
        #[cfg(windows)]
        {
            // Windows file IDs require a handle. Recheck the name without reading any bytes.
            let named = nara_core::vfs::open_regular(source)?;
            if !nara_core::fs::same_file(&self.file, &named)? {
                return Err(changed());
            }
        }
        Ok(())
    }

    fn verified_copy(
        &mut self,
        source: &Path,
        output: &mut fs::File,
        cancel: &dyn Fn() -> bool,
    ) -> Result<String, DevSessionError> {
        let mut digest = blake3::Hasher::new();
        let mut buffer = vec![0; 256 * 1024];
        let expected = self.before.len();
        let mut copied = 0u64;
        loop {
            check_cancel(cancel)?;
            let len = match self.file.read(&mut buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if len == 0 {
                break;
            }
            copied = copied.checked_add(len as u64).ok_or_else(changed)?;
            if copied > expected {
                return Err(changed().into());
            }
            output.write_all(&buffer[..len])?;
            digest.update(&buffer[..len]);
        }
        if copied != expected || output.metadata()?.len() != expected {
            return Err(changed().into());
        }
        #[cfg(unix)]
        output.set_permissions(self.before.permissions())?;
        check_cancel(cancel)?;
        output.sync_all()?;
        self.verify(source)?;
        Ok(digest.finalize().to_hex().to_string())
    }
}
// The generation is exclusively reserved. Publish the executable last, and never
// overwrite an existing generation even on filesystems where rename replaces files.
pub(super) fn stage(
    project: &Path,
    minimum: u64,
    source: &Path,
    cancel: &dyn Fn() -> bool,
) -> Result<(PathBuf, u64, Generation), DevSessionError> {
    let name = file_name(source)?;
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
    let parent = plain_dir(&dir)?;
    let slot_name = format!("gen-{n}");
    let slot_path = dir.join(&slot_name);
    let slot = create_authored_directory(&parent, &slot_name)?;
    let lease = (|| -> io::Result<_> {
        let lease = slot.open_file_with(".active", FileAccess::Stage)?;
        lease.try_lock()?;
        Ok(lease)
    })();
    let lease = match lease {
        Ok(lease) => lease,
        Err(error) => {
            let _ = clear_generation(slot);
            let _ = remove_empty_directory(&parent, &slot_name, &slot_path);
            return Err(error.into());
        }
    };
    drop(guard);
    let result = (|| -> Result<_, DevSessionError> {
        check_cancel(cancel)?;
        let path = slot_path.join(name);
        let source_dir = source
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let source_dir = nara_core::fs::CanonicalPath::resolve_existing(source_dir)?;
        let inputs = SafeDir::open_for_lookup(source_dir.as_path())?;
        let mut binary = Artifact::open(&inputs, name)?;
        let mut temp = slot.open_file_with(".binary.partial", FileAccess::Stage)?;
        let digest = binary.verified_copy(source, &mut temp, cancel)?;
        check_cancel(cancel)?;
        let pdb = source.with_extension("pdb");
        if pdb != source
            && let Some(mut symbols) =
                optional_not_found(Artifact::open(&inputs, file_name(&pdb)?))?
        {
            let mut output = slot.open_file_with(".symbols.partial", FileAccess::Stage)?;
            symbols.verified_copy(&pdb, &mut output, cancel)?;
            slot.publish_staging(&output, ".symbols.partial", file_name(&pdb)?, false)?;
        }
        check_cancel(cancel)?;
        binary.verify(source)?;
        slot.publish_staging(&temp, ".binary.partial", name, false)?;
        Ok(Generation {
            path,
            digest,
            _lease: lease,
        })
    })();
    drop(slot);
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
    let name = format!("gen-{n}");
    let Ok(parent) = plain_dir(dir) else { return };
    if parent.open_dir(&name).and_then(clear_generation).is_ok() {
        let _ = remove_empty_directory(&parent, &name, &dir.join(&name));
    }
}

fn clear_generation(mut slot: SafeDir) -> io::Result<()> {
    let entries = slot.read_dir()?;
    let lease = optional_not_found(slot.open_publish_file(".active"))?;
    if let Some(lease) = &lease {
        lease.try_lock()?;
    }
    // Generations are flat. Refuse unexpected directories and links, and retire the lease last.
    for entry in entries {
        let child = entry.name.to_str().ok_or(io::ErrorKind::InvalidData)?;
        if child != ".active" {
            slot.open_publish_file(child)?.remove()?;
        }
    }
    if let Some(lease) = lease {
        lease.remove()?;
    }
    Ok(())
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
    fn one_pass_staging_hashes_the_published_bytes_and_keeps_symbols() {
        let project = tempfile::tempdir().unwrap();
        let source = project.path().join("game.bin");
        let bytes = vec![17; 513 * 1024];
        fs::write(&source, &bytes).unwrap();
        fs::write(source.with_extension("pdb"), b"symbols").unwrap();
        let (_, _, generation) = stage(project.path(), 1, &source, &|| false).unwrap();
        assert_eq!(generation.digest, blake3::hash(&bytes).to_hex().as_str());
        assert_eq!(fs::read(&generation.path).unwrap(), bytes);
        assert_eq!(
            fs::read(generation.path.with_extension("pdb")).unwrap(),
            b"symbols"
        );
    }

    #[cfg(unix)]
    #[test]
    fn staging_refuses_linked_and_replaced_sources_and_linked_generations() {
        use std::os::unix::fs::symlink;
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let source = project.path().join("game.bin");
        let target = other.path().join("keep.bin");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, &source).unwrap();
        assert!(stage(project.path(), 1, &source, &|| false).is_err());
        fs::remove_file(&source).unwrap();
        fs::write(&source, vec![17; 512 * 1024]).unwrap();
        let dir = project.path().join(ProjectWorkspaceLayout::REBUILD_DIR_REL);
        let slot = dir.join("gen-1");
        let swapped = std::cell::Cell::new(false);
        let result = stage(project.path(), 1, &source, &|| {
            if !swapped.get()
                && slot
                    .join(".binary.partial")
                    .metadata()
                    .is_ok_and(|m| m.len() > 0)
            {
                fs::rename(&source, source.with_extension("old")).unwrap();
                symlink(&target, &source).unwrap();
                swapped.set(true);
            }
            false
        });
        assert!(swapped.get() && result.is_err());
        assert!(!slot.exists());
        symlink(other.path(), &slot).unwrap();
        let canonical = CanonicalPath::resolve_existing(&dir).unwrap();
        remove(canonical.as_path(), 1, &|| false);
        assert!(slot.is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }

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
