use std::{
    io::{self, Read as _, Write as _},
    path::Path,
};

use anyhow::{Context as _, Result, ensure};
use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};

pub(super) const MAX_LAYOUT_BYTES: usize = 1024 * 1024;

pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    (|| -> Result<_> {
        let Some((directory, name)) = open_parent(path, false)? else {
            return Ok(None);
        };
        let file = match directory.open_file(name) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_LAYOUT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        check_size(bytes.len())?;
        Ok(Some(bytes))
    })()
    .with_context(|| format!("Could not read editor layout at {}", path.display()))
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    (|| -> Result<()> {
        check_size(bytes.len())?;
        let (directory, name) =
            open_parent(path, true)?.ok_or_else(|| invalid("missing layout directory"))?;
        match directory.open_file(name) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut staged = directory.stage_file(false)?;
        staged.file().write_all(bytes)?;
        staged.file().sync_all()?;
        staged.publish(name, true)?;
        directory.sync_entries()?;
        Ok(())
    })()
    .with_context(|| format!("Could not write editor layout at {}", path.display()))
}

fn open_parent(path: &Path, create: bool) -> io::Result<Option<(SafeDir, &str)>> {
    let directory = path
        .parent()
        .ok_or_else(|| invalid("missing layout directory"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("missing layout filename"))?;
    if let Some((root_path, components)) =
        split_nested_parent(directory, ProjectWorkspaceLayout::LOCAL_COMPONENTS)
    {
        let root = match SafeDir::open_root(root_path) {
            Ok(root) => root,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let dir = if create {
            root.ensure_durable_nested_dir(components)?
        } else {
            match root.open_nested_dir(components) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
        };
        return Ok(Some((dir, name)));
    }
    let directory_name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("missing layout directory name"))?;
    let root_path = directory
        .parent()
        .filter(|root| !root.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = match SafeDir::open_root(root_path) {
        Ok(root) => root,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let dir = if create {
        root.ensure_durable_dir(directory_name)?
    } else {
        match root.open_dir(directory_name) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    };
    Ok(Some((dir, name)))
}

fn split_nested_parent<'a>(
    directory: &'a Path,
    components: &'static [&'static str],
) -> Option<(&'a Path, &'static [&'static str])> {
    let mut current = directory;
    for expected in components.iter().rev() {
        let actual = current.file_name()?.to_str()?;
        if actual != *expected {
            return None;
        }
        current = current.parent()?;
    }
    let root = if current.as_os_str().is_empty() {
        Path::new(".")
    } else {
        current
    };
    Some((root, components))
}

fn check_size(len: usize) -> Result<()> {
    ensure!(
        len <= MAX_LAYOUT_BYTES,
        "layout exceeds the {MAX_LAYOUT_BYTES}-byte limit"
    );
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
