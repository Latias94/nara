//! Portable sidecar metadata, structured RON references, and importer contracts.
pub mod authoring_refs;
pub mod importer;
mod meta;

use nara_asset_core::{
    AssetCatalog, AssetId, AssetMetadata, AssetSourceKind, CatalogRecord, CatalogResolver,
};

pub use importer::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
};
pub use meta::{AssetMeta, AssetMetaError, MAX_META_BYTES};
pub use ron::from_str as parse_authoring_ron;
pub use serde as import_settings_serde;

pub type AssetRecord = CatalogRecord<AssetMeta>;
pub type ProjectAssetDatabase = AssetCatalog<AssetMeta>;
pub type AssetReferenceResolver<'a> = CatalogResolver<'a, ProjectAssetDatabase, AssetMeta>;

impl AssetMetadata for AssetMeta {
    fn id(&self) -> AssetId {
        self.id()
    }

    fn source_kind(&self) -> AssetSourceKind {
        self.source_kind()
    }
}
