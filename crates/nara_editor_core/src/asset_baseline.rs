use std::{
    io::{self, Write},
    path::Path,
};

use nara_asset::source::content_digest;
use nara_core::{
    fs::{FileIdentity, SafeDir},
    vfs,
};

use crate::document::lock::{DocumentLock, document_parent};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct AssetBaseline {
    identity: FileIdentity,
    digest: [u8; 32],
    size: usize,
}

impl AssetBaseline {
    pub(crate) fn publish_edit<E: From<io::Error>>(
        baseline: &mut Option<Self>,
        path: &Path,
        bytes: &[u8],
        missing_filename: E,
        external_modification: impl FnOnce(std::path::PathBuf) -> E,
    ) -> Result<(), E> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(missing_filename)?;
        Self::publish(baseline, path, name, bytes).map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound => {
                external_modification(path.to_owned())
            }
            _ => error.into(),
        })
    }

    pub(crate) fn read(path: &Path, limit: usize) -> io::Result<(Self, Vec<u8>)> {
        let mut file = vfs::open_regular(path)?;
        let identity = FileIdentity::of(&file)?;
        let bytes = vfs::read_bounded(&mut file, limit)?;
        Ok((
            Self {
                identity,
                size: bytes.len(),
                digest: content_digest(&bytes),
            },
            bytes,
        ))
    }

    // Serialize cooperating writers across the rename. Recheck the pinned directory
    // after staging as other authoring tools may ignore the advisory lock.
    pub(crate) fn publish(
        baseline: &mut Option<Self>,
        path: &Path,
        name: &str,
        bytes: &[u8],
    ) -> io::Result<()> {
        let _lock = DocumentLock::lock_exclusive(path).map_err(io::Error::other)?;
        let dir = SafeDir::open_root(document_parent(path))?;
        let check = || {
            let Some(expected) = *baseline else {
                return Ok(());
            };
            let mut file = dir.open_file(name)?;
            if FileIdentity::of(&file)? != expected.identity
                || file.metadata()?.len() != expected.size as u64
                || content_digest(&vfs::read_bounded(&mut file, expected.size)?) != expected.digest
            {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok::<_, io::Error>(())
        };
        check()?;
        let mut staged = dir.stage_file(true)?;
        staged.file().write_all(bytes)?;
        staged.file().sync_all()?;
        let identity = FileIdentity::of(staged.file())?;
        check()?;
        staged.publish(name, baseline.is_some())?;
        *baseline = Some(Self {
            identity,
            size: bytes.len(),
            digest: content_digest(bytes),
        });
        dir.sync_entries()
    }
}
