use nara_core::wire::ByteReader;
use std::io::Read;

use super::{
    AssetId, AssetSourcePath, MAX_NPAK_ENTRIES, NpakEntry, NpakError, read_array, resize_bytes,
};

pub(super) const COUNT_BYTES: u64 = 4;
pub(super) const ROW_HEADER_BYTES: usize = 6;
pub(super) const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_PATH_BYTES: usize = 4096;

pub(super) fn read(
    reader: &mut impl Read,
    byte_len: u64,
    entries: &[NpakEntry],
    retain: bool,
) -> Result<Vec<(AssetSourcePath, AssetId)>, NpakError> {
    let mut reader = reader.take(byte_len);
    let count = ByteReader::new(&read_array::<4>(&mut reader)?)
        .u32()
        .map_err(|_| NpakError::InvalidPathIndex("truncated path count"))? as usize;
    if count > MAX_NPAK_ENTRIES || count as u64 > reader.limit() / (ROW_HEADER_BYTES + 1) as u64 {
        return Err(NpakError::InvalidPathIndex("incorrect path count"));
    }

    let mut paths = Vec::new();
    if retain {
        paths.try_reserve_exact(count)?;
    }
    let mut previous = None;
    for index in 0..count {
        let invalid = |reason| NpakError::InvalidPath { index, reason };
        let row = read_array::<ROW_HEADER_BYTES>(&mut reader)?;
        let mut row = ByteReader::new(&row);
        let product_index = row.u32().map_err(|_| invalid("truncated product index"))? as usize;
        let entry = entries
            .get(product_index)
            .filter(|entry| entry.reference().is_primary())
            .ok_or_else(|| invalid("expected a primary product row"))?;
        let len = row.u16().map_err(|_| invalid("truncated path length"))? as usize;
        if !(1..=MAX_PATH_BYTES).contains(&len) || len as u64 > reader.limit() {
            return Err(invalid("incorrect path length"));
        }
        let mut bytes = Vec::new();
        resize_bytes(&mut bytes, len)?;
        reader.read_exact(&mut bytes)?;
        let path = String::from_utf8(bytes).map_err(|_| invalid("expected UTF-8"))?;
        let path = AssetSourcePath::new(path).map_err(|_| invalid("invalid source path"))?;
        let last = if retain {
            paths.last().map(|(path, _)| path)
        } else {
            previous.as_ref()
        };
        if last.is_some_and(|last| last >= &path) {
            return Err(invalid("paths must be strictly increasing"));
        }
        if retain {
            paths.push((path, entry.id));
        } else {
            previous = Some(path);
        }
    }
    if reader.limit() != 0 {
        return Err(NpakError::InvalidPathIndex(
            "unused bytes in the path index",
        ));
    }
    Ok(paths)
}
