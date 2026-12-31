use std::io::{BufWriter, Cursor, Seek, SeekFrom, Write};

#[cfg(feature = "cooked")]
use zstd::zstd_safe;

use super::{
    AssetId, AssetProductRef, AssetSourcePath, HEADER_BYTES, MAGIC, MAX_NPAK_ENTRIES, NPAK_VERSION,
    NpakCompression, NpakEntry, NpakEntryKind, NpakError, TOC_ROW_BYTES,
    paths::{COUNT_BYTES, MAX_INDEX_BYTES, MAX_PATH_BYTES, ROW_HEADER_BYTES},
    resize_bytes,
};

#[cfg(feature = "cooked")]
const ZSTD_LEVEL: i32 = 3;

/// One borrowed cooked payload and its requested storage encoding.
#[derive(Debug, Clone, Copy)]
pub struct NpakInput<'a> {
    reference: AssetProductRef,
    kind: NpakEntryKind,
    bytes: &'a [u8],
    compression: NpakCompression,
}

impl<'a> NpakInput<'a> {
    /// Supplies the primary product for a source asset.
    #[must_use]
    pub const fn new(
        id: AssetId,
        kind: NpakEntryKind,
        bytes: &'a [u8],
        compression: NpakCompression,
    ) -> Self {
        Self::for_product(AssetProductRef::primary(id), kind, bytes, compression)
    }

    /// Supplies a cooked payload for an exact product.
    #[must_use]
    pub const fn for_product(
        reference: AssetProductRef,
        kind: NpakEntryKind,
        bytes: &'a [u8],
        compression: NpakCompression,
    ) -> Self {
        Self {
            reference,
            kind,
            bytes,
            compression,
        }
    }
}

/// Encodes a deterministic archive without source paths to memory.
pub fn encode_npak(entries: &[NpakInput<'_>]) -> Result<Vec<u8>, NpakError> {
    encode_npak_with_paths(entries, &[])
}

/// Encodes a deterministic archive with source paths. See [`write_npak_with_paths`].
pub fn encode_npak_with_paths(
    entries: &[NpakInput<'_>],
    paths: &[(&AssetSourcePath, AssetId)],
) -> Result<Vec<u8>, NpakError> {
    encode_bounded(entries, paths, MAX_MEMORY_BYTES)
}

// Larger archives must stream to a file. This bounds the aggregate encoded size,
// including the header, directory and paths even when inputs alias the same slice.
const MAX_MEMORY_BYTES: usize = 512 * 1024 * 1024;

fn encode_bounded(
    entries: &[NpakInput<'_>],
    paths: &[(&AssetSourcePath, AssetId)],
    limit: usize,
) -> Result<Vec<u8>, NpakError> {
    let mut writer = MemoryWriter {
        cursor: Cursor::new(Vec::new()),
        limit,
    };
    write_npak_with_paths(&mut writer, entries, paths)?;
    Ok(writer.cursor.into_inner())
}

struct MemoryWriter {
    cursor: Cursor<Vec<u8>>,
    limit: usize,
}
impl Seek for MemoryWriter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.cursor.seek(pos)
    }
}
impl Write for MemoryWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let end = usize::try_from(self.cursor.position())
            .ok()
            .and_then(|pos| pos.checked_add(buf.len()))
            .filter(|&end| end <= self.limit)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::FileTooLarge,
                    "in-memory NPAK budget exceeded",
                )
            })?;
        let bytes = self.cursor.get_mut();
        if end > bytes.capacity() {
            let target = bytes.capacity().saturating_mul(2).max(end).min(self.limit);
            bytes
                .try_reserve_exact(target - bytes.len())
                .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
        }
        self.cursor.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn geometric_growth_stops_at_the_memory_limit() {
    let mut writer = MemoryWriter {
        cursor: Cursor::new(Vec::new()),
        limit: 512,
    };
    for len in [200, 200, 1, 111] {
        writer.write_all(&vec![1; len]).unwrap();
        assert!(writer.cursor.get_ref().capacity() <= writer.limit);
    }
    assert_eq!(writer.cursor.get_ref().len(), 512);
    assert_eq!(
        writer.write(&[0]).unwrap_err().kind(),
        std::io::ErrorKind::FileTooLarge
    );
    assert!(writer.cursor.get_ref().capacity() <= writer.limit);
}

#[test]
fn shared_payloads_obey_the_aggregate_limit() {
    let bytes = [3; 1024];
    let inputs = [
        "0193a100-1111-7000-8000-000000000001",
        "0193a100-1111-7000-8000-000000000002",
    ]
    .map(|id| {
        NpakInput::new(
            id.parse().unwrap(),
            NpakEntryKind::Raw,
            &bytes,
            NpakCompression::None,
        )
    });
    let encoded = encode_npak(&inputs).unwrap();
    assert_eq!(
        encode_bounded(&inputs, &[], encoded.len()).unwrap(),
        encoded
    );
    assert!(
        matches!(encode_bounded(&inputs,&[],encoded.len()-1),Err(NpakError::Io(e)) if e.kind()==std::io::ErrorKind::FileTooLarge)
    );
}

/// Streams a deterministic archive without source paths into an empty seekable writer.
pub fn write_npak(
    writer: &mut (impl Write + Seek),
    entries: &[NpakInput<'_>],
) -> Result<(), NpakError> {
    write_npak_with_paths(writer, entries, &[])
}

/// Streams a deterministic archive with an index of source paths into an empty seekable writer.
///
/// Paths use exact spelling and must be unique. Each ID must have a primary product in `entries`.
/// Use paths relative to the configured asset root to support the same logical load paths as
/// a development mount. Pass an empty slice for a pathless archive.
///
/// Product key order determines both data and directory order. Requested compression is used
/// when the result fits the codec's limits and shrinks the payload. Raw payloads are written
/// from their borrowed slices.
/// Use a staging file when publishing to disk because I/O errors can leave partial output.
pub fn write_npak_with_paths(
    writer: &mut (impl Write + Seek),
    entries: &[NpakInput<'_>],
    paths: &[(&AssetSourcePath, AssetId)],
) -> Result<(), NpakError> {
    let count = entries.len();
    if count > MAX_NPAK_ENTRIES {
        return Err(NpakError::TooManyEntries { count });
    }
    let mut sorted = Vec::new();
    sorted.try_reserve_exact(count)?;
    for entry in entries {
        if entry.kind.checked_to_wire().is_none()
            || (entry.kind == NpakEntryKind::Video && entry.compression != NpakCompression::None)
        {
            return Err(NpakError::InvalidKind {
                reference: entry.reference,
                kind: entry.kind,
            });
        }
        if entry.bytes.len() > super::product_limit(entry.kind) {
            return Err(NpakError::EntryTooLarge {
                reference: entry.reference,
            });
        }
        sorted.push(entry);
    }
    sorted.sort_unstable_by_key(|entry| entry.reference.to_bytes());
    for pair in sorted.windows(2) {
        if pair[0].reference == pair[1].reference {
            return Err(NpakError::DuplicateProduct(pair[0].reference));
        }
    }
    let paths = index_paths(paths, &sorted)?;
    if writer.seek(SeekFrom::End(0))? != 0 {
        return Err(NpakError::NonEmptyOutput);
    }

    let mut toc = Vec::new();
    toc.try_reserve_exact(count)?;
    let mut scratch = Vec::new();
    let mut writer = BufWriter::new(writer);
    writer.write_all(&[0; HEADER_BYTES])?;
    let mut offset = HEADER_BYTES as u64;
    for input in sorted {
        let (bytes, compression) = encode_payload(input, &mut scratch)?;
        writer.write_all(bytes)?;
        let stored_len = bytes.len() as u64;
        toc.push(NpakEntry {
            id: input.reference.source_id(),
            product: input.reference.product(),
            kind: input.kind,
            offset,
            stored_len,
            uncompressed_len: input.bytes.len() as u64,
            compression,
        });
        offset += stored_len;
    }
    for entry in &toc {
        writer.write_all(&encode_row(entry))?;
    }
    writer.write_all(&(paths.rows.len() as u32).to_le_bytes())?;
    for (path, product_index) in paths.rows {
        let bytes = path.as_str().as_bytes();
        writer.write_all(&product_index.to_le_bytes())?;
        writer.write_all(&(bytes.len() as u16).to_le_bytes())?;
        writer.write_all(bytes)?;
    }

    let toc_len = (count * TOC_ROW_BYTES) as u64 + paths.byte_len;
    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(MAGIC);
    header[4..6].copy_from_slice(&NPAK_VERSION.to_le_bytes());
    header[6..10].copy_from_slice(&(count as u32).to_le_bytes());
    header[10..18].copy_from_slice(&offset.to_le_bytes());
    header[18..26].copy_from_slice(&toc_len.to_le_bytes());
    writer.seek(SeekFrom::Start(0))?;
    writer.write_all(&header)?;
    writer.seek(SeekFrom::Start(offset + toc_len))?;
    Ok(())
}

struct IndexedPaths<'a> {
    rows: Vec<(&'a AssetSourcePath, u32)>,
    byte_len: u64,
}

fn index_paths<'a>(
    paths: &[(&'a AssetSourcePath, AssetId)],
    entries: &[&NpakInput<'_>],
) -> Result<IndexedPaths<'a>, NpakError> {
    if paths.len() > MAX_NPAK_ENTRIES {
        return Err(NpakError::InvalidPathIndex("too many paths"));
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(paths.len())?;
    let mut byte_len = COUNT_BYTES;
    for (index, &(path, id)) in paths.iter().enumerate() {
        let len = path.as_str().len();
        if len > MAX_PATH_BYTES {
            return Err(NpakError::InvalidPath {
                index,
                reason: "path exceeds the byte limit",
            });
        }
        byte_len += (ROW_HEADER_BYTES + len) as u64;
        if byte_len > MAX_INDEX_BYTES {
            return Err(NpakError::InvalidPathIndex(
                "path index exceeds the byte limit",
            ));
        }
        let key = AssetProductRef::primary(id).to_bytes();
        let product_index = entries
            .binary_search_by_key(&key, |entry| entry.reference.to_bytes())
            .map_err(|_| NpakError::MissingPathTarget {
                path: path.clone(),
                id,
            })?;
        rows.push((path, product_index as u32));
    }
    rows.sort_unstable_by_key(|&(path, _)| path);
    for pair in rows.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(NpakError::DuplicatePath(pair[0].0.clone()));
        }
    }
    Ok(IndexedPaths { rows, byte_len })
}

fn encode_payload<'a>(
    input: &NpakInput<'a>,
    scratch: &'a mut Vec<u8>,
) -> Result<(&'a [u8], NpakCompression), NpakError> {
    if input.bytes.is_empty() {
        return Ok((input.bytes, NpakCompression::None));
    }
    let reference = input.reference;
    let len = match input.compression {
        NpakCompression::None => return Ok((input.bytes, NpakCompression::None)),
        NpakCompression::Lz4 => {
            let capacity = lz4_flex::block::get_maximum_output_size(input.bytes.len());
            if scratch.len() < capacity {
                resize_bytes(scratch, capacity)?;
            }
            lz4_flex::block::compress_into(input.bytes, scratch)
                .map_err(|source| NpakError::Compress { reference, source })?
        }
        #[cfg(not(feature = "cooked"))]
        NpakCompression::Zstd => {
            encode_portable_zstd(input.bytes, scratch)
                .map_err(|source| NpakError::CompressZstd { reference, source })?;
            scratch.len()
        }
        #[cfg(feature = "cooked")]
        NpakCompression::Zstd => {
            let capacity = zstd_safe::compress_bound(input.bytes.len());
            if scratch.len() < capacity {
                resize_bytes(scratch, capacity)?;
            }
            zstd_safe::compress(scratch.as_mut_slice(), input.bytes, ZSTD_LEVEL).map_err(
                |code| NpakError::CompressZstd {
                    reference,
                    source: std::io::Error::other(zstd_safe::get_error_name(code)),
                },
            )?
        }
    };
    if input
        .compression
        .valid_lengths(len as u64, input.bytes.len() as u64)
    {
        Ok((&scratch[..len], input.compression))
    } else {
        Ok((input.bytes, NpakCompression::None))
    }
}

/// Add the required NPAK content size to ruzstd's streaming frame. A single segment
/// caps the window at the entry length for short payloads. Larger entries retain the
/// encoder's small history window. Blocks and the optional checksum are unchanged.
#[cfg(any(not(feature = "cooked"), test))]
pub(super) fn encode_portable_zstd(input: &[u8], scratch: &mut Vec<u8>) -> std::io::Result<()> {
    use crate::zstd_frame::{header, invalid};

    let len = u32::try_from(input.len())
        .map_err(|_| invalid("entry exceeds 4-byte Zstd content size"))?;
    let frame = crate::zstd_frame::encode_portable(input);
    let window = header(&frame)?.window;
    let descriptor = frame[4];
    if descriptor & !0x04 != 0 {
        return Err(invalid("unexpected streaming Zstd header"));
    }
    let single = window > input.len() as u64;
    scratch.clear();
    scratch.extend_from_slice(&frame[..4]);
    // RFC 8878, section 3.1.1.1. A four-byte size covers all admitted NPAK entries.
    scratch.push(descriptor | 0x80 | if single { 0x20 } else { 0 });
    if !single {
        scratch.push(frame[5]);
    }
    scratch.extend_from_slice(&len.to_le_bytes());
    scratch.extend_from_slice(&frame[6..]);
    Ok(())
}

fn encode_row(entry: &NpakEntry) -> [u8; TOC_ROW_BYTES] {
    let mut row = [0; TOC_ROW_BYTES];
    row[..32].copy_from_slice(&entry.reference().to_bytes());
    row[32..40].copy_from_slice(&entry.kind.to_wire().to_le_bytes());
    row[40..48].copy_from_slice(&entry.offset.to_le_bytes());
    row[48..56].copy_from_slice(&entry.stored_len.to_le_bytes());
    row[56..64].copy_from_slice(&entry.uncompressed_len.to_le_bytes());
    row[64..68].copy_from_slice(&(entry.compression as u32).to_le_bytes());
    row
}
