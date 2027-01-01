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

#[cfg(windows)]
use std::sync::Mutex;
#[cfg(any(unix, windows))]
use std::{fs::File, io::BufReader, path::Path};

use nara_core::{
    AssetId,
    vfs::{AssetSource, VfsPath},
    wire::{ByteReader, WireError},
};

use crate::{AssetProductRef, AssetSourcePath, ImportedProductId, source::asset_product_path};

mod distribution;
mod manifest;
mod paths;
mod segment_budget;
#[cfg(feature = "runtime")]
pub mod segments;
#[cfg(all(feature = "write", not(target_family = "wasm")))]
mod write;
mod zstd_decode;

pub use crate::NpakEntryKind;
pub use distribution::*;
pub use manifest::*;
pub use segment_budget::SegmentBudgetConfig;
#[cfg(all(feature = "write", not(target_family = "wasm")))]
pub use write::{
    NpakInput, encode_npak, encode_npak_with_paths, write_npak, write_npak_with_paths,
};

pub const NPAK_VERSION: u16 = 1;
pub const MAX_NPAK_ENTRIES: usize = 262_144;
pub const MAX_NPAK_ENTRY_BYTES: usize = 256 * 1024 * 1024;
/// Bounds block length accumulation and output offsets on 32-bit readers as well.
pub const MAX_NPAK_LZ4_BYTES: usize = 15 * 1024 * 1024;

fn product_limit(kind: NpakEntryKind) -> usize {
    kind.default_max_product_bytes()
        .unwrap_or(MAX_NPAK_ENTRY_BYTES)
        .min(MAX_NPAK_ENTRY_BYTES)
}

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
        AssetProductRef::new(self.id, self.product)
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
    #[error("NPAK product '{reference}' exceeds its size limit")]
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

#[derive(Clone)]
enum Backing {
    Memory(Arc<[u8]>),
    #[cfg(unix)]
    File(Arc<File>),
    #[cfg(windows)]
    File(Arc<Mutex<File>>),
}

impl Backing {
    /// Unified explicit-offset read used by ALL payload reads (whole-entry, compressed fallback,
    /// VFS, range reads, and reopenable slices) so concurrent readers can never corrupt a shared
    /// file cursor on Windows or Unix.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        match self {
            Self::Memory(bytes) => {
                let start = usize::try_from(offset).map_err(|_| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "offset exceeds usize")
                })?;
                let end = start
                    .checked_add(buf.len())
                    .filter(|&end| end <= bytes.len())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "range exceeds NPAK memory backing",
                        )
                    })?;
                buf.copy_from_slice(&bytes[start..end]);
                Ok(())
            }
            #[cfg(unix)]
            Self::File(file) => {
                use std::os::unix::fs::FileExt;
                let mut remaining = buf;
                let mut cursor = offset;
                while !remaining.is_empty() {
                    match file.read_at(remaining, cursor) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "unexpected EOF reading NPAK file",
                            ));
                        }
                        Ok(read) => {
                            remaining = &mut remaining[read..];
                            cursor = cursor.checked_add(read as u64).ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "NPAK file offset overflow",
                                )
                            })?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            }
            #[cfg(windows)]
            Self::File(file) => {
                use std::os::windows::fs::FileExt;
                let file = file
                    .lock()
                    .map_err(|_| io::Error::other("NPAK file lock poisoned"))?;
                let mut remaining = buf;
                let mut cursor = offset;
                while !remaining.is_empty() {
                    match file.seek_read(remaining, cursor) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "unexpected EOF reading NPAK file",
                            ));
                        }
                        Ok(read) => {
                            remaining = &mut remaining[read..];
                            cursor = cursor.checked_add(read as u64).ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "NPAK file offset overflow",
                                )
                            })?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            }
        }
    }
}

#[cfg(any(unix, windows))]
struct NpakProductSlice {
    backing: Backing,
    base_offset: u64,
    len: u64,
}

#[cfg(any(unix, windows))]
impl nara_core::PositionalRead for NpakProductSlice {
    fn byte_len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let _end = offset
            .checked_add(buf.len() as u64)
            .filter(|&end| end <= self.len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "range exceeds NPAK product slice",
                )
            })?;
        let physical = self.base_offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "NPAK slice offset overflow")
        })?;
        self.backing.read_exact_at(physical, buf)
    }
}

#[derive(Clone)]
struct MemoryProductSlice {
    bytes: Arc<[u8]>,
    start: usize,
    len: usize,
}

impl AsRef<[u8]> for MemoryProductSlice {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[self.start..self.start + self.len]
    }
}

impl nara_core::PositionalRead for MemoryProductSlice {
    fn byte_len(&self) -> u64 {
        self.len as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let rel_start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "offset exceeds usize"))?;
        let rel_end = rel_start
            .checked_add(buf.len())
            .filter(|&end| end <= self.len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "range exceeds NPAK memory product slice",
                )
            })?;
        buf.copy_from_slice(&self.as_ref()[rel_start..rel_end]);
        Ok(())
    }
}

impl nara_core::ReopenableBytes for MemoryProductSlice {
    fn byte_len(&self) -> u64 {
        self.len as u64
    }

    fn open_reader(&self) -> io::Result<Box<dyn nara_core::SeekableRead>> {
        Ok(Box::new(Cursor::new(self.clone())))
    }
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
        Self::from_file(nara_core::vfs::open_regular(path.as_ref())?)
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
        let (entries, path_bytes) = read_toc(&mut reader, metadata.len(), None)?;
        let paths = paths::read(&mut reader, path_bytes, &entries, true)?;
        #[cfg(unix)]
        let backing = Backing::File(Arc::new(file));
        #[cfg(windows)]
        let backing = Backing::File(Arc::new(Mutex::new(file)));
        Ok(Self {
            entries,
            paths,
            backing,
        })
    }

    /// Opens a shared immutable memory buffer with the same validation as a file.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, NpakError> {
        let bytes = bytes.into();
        let mut reader = Cursor::new(bytes.as_ref());
        let (entries, path_bytes) = read_toc(&mut reader, bytes.len() as u64, None)?;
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

    pub fn resolve_path_str(&self, path: &str) -> Option<AssetId> {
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

    /// Returns `(uncompressed_len, compression)` for an exact product without reading its payload.
    #[must_use]
    pub fn product_byte_len(&self, product: AssetProductRef) -> Option<(u64, NpakCompression)> {
        self.entry_product(product)
            .map(|entry| (entry.uncompressed_len, entry.compression))
    }

    /// Reads an exact sub-range `[offset, offset + len)` of an uncompressed product without
    /// fetching or decompressing the whole entry.
    ///
    /// Returns `Ok(None)` when the product is outer-compressed (`Lz4` or `Zstd`), allowing
    /// callers to fall back cleanly to a full read. Returns `Err(NotFound)` if absent.
    pub fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(entry) = self.entry_product(product) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("NPAK does not contain product '{product}'"),
            ));
        };
        if entry.compression != NpakCompression::None {
            return Ok(None);
        }
        let _end = offset
            .checked_add(len as u64)
            .filter(|&end| end <= entry.stored_len)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "range exceeds NPAK entry bounds",
                )
            })?;
        let physical = entry.offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "NPAK entry offset overflow")
        })?;
        let mut bytes = Vec::new();
        resize_bytes(&mut bytes, len)
            .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
        if len > 0 {
            self.backing.read_exact_at(physical, &mut bytes)?;
        }
        Ok(Some(bytes))
    }

    /// Opens a reopenable byte-stream factory over an uncompressed product entry.
    ///
    /// Returns `Ok(None)` when the product is outer-compressed (`Lz4` or `Zstd`).
    pub fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn nara_core::ReopenableBytes>>> {
        let Some(entry) = self.entry_product(product) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("NPAK does not contain product '{product}'"),
            ));
        };
        if entry.compression != NpakCompression::None {
            return Ok(None);
        }
        match &self.backing {
            Backing::Memory(bytes) => Ok(Some(Arc::new(MemoryProductSlice {
                bytes: Arc::clone(bytes),
                start: entry.offset as usize,
                len: entry.stored_len as usize,
            }))),
            #[cfg(any(unix, windows))]
            Backing::File(_) => Ok(Some(Arc::new(nara_core::PositionalBytes::new(Arc::new(
                NpakProductSlice {
                    backing: self.backing.clone(),
                    base_offset: entry.offset,
                    len: entry.stored_len,
                },
            ))))),
        }
    }

    /// Opens a direct positional reader over an uncompressed product entry.
    ///
    /// Returns `Ok(None)` when the product is outer-compressed (`Lz4` or `Zstd`).
    pub fn open_product_positional(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn nara_core::PositionalRead>>> {
        let Some(entry) = self.entry_product(product) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("NPAK does not contain product '{product}'"),
            ));
        };
        if entry.compression != NpakCompression::None {
            return Ok(None);
        }
        match &self.backing {
            Backing::Memory(bytes) => Ok(Some(Arc::new(MemoryProductSlice {
                bytes: Arc::clone(bytes),
                start: entry.offset as usize,
                len: entry.stored_len as usize,
            }))),
            #[cfg(any(unix, windows))]
            Backing::File(_) => Ok(Some(Arc::new(NpakProductSlice {
                backing: self.backing.clone(),
                base_offset: entry.offset,
                len: entry.stored_len,
            }))),
        }
    }

    fn read_entry(&self, entry: &NpakEntry) -> Result<Vec<u8>, NpakError> {
        let stored_len = entry.stored_len as usize;
        let encoded = match &self.backing {
            Backing::Memory(bytes) => {
                let start = entry.offset as usize;
                Cow::Borrowed(&bytes[start..start + stored_len])
            }
            #[cfg(any(unix, windows))]
            Backing::File(_) => {
                let mut bytes = Vec::new();
                resize_bytes(&mut bytes, stored_len)?;
                if stored_len > 0 {
                    self.backing.read_exact_at(entry.offset, &mut bytes)?;
                }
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
fn staged_entries(bytes: &[u8], count: usize) -> Result<Vec<NpakEntry>, NpakError> {
    let mut reader = Cursor::new(bytes);
    let (entries, path_bytes) = read_toc(&mut reader, bytes.len() as u64, Some(count))?;
    paths::read(&mut reader, path_bytes, &entries, false)?;
    Ok(entries)
}

/// Staged readers validate and discard path rows while retaining at most two path strings.
#[cfg(feature = "runtime")]
pub const STAGED_DIRECTORY_SCRATCH_BYTES: usize = 2 * paths::MAX_PATH_BYTES;

#[cfg(feature = "runtime")]
fn decode_staged(bytes: &[u8], entry: &NpakEntry) -> Result<Vec<u8>, NpakError> {
    decode_entry(Cow::Borrowed(staged_payload(bytes, entry)), entry)
}

#[cfg(feature = "runtime")]
fn staged_decode_workspace(bytes: &[u8], entry: &NpakEntry) -> Result<usize, NpakError> {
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
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>> {
        let entry = self.entry_at_path(path)?;
        self.read_entry(entry).map_err(|error| match error {
            NpakError::Io(error) => error,
            error @ NpakError::Capacity(_) => io::Error::new(io::ErrorKind::OutOfMemory, error),
            error => io::Error::new(io::ErrorKind::InvalidData, error),
        })
    }

    fn exists(&self, path: &VfsPath) -> bool {
        path == &VfsPath::ROOT || self.entry_at_path(path).is_ok()
    }

    fn list_dir(&self, dir: &VfsPath) -> io::Result<Vec<VfsPath>> {
        if dir != &VfsPath::ROOT {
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
    fn entry_at_path(&self, path: &VfsPath) -> io::Result<&NpakEntry> {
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
            .entry_product(AssetProductRef::new(id, product))
            .ok_or(io::ErrorKind::NotFound)?;
        if child {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(entry)
    }
}

fn read_toc(
    reader: &mut (impl Read + Seek),
    len: u64,
    expected_count: Option<usize>,
) -> Result<(Vec<NpakEntry>, u64), NpakError> {
    let header = read_array::<HEADER_BYTES>(reader)?;
    let mut header = ByteReader::new(&header);
    let truncated = |_| NpakError::InvalidHeader("truncated header");
    header
        .expect_header(MAGIC, NPAK_VERSION)
        .map_err(|error| match error {
            WireError::UnsupportedVersion(version) => NpakError::UnsupportedVersion(version),
            WireError::InvalidMagic => NpakError::InvalidHeader("incorrect magic"),
            error => truncated(error),
        })?;
    let count = header.u32().map_err(truncated)? as usize;
    if expected_count.is_some_and(|expected| expected != count) {
        return Err(NpakError::InvalidHeader(
            "entry count differs from the build manifest",
        ));
    }
    if count > MAX_NPAK_ENTRIES {
        return Err(NpakError::TooManyEntries { count });
    }
    let toc_offset = header.u64().map_err(truncated)?;
    let toc_len = header.u64().map_err(truncated)?;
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
        let mut row = ByteReader::new(&row);
        let truncated = |_| invalid("truncated entry");
        let key = row.array().map_err(truncated)?;
        let reference =
            AssetProductRef::from_bytes(key).map_err(|_| invalid("invalid product key"))?;
        if previous_key.is_some_and(|previous| previous >= key) {
            return Err(invalid("product keys must be strictly increasing"));
        }
        let kind = NpakEntryKind::from_wire(row.u64().map_err(truncated)?)
            .ok_or_else(|| invalid("unknown entry kind"))?;
        let offset = row.u64().map_err(truncated)?;
        let stored_len = row.u64().map_err(truncated)?;
        let uncompressed_len = row.u64().map_err(truncated)?;
        if stored_len > MAX_NPAK_ENTRY_BYTES as u64 || uncompressed_len > product_limit(kind) as u64
        {
            return Err(NpakError::EntryTooLarge { reference });
        }
        let compression = NpakCompression::from_wire(row.u32().map_err(truncated)?)
            .ok_or_else(|| invalid("unknown compression"))?;
        if kind == NpakEntryKind::Video && compression != NpakCompression::None {
            return Err(invalid("compressed video"));
        }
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

fn resize_bytes(bytes: &mut Vec<u8>, len: usize) -> Result<(), TryReserveError> {
    bytes.try_reserve_exact(len.saturating_sub(bytes.len()))?;
    bytes.resize(len, 0);
    Ok(())
}

#[test]
fn lz4_rejects_corrupt_and_truncated_blocks() {
    let block = lz4_flex::block::compress(&[3; 4096]);
    let corrupt = vec![0xff; block.len()];
    for bytes in [&block[..block.len() - 1], &corrupt[..]] {
        let entry = NpakEntry {
            id: "0193a100-1111-7000-8000-000000000701".parse().unwrap(),
            product: ImportedProductId::PRIMARY,
            kind: NpakEntryKind::Raw,
            offset: 0,
            stored_len: bytes.len() as u64,
            uncompressed_len: 4096,
            compression: NpakCompression::Lz4,
        };
        assert!(matches!(
            decode_entry(Cow::Borrowed(bytes), &entry),
            Err(NpakError::Decompress { reference, .. }) if reference == entry.reference()
        ));
    }
}

#[cfg(all(test, feature = "write", any(unix, windows)))]
mod positional_tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::Barrier;

    fn prod(index: u128) -> AssetProductRef {
        AssetProductRef::primary(format!("{index:032x}").parse().unwrap())
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i.wrapping_mul(31) ^ (i >> 7)) as u8))
            .collect()
    }

    #[test]
    fn concurrent_mixed_reads_on_single_file_npak_stay_bit_identical() {
        // Own just one exclusive file. Cleanup also runs if a reader assertion unwinds.
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                if let Err(error) = std::fs::remove_file(&self.0)
                    && !std::thread::panicking()
                {
                    panic!("failed to remove NPAK fixture: {error}");
                }
            }
        }
        let path = std::env::temp_dir().join(format!(
            "nara-{}.npak",
            nara_core::identity::try_uuid_v7().unwrap()
        ));
        let (fixture, mut file) = {
            let file = std::fs::File::create_new(&path).unwrap();
            (Fixture(path), file)
        };

        let audio_a = pattern(0x11, 256 * 1024);
        let audio_b = pattern(0x57, 256 * 1024);
        let mip_tex = pattern(0xA3, 192 * 1024);
        let raw_whole = pattern(0x3D, 64 * 1024);
        let lz4_whole: Vec<u8> = (0..64 * 1024).map(|i| ((i / 17) % 23) as u8).collect();

        write_npak(
            &mut file,
            &[
                NpakInput::for_product(
                    prod(1),
                    NpakEntryKind::Audio,
                    &audio_a,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    prod(2),
                    NpakEntryKind::Audio,
                    &audio_b,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    prod(3),
                    NpakEntryKind::Image,
                    &mip_tex,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    prod(4),
                    NpakEntryKind::Raw,
                    &raw_whole,
                    NpakCompression::None,
                ),
                NpakInput::for_product(
                    prod(5),
                    NpakEntryKind::Raw,
                    &lz4_whole,
                    NpakCompression::Lz4,
                ),
            ],
        )
        .unwrap();
        drop(file);

        let archive = Arc::new(NpakArchive::open(&fixture.0).unwrap());

        // Compressed entry must return Ok(None) for range/slice reads while uncompressed returns Some.
        assert_eq!(
            archive.product_byte_len(prod(5)),
            Some((lz4_whole.len() as u64, NpakCompression::Lz4))
        );
        assert!(
            archive
                .read_product_range(prod(5), 0, 16)
                .unwrap()
                .is_none()
        );
        assert!(archive.open_product_slice(prod(5)).unwrap().is_none());
        assert!(archive.open_product_positional(prod(5)).unwrap().is_none());
        assert_eq!(
            archive
                .read_product_range(prod(999), 0, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            archive
                .read_product_range(prod(3), mip_tex.len() as u64, 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            archive
                .read_product_range(prod(3), u64::MAX - 4, 8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );

        let slice_a = archive.open_product_slice(prod(1)).unwrap().unwrap();
        let slice_b = archive.open_product_slice(prod(2)).unwrap().unwrap();
        let barrier = Arc::new(Barrier::new(5));

        std::thread::scope(|scope| {
            // Thread 1: audio-style sequential + seek reader on product 1.
            let b = Arc::clone(&barrier);
            let s = Arc::clone(&slice_a);
            let expected = &audio_a;
            scope.spawn(move || {
                b.wait();
                for round in 0..8 {
                    let mut reader = s.open_reader().unwrap();
                    let mut out = Vec::with_capacity(expected.len());
                    let mut chunk = [0u8; 4093];
                    loop {
                        let n = reader.read(&mut chunk).unwrap();
                        if n == 0 {
                            break;
                        }
                        out.extend_from_slice(&chunk[..n]);
                    }
                    assert_eq!(out.as_slice(), expected.as_slice());
                    // Seek backwards and verify sub-chunk.
                    let seek_off = (round * 13_107) % (expected.len() - 512);
                    assert_eq!(
                        reader.seek(SeekFrom::Start(seek_off as u64)).unwrap(),
                        seek_off as u64
                    );
                    let mut verify = [0u8; 512];
                    reader.read_exact(&mut verify).unwrap();
                    assert_eq!(&verify[..], &expected[seek_off..seek_off + 512]);
                }
            });

            // Thread 2: concurrent audio-style reader on product 2 (reverse-chunked + End seeks).
            let b = Arc::clone(&barrier);
            let s = Arc::clone(&slice_b);
            let expected = &audio_b;
            scope.spawn(move || {
                b.wait();
                for round in 0..8 {
                    let mut reader = s.open_reader().unwrap();
                    let tail_len = 8192 + (round * 137);
                    let pos = reader.seek(SeekFrom::End(-(tail_len as i64))).unwrap();
                    assert_eq!(pos, (expected.len() - tail_len) as u64);
                    let mut tail = vec![0u8; tail_len];
                    reader.read_exact(&mut tail).unwrap();
                    assert_eq!(tail.as_slice(), &expected[expected.len() - tail_len..]);
                    reader.seek(SeekFrom::Start(0)).unwrap();
                    let mut full = Vec::new();
                    reader.read_to_end(&mut full).unwrap();
                    assert_eq!(full.as_slice(), expected.as_slice());
                }
            });

            // Thread 3: mip-style range reads on product 3.
            let b = Arc::clone(&barrier);
            let a = Arc::clone(&archive);
            let expected = &mip_tex;
            scope.spawn(move || {
                b.wait();
                for step in 0..128 {
                    let offset = (step * 1_489) % (expected.len() - 2_048);
                    let len = 280 + ((step * 313) % 1_700);
                    let got = a
                        .read_product_range(prod(3), offset as u64, len)
                        .unwrap()
                        .unwrap();
                    assert_eq!(got.as_slice(), &expected[offset..offset + len]);
                }
            });

            // Thread 4: raw whole-entry reads + VFS read_bytes on product 4.
            let b = Arc::clone(&barrier);
            let a = Arc::clone(&archive);
            let expected = &raw_whole;
            scope.spawn(move || {
                b.wait();
                let vfs_path = asset_product_path(prod(4));
                for step in 0..32 {
                    let got = if step % 2 == 0 {
                        a.read_product(prod(4)).unwrap()
                    } else {
                        a.read_bytes(&vfs_path).unwrap()
                    };
                    assert_eq!(got.as_slice(), expected.as_slice());
                }
            });

            // Thread 5: LZ4 compressed whole-entry reads on product 5.
            let b = Arc::clone(&barrier);
            let a = Arc::clone(&archive);
            let expected = &lz4_whole;
            scope.spawn(move || {
                b.wait();
                for _ in 0..32 {
                    let got = a.read_product(prod(5)).unwrap();
                    assert_eq!(got.as_slice(), expected.as_slice());
                }
            });
        });

        drop(slice_a);
        drop(slice_b);
        drop(archive);
        drop(fixture);
    }
}
