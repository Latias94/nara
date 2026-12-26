//! Stable asset IDs in a flat virtual byte source.
pub mod fetcher;
pub use nara_asset_core::source::*;
#[cfg(all(not(feature = "authoring"), any(unix, windows)))]
pub type ProjectAssetSource<'a> = nara_asset_core::source::IndexedAssetSource<'a, ()>;
#[cfg(all(feature = "authoring", feature = "runtime", any(unix, windows)))]
pub(crate) use nara_asset_authoring::source::open_indexed_source;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use nara_asset_authoring::source::{
    LinkedSourceEntry, ProjectAssetSource, SourceDirectory, SourceDirectoryEntry, StagedSourceFile,
    same_file,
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
pub(crate) use runtime::ProjectImportInputs;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use runtime::ProjectInput;
#[cfg(feature = "runtime")]
pub use runtime::{
    AssetResidency, GpuStagingLease, ProductSnapshot, ProductSnapshotResolution,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use runtime::{ImportPayload, ProjectImport};
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use runtime::{
    RuntimeAssetRequest, SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend, SharedProductBytes,
};
