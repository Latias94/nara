//! Typed asset handles and stores, code-first loading, and authored asset references.

mod assets;
mod classification;
pub mod convex_hull;
#[cfg(any(feature = "cook", feature = "heightfield-import"))]
pub mod cook;
#[cfg(feature = "cooked")]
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
mod product_identity;
mod reference;
mod revision;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(all(feature = "authoring", any(unix, windows)))]
mod scan;
mod server;
pub mod source;
pub mod tilemap;
/// Browser binding tools used by segmented game entry points.
#[cfg(all(feature = "cooked", target_arch = "wasm32", target_os = "unknown"))]
pub mod web {
    pub use js_sys::futures as wasm_bindgen_futures;
    pub use wasm_bindgen;
}
#[cfg(all(feature = "hot-reload", any(unix, windows)))]
pub mod watch;

use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

pub use assets::{Asset, AssetSlotRevision, Assets, Handle, allocate_anonymous_handle};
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
pub use identity::{AssetHandleId, AssetPath, AssetPathScope, AssetRef};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use importer::ImportDependencyIo;
#[cfg(all(feature = "authoring", feature = "cooked", any(unix, windows)))]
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
    AssetPathError, AssetSourcePath, StableAssetId, StableAssetIdError,
    StableAssetIdGenerationError,
};
#[cfg(feature = "runtime")]
pub use plugin::{
    ASSET_PLUGIN_DECLARATION, ASSET_PLUGIN_ID, AddAssetError, AssetPlugin, AssetStore, add_asset,
};
pub use product_identity::{AssetProductIdentityError, AssetProductRef, ImportedProductId};
pub use reference::AssetReferenceDemand;
#[cfg(feature = "runtime")]
pub use runtime::{
    AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoadSet, AssetLoader, AssetLoaderRegistry,
    PreparedAsset, evict_runtime_asset, is_runtime_asset_resident, load_asset_product_sync,
    load_asset_sync, load_dependency_sync, load_product_dependency_sync, prepare_asset,
    prepare_asset_product, reload_asset_product_sync, runtime_asset_slot_revision,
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
    GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
};
#[cfg(all(feature = "runtime", feature = "cooked"))]
pub use source::{
    RuntimeAssetRequest, SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
};

/// Common asset types and the loading and authoring APIs enabled by the selected features.
pub mod prelude {
    pub use nara_core::AssetId;

    #[cfg(feature = "cooked")]
    pub use crate::cooked::NpakArchive;
    #[cfg(feature = "runtime")]
    pub use crate::{
        AddAssetError, AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoader, AssetPlugin,
        AssetStore, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetSource, add_asset,
        load_asset_product_sync, load_asset_sync,
    };
    pub use crate::{
        Asset, AssetError, AssetEvent, AssetEventKind, AssetEvents, AssetPath, AssetPathScope,
        AssetProductRef, AssetRef, AssetServer, AssetSourcePath, AssetStates, Assets, Handle,
        ImportedProductId, LoadState, NpakEntryKind, StableAssetId,
    };
    #[cfg(feature = "authoring")]
    pub use crate::{
        AssetImporter, AssetMeta, ImportContext, ImporterRegistry, ProjectAssetDatabase,
    };
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    pub use crate::{AssetScanError, AssetScanMode, AssetScanOptions, AssetScanReport};
}

/// Selects the export form for source-bound primary products.
///
/// Auxiliary products and primary products without source paths always preserve their complete
/// [`AssetRef::Product`] identity. A preferred path outside the export scope also preserves the
/// complete Product; a path-only identity outside that scope rejects.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AssetRefExportPolicy {
    #[default]
    Path,
    StableIdWhenKnown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetRefError {
    InvalidPath(AssetPathError),
    MissingProjectDatabase(StableAssetId),
    UnsupportedProductSelection(AssetProductRef),
    UnexpectedSourceKind {
        asset_ref: String,
        expected: AssetSourceKind,
        actual: AssetSourceKind,
    },
    UnknownHandle(AssetHandleId),
    SourceOutsideScope(AssetSourcePath),
    Database(AssetDatabaseError),
    Asset(AssetError),
}

impl Display for AssetRefError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(error) => write!(formatter, "invalid asset path: {error}"),
            Self::MissingProjectDatabase(id) => {
                write!(
                    formatter,
                    "stable asset id '{id}' requires a project asset database"
                )
            }
            Self::UnsupportedProductSelection(reference) => write!(
                formatter,
                "asset product '{reference}' cannot be selected by a primary runtime handle"
            ),
            Self::UnexpectedSourceKind {
                asset_ref,
                expected,
                actual,
            } => write!(
                formatter,
                "asset reference '{asset_ref}' expected source kind '{expected}', got '{actual}'"
            ),
            Self::UnknownHandle(id) => write!(formatter, "asset handle {:?} has no known path", id),
            Self::SourceOutsideScope(path) => write!(
                formatter,
                "asset source '{path}' has no authored alias in the selected scope"
            ),
            Self::Database(error) => Display::fmt(error, formatter),
            Self::Asset(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for AssetRefError {}

impl From<AssetPathError> for AssetRefError {
    fn from(error: AssetPathError) -> Self {
        Self::InvalidPath(error)
    }
}

impl From<AssetError> for AssetRefError {
    fn from(error: AssetError) -> Self {
        Self::Asset(error)
    }
}

impl From<AssetDatabaseError> for AssetRefError {
    fn from(error: AssetDatabaseError) -> Self {
        Self::Database(error)
    }
}

impl AssetRef {
    /// Resolves an existing complete product binding or reserves a source-path handle.
    ///
    /// Product lookup supports primary and auxiliary selections without a source database. Unknown
    /// products reject without allocating an identity. Stable source IDs require a real project
    /// database. A successful resolution proves no actual content existence or residency.
    pub fn resolve<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        scope: &AssetPathScope,
    ) -> Result<Handle<T>, AssetRefError> {
        match self {
            Self::Path(path) => {
                let id = asset_server.reserve_path_id(scope.resolve(path))?;
                asset_server.claim(id).map_err(Into::into)
            }
            Self::StableId(id) => Err(AssetRefError::MissingProjectDatabase(*id)),
            Self::Product(reference) => {
                asset_server.resolve_product(*reference).map_err(Into::into)
            }
        }
    }

    /// Resolves a primary product handle through its registered source.
    ///
    /// A source record proves only its primary product. Auxiliary selections reject before any
    /// allocation or binding, even when the server already has their complete product identity.
    pub fn resolve_with_database<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
    ) -> Result<Handle<T>, AssetRefError> {
        self.validate_primary_selection()?;
        let record = resolver.resolve_ref(self)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    /// Resolves a primary product handle after checking the registered source kind.
    pub fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError> {
        let record = self.validate_with_database_as(resolver, expected_source_kind)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    /// Checks a primary selection's enclosing source identity and kind without reserving a handle.
    ///
    /// Auxiliary selections are rejected. Use [`AssetReferenceResolver::resolve_ref`] to look up
    /// their source, then let the concrete domain check membership in its admitted product.
    pub fn validate_with_database_as<'a>(
        &self,
        resolver: AssetReferenceResolver<'a>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a AssetRecord, AssetRefError> {
        self.validate_primary_selection()?;
        let record = resolver.resolve_ref(self)?;
        if record.source_kind() != expected_source_kind {
            return Err(AssetRefError::UnexpectedSourceKind {
                asset_ref: self.to_string(),
                expected: expected_source_kind.clone(),
                actual: record.source_kind().clone(),
            });
        }
        Ok(record)
    }

    fn validate_primary_selection(&self) -> Result<(), AssetRefError> {
        if let Self::Product(reference) = self
            && !self.is_primary()
        {
            return Err(AssetRefError::UnsupportedProductSelection(*reference));
        }
        Ok(())
    }

    pub fn from_handle<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
    ) -> Result<Self, AssetRefError> {
        Self::from_handle_with_policy(asset_server, handle, scope, AssetRefExportPolicy::Path)
    }

    /// Exports a handle while preserving complete auxiliary and pathless primary product identity.
    ///
    /// The policy selects a scoped alias or stable source ID only for a source-bound primary
    /// product. An unrepresentable preferred path preserves the complete Product, while a
    /// path-only handle outside the scope returns [`AssetRefError::SourceOutsideScope`].
    pub fn from_handle_with_policy<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
        policy: AssetRefExportPolicy,
    ) -> Result<Self, AssetRefError> {
        if let Err(error) = asset_server.validate_type_claim::<T>(handle.id()) {
            return match error {
                AssetError::UnknownAssetHandleId(_) => {
                    Err(AssetRefError::UnknownHandle(handle.id()))
                }
                error => Err(AssetRefError::Asset(error)),
            };
        }
        let path = asset_server.path(handle.id());
        if let Some(product) = asset_server.product(handle.id()) {
            if product.product() != ImportedProductId::PRIMARY || path.is_none() {
                return Ok(Self::Product(product));
            }
            if policy == AssetRefExportPolicy::StableIdWhenKnown {
                return Ok(Self::StableId(product.source()));
            }
            return Ok(match path.and_then(|path| scope.relativize(path)) {
                Some(path) => Self::Path(path),
                None => Self::Product(product),
            });
        }

        let path = path.ok_or_else(|| AssetRefError::UnknownHandle(handle.id()))?;
        scope
            .relativize(path)
            .map(Self::Path)
            .ok_or_else(|| AssetRefError::SourceOutsideScope(path.clone()))
    }
}

#[cfg(test)]
#[path = "../tests/unit/asset_core.rs"]
mod tests;
