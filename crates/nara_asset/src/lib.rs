//! Typed asset handles and stores, code-first loading, and authored asset references.

mod alpha;
#[cfg(feature = "runtime")]
mod asset_set;
mod asset_slot;
mod assets;
pub mod authoring_refs;
mod classification;
pub mod convex_hull;
#[cfg(any(feature = "cook", feature = "heightfield-import"))]
pub mod cook;
#[cfg(feature = "cooked-portable")]
pub mod cooked;
mod database;
pub mod dependency;
pub mod fret;
pub mod heightfield;
mod identity;
pub mod image;
#[cfg(feature = "authoring")]
mod importer;
mod kind;
mod load_state;
#[cfg(feature = "authoring")]
mod meta;
/// Decodes RON used by project authoring tools and importer settings.
#[cfg(feature = "authoring")]
pub use ron::from_str as parse_authoring_ron;
pub mod model;
pub use model::{export_mesh_to_glb, export_scene_to_glb};
#[cfg(feature = "runtime")]
mod plugin;
mod reference;
mod residency;
mod revision;
pub use residency::{
    AssetResidencyEntry, AssetResidencyPolicy, AssetResidencyStats, AssetResidencyTracker,
};
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(all(feature = "authoring", any(unix, windows)))]
mod scan;
mod server;
pub mod source;
#[cfg(any(unix, windows))]
pub use source::fetcher::DiskAssetFetcher;
pub use source::fetcher::{AssetFetchError, AssetFetcher, MemoryAssetFetcher};
mod texture_ref;
pub mod tilemap;
#[cfg(feature = "cooked-portable")]
mod zstd_frame;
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

pub use alpha::{AlphaMode, BlendMode};
#[cfg(feature = "runtime")]
pub use asset_set::{
    AssetDependencyImportance, AssetSetAttempt, AssetSetBlockingPath, AssetSetBlockingReason,
    AssetSetDependencyFilter, AssetSetLease, AssetSetRequest, AssetSetStatus, AssetSetTracker,
};
pub use asset_slot::{AssetResolution, AssetResolutionState, AssetSlot};
#[cfg(feature = "runtime")]
pub use asset_slot::{AssetResolver, AssetSnapshots};
pub use assets::{Asset, AssetSlotRevision, Assets, Handle, allocate_anonymous_handle};
#[cfg(feature = "authoring")]
pub use authoring_refs::extract_structured_ron_refs;
pub use authoring_refs::{
    AuthoringDocKey, AuthoringDocRecord, AuthoringRefEdge, AuthoringRefKind, AuthoringRefTarget,
    AuthoringReferenceGraph, MoveImpactReport,
};
pub use classification::*;
pub use database::{
    AssetDatabaseError, AssetRecord, AssetReferenceResolver, AssetSourceKind, ProjectAssetDatabase,
};
pub use dependency::{
    AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind, AssetLease, AssetLeaseRegistry,
};
pub use heightfield::{Heightfield3dAsset, Heightfield3dLoader, HeightfieldError};
#[cfg(feature = "authoring")]
pub use heightfield::{
    HeightfieldSource, HeightfieldSourceData, HeightfieldSourceError, MAX_HEIGHTFIELD_SOURCE_BYTES,
};
pub use identity::AssetHandleId;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use importer::ImportDependencyIo;
#[cfg(all(feature = "authoring", feature = "cooked-portable", any(unix, windows)))]
pub use importer::register_raw_importer;
#[cfg(feature = "authoring")]
pub use importer::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
};
pub use kind::{CUSTOM_TAG_BIT, CustomEntryKindError, NpakEntryKind, ProductCompression};
pub use load_state::{
    AssetEvent, AssetEventKind, AssetEvents, AssetState, AssetStateError, AssetStates,
    AssetVersion, LoadState,
};
#[cfg(feature = "authoring")]
pub use meta::{AssetMeta, AssetMetaError};
pub use nara_core::source::{
    AssetId, AssetPath, AssetPathError, AssetPathScope, AssetProductIdentityError, AssetProductRef,
    AssetRef, AssetReferenceDemand, AssetSourcePath, ImportedProductId,
};
#[cfg(feature = "runtime")]
pub use plugin::{
    ASSET_PLUGIN_DECLARATION, ASSET_PLUGIN_ID, AddAssetError, AssetBatch, AssetPlugin, AssetStore,
    add_asset,
};
pub use reference::{AssetRefError, AssetRefExportPolicy, AssetRefExt};
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use runtime::AssetPrefetches;
#[cfg(feature = "runtime")]
pub use runtime::{
    AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoadSet, AssetLoader, AssetLoaderRegistry,
    AssetRequest, AssetRequestError, AssetRequestId, AssetRequestProgress, AssetRequestStatus,
    AssetRequests, PreparedAsset, evict_runtime_asset, is_runtime_asset_resident,
    load_asset_product_sync, load_asset_sync, load_dependency_sync, load_product_dependency_sync,
    prepare_asset, prepare_asset_product, reload_asset_product_sync, runtime_asset_slot_revision,
    set_runtime_asset_source,
};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub use runtime::{
    AssetReloaded, ProjectReloadBatch, ProjectReloadCommit, ProjectReloadConsumer,
    ProjectReloadValidation,
};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use scan::{AssetScanError, AssetScanMode, AssetScanOptions, AssetScanReport};
/// Serde derives and visitors for types read by [`ImportContext::settings`].
#[cfg(feature = "authoring")]
pub use serde as import_settings_serde;
pub use server::{AssetError, AssetServer};
#[cfg(feature = "runtime")]
pub use source::{
    AssetResidency, GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource,
};
#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
pub use source::{
    RuntimeAssetRequest, SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
};
pub use texture_ref::{RenderImage2d, TextureRef};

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
        add_asset, load_asset_product_sync, load_asset_sync,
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

#[cfg(test)]
#[path = "../tests/unit/asset_core.rs"]
mod tests;
