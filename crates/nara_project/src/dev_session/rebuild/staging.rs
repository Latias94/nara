use std::{
    fs, io,
    path::{Path, PathBuf},
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::{CanonicalPath, SafeDir, is_link_at},
};
fn plain_dir(path: &Path) -> io::Result<()> {
    if is_link_at(path)? || CanonicalPath::resolve_existing(path)?.as_path() != path {
        return Err(io::Error::other("unsafe rebuild directory"));
    }
    SafeDir::open_root(path).map(drop)
}
pub(super) fn root(project: &Path) -> io::Result<PathBuf> {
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
pub(super) fn next(dir: &Path) -> io::Result<u64> {
    generations(dir)?
        .map(|(n, _)| n)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| io::Error::other("generation exhausted"))
}
fn copy(source: &Path, dest: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || is_link_at(source)? {
        return Err(io::Error::other("expected regular build artifact"));
    }
    let mut output = fs::File::create_new(dest)?;
    io::copy(&mut fs::File::open(source)?, &mut output)?;
    #[cfg(unix)]
    output.set_permissions(metadata.permissions())?;
    output.sync_all()
}
fn hash(path: &Path) -> io::Result<String> {
    let mut digest = blake3::Hasher::new();
    digest.update_reader(fs::File::open(path)?)?;
    Ok(digest.finalize().to_hex().to_string())
}
pub(super) struct Generation {
    pub path: PathBuf,
    pub digest: String,
    _lease: fs::File,
}
fn verified_copy(source: &Path, temp: &Path) -> io::Result<String> {
    copy(source, temp)?;
    let digest = hash(temp)?;
    if digest != hash(source)? {
        return Err(io::Error::other("build artifact changed during staging"));
    }
    Ok(digest)
}
// The generation is exclusively reserved. Publish the executable last, and never
// overwrite an existing generation even on filesystems where rename replaces files.
pub(super) fn stage(dir: &Path, n: u64, source: &Path) -> io::Result<Generation> {
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("missing executable name"))?;
    plain_dir(dir)?;
    let slot = dir.join(format!("gen-{n}"));
    fs::create_dir(&slot)?;
    let result = (|| {
        plain_dir(&slot)?;
        let lease = fs::File::create_new(slot.join(".active"))?;
        lease.try_lock()?;
        let path = slot.join(name);
        let temp = slot.join(".binary.partial");
        let digest = verified_copy(source, &temp)?;
        let pdb = source.with_extension("pdb");
        if pdb != source && pdb.try_exists()? {
            let symbols = slot.join(".symbols.partial");
            verified_copy(&pdb, &symbols)?;
            if digest != hash(source)? {
                return Err(io::Error::other("executable changed during symbol staging"));
            }
            fs::rename(symbols, path.with_extension("pdb"))?;
        }
        fs::rename(temp, &path)?;
        Ok(Generation {
            path,
            digest,
            _lease: lease,
        })
    })();
    if result.is_err() {
        remove(dir, n)
    }
    result
}
pub(super) fn remove(dir: &Path, n: u64) {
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
pub(super) fn prune(dir: &Path, previous: u64) {
    if let Ok(entries) = generations(dir) {
        for (n, _) in entries.filter(|(n, _)| *n < previous).take(32) {
            remove(dir, n);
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
    fn remove_and_prune_delete_entire_generation_directory_after_lease_drop() {
        let project = tempfile::tempdir().unwrap();
        let rebuild_root = root(project.path()).unwrap();
        let source = project.path().join("dummy-game.bin");
        fs::write(&source, b"fake binary payload").unwrap();

        let gen1 = stage(&rebuild_root, 1, &source).unwrap();
        let gen2 = stage(&rebuild_root, 2, &source).unwrap();
        let gen1_dir = rebuild_root.join("gen-1");
        let gen2_dir = rebuild_root.join("gen-2");
        assert!(gen1_dir.is_dir());
        assert!(gen2_dir.is_dir());

        // Active lease protects `gen-1` from removal.
        remove(&rebuild_root, 1);
        assert!(gen1_dir.is_dir());
        assert!(gen1.path.is_file());

        // Dropping the lease allows `prune(&rebuild_root, 2)` to delete the entire `gen-1`
        // directory (including `.active`), while leaving active `gen-2` intact.
        drop(gen1);
        prune(&rebuild_root, 2);
        assert!(
            !gen1_dir.exists(),
            "gen-1 directory leaked after prune: {}",
            gen1_dir.display()
        );
        assert!(gen2_dir.is_dir());
        assert!(gen2.path.is_file());

        // Dropping `gen-2` lease allows direct `remove` to delete the entire `gen-2` directory.
        drop(gen2);
        remove(&rebuild_root, 2);
        assert!(
            !gen2_dir.exists(),
            "gen-2 directory leaked after remove: {}",
            gen2_dir.display()
        );
    }
}
