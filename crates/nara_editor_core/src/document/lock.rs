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
    ProjectWorkspaceLayout,
    fs::{CanonicalPath, LinkedEntry, SafeDir, is_link},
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LockKey {
    lock_root: PathBuf,
    file_name: String,
}

fn lock_identity(path: &Path) -> Result<(LockKey, PathBuf), DocumentLockError> {
    let name = document_name(path)?;
    let parent = CanonicalPath::resolve_existing(document_parent(path))?;
    let target = parent.join_portable(name);
    let exists = regular_file_exists(&target)?;
    #[cfg(any(windows, target_os = "macos"))]
    let hash = {
        // Normalize existing 8.3 spellings and path case for the lock key only. Keep I/O on the
        // original final component under the canonical parent.
        let canonical;
        let canonical_target: &Path = if exists {
            canonical = CanonicalPath::resolve_existing(&target)?;
            canonical.as_path()
        } else {
            &target
        };
        content_digest(canonical_target.to_string_lossy().to_uppercase().as_bytes())
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let hash = {
        let _ = exists;
        content_digest(target.as_os_str().as_encoded_bytes())
    };
    let key = u128::from_le_bytes(*hash.first_chunk().expect("document digest is 32 bytes"));
    let lock_root = resolve_lock_root(&parent)?.to_path_buf();
    let lock_key = LockKey {
        lock_root,
        file_name: ProjectWorkspaceLayout::document_lock_file(key),
    };
    Ok((lock_key, target))
}

fn resolve_lock_root(parent: &CanonicalPath) -> io::Result<&Path> {
    for ancestor in parent.as_path().ancestors() {
        match std::fs::symlink_metadata(ancestor.join("nara.toml")) {
            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => return Ok(ancestor),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(parent.as_path())
}

fn map_safe_dir_error(error: io::Error) -> DocumentLockError {
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<LinkedEntry>())
    {
        DocumentLockError::Link
    } else {
        DocumentLockError::Io(error)
    }
}

fn acquire(key: &LockKey, deadline: Instant) -> Result<File, DocumentLockError> {
    let locks_dir = SafeDir::open_root(&key.lock_root)
        .and_then(|root| root.ensure_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS))
        .map_err(map_safe_dir_error)?;
    let lock = locks_dir
        .lock_file(&key.file_name)
        .map_err(map_safe_dir_error)?;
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

type LockPlan<'a> = BTreeMap<LockKey, Vec<(&'a Path, PathBuf)>>;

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

    fn create_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&status.stdout),
                String::from_utf8_lossy(&status.stderr)
            );
        }
    }

    #[test]
    fn project_scene_lock_keeps_assets_clean_and_uses_run_locks_tier() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Locks'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let assets = root.join("assets");
        std::fs::create_dir(&assets).unwrap();
        let scene = assets.join("main.scene.ron");
        std::fs::write(&scene, b"scene").unwrap();

        let _guard = DocumentLock::lock_exclusive(&scene).unwrap();
        let asset_entries: Vec<_> = std::fs::read_dir(&assets)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(asset_entries, vec!["main.scene.ron"]);

        let locks_dir = ProjectWorkspaceLayout::new(root).locks_dir();
        let lock_entries: Vec<_> = std::fs::read_dir(&locks_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(lock_entries.len(), 1);
        assert!(
            lock_entries[0].starts_with("doc-") && lock_entries[0].ends_with(".lock"),
            "unexpected lock filename: {}",
            lock_entries[0]
        );
    }

    #[test]
    fn identical_filenames_in_distinct_subdirs_do_not_collide() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Locks'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let a_dir = root.join("assets/a");
        let b_dir = root.join("assets/b");
        std::fs::create_dir_all(&a_dir).unwrap();
        std::fs::create_dir_all(&b_dir).unwrap();
        let a_scene = a_dir.join("main.scene.ron");
        let b_scene = b_dir.join("main.scene.ron");
        std::fs::write(&a_scene, b"scene-a").unwrap();
        std::fs::write(&b_scene, b"scene-b").unwrap();

        let (key_a, _) = lock_identity(&a_scene).unwrap();
        let (key_b, _) = lock_identity(&b_scene).unwrap();
        assert_eq!(key_a.lock_root, key_b.lock_root);
        assert_ne!(key_a.file_name, key_b.file_name);

        let guard_a = DocumentLock::lock_exclusive(&a_scene).unwrap();
        let guard_b = DocumentLock::lock_exclusive(&b_scene).unwrap();
        assert_ne!(
            FileIdentity::of(&guard_a._lock).unwrap(),
            FileIdentity::of(&guard_b._lock).unwrap()
        );

        let locks_dir = ProjectWorkspaceLayout::new(root).locks_dir();
        let mut lock_entries: Vec<_> = std::fs::read_dir(&locks_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        lock_entries.sort();
        let mut expected = vec![key_a.file_name, key_b.file_name];
        expected.sort();
        assert_eq!(lock_entries, expected);

        for dir in [&a_dir, &b_dir] {
            let names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, vec!["main.scene.ron"]);
        }
    }

    #[test]
    fn symlink_or_junction_locks_dir_and_target_are_rejected() {
        let sandbox = tempfile::tempdir().unwrap();
        let outside = sandbox.path().join("outside");
        std::fs::create_dir(&outside).unwrap();

        // Case 1: `.nara/run/locks` is a symlink/junction pointing outside the project.
        let project = sandbox.path().join("project");
        let assets = project.join("assets");
        let run_dir = ProjectWorkspaceLayout::new(&project).run_dir();
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            project.join("nara.toml"),
            "[project]\nname = 'Links'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let scene = assets.join("main.scene.ron");
        std::fs::write(&scene, b"scene").unwrap();
        create_dir_link(&outside, &ProjectWorkspaceLayout::new(&project).locks_dir());

        assert!(matches!(
            DocumentLock::lock_exclusive(&scene),
            Err(DocumentLockError::Link)
        ));

        // Case 2: target document file itself is a symlink (when privileges allow creating one).
        let target = assets.join("real.scene.ron");
        std::fs::write(&target, b"real").unwrap();
        let linked_scene = assets.join("linked.scene.ron");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &linked_scene);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &linked_scene);
        match linked {
            Ok(()) => {
                assert!(matches!(
                    DocumentLock::lock_exclusive(&linked_scene),
                    Err(DocumentLockError::Link)
                ));
            }
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(1314) => {}
            Err(error) => panic!("failed to create file symlink: {error}"),
        }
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
