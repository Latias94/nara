use std::{
    any::TypeId,
    collections::HashMap,
    error::Error,
    fmt::{self, Display, Formatter},
};

#[cfg(feature = "runtime")]
use nara_ecs::Resource;

use crate::{
    AssetDependencyEdge, AssetDependencyGraph, AssetHandleId, AssetId, AssetLease,
    AssetLeaseRegistry, AssetPath, AssetPathError, AssetProductRef, AssetRecord, AssetSourcePath,
    Handle, ImportedProductId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetError {
    IdSpaceExhausted,
    InvalidPath(AssetPathError),
    ConflictingAssetIdentity {
        path: AssetSourcePath,
        stable_id: AssetId,
    },
    PathAlreadyBound {
        path: AssetSourcePath,
        existing_id: AssetHandleId,
        requested_id: AssetHandleId,
    },
    StableIdAlreadyBound {
        stable_id: AssetId,
        existing_id: AssetHandleId,
        requested_id: AssetHandleId,
    },
    AssetHandleIdAlreadyBoundToPath {
        id: AssetHandleId,
        existing_path: AssetSourcePath,
        requested_path: AssetSourcePath,
    },
    AssetHandleIdAlreadyBoundToStableId {
        id: AssetHandleId,
        existing_stable_id: AssetId,
        requested_stable_id: AssetId,
    },
    UnknownAssetHandleId(AssetHandleId),
    UnknownProduct(AssetProductRef),
    MissingRuntimeSource,
    MissingLoader(&'static str),
    UnresolvedPath(AssetPath),
    UnknownRuntimeKind(nara_core::AssetId),
    UnknownRuntimeProductKind(AssetProductRef),
    RuntimeProductLookup {
        reference: AssetProductRef,
        message: String,
    },
    WrongRuntimeKind {
        id: nara_core::AssetId,
        expected: crate::NpakEntryKind,
        actual: crate::NpakEntryKind,
    },
    WrongRuntimeProductKind {
        reference: AssetProductRef,
        expected: crate::NpakEntryKind,
        actual: crate::NpakEntryKind,
    },
    MissingKindLoader(crate::NpakEntryKind),
    AmbiguousKindLoader(crate::NpakEntryKind),
    AssetTypeMismatch {
        id: AssetHandleId,
        existing: &'static str,
        requested: &'static str,
    },
}

impl Display for AssetError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdSpaceExhausted => formatter.write_str("asset handle id space exhausted"),
            Self::InvalidPath(error) => write!(formatter, "invalid asset path: {error}"),
            Self::ConflictingAssetIdentity { path, stable_id } => write!(
                formatter,
                "asset path '{path}' and stable id '{stable_id}' are bound to different runtime handles"
            ),
            Self::PathAlreadyBound {
                path,
                existing_id,
                requested_id,
            } => write!(
                formatter,
                "asset path '{path}' is already bound to runtime handle {:?}, not {:?}",
                existing_id, requested_id
            ),
            Self::StableIdAlreadyBound {
                stable_id,
                existing_id,
                requested_id,
            } => write!(
                formatter,
                "stable asset id '{stable_id}' is already bound to runtime handle {:?}, not {:?}",
                existing_id, requested_id
            ),
            Self::AssetHandleIdAlreadyBoundToPath {
                id,
                existing_path,
                requested_path,
            } => write!(
                formatter,
                "runtime handle {:?} is already bound to asset path '{existing_path}', not '{requested_path}'",
                id
            ),
            Self::AssetHandleIdAlreadyBoundToStableId {
                id,
                existing_stable_id,
                requested_stable_id,
            } => write!(
                formatter,
                "runtime handle {:?} is already bound to stable asset id '{existing_stable_id}', not '{requested_stable_id}'",
                id
            ),
            Self::UnknownAssetHandleId(id) => {
                write!(formatter, "asset handle id {id:?} is unknown")
            }
            Self::MissingRuntimeSource => {
                formatter.write_str("configure a runtime asset source first")
            }
            Self::MissingLoader(asset_type) => {
                write!(formatter, "no asset loader is registered for {asset_type}")
            }
            Self::UnresolvedPath(path) => write!(
                formatter,
                "asset path '{path}' is not in the runtime source"
            ),
            Self::UnknownRuntimeKind(id) => write!(
                formatter,
                "the runtime source has no known kind for asset '{id}'"
            ),
            Self::UnknownRuntimeProductKind(reference) => write!(
                formatter,
                "the runtime source has no known kind for product '{reference}'"
            ),
            Self::RuntimeProductLookup { reference, message } => write!(
                formatter,
                "could not determine the kind of product '{reference}': {message}"
            ),
            Self::WrongRuntimeKind {
                id,
                expected,
                actual,
            } => write!(
                formatter,
                "asset '{id}' has kind {actual:?}; expected {expected:?}"
            ),
            Self::WrongRuntimeProductKind {
                reference,
                expected,
                actual,
            } => write!(
                formatter,
                "product '{reference}' has kind {actual:?}; expected {expected:?}"
            ),
            Self::MissingKindLoader(kind) => {
                write!(formatter, "no asset loader is registered for kind {kind:?}")
            }
            Self::AmbiguousKindLoader(kind) => write!(
                formatter,
                "multiple asset loaders are registered for kind {kind:?}"
            ),
            Self::UnknownProduct(reference) => {
                write!(
                    formatter,
                    "asset product '{reference}' has no runtime identity"
                )
            }
            Self::AssetTypeMismatch {
                id,
                existing,
                requested,
            } => write!(
                formatter,
                "asset handle id {:?} is claimed as {existing}, not {requested}",
                id
            ),
        }
    }
}

impl Error for AssetError {}

/// Weak runtime identities and type claims for complete products, source paths and anonymous assets.
///
/// Source paths alias only their source's primary product. Concrete content owners may reserve
/// primary or auxiliary products without authoring paths. A binding proves neither actual content
/// existence, codec compatibility nor residency; those remain the content owner's responsibility.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct AssetServer {
    paths: HashMap<AssetSourcePath, AssetHandleId>,
    reverse_paths: HashMap<AssetHandleId, AssetSourcePath>,
    products: HashMap<AssetProductRef, AssetHandleId>,
    reverse_products: HashMap<AssetHandleId, AssetProductRef>,
    type_claims: HashMap<AssetHandleId, (TypeId, &'static str)>,
    dependencies: AssetDependencyGraph,
    leases: AssetLeaseRegistry,
    #[cfg(feature = "runtime")]
    pub(crate) runtime: crate::runtime::RuntimeLoading,
    #[cfg(feature = "runtime")]
    pub(crate) mount_leases: Option<std::sync::Arc<AssetLeaseRegistry>>,
}

// Residency pins belong to the shared registry, independently of the catalogue snapshot.
impl PartialEq for AssetServer {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(feature = "runtime")]
        if self.runtime != other.runtime {
            return false;
        }
        self.paths == other.paths
            && self.reverse_paths == other.reverse_paths
            && self.products == other.products
            && self.reverse_products == other.reverse_products
            && self.type_claims == other.type_claims
            && self.dependencies == other.dependencies
    }
}

impl Eq for AssetServer {}

impl Default for AssetServer {
    fn default() -> Self {
        Self::new()
    }
}

impl AssetServer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            paths: HashMap::new(),
            reverse_paths: HashMap::new(),
            products: HashMap::new(),
            reverse_products: HashMap::new(),
            type_claims: HashMap::new(),
            dependencies: AssetDependencyGraph::default(),
            leases: AssetLeaseRegistry::default(),
            #[cfg(feature = "runtime")]
            runtime: crate::runtime::RuntimeLoading::default(),
            #[cfg(feature = "runtime")]
            mount_leases: None,
        }
    }

    #[must_use]
    pub const fn dependency_graph(&self) -> &AssetDependencyGraph {
        &self.dependencies
    }

    pub fn dependency_graph_mut(&mut self) -> &mut AssetDependencyGraph {
        &mut self.dependencies
    }

    pub fn set_dependencies(
        &mut self,
        owner: AssetProductRef,
        edges: impl IntoIterator<Item = AssetDependencyEdge>,
    ) {
        self.dependencies.set_dependencies(owner, edges);
    }

    #[must_use]
    pub const fn leases(&self) -> &AssetLeaseRegistry {
        &self.leases
    }

    pub fn acquire_lease(&self, target: AssetProductRef) -> AssetLease {
        self.leases.acquire(target)
    }

    pub fn acquire_lease_closure(&self, root: AssetProductRef) -> AssetLease {
        self.leases.acquire_closure(root, &self.dependencies)
    }

    /// Reserves a canonical source location, independently of authored alias scopes.
    pub fn reserve<T: 'static>(
        &mut self,
        path: impl Into<String>,
    ) -> Result<Handle<T>, AssetError> {
        let path = AssetSourcePath::new(path.into()).map_err(AssetError::InvalidPath)?;
        self.reserve_source(path)
    }

    pub(crate) fn reserve_source<T: 'static>(
        &mut self,
        path: AssetSourcePath,
    ) -> Result<Handle<T>, AssetError> {
        let id = self.reserve_path_id(path)?;
        self.claim(id)
    }

    pub fn reserve_path_id(&mut self, path: AssetSourcePath) -> Result<AssetHandleId, AssetError> {
        if let Some(id) = self.paths.get(&path).copied() {
            return Ok(id);
        }

        let id = AssetHandleId::allocate()?;
        self.bind_path(id, path)?;
        Ok(id)
    }

    /// Reserves a complete product identity and claims its Rust type.
    ///
    /// The concrete content owner must separately validate product membership, codec compatibility
    /// and actual resources. Repeating a reservation with another Rust type rejects without
    /// changing the catalogue. This does not create a source-path alias or retain an asset value.
    pub fn reserve_product<T: 'static>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        let id = self.reserve_product_id(reference)?;
        self.claim(id)
    }

    fn reserve_product_id(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError> {
        if let Some(id) = self.products.get(&reference).copied() {
            return Ok(id);
        }
        let id = AssetHandleId::allocate()?;
        self.products.insert(reference, id);
        self.reverse_products.insert(id, reference);
        Ok(id)
    }

    /// Preflights a type claim for a staged product without reserving or changing it.
    pub fn validate_product_type<T: 'static>(
        &self,
        reference: AssetProductRef,
    ) -> Result<(), AssetError> {
        self.products
            .get(&reference)
            .map_or(Ok(()), |&id| self.validate_type_claim::<T>(id))
    }

    /// Resolves only an existing complete product identity and checks or establishes its Rust type.
    ///
    /// Unknown products and incompatible type claims reject without changing the catalogue or
    /// allocating an identity. Success proves no content existence, compatibility or residency.
    pub fn resolve_product<T: 'static>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        let id = self
            .products
            .get(&reference)
            .copied()
            .ok_or(AssetError::UnknownProduct(reference))?;
        self.claim(id)
    }

    /// Reserves the source's primary product; the record proves no auxiliary product membership.
    pub fn reserve_record<T: 'static>(
        &mut self,
        record: &AssetRecord,
    ) -> Result<Handle<T>, AssetError> {
        let primary = AssetProductRef::primary(record.stable_id());
        if let Some(id) = self
            .paths
            .get(record.path())
            .copied()
            .or_else(|| self.products.get(&primary).copied())
        {
            self.validate_type_claim::<T>(id)?;
        }
        let id = self.reserve_primary(record, primary)?;
        self.claim(id)
    }

    /// Binds the actual source path and primary product transactionally.
    pub fn reserve_record_id(&mut self, record: &AssetRecord) -> Result<AssetHandleId, AssetError> {
        let primary = AssetProductRef::primary(record.stable_id());
        self.reserve_primary(record, primary)
    }

    fn reserve_primary(
        &mut self,
        record: &AssetRecord,
        primary: AssetProductRef,
    ) -> Result<AssetHandleId, AssetError> {
        let path_id = self.paths.get(record.path()).copied();
        let product_id = self.products.get(&primary).copied();

        let id = match (path_id, product_id) {
            (Some(path_id), Some(product_id)) if path_id != product_id => {
                return Err(AssetError::ConflictingAssetIdentity {
                    path: record.path().clone(),
                    stable_id: record.stable_id(),
                });
            }
            (Some(id), _) | (_, Some(id)) => id,
            (None, None) => AssetHandleId::allocate()?,
        };

        self.validate_path_binding(id, record.path())?;
        self.validate_primary_binding(id, primary)?;
        self.bind_path(id, record.path().clone())?;
        self.products.insert(primary, id);
        self.reverse_products.insert(id, primary);
        Ok(id)
    }

    /// Moves the path of an existing primary Product while retaining its identity and type claim.
    ///
    /// The caller must have verified the source relocation and retain authority over both paths.
    /// A stale predecessor or occupied destination leaves both path indices unchanged. This moves
    /// only the weak alias; the content owner still owns resource publication and retirement.
    pub fn relocate_primary_source(
        &mut self,
        previous: &AssetSourcePath,
        record: &AssetRecord,
    ) -> Result<(), AssetError> {
        let primary = AssetProductRef::primary(record.stable_id());
        let id = self
            .products
            .get(&primary)
            .copied()
            .ok_or(AssetError::UnknownProduct(primary))?;
        if self.path(id) != Some(previous) || self.paths.get(previous) != Some(&id) {
            return Err(AssetError::ConflictingAssetIdentity {
                path: previous.clone(),
                stable_id: record.stable_id(),
            });
        }
        if previous == record.path() {
            return Ok(());
        }
        if let Some(existing_id) = self.paths.get(record.path()).copied() {
            return Err(AssetError::PathAlreadyBound {
                path: record.path().clone(),
                existing_id,
                requested_id: id,
            });
        }

        self.paths.remove(previous);
        self.paths.insert(record.path().clone(), id);
        self.reverse_paths.insert(id, record.path().clone());
        Ok(())
    }

    pub(crate) fn release_anonymous(&mut self, id: AssetHandleId) {
        debug_assert!(self.product(id).is_none() && self.path(id).is_none());
        self.type_claims.remove(&id);
    }

    pub fn reserve_anonymous<T: 'static>(&mut self) -> Result<Handle<T>, AssetError> {
        let id = AssetHandleId::allocate()?;
        self.type_claims
            .insert(id, (TypeId::of::<T>(), std::any::type_name::<T>()));
        Ok(Handle::new(id))
    }

    pub fn claim<T: 'static>(&mut self, id: AssetHandleId) -> Result<Handle<T>, AssetError> {
        self.claim_type(id, TypeId::of::<T>(), std::any::type_name::<T>())?;
        Ok(Handle::new(id))
    }

    #[inline(never)]
    fn claim_type(
        &mut self,
        id: AssetHandleId,
        requested: TypeId,
        name: &'static str,
    ) -> Result<(), AssetError> {
        self.check_type_claim(id, requested, name)?;
        self.type_claims.entry(id).or_insert((requested, name));
        Ok(())
    }

    #[must_use]
    pub fn get_handle<T: 'static>(&self, id: AssetHandleId) -> Option<Handle<T>> {
        self.type_claims
            .get(&id)
            .filter(|(asset_type, _)| *asset_type == TypeId::of::<T>())
            .map(|_| Handle::new(id))
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn claimed_type(&self, id: AssetHandleId) -> Option<TypeId> {
        self.type_claims.get(&id).map(|(asset_type, _)| *asset_type)
    }

    /// Returns an already reserved product with its existing exact Rust type claim.
    ///
    /// This read-only query neither reserves an identity nor establishes a type claim. A handle
    /// proves catalogue association only; the original asset storage owns its resident value.
    #[must_use]
    pub fn get_product_handle<T: 'static>(&self, reference: AssetProductRef) -> Option<Handle<T>> {
        self.get_handle(self.product_handle_id(reference)?)
    }

    pub(crate) fn product_handle_id(&self, reference: AssetProductRef) -> Option<AssetHandleId> {
        self.products.get(&reference).copied()
    }

    #[must_use]
    #[cfg(any(all(feature = "image-import", any(unix, windows)), test))]
    pub(crate) fn id_for_path(&self, path: &AssetSourcePath) -> Option<AssetHandleId> {
        self.paths.get(path).copied()
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn id_for_stable_id(&self, stable_id: AssetId) -> Option<AssetHandleId> {
        let primary = AssetProductRef::primary(stable_id);
        self.products.get(&primary).copied()
    }

    #[must_use]
    pub fn path(&self, id: AssetHandleId) -> Option<&AssetSourcePath> {
        self.reverse_paths.get(&id)
    }

    /// Returns the complete product identity, including any auxiliary selection.
    #[must_use]
    pub fn product(&self, id: AssetHandleId) -> Option<AssetProductRef> {
        self.reverse_products.get(&id).copied()
    }

    /// Returns a stable source identity only for its primary product.
    ///
    /// Use [`Self::product`] to preserve an auxiliary selection.
    #[must_use]
    pub fn stable_id(&self, id: AssetHandleId) -> Option<AssetId> {
        self.product(id)
            .filter(|reference| reference.product() == ImportedProductId::PRIMARY)
            .map(AssetProductRef::source_id)
    }

    pub(crate) fn validate_type_claim<T: 'static>(
        &self,
        id: AssetHandleId,
    ) -> Result<(), AssetError> {
        self.check_type_claim(id, TypeId::of::<T>(), std::any::type_name::<T>())
    }

    fn check_type_claim(
        &self,
        id: AssetHandleId,
        requested: TypeId,
        name: &'static str,
    ) -> Result<(), AssetError> {
        let known = self.reverse_paths.contains_key(&id)
            || self.reverse_products.contains_key(&id)
            || self.type_claims.contains_key(&id);
        if !known {
            return Err(AssetError::UnknownAssetHandleId(id));
        }
        if let Some((existing, existing_name)) = self.type_claims.get(&id)
            && *existing != requested
        {
            return Err(AssetError::AssetTypeMismatch {
                id,
                existing: existing_name,
                requested: name,
            });
        }
        Ok(())
    }

    fn bind_path(&mut self, id: AssetHandleId, path: AssetSourcePath) -> Result<(), AssetError> {
        self.validate_path_binding(id, &path)?;
        self.paths.insert(path.clone(), id);
        self.reverse_paths.insert(id, path);
        Ok(())
    }

    fn validate_path_binding(
        &self,
        id: AssetHandleId,
        path: &AssetSourcePath,
    ) -> Result<(), AssetError> {
        if let Some(existing_id) = self.paths.get(path).copied()
            && existing_id != id
        {
            return Err(AssetError::PathAlreadyBound {
                path: path.clone(),
                existing_id,
                requested_id: id,
            });
        }
        if let Some(existing_path) = self.reverse_paths.get(&id).cloned()
            && &existing_path != path
        {
            return Err(AssetError::AssetHandleIdAlreadyBoundToPath {
                id,
                existing_path,
                requested_path: path.clone(),
            });
        }

        Ok(())
    }

    fn validate_primary_binding(
        &self,
        id: AssetHandleId,
        primary: AssetProductRef,
    ) -> Result<(), AssetError> {
        if let Some(existing_id) = self.products.get(&primary).copied()
            && existing_id != id
        {
            return Err(AssetError::StableIdAlreadyBound {
                stable_id: primary.source_id(),
                existing_id,
                requested_id: id,
            });
        }
        // Source reservation selects only a path alias or a primary product, never an auxiliary.
        if let Some(existing_product) = self.product(id)
            && existing_product != primary
        {
            return Err(AssetError::AssetHandleIdAlreadyBoundToStableId {
                id,
                existing_stable_id: existing_product.source_id(),
                requested_stable_id: primary.source_id(),
            });
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/asset_server.rs"]
mod tests;

#[test]
fn retiring_procedural_assets_releases_claims_and_tombstones() {
    let mut server = AssetServer::new();
    let mut states = crate::AssetStates::new();
    let mut events = crate::AssetEvents::new();
    let mut assets = crate::Assets::default();
    for i in 0..10_000u32 {
        let handle = server.reserve_anonymous().unwrap();
        assets
            .commit_loaded(handle, i, &mut states, &mut events)
            .unwrap();
        if i % 2 == 0 {
            assets
                .remove_with_state(handle, &mut states, &mut events)
                .unwrap();
            assert!(server.get_handle::<u32>(handle.id()).is_some());
        }
        assert_eq!(
            assets
                .retire(handle, &mut server, &mut states, &mut events)
                .unwrap(),
            (i % 2 != 0).then_some(i)
        );
        assert!(server.type_claims.is_empty());
        assert!(states.is_empty());
    }
}
