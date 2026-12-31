//! Private per-run storage for frozen executables and tool inputs.

use super::{ExternalImporterBridge, NpakEntryKind, SafeDir, VfsPath};
use crate::process::private_tempdir_in;
use nara_core::{fs::FileAccess, vfs::reject_link_components};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub(super) fn private_workspace(
    scratch: Option<&Path>,
    prefix: &str,
) -> io::Result<(tempfile::TempDir, SafeDir)> {
    let parent = scratch
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("NARA_COOK_SCRATCH_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(std::env::temp_dir);
    // The child changes its working directory. Keep absolute paths in the request.
    let parent = std::path::absolute(parent)?;
    reject_link_components(&parent)?;
    fs::create_dir_all(&parent)?;
    let root = SafeDir::open_for_lookup(&parent)?;
    let temp = private_tempdir_in(&parent, prefix)?;
    let name = temp
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let directory = root.open_dir(name)?;
    if !directory.is_same_directory(&SafeDir::open_for_lookup(temp.path())?)? {
        return Err(io::Error::other(
            "tool scratch directory changed during staging",
        ));
    }
    Ok((temp, directory))
}

pub(super) fn source_basename(name: &str) -> String {
    // VfsPath checks portable components including Windows device stems, but also
    // accepts multiple components. The snapshot must be a direct child of `in`.
    if !name.contains('/') && !name.chars().any(char::is_control) && VfsPath::new(name).is_ok() {
        return name.to_owned();
    }
    if let Some((_, ext)) = name.rsplit_once('.')
        && ext.len() <= 128
        && NpakEntryKind::custom(ext).is_ok()
    {
        return format!("source.{}", ext.to_ascii_lowercase());
    }
    "source".into()
}

pub(super) struct StagedImport {
    // Release the output handle before TempDir removes the workspace on Windows.
    pub(super) output: SafeDir,
    pub(super) source: PathBuf,
    work: tempfile::TempDir,
}

impl StagedImport {
    pub(super) fn path(&self) -> &Path {
        self.work.path()
    }
}

impl ExternalImporterBridge {
    pub(super) fn stage(&self, name: &str, bytes: &[u8]) -> io::Result<StagedImport> {
        let (work, root) = private_workspace(self.scratch_dir.as_deref(), "nara-import-")?;
        let output = root.ensure_dir("out")?;
        let input = root.ensure_dir("in")?;
        let name = source_basename(name);
        let mut file = input.open_file_with(&name, FileAccess::Stage)?;
        file.write_all(bytes)?;
        let source = work.path().join("in").join(name);
        Ok(StagedImport {
            output,
            source,
            work,
        })
    }
}
