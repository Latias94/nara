use crate::{AssetDatabaseError, AssetId, AssetMeta, AssetPathScope, AssetSourcePath};
use nara_asset_core::{AssetCatalog, CatalogResolver};
use std::ops::{Deref, DerefMut};

pub use nara_asset_formats::authoring::AssetRecord;
pub type AssetReferenceResolver<'a> = CatalogResolver<'a, ProjectAssetDatabase, AssetMeta>;

/// A source catalogue with validated sidecars and native scan operations.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
pub struct ProjectAssetDatabase(pub(crate) AssetCatalog<AssetMeta>);

impl ProjectAssetDatabase {
    pub const fn resolver<'a>(&'a self, scope: &'a AssetPathScope) -> AssetReferenceResolver<'a> {
        CatalogResolver::new(self, &self.0, scope)
    }

    pub fn insert(&mut self, record: AssetRecord) -> Result<(), AssetDatabaseError> {
        self.0.insert(record)
    }

    /// Checks whether a record can be inserted without modifying the database.
    ///
    /// The caller must retain exclusive mutation authority until a later insertion. A successful
    /// check does not reserve the identity against another writer.
    pub fn validate_insert(&self, record: &AssetRecord) -> Result<(), AssetDatabaseError> {
        self.0.validate_insert(record)
    }

    #[must_use]
    pub fn record_for_path(&self, path: &AssetSourcePath) -> Option<&AssetRecord> {
        self.0.record_for_path(path)
    }

    /// Finds the record that occupies this path under the index's case-insensitive uniqueness rule.
    #[must_use]
    pub fn record_for_path_ignoring_case(&self, path: &AssetSourcePath) -> Option<&AssetRecord> {
        self.0.record_for_path_ignoring_case(path)
    }

    #[must_use]
    pub fn record_for_stable_id(&self, stable_id: AssetId) -> Option<&AssetRecord> {
        self.0.record_for_stable_id(stable_id)
    }

    /// Observes registered records in deterministic source-path order.
    pub fn records(&self) -> impl ExactSizeIterator<Item = &AssetRecord> {
        self.0.records()
    }

    /// Removes a record only while the source path still has exactly the expected identity.
    ///
    /// This updates all catalogue indexes together. An equal record is a comparison guard, not
    /// proof of ownership; callers remain responsible for retiring only their own registrations.
    pub fn remove_exact(&mut self, expected: &AssetRecord) -> bool {
        self.0.remove_exact(expected)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl Deref for ProjectAssetDatabase {
    type Target = AssetCatalog<AssetMeta>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for ProjectAssetDatabase {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
