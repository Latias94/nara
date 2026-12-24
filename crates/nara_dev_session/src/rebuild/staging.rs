use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn plain_dir(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("rebuild path is a reparse point"));
        }
    }
    if !meta.is_dir() || meta.is_symlink() || path.canonicalize()? != path {
        return Err(io::Error::other("unsafe rebuild directory"));
    }
    Ok(())
}
pub(super) fn root(project: &Path) -> io::Result<PathBuf> {
    let mut path = project.canonicalize()?;
    for component in [".nara", "rebuild"] {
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
    if !metadata.is_file() {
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
// The generation is exclusively reserved. Publish the executable last, and never
// overwrite an existing generation even on filesystems where rename replaces files.
pub(super) fn stage(dir: &Path, n: u64, source: &Path) -> io::Result<(PathBuf, String)> {
    let name = source
        .file_name()
        .ok_or_else(|| io::Error::other("missing executable name"))?;
    plain_dir(dir)?;
    let slot = dir.join(format!("gen-{n}"));
    fs::create_dir(&slot)?;
    let result = (|| {
        plain_dir(&slot)?;
        let path = slot.join(name);
        let temp = slot.join(".binary.partial");
        copy(source, &temp)?;
        let digest = hash(&temp)?;
        if digest != hash(source)? {
            return Err(io::Error::other("build artifact changed during staging"));
        }
        let pdb = source.with_extension("pdb");
        if pdb != source && pdb.try_exists()? {
            copy(&pdb, &path.with_extension("pdb"))?;
        }
        fs::rename(temp, &path)?;
        Ok((path, digest))
    })();
    if result.is_err() {
        remove(dir, n)
    }
    result
}
pub(super) fn remove(dir: &Path, n: u64) {
    let path = dir.join(format!("gen-{n}"));
    if plain_dir(dir).is_ok() && plain_dir(&path).is_ok() {
        let _ = fs::remove_dir_all(path);
    }
}
pub(super) fn prune(dir: &Path, previous: u64) {
    if let Ok(entries) = generations(dir) {
        for (n, _) in entries {
            if n < previous {
                remove(dir, n)
            }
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
