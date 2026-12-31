//! Confined native directory handles, atomic staged publication, and journaled commits.

use crate::vfs::{self, VfsPath};
use std::{
    borrow::Cow,
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// A generation's last publication boundary. Staging, scans and fsync run outside it.
#[derive(Clone, Default)]
pub struct PublishGate(Arc<Publication>);

#[derive(Default)]
struct Publication {
    revoked: AtomicBool,
    publishing: Mutex<()>,
}

impl PublishGate {
    /// Prevent later publications without waiting for an ongoing rename.
    pub fn revoke(&self) {
        self.0.revoked.store(true, Ordering::Release)
    }

    /// Wait for a rename admitted before revocation to finish.
    pub fn synchronize(&self) {
        drop(
            self.0
                .publishing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    pub fn publish<T>(&self, rename: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _guard = self
            .0
            .publishing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.0.revoked.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "publication revoked",
            ));
        }
        rename()
    }
}

/// A native absolute path with existing ancestors resolved. Keep this spelling for I/O.
#[derive(Clone, Debug)]
pub struct CanonicalPath(PathBuf);

impl CanonicalPath {
    pub fn resolve(path: &Path) -> io::Result<Self> {
        vfs::canonical_path(path).map(Self)
    }
    pub fn resolve_existing(path: &Path) -> io::Result<Self> {
        fs::canonicalize(path).map(Self)
    }
    pub fn as_path(&self) -> &Path {
        &self.0
    }
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
    pub fn join_portable(&self, rel: impl AsRef<Path>) -> PathBuf {
        vfs::join_native_path(&self.0, rel)
    }
    pub fn same_as(&self, other: &Self) -> bool {
        vfs::same_path(&self.0, &other.0)
    }
    pub fn contains(&self, candidate: &Self) -> bool {
        vfs::contains_path(&self.0, &candidate.0)
    }
    /// Returns the suffix below this root, or an empty path for the root itself.
    pub fn relative_path(&self, candidate: &Self) -> Option<PathBuf> {
        vfs::strip_prefix_under(&self.0, &candidate.0)
    }
    pub fn for_external_tool(&self) -> Cow<'_, Path> {
        vfs::strip_verbatim_prefix(&self.0)
    }
}
impl AsRef<Path> for CanonicalPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}
impl std::ops::Deref for CanonicalPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.as_path()
    }
}

/// Includes dangling symlinks and Windows junctions. Missing entries return NotFound.
pub fn is_link_at(path: &Path) -> io::Result<bool> {
    fs::symlink_metadata(path).map(|metadata| is_link(&metadata))
}

#[cfg(feature = "journal-fs")]
pub mod journal;

#[cfg_attr(unix, path = "fs/unix.rs")]
#[cfg_attr(windows, path = "fs/windows.rs")]
mod native;

mod writable;
pub use writable::{FileAccess, FileEntry, StagedFile, single_link};

/// A native directory held open for confined, symlink-rejecting file operations.
#[derive(Debug)]
pub struct SafeDir {
    #[cfg(feature = "journal-fs")]
    publication: std::sync::Mutex<std::sync::Weak<std::sync::Mutex<journal::Publication>>>,
    handle: fs::File,
    list: bool,
}

/// A named child observed during enumeration. Opening it verifies the current file type.
#[derive(Debug)]
pub struct SafeDirEntry {
    pub name: OsString,
    pub is_dir: bool,
}

impl SafeDir {
    /// Opens a trusted root path whose ancestors are controlled by the caller.
    /// The path's final component must be a real directory.
    pub fn open_root(path: &Path) -> io::Result<Self> {
        Self::open(path, true)
    }

    /// Canonicalizes an existing root directory (for example under macOS `/var/folders` or `/tmp`)
    /// before opening it as a confined [`SafeDir`].
    pub fn open_canonical_root(path: &Path) -> io::Result<Self> {
        let canonical = CanonicalPath::resolve_existing(path)?;
        Self::open_root(canonical.as_path())
    }

    /// Opens a trusted root path for child lookups without directory listing rights.
    pub fn open_for_lookup(path: &Path) -> io::Result<Self> {
        Self::open(path, false)
    }

    fn open(path: &Path, list: bool) -> io::Result<Self> {
        let handle = native::open_root(path, list)?;
        Ok(Self {
            #[cfg(feature = "journal-fs")]
            publication: Default::default(),
            handle,
            list,
        })
    }

    /// Opens one portable directory name relative to this handle, rejecting links.
    pub fn open_dir(&self, name: &str) -> io::Result<Self> {
        check_name(name)?;
        let handle = native::open_dir(&self.handle, name, self.list)?;
        Ok(Self {
            #[cfg(feature = "journal-fs")]
            publication: Default::default(),
            handle,
            list: self.list,
        })
    }

    /// Opens one portable regular filename relative to this handle, rejecting links.
    pub fn open_file(&self, name: &str) -> io::Result<fs::File> {
        check_name(name)?;
        native::open_file(&self.handle, name)
    }

    /// Lists immediate children from the opened directory.
    pub fn read_dir(&mut self) -> io::Result<Vec<SafeDirEntry>> {
        let mut entries = Vec::new();
        self.visit_dir_entries(|_, entry| {
            entries.push(entry);
            Ok(())
        })?;
        Ok(entries)
    }

    /// Visits immediate children as they are enumerated. Returning an error stops
    /// enumeration immediately. Each call starts again at the first entry.
    pub fn visit_dir_entries(
        &mut self,
        mut visit: impl FnMut(&Self, SafeDirEntry) -> io::Result<()>,
    ) -> io::Result<()> {
        native::visit_dir_entries(&self.handle, |entry| visit(self, entry))
    }

    /// Checks whether both open handles refer to the same directory.
    pub fn is_same_directory(&self, other: &Self) -> io::Result<bool> {
        same_file(&self.handle, &other.handle)
    }

    /// Checks whether a directory or its nearest existing ancestor resolves through this directory.
    /// The caller must control the candidate path during the check.
    pub fn contains_directory(&self, candidate: &Path) -> io::Result<bool> {
        let identity = native::directory_id(&self.handle)?;
        for ancestor in CanonicalPath::resolve(candidate)?.ancestors() {
            match native::directory_id_at(ancestor) {
                Ok(id) if id == identity => return Ok(true),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }
}

/// Opaque filesystem identity of an open file or directory (`(dev, ino)` on Unix,
/// `(volume_serial, file_id)` via `FileIdInfo` on Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity(native::FileId);

impl FileIdentity {
    #[cfg(windows)]
    pub(crate) fn case_sensitive(path: &Path) -> io::Result<bool> {
        native::case_sensitive(path)
    }

    #[cfg(windows)]
    pub(crate) fn at(path: &Path) -> io::Result<Self> {
        native::directory_id_at(path).map(Self)
    }

    /// Reads the filesystem identity of an open file or directory handle.
    pub fn of(file: &fs::File) -> io::Result<Self> {
        Ok(Self(native::directory_id(file)?))
    }
}

/// Returns [`fs::OpenOptions`] configured not to follow final symlinks/reparse points and
/// (on Unix) not to block when opening a FIFO.
#[must_use]
pub fn open_nofollow_options() -> fs::OpenOptions {
    native::open_nofollow_options()
}

/// Compares the filesystem identities of two open files or directories.
pub fn same_file(left: &fs::File, right: &fs::File) -> io::Result<bool> {
    Ok(FileIdentity::of(left)? == FileIdentity::of(right)?)
}

pub use crate::vfs::is_link;

/// Publishes a staged directory to `destination` without replacing any existing path
/// (including an existing empty directory on Unix).
pub fn publish_dir_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    native::publish_dir_noreplace(source, destination)
}

fn check_name(name: &str) -> io::Result<()> {
    if name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a single filename",
        ));
    }
    VfsPath::new(name)?;
    Ok(())
}

/// A filesystem path violates the directory's policy on symbolic links or reparse points.
#[derive(Debug)]
pub struct LinkedEntry;

impl fmt::Display for LinkedEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("use a regular file or directory in place of the link")
    }
}

impl std::error::Error for LinkedEntry {}

fn link_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, LinkedEntry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{sync_directory_handle, sync_file_path};

    #[test]
    fn open_directory_contains_missing_descendants_only_under_its_real_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = SafeDir::open_root(tmp.path()).unwrap();
        let child = root.ensure_dir("child").unwrap();
        assert!(
            child
                .contains_directory(&tmp.path().join("child/missing/deep"))
                .unwrap()
        );
        assert!(
            !child
                .contains_directory(&tmp.path().join("other/missing"))
                .unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn existing_unicode_aliases_are_resolved_before_missing_suffixes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("École");
        let other = tmp.path().join("école");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(&other).unwrap();
        let same = SafeDir::open_root(&root)
            .unwrap()
            .is_same_directory(&SafeDir::open_root(&other).unwrap())
            .unwrap();
        assert_eq!(
            vfs::strip_prefix_under(&root.join("absent"), &other.join("absent/file")).is_some(),
            same
        );
    }

    #[test]
    fn canonical_paths_compare_components_and_missing_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let root = CanonicalPath::resolve_existing(tmp.path()).unwrap();
        let foo = CanonicalPath::resolve(&root.join("foo")).unwrap();
        assert!(root.same_as(&CanonicalPath::resolve(&root.join(".")).unwrap()));
        assert!(foo.contains(&CanonicalPath::resolve(&foo.join_portable("dir/test")).unwrap()));
        assert!(!foo.contains(&CanonicalPath::resolve(&root.join("foobar")).unwrap()));
        assert!(!is_link_at(tmp.path()).unwrap());
        assert_eq!(
            is_link_at(&foo).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(root.same_as(&CanonicalPath::resolve_existing(&root.for_external_tool()).unwrap()));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", foo.as_path()).unwrap();
            assert!(is_link_at(&foo).unwrap());
        }
    }

    #[cfg(windows)]
    #[test]
    fn relative_paths_match_drive_and_unc_prefixes_in_either_spelling() {
        for (ordinary, verbatim) in [
            (r"z:\Assets", r"\\?\Z:\ASSETS"),
            // No network lookup is required for this representation change.
            // An offline share cannot establish the case policy of its children.
            (r"\\server\Share\Assets", r"\\?\UNC\server\Share\Assets"),
        ] {
            for (root, target) in [(ordinary, verbatim), (verbatim, ordinary)] {
                let root = CanonicalPath(root.into());
                let target = CanonicalPath(target.into());
                assert_eq!(root.relative_path(&target), Some(PathBuf::new()));
                let file = CanonicalPath(target.join_portable("Scenes/New.ron"));
                assert!(root.contains(&file));
                assert_eq!(
                    root.relative_path(&file).as_deref(),
                    Some(Path::new("Scenes/New.ron"))
                );
                assert!(file.relative_path(&root).is_none());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_paths_preserve_case_sensitive_roots() {
        let root = CanonicalPath("/Assets".into());
        let file = CanonicalPath("/assets/scene.ron".into());
        assert!(!root.contains(&file));
        assert!(root.relative_path(&file).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn drive_prefix_and_case_do_not_change_containment() {
        let foo = CanonicalPath(PathBuf::from(r"\\?\Z:\Foo"));
        assert!(foo.same_as(&CanonicalPath(PathBuf::from(r"z:\foo"))));
        assert!(foo.contains(&CanonicalPath(PathBuf::from(r"Z:\FOO\bar"))));
        assert!(!foo.contains(&CanonicalPath(PathBuf::from(r"Z:\foobar"))));
        assert_eq!(foo.join_portable("a/b"), Path::new(r"\\?\Z:\Foo\a\b"));
        assert_eq!(foo.for_external_tool().as_ref(), Path::new(r"Z:\Foo"));
    }

    #[test]
    fn publish_dir_noreplace_rejects_existing_empty_directory_and_publishes_fresh() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join(".staging");
        let existing = root.path().join("existing");
        let target = root.path().join("published");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("file.txt"), b"ok").unwrap();
        fs::create_dir(&existing).unwrap();

        assert!(publish_dir_noreplace(&staging, &existing).is_err());
        assert!(staging.exists());

        publish_dir_noreplace(&staging, &target).unwrap();
        assert!(!staging.exists());
        assert_eq!(fs::read(target.join("file.txt")).unwrap(), b"ok");
    }

    #[test]
    fn file_identity_and_nofollow_open_distinguish_files() {
        let root = tempfile::tempdir().unwrap();
        let first_path = root.path().join("first.txt");
        let second_path = root.path().join("second.txt");
        fs::write(&first_path, b"first").unwrap();
        fs::write(&second_path, b"second").unwrap();

        let first = fs::File::open(&first_path).unwrap();
        let first_again = fs::File::open(&first_path).unwrap();
        let second = fs::File::open(&second_path).unwrap();
        assert_eq!(
            FileIdentity::of(&first).unwrap(),
            FileIdentity::of(&first_again).unwrap()
        );
        assert!(same_file(&first, &first_again).unwrap());
        assert_ne!(
            FileIdentity::of(&first).unwrap(),
            FileIdentity::of(&second).unwrap()
        );
        assert!(!same_file(&first, &second).unwrap());

        let opened = open_nofollow_options()
            .read(true)
            .open(&first_path)
            .unwrap();
        assert!(opened.metadata().unwrap().is_file());
    }

    #[test]
    fn sync_file_path_flushes_existing_file_and_reports_missing_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data.bin");
        fs::write(&path, b"data").unwrap();
        sync_file_path(&path).unwrap();
        assert_eq!(
            sync_file_path(&root.path().join("missing.bin"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn sync_directory_handle_accepts_real_directory_with_both_policies() {
        let root = tempfile::tempdir().unwrap();
        let directory = SafeDir::open_root(root.path()).unwrap();
        sync_directory_handle(&directory.handle, false).unwrap();
        sync_directory_handle(&directory.handle, true).unwrap();
    }
}

#[cfg(test)]
#[test]
fn directory_visitor_can_interrupt_and_restart_on_the_same_handle() {
    let root = tempfile::tempdir().unwrap();
    for i in 0..200 {
        fs::write(root.path().join(format!("entry-{i}")), []).unwrap();
    }
    let mut directory = SafeDir::open_root(root.path()).unwrap();
    let mut visited = 0;
    let result = directory.visit_dir_entries(|parent, entry| {
        parent.open_file(entry.name.to_str().unwrap())?;
        visited += 1;
        if visited == 3 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(visited, 3);
    assert_eq!(directory.read_dir().unwrap().len(), 200);
}
