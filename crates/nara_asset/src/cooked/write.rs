use std::io::{self, BufWriter, Cursor, Seek, SeekFrom, Write};

use zstd::zstd_safe;

use super::{
    AssetId, AssetProductRef, HEADER_BYTES, MAGIC, MAX_NPAK_ENTRIES, MAX_NPAK_ENTRY_BYTES,
    NPAK_VERSION, NpakCompression, NpakEntry, NpakEntryKind, NpakError, TOC_ROW_BYTES,
    resize_bytes,
};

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

/// Encodes a deterministic archive to memory.
pub fn encode_npak(entries: &[NpakInput<'_>]) -> Result<Vec<u8>, NpakError> {
    let mut writer = Cursor::new(Vec::new());
    write_npak(&mut writer, entries)?;
    Ok(writer.into_inner())
}

/// Streams a deterministic archive into an empty seekable writer.
///
/// Product key order determines both data and directory order. Requested compression is used
/// when the result fits the codec's limits and shrinks the payload. Raw payloads are written
/// from their borrowed slices.
/// Use a staging file when publishing to disk because I/O errors can leave partial output.
pub fn write_npak(
    writer: &mut (impl Write + Seek),
    entries: &[NpakInput<'_>],
) -> Result<(), NpakError> {
    let count = entries.len();
    if count > MAX_NPAK_ENTRIES {
        return Err(NpakError::TooManyEntries { count });
    }
    let mut sorted = Vec::new();
    sorted.try_reserve_exact(count)?;
    for entry in entries {
        if entry.kind.checked_to_wire().is_none() {
            return Err(NpakError::InvalidKind {
                reference: entry.reference,
                kind: entry.kind,
            });
        }
        if entry.bytes.len() > MAX_NPAK_ENTRY_BYTES {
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

    let toc_len = (count * TOC_ROW_BYTES) as u64;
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
        NpakCompression::Zstd => {
            let capacity = zstd_safe::compress_bound(input.bytes.len());
            if scratch.len() < capacity {
                resize_bytes(scratch, capacity)?;
            }
            zstd_safe::compress(scratch.as_mut_slice(), input.bytes, ZSTD_LEVEL).map_err(
                |code| NpakError::CompressZstd {
                    reference,
                    source: io::Error::other(zstd_safe::get_error_name(code)),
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
