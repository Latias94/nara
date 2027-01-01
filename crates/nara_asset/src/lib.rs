//! Typed asset stores, runtime loading and the unified asset API.
//!
//! Standalone tools can use `nara_asset_core` and `nara_asset_npak` directly to avoid payload codecs.
#[cfg(all(feature = "heightfield-import", any(unix, windows)))]
pub use nara_asset_authoring::cook;
#[cfg(all(feature = "authoring", feature = "runtime", any(unix, windows)))]
use nara_asset_authoring::importer;
#[cfg(all(feature = "authoring", feature = "cooked-portable", any(unix, windows)))]
pub use nara_asset_authoring::register_raw_importer;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use nara_asset_authoring::transaction;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use nara_asset_authoring::{AssetReferenceResolver, ProjectAssetDatabase};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use nara_asset_authoring::{
    AssetScanError, AssetScanMode, AssetScanOptions, AssetScanReport, ImportDependencyIo,
};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use nara_asset_formats::authoring::importer::project_dependencies::DependencyManifest;
#[cfg(feature = "authoring")]
pub use nara_asset_formats::authoring::{
    AssetImporter, AssetMeta, AssetMetaError, AssetRecord, ImportContext, ImportError,
    ImportedBundle, ImportedProduct, ImporterRegistry, MAX_META_BYTES, authoring_refs,
    import_settings_serde, parse_authoring_ron,
};
#[cfg(all(feature = "authoring", not(any(unix, windows))))]
pub use nara_asset_formats::authoring::{AssetReferenceResolver, ProjectAssetDatabase};

pub use nara_asset_core::{
    Asset, AssetDatabaseError, AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind,
    AssetError, AssetEvent, AssetEventKind, AssetEvents, AssetHandleId, AssetId, AssetLease,
    AssetLeaseRegistry, AssetPath, AssetPathError, AssetPathScope, AssetProductIdentityError,
    AssetProductRef, AssetRef, AssetRefError, AssetRefExportPolicy, AssetReferenceDemand,
    AssetResidencyEntry, AssetResidencyPolicy, AssetResidencyStats, AssetSlotRevision,
    AssetSourceKind, AssetSourcePath, AssetState, AssetStateError, AssetVersion, Assets,
    CUSTOM_TAG_BIT, CustomEntryKindError, Handle, ImportedProductId, LoadState, NpakEntryKind,
    ProductCompression, allocate_anonymous_handle, classification::*, dependency, texture::*,
};
#[cfg(feature = "runtime")]
pub use nara_asset_core::{
    AssetDependencyImportance, AssetSetAttempt, AssetSetBlockingPath, AssetSetBlockingReason,
    AssetSetDependencyFilter, AssetSetRequest, AssetSetStatus,
};
#[cfg(not(feature = "authoring"))]
pub use nara_asset_core::{
    AssetRecord, AssetReferenceResolver, ProjectAssetDatabase, authoring_refs,
};
pub use nara_asset_formats::bmfont;
pub use nara_asset_formats::{
    AlphaMode, AssetResolution, AssetResolutionState, AssetSlot, BlendMode, CookedSpine2d,
    CookedSpineError, CookedSpinePage, RenderImage2d, TextureRef,
};
#[cfg(feature = "cooked-portable")]
pub use nara_asset_npak::cooked;
#[cfg(feature = "runtime")]
mod asset_set;
#[cfg(feature = "runtime")]
pub use asset_set::{AssetSetLease, AssetSetTracker};
#[cfg(feature = "runtime")]
mod asset_slot;
#[cfg(feature = "runtime")]
pub use asset_slot::{AssetResolver, AssetSnapshots};
mod product;
pub use product::{ResolveProduct, ResolveProductError};
mod reference;
pub use reference::AssetRefExt;
mod server;
pub use server::AssetServer;
#[cfg(feature = "runtime")]
pub type AssetStates = nara_asset_core::AssetStateTable<AssetLoadError>;
#[cfg(not(feature = "runtime"))]
pub use nara_asset_core::AssetStates;
mod residency;
pub use residency::AssetResidencyTracker;
#[cfg(feature = "runtime")]
pub use residency::MemoryLedgerResource;
pub mod convex_hull;
pub mod fret;
pub mod heightfield;
pub mod image;
pub mod model;
pub mod tilemap;
pub use nara_asset_formats::video;
#[cfg(feature = "runtime")]
pub use nara_ecs::World as AssetWorld;
pub use tilemap::{HexAxial, TileCoord, TileGridProjection2d, TileStaggerAxis, TileStaggerIndex};
#[cfg(feature = "runtime")]
mod video_asset;
pub use model::{export_mesh_to_glb, export_scene_to_glb};
pub use nara_asset_formats::{vfx, vfx::*};
#[cfg(feature = "runtime")]
pub use video_asset::{VideoAsset, VideoAssetLoader, VideoReader};
#[cfg(feature = "runtime")]
mod plugin;
#[cfg(feature = "runtime")]
mod runtime;
pub mod source;
#[cfg(feature = "runtime")]
pub mod sync;
#[cfg(any(unix, windows))]
pub use source::fetcher::DiskAssetFetcher;
pub use source::fetcher::{AssetFetchError, AssetFetcher, MemoryAssetFetcher};
/// Browser binding tools used by segmented game entry points.
#[cfg(all(
    feature = "cooked-portable",
    target_arch = "wasm32",
    target_os = "unknown"
))]
pub mod web {
    pub use js_sys::futures as wasm_bindgen_futures;
    pub use wasm_bindgen;
}
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub mod watch;

#[cfg(feature = "authoring")]
pub use authoring_refs::extract_structured_ron_refs;
pub use authoring_refs::{
    AuthoringDocKey, AuthoringDocRecord, AuthoringRefEdge, AuthoringRefKind, AuthoringRefTarget,
    AuthoringReferenceGraph, MoveImpactReport,
};
pub use heightfield::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
#[cfg(feature = "authoring")]
pub use heightfield::{
    HeightfieldSource, HeightfieldSourceData, HeightfieldSourceError, MAX_HEIGHTFIELD_SOURCE_BYTES,
};
#[cfg(feature = "runtime")]
pub use plugin::{
    ASSET_PLUGIN_DECLARATION, ASSET_PLUGIN_ID, AddAssetError, AssetBatch, AssetPlugin, AssetStore,
    add_asset, add_asset_product, publish_product_if_missing,
};
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use runtime::AssetPrefetches;
#[cfg(feature = "runtime")]
pub use runtime::{
    AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoadSet, AssetLoader, AssetLoaderRegistry,
    AssetRequest, AssetRequestError, AssetRequestId, AssetRequestProgress, AssetRequestStatus,
    AssetRequests, IoLimits, IoPriority, IoSchedulerStats, PreparedAsset, evict_runtime_asset,
    is_runtime_asset_resident, load_asset_product_sync, load_asset_sync, load_dependency_sync,
    load_product_dependency_sync, prepare_asset, prepare_asset_product, reload_asset_product_sync,
    runtime_asset_slot_revision, runtime_assets_ready, set_runtime_asset_source,
};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub use runtime::{
    AssetReloaded, ProjectReloadBatch, ProjectReloadCommit, ProjectReloadConsumer,
    ProjectReloadValidation,
};
#[cfg(feature = "runtime")]
pub use source::{
    AssetResidency, GpuStagingLease, ProductSnapshot, ProductSnapshotResolution,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
};
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use source::{
    RuntimeAssetRequest, SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend, SharedProductBytes,
};
/// Immutable runtime view over a base release and prioritized distribution patches.
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub struct OverlayAssetBackend {
    base_build_id: [u8; 32],
    base: RuntimeAssetSource,
    patches: Vec<OverlayLayer>,
}

#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
struct OverlayLayer {
    policy: cooked::PatchPolicy,
    tombstones: cooked::TombstoneSet,
    source: RuntimeAssetSource,
}

/// Common asset types and the loading and authoring APIs enabled by the selected features.
pub mod prelude {
    #[cfg(feature = "cooked-portable")]
    pub use crate::cooked::NpakArchive;
    #[cfg(feature = "runtime")]
    pub use crate::{
        AddAssetError, AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoader, AssetPlugin,
        AssetRequest, AssetRequestError, AssetRequestId, AssetRequestProgress, AssetRequestStatus,
        AssetRequests, AssetStore, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetSource,
        add_asset, add_asset_product, load_asset_product_sync, load_asset_sync,
        publish_product_if_missing,
    };
    pub use crate::{
        Asset, AssetError, AssetEvent, AssetEventKind, AssetEvents, AssetId, AssetPath,
        AssetPathScope, AssetProductRef, AssetRef, AssetRefExt, AssetReferenceDemand,
        AssetResidencyPolicy, AssetResidencyStats, AssetResidencyTracker, AssetServer,
        AssetSourcePath, AssetStates, Assets, Handle, ImportedProductId, LoadState, NpakEntryKind,
    };
    #[cfg(feature = "authoring")]
    pub use crate::{
        AssetImporter, AssetMeta, ImportContext, ImporterRegistry, ProjectAssetDatabase,
    };
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    pub use crate::{AssetScanError, AssetScanMode, AssetScanOptions, AssetScanReport};
}
