//! NPAK v1 cooked asset archives.
//!
//! All integers are little-endian. The 26-byte header is `NPAK`, version `u16`, entry count
//! `u32`, directory offset `u64`, and directory length `u64`. The data region follows immediately. Entries
//! are stored consecutively in lexicographic order of their 32-byte product keys. Each key
//! stores the source UUID followed by the product UUID in network byte order. A zero product
//! UUID selects the primary product. The directory ends at EOF.
//! Each 68-byte row stores the key, kind `u64`, absolute offset `u64`, stored length `u64`,
//! uncompressed length `u64`, and compression `u32`. Compression is zero for raw bytes, one
//! for a bare LZ4 block, and two for a single standard Zstd frame. Compressed payloads are
//! independent, dictionary-free, and smaller than their decoded lengths. Zstd frames declare
//! their decoded size. Zero-length entries are raw.
//!
//! The product rows are followed by a `u32` path count, including zero for pathless archives.
//! Each row stores a primary product's zero-based TOC index `u32`, a path byte length `u16`,
//! and the exact UTF-8 source path bytes. Paths are strictly ordered by those bytes. Use
//! asset-root-relative paths to match development mounts. The path table is limited to 16 MiB,
//! with up to 262,144 paths and 4,096 bytes per path.

use std::{
    borrow::Cow,
    collections::TryReserveError,
    fmt,
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::Arc,
};

#[cfg(any(unix, windows))]
use std::{
    fs::{self, File},
    io::BufReader,
    path::Path,
    sync::Mutex,
};

use nara_core::{
    AssetId,
    vfs::{AssetPath, AssetSource},
};

use crate::{AssetProductRef, AssetSourcePath, ImportedProductId, source::asset_product_path};

mod manifest;
mod paths;
pub(crate) mod segment_budget;
#[cfg(not(target_family = "wasm"))]
mod write;
mod zstd_decode;

pub use crate::NpakEntryKind;
pub use manifest::*;
pub use segment_budget::SegmentBudgetConfig;
#[cfg(not(target_family = "wasm"))]
pub use write::{
    NpakInput, encode_npak, encode_npak_with_paths, write_npak, write_npak_with_paths,
};

pub const NPAK_VERSION: u16 = 1;
pub const MAX_NPAK_ENTRIES: usize = 262_144;
pub const MAX_NPAK_ENTRY_BYTES: usize = 256 * 1024 * 1024;
/// Bounds block length accumulation and output offsets on 32-bit readers as well.
pub const MAX_NPAK_LZ4_BYTES: usize = 15 * 1024 * 1024;

const MAGIC: &[u8; 4] = b"NPAK";
const HEADER_BYTES: usize = 26;
const TOC_ROW_BYTES: usize = 68;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum NpakCompression {
    #[default]
    None = 0,
    Lz4 = 1,
    Zstd = 2,
}

impl NpakCompression {
    fn from_wire(tag: u32) -> Option<Self> {
        match tag {
            0 => Some(Self::None),
            1 => Some(Self::Lz4),
            2 => Some(Self::Zstd),
            _ => None,
        }
    }

    fn valid_lengths(self, stored: u64, uncompressed: u64) -> bool {
        match self {
            Self::None => stored == uncompressed,
            Self::Lz4 => {
                (1..=MAX_NPAK_LZ4_BYTES as u64).contains(&stored)
                    && stored < uncompressed
                    && uncompressed <= stored * 255
            }
            Self::Zstd => stored > 0 && stored < uncompressed,
        }
    }
}

/// Checked metadata for one entry in an open archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct NpakEntry {
    /// The source asset ID shared by its primary and auxiliary products.
    pub id: AssetId,
    product: ImportedProductId,
    pub kind: NpakEntryKind,
    pub offset: u64,
    pub stored_len: u64,
    pub uncompressed_len: u64,
    pub compression: NpakCompression,
}

impl NpakEntry {
    #[must_use]
    pub const fn reference(&self) -> AssetProductRef {
        AssetProductRef::from_asset_id(self.id, self.product)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NpakError {
    #[error("NPAK I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("could not allocate NPAK data: {0}")]
    Capacity(#[from] TryReserveError),
    #[error("invalid NPAK header: {0}")]
    InvalidHeader(&'static str),
    #[error("unsupported NPAK version {0}")]
    UnsupportedVersion(u16),
    #[error(
        "NPAK v1 archive is missing its path index. Re-cook or re-export it with the current Nara CLI"
    )]
    MissingPathIndex,
    #[error("NPAK has {count} entries, exceeding the {MAX_NPAK_ENTRIES}-entry limit")]
    TooManyEntries { count: usize },
    #[error("invalid NPAK entry {index}: {reason}")]
    InvalidEntry { index: usize, reason: &'static str },
    #[error("NPAK product '{reference}' has invalid kind {kind:?}. Custom tags must set bit 63")]
    InvalidKind {
        reference: AssetProductRef,
        kind: NpakEntryKind,
    },
    #[error("NPAK contains duplicate product '{0}'")]
    DuplicateProduct(AssetProductRef),
    #[error("invalid NPAK path index: {0}")]
    InvalidPathIndex(&'static str),
    #[error("invalid NPAK path index row {index}: {reason}")]
    InvalidPath { index: usize, reason: &'static str },
    #[error("NPAK contains duplicate source path '{0}'")]
    DuplicatePath(AssetSourcePath),
    #[error("NPAK source path '{path}' refers to missing primary product '{id}'")]
    MissingPathTarget { path: AssetSourcePath, id: AssetId },
    #[error("NPAK product '{reference}' exceeds the {MAX_NPAK_ENTRY_BYTES}-byte limit")]
    EntryTooLarge { reference: AssetProductRef },
    #[error("NPAK does not contain product '{0}'")]
    NotFound(AssetProductRef),
    #[error("NPAK product '{reference}' has kind {actual:?}, expected {expected:?}")]
    WrongKind {
        reference: AssetProductRef,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("could not decompress LZ4 NPAK product '{reference}': {source}")]
    Decompress {
        reference: AssetProductRef,
        source: lz4_flex::block::DecompressError,
    },
    #[error("could not decompress Zstd NPAK product '{reference}': {source}")]
    DecompressZstd {
        reference: AssetProductRef,
        source: io::Error,
    },
    #[error("NPAK product '{reference}' decoded to {actual} bytes, expected {expected}")]
    DecodedLength {
        reference: AssetProductRef,
        actual: usize,
        expected: usize,
    },
    #[error("could not compress LZ4 NPAK product '{reference}': {source}")]
    Compress {
        reference: AssetProductRef,
        source: lz4_flex::block::CompressError,
    },
    #[error("could not compress Zstd NPAK product '{reference}': {source}")]
    CompressZstd {
        reference: AssetProductRef,
        source: io::Error,
    },
    #[error("NPAK output must be empty before writing")]
    NonEmptyOutput,
}

/// An archive with an eagerly checked directory and independently readable asset blocks.
///
/// Its [`AssetSource`] view exposes every product on a canonical flat virtual path.
pub struct NpakArchive {
    entries: Vec<NpakEntry>,
    paths: Vec<(AssetSourcePath, AssetId)>,
    backing: Backing,
}

enum Backing {
    Memory(Arc<[u8]>),
    #[cfg(any(unix, windows))]
    File(Mutex<File>),
}

impl fmt::Debug for NpakArchive {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NpakArchive")
            .field("entry_count", &self.entries.len())
            .field("path_count", &self.paths.len())
            .finish_non_exhaustive()
    }
}

impl NpakArchive {
    /// Reads only the header and directory from an existing regular file.
    ///
    /// The archive holds the opened file. Publish updates as a new file and keep the opened file
    /// immutable. Short reads caused by truncation fail at the affected entry.
    #[cfg(any(unix, windows))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self, NpakError> {
        let path = path.as_ref();
        if !fs::metadata(path)?.is_file() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into(),
            );
        }
        Self::from_file(File::open(path)?)
    }

    /// Parses the directory of an already opened file and retains it for product reads.
    #[cfg(any(unix, windows))]
    pub fn from_file(mut file: File) -> Result<Self, NpakError> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into(),
            );
        }
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new(&mut file);
        let (entries, path_bytes) = read_toc(&mut reader, metadata.len())?;
        let paths = paths::read(&mut reader, path_bytes, &entries, true)?;
        Ok(Self {
            entries,
            paths,
            backing: Backing::File(Mutex::new(file)),
        })
    }

    /// Opens a shared immutable memory buffer with the same validation as a file.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, NpakError> {
        let bytes = bytes.into();
        let mut reader = Cursor::new(bytes.as_ref());
        let (entries, path_bytes) = read_toc(&mut reader, bytes.len() as u64)?;
        let paths = paths::read(&mut reader, path_bytes, &entries, true)?;
        Ok(Self {
            entries,
            paths,
            backing: Backing::Memory(bytes),
        })
    }

    /// Returns the checked directory in product key order without reading any payloads.
    #[must_use]
    pub fn entries(&self) -> &[NpakEntry] {
        &self.entries
    }

    /// Returns whether the archive contains an authored source-path index.
    #[must_use]
    pub fn has_path_index(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Resolves an exact source path in the archive's logical namespace to its primary asset ID.
    #[must_use]
    pub fn resolve_path(&self, path: &AssetSourcePath) -> Option<AssetId> {
        self.resolve_path_str(path.as_str())
    }

    pub(crate) fn resolve_path_str(&self, path: &str) -> Option<AssetId> {
        let index = self
            .paths
            .binary_search_by(|(key, _)| key.as_str().cmp(path))
            .ok()?;
        Some(self.paths[index].1)
    }

    /// Finds the primary product for a source asset.
    #[must_use]
    pub fn entry(&self, id: AssetId) -> Option<&NpakEntry> {
        self.entry_product(AssetProductRef::primary(id))
    }

    /// Finds an exact product by binary search in the checked directory.
    #[must_use]
    pub fn entry_product(&self, reference: AssetProductRef) -> Option<&NpakEntry> {
        let key = reference.to_bytes();
        let position = self
            .entries
            .binary_search_by_key(&key, |entry| entry.reference().to_bytes())
            .ok()?;
        self.entries.get(position)
    }

    /// Reads the primary product for a source asset.
    pub fn read(&self, id: AssetId) -> Result<Vec<u8>, NpakError> {
        self.read_product(AssetProductRef::primary(id))
    }

    /// Reads the primary product after checking its kind.
    pub fn read_kind(&self, id: AssetId, kind: NpakEntryKind) -> Result<Vec<u8>, NpakError> {
        self.read_product_kind(AssetProductRef::primary(id), kind)
    }

    /// Reads the payload for an exact product.
    pub fn read_product(&self, reference: AssetProductRef) -> Result<Vec<u8>, NpakError> {
        let entry = self
            .entry_product(reference)
            .ok_or(NpakError::NotFound(reference))?;
        self.read_entry(entry)
    }

    /// Checks the expected kind before reading or decompressing bytes.
    pub fn read_product_kind(
        &self,
        reference: AssetProductRef,
        kind: NpakEntryKind,
    ) -> Result<Vec<u8>, NpakError> {
        let entry = self
            .entry_product(reference)
            .ok_or(NpakError::NotFound(reference))?;
        if entry.kind != kind {
            return Err(NpakError::WrongKind {
                reference,
                expected: kind,
                actual: entry.kind,
            });
        }
        self.read_entry(entry)
    }

    fn read_entry(&self, entry: &NpakEntry) -> Result<Vec<u8>, NpakError> {
        let stored_len = entry.stored_len as usize;
        let encoded = match &self.backing {
            Backing::Memory(bytes) => {
                let start = entry.offset as usize;
                Cow::Borrowed(&bytes[start..start + stored_len])
            }
            #[cfg(any(unix, windows))]
            Backing::File(file) => {
                let mut bytes = Vec::new();
                resize_bytes(&mut bytes, stored_len)?;
                let mut file = file
                    .lock()
                    .map_err(|_| io::Error::other("NPAK file lock poisoned"))?;
                file.seek(SeekFrom::Start(entry.offset))?;
                file.read_exact(&mut bytes)?;
                Cow::Owned(bytes)
            }
        };
        decode_entry(encoded, entry)
    }
}

fn decode_entry(encoded: Cow<'_, [u8]>, entry: &NpakEntry) -> Result<Vec<u8>, NpakError> {
    let expected = entry.uncompressed_len as usize;
    let reference = entry.reference();
    let mut decoded = Vec::new();
    let actual = match entry.compression {
        NpakCompression::None => {
            return match encoded {
                Cow::Owned(bytes) => Ok(bytes),
                Cow::Borrowed(bytes) => {
                    decoded.try_reserve_exact(bytes.len())?;
                    decoded.extend_from_slice(bytes);
                    Ok(decoded)
                }
            };
        }
        NpakCompression::Lz4 => {
            resize_bytes(&mut decoded, expected)?;
            lz4_flex::block::decompress_into(&encoded, &mut decoded)
                .map_err(|source| NpakError::Decompress { reference, source })?
        }
        NpakCompression::Zstd => return zstd_decode::decode(&encoded, expected, reference),
    };
    if actual != expected {
        return Err(NpakError::DecodedLength {
            reference,
            actual,
            expected,
        });
    }
    Ok(decoded)
}

#[cfg(feature = "runtime")]
pub(crate) fn staged_entries(bytes: &[u8], count: usize) -> Result<Vec<NpakEntry>, NpakError> {
    let header = bytes
        .get(..HEADER_BYTES)
        .ok_or(NpakError::InvalidHeader("truncated header"))?;
    if u32::from_le_bytes(field(header, 6)) as usize != count {
        return Err(NpakError::InvalidHeader(
            "entry count differs from the build manifest",
        ));
    }
    let mut reader = Cursor::new(bytes);
    let (entries, path_bytes) = read_toc(&mut reader, bytes.len() as u64)?;
    paths::read(&mut reader, path_bytes, &entries, false)?;
    Ok(entries)
}

/// Staged readers validate and discard path rows while retaining at most two path strings.
#[cfg(feature = "runtime")]
pub(crate) const STAGED_DIRECTORY_SCRATCH_BYTES: usize = 2 * paths::MAX_PATH_BYTES;

#[cfg(feature = "runtime")]
pub(crate) fn decode_staged(bytes: &[u8], entry: &NpakEntry) -> Result<Vec<u8>, NpakError> {
    decode_entry(Cow::Borrowed(staged_payload(bytes, entry)), entry)
}

#[cfg(feature = "runtime")]
pub(crate) fn staged_decode_workspace(bytes: &[u8], entry: &NpakEntry) -> Result<usize, NpakError> {
    match entry.compression {
        NpakCompression::Zstd => zstd_decode::staged_workspace(
            staged_payload(bytes, entry),
            entry.uncompressed_len as usize,
            entry.reference(),
        ),
        _ => Ok(0),
    }
}

#[cfg(feature = "runtime")]
fn staged_payload<'a>(bytes: &'a [u8], entry: &NpakEntry) -> &'a [u8] {
    let start = entry.offset as usize;
    &bytes[start..start + entry.stored_len as usize]
}

impl AssetSource for NpakArchive {
    fn read_bytes(&self, path: &AssetPath) -> io::Result<Vec<u8>> {
        let entry = self.entry_at_path(path)?;
        self.read_entry(entry).map_err(|error| match error {
            NpakError::Io(error) => error,
            error @ NpakError::Capacity(_) => io::Error::new(io::ErrorKind::OutOfMemory, error),
            error => io::Error::new(io::ErrorKind::InvalidData, error),
        })
    }

    fn exists(&self, path: &AssetPath) -> bool {
        path == &AssetPath::ROOT || self.entry_at_path(path).is_ok()
    }

    fn list_dir(&self, dir: &AssetPath) -> io::Result<Vec<AssetPath>> {
        if dir != &AssetPath::ROOT {
            self.entry_at_path(dir)?;
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(self
            .entries
            .iter()
            .map(|entry| asset_product_path(entry.reference()))
            .collect())
    }
}

impl NpakArchive {
    fn entry_at_path(&self, path: &AssetPath) -> io::Result<&NpakEntry> {
        let path = path.as_str();
        if path.is_empty() {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        let (name, child) = path
            .split_once('/')
            .map_or((path, false), |(name, _)| (name, true));
        let (source, product) = name
            .split_once('.')
            .map_or((name, None), |(id, product)| (id, Some(product)));
        let id: AssetId = source.parse().map_err(|_| io::ErrorKind::NotFound)?;
        if id.as_uuid().hyphenated().encode_lower(&mut [0; 36]) != source {
            return Err(io::ErrorKind::NotFound.into());
        }
        let product = product
            .map(ImportedProductId::parse_subproduct)
            .transpose()
            .map_err(|_| io::ErrorKind::NotFound)?
            .unwrap_or(ImportedProductId::PRIMARY);
        let entry = self
            .entry_product(AssetProductRef::from_asset_id(id, product))
            .ok_or(io::ErrorKind::NotFound)?;
        if child {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(entry)
    }
}

fn read_toc(reader: &mut (impl Read + Seek), len: u64) -> Result<(Vec<NpakEntry>, u64), NpakError> {
    let header = read_array::<HEADER_BYTES>(reader)?;
    if &header[..4] != MAGIC {
        return Err(NpakError::InvalidHeader("incorrect magic"));
    }
    let version = u16::from_le_bytes(field(&header, 4));
    if version != NPAK_VERSION {
        return Err(NpakError::UnsupportedVersion(version));
    }
    let count = u32::from_le_bytes(field(&header, 6)) as usize;
    if count > MAX_NPAK_ENTRIES {
        return Err(NpakError::TooManyEntries { count });
    }
    let toc_offset = u64::from_le_bytes(field(&header, 10));
    let toc_len = u64::from_le_bytes(field(&header, 18));
    let row_bytes = (count * TOC_ROW_BYTES) as u64;
    if toc_offset >= HEADER_BYTES as u64
        && toc_len == row_bytes
        && toc_offset.checked_add(toc_len) == Some(len)
    {
        return Err(NpakError::MissingPathIndex);
    }
    let path_bytes = toc_len.saturating_sub(row_bytes);
    if toc_offset < HEADER_BYTES as u64
        || !(paths::COUNT_BYTES..=paths::MAX_INDEX_BYTES).contains(&path_bytes)
        || toc_offset.checked_add(toc_len) != Some(len)
    {
        return Err(NpakError::InvalidHeader("incorrect directory extent"));
    }

    reader.seek(SeekFrom::Start(toc_offset))?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(count)?;
    let mut next_offset = HEADER_BYTES as u64;
    let mut previous_key = None;
    for index in 0..count {
        let row = read_array::<TOC_ROW_BYTES>(reader)?;
        let invalid = |reason| NpakError::InvalidEntry { index, reason };
        let key = field(&row, 0);
        let reference =
            AssetProductRef::from_bytes(key).map_err(|_| invalid("invalid product key"))?;
        if previous_key.is_some_and(|previous| previous >= key) {
            return Err(invalid("product keys must be strictly increasing"));
        }
        let kind = NpakEntryKind::from_wire(u64::from_le_bytes(field(&row, 32)))
            .ok_or_else(|| invalid("unknown entry kind"))?;
        let offset = u64::from_le_bytes(field(&row, 40));
        let stored_len = u64::from_le_bytes(field(&row, 48));
        let uncompressed_len = u64::from_le_bytes(field(&row, 56));
        if stored_len > MAX_NPAK_ENTRY_BYTES as u64
            || uncompressed_len > MAX_NPAK_ENTRY_BYTES as u64
        {
            return Err(NpakError::EntryTooLarge { reference });
        }
        let compression = NpakCompression::from_wire(u32::from_le_bytes(field(&row, 64)))
            .ok_or_else(|| invalid("unknown compression"))?;
        if !compression.valid_lengths(stored_len, uncompressed_len) {
            return Err(invalid("incorrect entry lengths for compression"));
        }
        if offset != next_offset || stored_len > toc_offset - next_offset {
            return Err(invalid(
                "entries must be contiguous and end before the directory",
            ));
        }
        entries.push(NpakEntry {
            id: reference.source_id(),
            product: reference.product(),
            kind,
            offset,
            stored_len,
            uncompressed_len,
            compression,
        });
        next_offset += stored_len;
        previous_key = Some(key);
    }
    if next_offset != toc_offset {
        return Err(NpakError::InvalidHeader("unused bytes in the data region"));
    }
    Ok((entries, path_bytes))
}

fn read_array<const LEN: usize>(reader: &mut impl Read) -> io::Result<[u8; LEN]> {
    let mut field = [0; LEN];
    reader.read_exact(&mut field)?;
    Ok(field)
}

fn field<const LEN: usize>(bytes: &[u8], offset: usize) -> [u8; LEN] {
    bytes[offset..offset + LEN]
        .try_into()
        .expect("fixed wire field")
}

fn resize_bytes(bytes: &mut Vec<u8>, len: usize) -> Result<(), TryReserveError> {
    bytes.try_reserve_exact(len.saturating_sub(bytes.len()))?;
    bytes.resize(len, 0);
    Ok(())
}
