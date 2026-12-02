//! NIC1 prefixes its product records with a path-ordered input manifest. Explicit keys write
//! an empty manifest.
//! Each row contains a length-prefixed UTF-8 path, UUID, sidecar hash, and a flag followed
//! by the content length and hash when the importer read file contents.

use std::io::{self, Write};

use nara_core::{AssetId, vfs::AssetPath as VfsPath};
use uuid::Uuid;

use crate::{
    AssetSourcePath,
    importer::{
        DEFAULT_SOURCE_LIMIT,
        project_dependencies::{
            ContentFingerprint, DependencyFingerprint, DependencyManifest, MAX_DEPENDENCIES,
            MAX_DEPENDENCY_PATH_BYTES,
        },
    },
};

use super::{PayloadReader, read_array, read_bytes};

const MIN_ROW_BYTES: u64 = 2 + 1 + 16 + blake3::OUT_LEN as u64 + 1;
pub(super) const MAX_MANIFEST_BYTES: u64 = 4 + MAX_DEPENDENCIES as u64
    * (MIN_ROW_BYTES - 1 + MAX_DEPENDENCY_PATH_BYTES as u64 + 8 + blake3::OUT_LEN as u64);

pub(super) fn write(output: &mut dyn Write, manifest: &DependencyManifest) -> io::Result<()> {
    output.write_all(&(manifest.len() as u32).to_le_bytes())?;
    for (path, fingerprint) in manifest {
        let path = path.as_str().as_bytes();
        output.write_all(&(path.len() as u16).to_le_bytes())?;
        output.write_all(path)?;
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
    Ok(())
}

pub(super) fn read(input: &mut PayloadReader) -> io::Result<DependencyManifest> {
    let count = u32::from_le_bytes(read_array(input)?) as usize;
    if count > MAX_DEPENDENCIES || count as u64 * MIN_ROW_BYTES > input.remaining() {
        return Err(invalid("invalid import input count"));
    }
    let mut manifest = DependencyManifest::new();
    for _ in 0..count {
        let len = u16::from_le_bytes(read_array(input)?) as usize;
        if !(1..=MAX_DEPENDENCY_PATH_BYTES).contains(&len) {
            return Err(invalid("invalid import input path length"));
        }
        let path = String::from_utf8(read_bytes(input, len)?)
            .map_err(|_| invalid("invalid import input path encoding"))?;
        VfsPath::new(path.as_str()).map_err(|_| invalid("invalid import input path"))?;
        let path = AssetSourcePath::new(path).map_err(|_| invalid("invalid import input path"))?;
        if manifest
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
        manifest.insert(path, DependencyFingerprint { id, meta, content });
    }
    Ok(manifest)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
