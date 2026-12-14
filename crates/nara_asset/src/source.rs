//! Stable asset IDs in a flat virtual byte source.

mod native_path;
pub use native_path::{join_native_path, strip_verbatim_prefix};

use std::io;

pub use nara_core::vfs::MemoryAssetSource;
use nara_core::{
    AssetId,
    vfs::{AssetSource, VfsPath},
};

#[cfg(all(any(feature = "authoring", feature = "hot-reload"), any(unix, windows)))]
pub(crate) const ASSET_IGNORE_FILENAME: &str = ".naraignore";

/// Returns the canonical lower-case, hyphenated UUID path at the source root.
#[must_use]
pub fn asset_id_path(id: AssetId) -> VfsPath {
    VfsPath::new(id.to_string()).expect("a UUID is a portable filename")
}

/// Returns a flat virtual filename for an imported product.
#[must_use]
pub fn asset_product_path(reference: crate::AssetProductRef) -> VfsPath {
    match reference.product().as_subproduct() {
        Some(product) => VfsPath::new(format!("{}.{product}", reference.source_id()))
            .expect("two UUIDs are a portable filename"),
        None => asset_id_path(reference.source_id()),
    }
}

/// Reads an asset by stable ID using a directory, archive, or memory source.
pub fn read_asset(source: &dyn AssetSource, id: AssetId) -> io::Result<Vec<u8>> {
    source.read_bytes(&asset_id_path(id))
}

/// Computes the BLAKE3 digest of the exact source bytes.
#[must_use]
pub fn content_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

#[cfg(any(unix, windows))]
pub(crate) fn lookup_id<T>(
    path: &VfsPath,
    lookup: impl FnOnce(AssetId) -> Option<T>,
) -> io::Result<T> {
    let path = path.as_str();
    if path.is_empty() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    let (name, child) = path
        .split_once('/')
        .map_or((path, false), |(name, _)| (name, true));
    let id: AssetId = name.parse().map_err(|_| io::ErrorKind::NotFound)?;
    if id.as_uuid().hyphenated().encode_lower(&mut [0; 36]) != name {
        return Err(io::ErrorKind::NotFound.into());
    }
    let entry = lookup(id).ok_or(io::ErrorKind::NotFound)?;
    if child {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(entry)
}

#[cfg(any(unix, windows))]
pub(crate) fn check_root_dir<T>(
    path: &VfsPath,
    lookup: impl FnOnce(AssetId) -> Option<T>,
) -> io::Result<()> {
    if path == &VfsPath::ROOT {
        return Ok(());
    }
    lookup_id(path, lookup)?;
    Err(io::ErrorKind::NotADirectory.into())
}

#[cfg(any(unix, windows))]
mod project;
#[cfg(any(unix, windows))]
pub use project::ProjectAssetSource;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub(crate) use project::{ReadMetaError, open_indexed_source, read_bounded, read_meta};

#[cfg(all(feature = "authoring", any(unix, windows)))]
pub(crate) mod directory;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use directory::{
    LinkedSourceEntry, SourceDirectory, SourceDirectoryEntry, StagedSourceFile, same_file,
};

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(all(
    feature = "authoring",
    feature = "hot-reload",
    feature = "tasks",
    any(unix, windows)
))]
pub(crate) use runtime::ProjectCatalogueUpdate;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use runtime::ProjectImport;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use runtime::ProjectImportInputs;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use runtime::ProjectInput;
#[cfg(feature = "runtime")]
pub use runtime::{
    AssetResidency, GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource,
};
#[cfg(all(feature = "runtime", feature = "cooked"))]
pub use runtime::{
    RuntimeAssetRequest, SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
};
