use std::{
    collections::BTreeMap,
    fmt::{self, Display, Formatter},
    sync::Arc,
};

#[cfg(feature = "runtime")]
use nara_ecs::Resource;

use crate::{AssetId, AssetPath, AssetPathScope, AssetRef, AssetSourcePath};

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum AssetSourceKind {
    Unknown,
    Image,
    Audio,
    Font,
    Scene,
    Prefab,
    Other(String),
}

impl Display for AssetSourceKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => formatter.write_str("unknown"),
            Self::Image => formatter.write_str("image"),
            Self::Audio => formatter.write_str("audio"),
            Self::Font => formatter.write_str("font"),
            Self::Scene => formatter.write_str("scene"),
            Self::Prefab => formatter.write_str("prefab"),
            Self::Other(kind) => formatter.write_str(kind),
        }
    }
}

/// Identity supplied by a validated sidecar, independent of its text representation.
pub trait AssetMetadata {
    fn id(&self) -> AssetId;
    fn source_kind(&self) -> AssetSourceKind;
}

pub type AssetRecord = CatalogRecord<()>;
pub type ProjectAssetDatabase = AssetCatalog<()>;
pub type AssetReferenceResolver<'a> = CatalogResolver<'a, ProjectAssetDatabase, ()>;

/// One stable source at its canonical logical catalogue location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRecord<M> {
    stable_id: AssetId,
    path: AssetSourcePath,
    source_kind: AssetSourceKind,
    meta: Option<M>,
}

impl<M> CatalogRecord<M> {
    #[must_use]
    pub const fn new(
        stable_id: AssetId,
        path: AssetSourcePath,
        source_kind: AssetSourceKind,
    ) -> Self {
        Self {
            stable_id,
            path,
            source_kind,
            meta: None,
        }
    }

    /// Creates a record using the identity and importer from an admitted sidecar.
    #[must_use]
    pub fn from_meta(path: AssetSourcePath, meta: M) -> Self
    where
        M: AssetMetadata,
    {
        Self {
            stable_id: meta.id(),
            path,
            source_kind: meta.source_kind(),
            meta: Some(meta),
        }
    }

    /// Returns the sidecar of a scanned record. Manually registered records have no sidecar.
    #[must_use]
    pub const fn meta(&self) -> Option<&M> {
        self.meta.as_ref()
    }

    #[must_use]
    pub const fn stable_id(&self) -> AssetId {
        self.stable_id
    }

    #[must_use]
    pub const fn path(&self) -> &AssetSourcePath {
        &self.path
    }

    #[must_use]
    pub const fn source_kind(&self) -> &AssetSourceKind {
        &self.source_kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetDatabaseError {
    #[error("asset path '{path}' is already registered")]
    DuplicatePath { path: AssetSourcePath },
    #[error(
        "stable asset id '{stable_id}' is already registered for '{existing_path}', not '{new_path}'"
    )]
    DuplicateStableId {
        stable_id: AssetId,
        existing_path: AssetSourcePath,
        new_path: AssetSourcePath,
    },
    #[error(
        "asset paths '{existing_path}' and '{new_path}' collide on case-insensitive filesystems"
    )]
    CaseInsensitivePathCollision {
        existing_path: AssetSourcePath,
        new_path: AssetSourcePath,
    },
    #[error("asset path '{0}' is not registered")]
    UnknownPath(AssetSourcePath),
    #[error("stable asset id '{0}' is not registered")]
    UnknownStableId(AssetId),
}

/// A canonical source index without an implicit authored-reference scope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct AssetCatalog<M> {
    index: Arc<AssetIndex<M>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AssetIndex<M> {
    by_path: BTreeMap<AssetSourcePath, CatalogRecord<M>>,
    by_stable_id: BTreeMap<AssetId, AssetSourcePath>,
    case_folded_paths: BTreeMap<String, AssetSourcePath>,
}

impl<M> Default for AssetCatalog<M> {
    fn default() -> Self {
        Self {
            index: Arc::new(AssetIndex {
                by_path: BTreeMap::new(),
                by_stable_id: BTreeMap::new(),
                case_folded_paths: BTreeMap::new(),
            }),
        }
    }
}

impl<M: Clone + Eq> AssetCatalog<M> {
    pub fn insert(&mut self, record: CatalogRecord<M>) -> Result<(), AssetDatabaseError> {
        self.validate_insert(&record)?;

        let index = Arc::make_mut(&mut self.index);
        index
            .by_stable_id
            .insert(record.stable_id(), record.path().clone());
        index
            .case_folded_paths
            .insert(record.path().as_str().to_lowercase(), record.path().clone());
        index.by_path.insert(record.path().clone(), record);
        Ok(())
    }

    /// Checks whether a record can be inserted without modifying the database.
    ///
    /// The caller must retain exclusive mutation authority until a later insertion. A successful
    /// check does not reserve the identity against another writer.
    pub fn validate_insert(&self, record: &CatalogRecord<M>) -> Result<(), AssetDatabaseError> {
        if self.index.by_path.contains_key(record.path()) {
            return Err(AssetDatabaseError::DuplicatePath {
                path: record.path().clone(),
            });
        }

        if let Some(existing_path) = self.index.by_stable_id.get(&record.stable_id()).cloned() {
            return Err(AssetDatabaseError::DuplicateStableId {
                stable_id: record.stable_id(),
                existing_path,
                new_path: record.path().clone(),
            });
        }

        if let Some(existing) = self.record_for_path_ignoring_case(record.path()) {
            return Err(AssetDatabaseError::CaseInsensitivePathCollision {
                existing_path: existing.path().clone(),
                new_path: record.path().clone(),
            });
        }

        Ok(())
    }

    #[must_use]
    pub fn record_for_path(&self, path: &AssetSourcePath) -> Option<&CatalogRecord<M>> {
        self.index.by_path.get(path)
    }

    /// Finds the record that occupies this path under the index's case-insensitive uniqueness rule.
    #[must_use]
    pub fn record_for_path_ignoring_case(
        &self,
        path: &AssetSourcePath,
    ) -> Option<&CatalogRecord<M>> {
        self.index
            .case_folded_paths
            .get(&path.as_str().to_lowercase())
            .and_then(|path| self.record_for_path(path))
    }

    #[must_use]
    pub fn record_for_stable_id(&self, stable_id: AssetId) -> Option<&CatalogRecord<M>> {
        self.index
            .by_stable_id
            .get(&stable_id)
            .and_then(|path| self.record_for_path(path))
    }

    /// Observes registered records in deterministic source-path order.
    pub fn records(&self) -> impl ExactSizeIterator<Item = &CatalogRecord<M>> {
        self.index.by_path.values()
    }

    pub fn records_with_prefix<'a>(
        &'a self,
        prefix: &str,
    ) -> impl Iterator<Item = &'a CatalogRecord<M>> {
        use std::ops::Bound::{Included, Unbounded};

        self.index
            .by_path
            .range::<str, _>((Included(prefix), Unbounded))
            .take_while(move |(path, _)| path.as_str().starts_with(prefix))
            .map(|(_, record)| record)
    }

    /// Removes a record only while the source path still has exactly the expected identity.
    ///
    /// This updates all catalogue indexes together. An equal record is a comparison guard, not
    /// proof of ownership; callers remain responsible for retiring only their own registrations.
    pub fn remove_exact(&mut self, expected: &CatalogRecord<M>) -> bool {
        if self.record_for_path(expected.path()) != Some(expected) {
            return false;
        }
        let index = Arc::make_mut(&mut self.index);
        index.by_path.remove(expected.path());
        index.by_stable_id.remove(&expected.stable_id());
        index
            .case_folded_paths
            .remove(&expected.path().as_str().to_lowercase());
        true
    }

    /// Borrows this canonical index with an explicit authored-reference scope.
    #[must_use]
    pub const fn resolver<'a>(&'a self, scope: &'a AssetPathScope) -> CatalogResolver<'a, Self, M> {
        CatalogResolver::new(self, self, scope)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index.by_path.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.by_path.is_empty()
    }
}

/// A borrowed canonical catalogue and its explicit authored-reference context.
#[derive(Debug)]
pub struct CatalogResolver<'a, D, M> {
    database: &'a D,
    catalog: &'a AssetCatalog<M>,
    scope: &'a AssetPathScope,
}

impl<D, M> Copy for CatalogResolver<'_, D, M> {}
impl<D, M> Clone for CatalogResolver<'_, D, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, D, M: Clone + Eq> CatalogResolver<'a, D, M> {
    pub const fn new(
        database: &'a D,
        catalog: &'a AssetCatalog<M>,
        scope: &'a AssetPathScope,
    ) -> Self {
        Self {
            database,
            catalog,
            scope,
        }
    }

    #[must_use]
    pub const fn database(self) -> &'a D {
        self.database
    }

    #[must_use]
    pub const fn scope(self) -> &'a AssetPathScope {
        self.scope
    }

    #[must_use]
    pub fn record_for_path(self, path: &AssetPath) -> Option<&'a CatalogRecord<M>> {
        if self.scope.prefix().is_none() {
            return self.catalog.index.by_path.get(path.as_str());
        }
        self.catalog.record_for_path(&self.scope.resolve(path))
    }

    /// Resolves only the enclosing source, including for an explicit product selection.
    ///
    /// A source record does not prove product membership. The concrete domain must validate
    /// the selection against its admitted value.
    pub fn resolve_ref(
        self,
        asset_ref: &AssetRef,
    ) -> Result<&'a CatalogRecord<M>, AssetDatabaseError> {
        match asset_ref {
            AssetRef::Path(path) if self.scope.prefix().is_none() => self
                .record_for_path(path)
                .ok_or_else(|| AssetDatabaseError::UnknownPath(self.scope.resolve(path))),
            AssetRef::Path(path) => {
                let source_path = self.scope.resolve(path);
                self.catalog
                    .record_for_path(&source_path)
                    .ok_or(AssetDatabaseError::UnknownPath(source_path))
            }
            AssetRef::StableId(id) => self
                .catalog
                .record_for_stable_id(*id)
                .ok_or(AssetDatabaseError::UnknownStableId(*id)),
            AssetRef::Product(reference) => self
                .catalog
                .record_for_stable_id(reference.source_id())
                .ok_or(AssetDatabaseError::UnknownStableId(reference.source_id())),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/database_insertion.rs"]
mod insertion_tests;
