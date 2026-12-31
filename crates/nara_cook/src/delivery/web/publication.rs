//! Finalize the staged tree bottom-up, keeping the staging root private until last.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use nara_core::fs::{SafeDir, SafeDirEntry, open_nofollow_options, single_link};

struct Directory {
    path: PathBuf,
    directory: SafeDir,
    entries: std::vec::IntoIter<SafeDirEntry>,
}

impl Directory {
    fn new(path: PathBuf, mut directory: SafeDir) -> io::Result<Self> {
        let mut entries = directory.read_dir()?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            path,
            directory,
            entries: entries.into_iter(),
        })
    }

    fn finish(self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let handle = open_nofollow_options().read(true).open(&self.path)?;
            if !handle.metadata()?.is_dir()
                || nara_core::fs::FileIdentity::of(&handle)?
                    != nara_core::fs::journal::directory_identity(&self.directory)?
            {
                return Err(unexpected(&self.path));
            }
            handle.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        self.directory.sync_entries()
    }
}

pub(in crate::delivery) fn prepare_publication(staging: &Path) -> io::Result<()> {
    let mut stack = vec![Directory::new(
        staging.to_owned(),
        SafeDir::open_root(staging)?,
    )?];
    while let Some(parent) = stack.last_mut() {
        let Some(entry) = parent.entries.next() else {
            stack.pop().expect("active directory").finish()?;
            continue;
        };
        let path = parent.path.join(&entry.name);
        let name = entry.name.to_str().ok_or_else(|| unexpected(&path))?;
        let metadata = fs::symlink_metadata(&path)?;
        if nara_core::fs::is_link(&metadata) || !(metadata.is_dir() || metadata.is_file()) {
            return Err(unexpected(&path));
        }
        if entry.is_dir {
            let child = parent.directory.open_dir(name)?;
            stack.push(Directory::new(path, child)?);
        } else {
            let file = parent.directory.open_file(name)?;
            if !single_link(&file)? {
                return Err(unexpected(&path));
            }
            #[cfg(unix)]
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
            // Windows FlushFileBuffers needs write access. Check the reopened
            // handle against the confined read handle before flushing it.
            #[cfg(windows)]
            let file = {
                let writable = open_nofollow_options().write(true).open(&path)?;
                if !nara_core::fs::same_file(&writable, &file)? {
                    return Err(unexpected(&path));
                }
                writable
            };
            file.sync_all()?;
        }
    }
    Ok(())
}

fn unexpected(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected web bundle entry at {}", path.display()),
    )
}

#[cfg(unix)]
#[test]
fn publication_does_not_chmod_an_external_hard_link() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir_in(root.path()).unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, b"private").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&outside, stage.path().join("linked")).unwrap();
    assert_eq!(
        prepare_publication(stage.path()).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        fs::metadata(outside).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(unix)]
#[test]
fn directory_finish_refuses_to_chmod_a_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("staged");
    fs::create_dir(&path).unwrap();
    let original = Directory::new(path.clone(), SafeDir::open_root(&path).unwrap()).unwrap();
    fs::rename(&path, root.path().join("old")).unwrap();
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(original.finish().is_err());
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o700
    );
}
