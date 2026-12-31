//! NIC1 prefixes product records with file fingerprints and unique stem resolutions.
//! An enumerated catalogue sets the high bit of the file count and prefixes the rows
//! with the registration digest. Old readers reject that count as out of bounds.
//! Both sections start with a little-endian `u32` row count and are written in key order.
//! Paths and extensions are UTF-8 with little-endian `u16` lengths. File rows store a path,
//! source UUID, sidecar hash, and a flag followed by optional content length and hash.
//! Stem rows store a scoped stem, `u16` extension count, extensions, and the matched file path.

use std::io::{self, Write};

use nara_core::{AssetId, vfs::VfsPath};
use uuid::Uuid;

use crate::{
    AssetSourcePath,
    importer::{
        DEFAULT_SOURCE_LIMIT,
        project_dependencies::{
            ContentFingerprint, DependencyFingerprint, DependencyManifest, MAX_DEPENDENCIES,
            MAX_DEPENDENCY_PATH_BYTES, MAX_STEM_EXTENSION_BYTES, MAX_STEM_EXTENSIONS, StemProbe,
        },
    },
};

use super::{PayloadReader, read_array, read_bytes};

const MIN_FILE_ROW_BYTES: u64 = 2 + 1 + 16 + blake3::OUT_LEN as u64 + 1;
const MIN_STEM_ROW_BYTES: u64 = (2 + 1) + 2 + 2 + (2 + 1);
const MAX_FILE_ROW_BYTES: u64 =
    MIN_FILE_ROW_BYTES - 1 + MAX_DEPENDENCY_PATH_BYTES as u64 + 8 + blake3::OUT_LEN as u64;
const MAX_STEM_ROW_BYTES: u64 = 2 * (2 + MAX_DEPENDENCY_PATH_BYTES as u64)
    + 2
    + MAX_STEM_EXTENSIONS as u64 * (2 + MAX_STEM_EXTENSION_BYTES as u64);
pub(super) const MAX_MANIFEST_BYTES: u64 = 8
    + blake3::OUT_LEN as u64
    + MAX_DEPENDENCIES as u64 * (MAX_FILE_ROW_BYTES + MAX_STEM_ROW_BYTES);

pub(super) fn write(output: &mut dyn Write, manifest: &DependencyManifest) -> io::Result<()> {
    if !manifest.disk_cacheable() {
        return Err(invalid("missing optional inputs cannot be persisted"));
    }
    let flags = u32::from(manifest.catalogue.is_some()) << 31;
    output.write_all(&(manifest.files.len() as u32 | flags).to_le_bytes())?;
    if let Some(hash) = manifest.catalogue {
        output.write_all(hash.as_bytes())?;
    }
    for (path, fingerprint) in &manifest.files {
        write_text(output, path.as_str())?;
        output.write_all(fingerprint.id.as_uuid().as_bytes())?;
        output.write_all(fingerprint.meta.as_bytes())?;
        if let Some(content) = fingerprint.content {
            output.write_all(&[1])?;
            output.write_all(&content.len.to_le_bytes())?;
            output.write_all(content.hash.as_bytes())?;
        } else {
            output.write_all(&[0])?;
        }
    }
    output.write_all(&(manifest.stem_resolutions.len() as u32).to_le_bytes())?;
    for (probe, matched) in &manifest.stem_resolutions {
        write_text(output, probe.stem.as_str())?;
        output.write_all(&(probe.extensions.len() as u16).to_le_bytes())?;
        for extension in &probe.extensions {
            write_text(output, extension)?;
        }
        write_text(output, matched.as_str())?;
    }
    Ok(())
}

fn write_text(output: &mut dyn Write, text: &str) -> io::Result<()> {
    output.write_all(&(text.len() as u16).to_le_bytes())?;
    output.write_all(text.as_bytes())
}

pub(super) fn read(input: &mut PayloadReader) -> io::Result<DependencyManifest> {
    let header = u32::from_le_bytes(read_array(input)?);
    let mut manifest = DependencyManifest::default();
    if header >> 31 != 0 {
        manifest.catalogue = Some(blake3::Hash::from_bytes(read_array(input)?));
    }
    let count = checked_count(input, header & 0x7fff_ffff, MIN_FILE_ROW_BYTES)?;
    for _ in 0..count {
        let path = read_path(input)?;
        if manifest
            .files
            .last_key_value()
            .is_some_and(|(previous, _)| previous >= &path)
        {
            return Err(invalid("import input paths are out of order or duplicated"));
        }
        let id = AssetId::try_from_uuid(Uuid::from_bytes(read_array(input)?))
            .map_err(|_| invalid("invalid import input UUID"))?;
        let meta = blake3::Hash::from_bytes(read_array(input)?);
        let content = match read_array(input)? {
            [0] => None,
            [1] => {
                let len = u64::from_le_bytes(read_array(input)?);
                if len > DEFAULT_SOURCE_LIMIT as u64 {
                    return Err(invalid("import input exceeds the companion limit"));
                }
                Some(ContentFingerprint {
                    len,
                    hash: blake3::Hash::from_bytes(read_array(input)?),
                })
            }
            _ => return Err(invalid("invalid import input content flag")),
        };
        manifest
            .files
            .insert(path, DependencyFingerprint { id, meta, content });
    }
    let count = read_count(input, MIN_STEM_ROW_BYTES)?;
    for _ in 0..count {
        let stem = read_path(input)?;
        let extensions = read_extensions(input)?;
        let probe = StemProbe { stem, extensions };
        if manifest
            .stem_resolutions
            .last_key_value()
            .is_some_and(|(previous, _)| previous >= &probe)
        {
            return Err(invalid("import stem probes are out of order or duplicated"));
        }
        let matched = read_path(input)?;
        if manifest
            .files
            .get(&matched)
            .is_none_or(|file| file.content.is_none())
        {
            return Err(invalid(
                "import stem probe does not identify a recorded companion",
            ));
        }
        manifest.stem_resolutions.insert(probe, matched);
    }
    Ok(manifest)
}

fn read_count(input: &mut PayloadReader, min_row_bytes: u64) -> io::Result<usize> {
    let count = u32::from_le_bytes(read_array(input)?);
    checked_count(input, count, min_row_bytes)
}
fn checked_count(input: &PayloadReader, count: u32, min_row_bytes: u64) -> io::Result<usize> {
    let count = count as usize;
    if count > MAX_DEPENDENCIES || count as u64 * min_row_bytes > input.remaining() {
        return Err(invalid("invalid import input count"));
    }
    Ok(count)
}

fn read_path(input: &mut PayloadReader) -> io::Result<AssetSourcePath> {
    let len = u16::from_le_bytes(read_array(input)?) as usize;
    if !(1..=MAX_DEPENDENCY_PATH_BYTES).contains(&len) {
        return Err(invalid("invalid import input path length"));
    }
    let path = String::from_utf8(read_bytes(input, len)?)
        .map_err(|_| invalid("invalid import input path encoding"))?;
    VfsPath::new(path.as_str()).map_err(|_| invalid("invalid import input path"))?;
    AssetSourcePath::new(path).map_err(|_| invalid("invalid import input path"))
}

fn read_extensions(input: &mut PayloadReader) -> io::Result<Vec<String>> {
    let count = u16::from_le_bytes(read_array(input)?) as usize;
    if !(1..=MAX_STEM_EXTENSIONS).contains(&count) || count as u64 * 2 > input.remaining() {
        return Err(invalid("invalid import stem extension count"));
    }
    let mut extensions = Vec::new();
    extensions
        .try_reserve_exact(count)
        .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "import extension allocation"))?;
    for _ in 0..count {
        let len = u16::from_le_bytes(read_array(input)?) as usize;
        if len > MAX_STEM_EXTENSION_BYTES {
            return Err(invalid("invalid import stem extension length"));
        }
        let extension = String::from_utf8(read_bytes(input, len)?)
            .map_err(|_| invalid("invalid import stem extension encoding"))?;
        if extension.bytes().any(|byte| byte.is_ascii_uppercase())
            || extensions
                .last()
                .is_some_and(|previous| previous >= &extension)
        {
            return Err(invalid("import stem extensions are not canonical"));
        }
        extensions.push(extension);
    }
    Ok(extensions)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
