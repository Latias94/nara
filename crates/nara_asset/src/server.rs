#[cfg(feature = "runtime")]
use std::sync::Arc;

#[cfg(feature = "runtime")]
use crate::runtime::RuntimeLoading;
use crate::{
    AssetDependencyEdge, AssetDependencyGraph, AssetError, AssetHandleId, AssetId, AssetLease,
    AssetLeaseRegistry, AssetProductRef, AssetRecord, AssetSourcePath, Handle,
};

/// Product identities with the loader registry and pending work for a runtime mount.
#[derive(Debug, Default, Clone)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Resource))]
#[cfg_attr(feature = "runtime", component(on_add = nara_asset_core::AssetWorldView::register_server::<Self>))]
pub struct AssetServer {
    identities: nara_asset_core::AssetServer,
    #[cfg(feature = "runtime")]
    pub(crate) runtime: RuntimeLoading,
    #[cfg(feature = "runtime")]
    pub(crate) io: crate::runtime::IoScheduler,
    #[cfg(feature = "runtime")]
    pub(crate) mount_leases: Option<Arc<AssetLeaseRegistry>>,
}
impl AssetServer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn dependency_graph(&self) -> &AssetDependencyGraph {
        self.identities.dependency_graph()
    }

    pub fn dependency_graph_mut(&mut self) -> &mut AssetDependencyGraph {
        self.identities.dependency_graph_mut()
    }

    pub fn set_dependencies(
        &mut self,
        owner: AssetProductRef,
        edges: impl IntoIterator<Item = AssetDependencyEdge>,
    ) {
        self.identities.set_dependencies(owner, edges)
    }

    #[must_use]
    pub const fn leases(&self) -> &AssetLeaseRegistry {
        self.identities.leases()
    }

    pub fn acquire_lease(&self, target: AssetProductRef) -> AssetLease {
        self.identities.acquire_lease(target)
    }

    pub fn acquire_lease_closure(&self, root: AssetProductRef) -> AssetLease {
        self.identities.acquire_lease_closure(root)
    }

    /// Reserves a canonical source location, independently of authored alias scopes.
    pub fn reserve<T: 'static>(
        &mut self,
        path: impl Into<String>,
    ) -> Result<Handle<T>, AssetError> {
        self.identities.reserve(path)
    }

    pub fn reserve_path_id(&mut self, path: AssetSourcePath) -> Result<AssetHandleId, AssetError> {
        self.identities.reserve_path_id(path)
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
        self.identities.reserve_product(reference)
    }

    /// Preflights a type claim for a staged product without reserving or changing it.
    pub fn validate_product_type<T: 'static>(
        &self,
        reference: AssetProductRef,
    ) -> Result<(), AssetError> {
        self.identities.validate_product_type::<T>(reference)
    }

    /// Resolves only an existing complete product identity and checks or establishes its Rust type.
    ///
    /// Unknown products and incompatible type claims reject without changing the catalogue or
    /// allocating an identity. Success proves no content existence, compatibility or residency.
    pub fn resolve_product<T: 'static>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        self.identities.resolve_product(reference)
    }

    /// Reserves the source's primary product; the record proves no auxiliary product membership.
    pub fn reserve_record<T: 'static>(
        &mut self,
        record: &AssetRecord,
    ) -> Result<Handle<T>, AssetError> {
        self.identities.reserve_record(record)
    }

    /// Binds the actual source path and primary product transactionally.
    pub fn reserve_record_id(&mut self, record: &AssetRecord) -> Result<AssetHandleId, AssetError> {
        self.identities.reserve_record_id(record)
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
        self.identities.relocate_primary_source(previous, record)
    }

    pub fn reserve_anonymous<T: 'static>(&mut self) -> Result<Handle<T>, AssetError> {
        self.identities.reserve_anonymous()
    }

    pub fn claim<T: 'static>(&mut self, id: AssetHandleId) -> Result<Handle<T>, AssetError> {
        self.identities.claim(id)
    }

    #[must_use]
    pub fn get_handle<T: 'static>(&self, id: AssetHandleId) -> Option<Handle<T>> {
        self.identities.get_handle(id)
    }

    /// Returns an already reserved product with its existing exact Rust type claim.
    ///
    /// This read-only query neither reserves an identity nor establishes a type claim. A handle
    /// proves catalogue association only; the original asset storage owns its resident value.
    #[must_use]
    pub fn get_product_handle<T: 'static>(&self, reference: AssetProductRef) -> Option<Handle<T>> {
        self.identities.get_product_handle(reference)
    }

    #[must_use]
    pub fn path(&self, id: AssetHandleId) -> Option<&AssetSourcePath> {
        self.identities.path(id)
    }

    /// Returns the complete product identity, including any auxiliary selection.
    #[must_use]
    pub fn product(&self, id: AssetHandleId) -> Option<AssetProductRef> {
        self.identities.product(id)
    }

    /// Returns a stable source identity only for its primary product.
    ///
    /// Use [`Self::product`] to preserve an auxiliary selection.
    #[must_use]
    pub fn stable_id(&self, id: AssetHandleId) -> Option<AssetId> {
        self.identities.stable_id(id)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn product_handle_id(&self, reference: AssetProductRef) -> Option<AssetHandleId> {
        self.identities.product_handle_id(reference)
    }

    #[cfg(all(feature = "image-import", any(unix, windows)))]
    pub(crate) fn id_for_path(&self, path: &AssetSourcePath) -> Option<AssetHandleId> {
        self.identities.id_for_path(path)
    }

    pub fn reserve_source<T: 'static>(
        &mut self,
        path: AssetSourcePath,
    ) -> Result<Handle<T>, AssetError> {
        self.identities.reserve_source(path)
    }

    #[cfg(all(feature = "image-import", any(unix, windows)))]
    pub(crate) fn validate_type_claim<T: 'static>(
        &self,
        id: AssetHandleId,
    ) -> Result<(), AssetError> {
        self.identities.validate_type_claim::<T>(id)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn claimed_type(&self, id: AssetHandleId) -> Option<std::any::TypeId> {
        self.identities.claimed_type(id)
    }
}
impl PartialEq for AssetServer {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(feature = "runtime")]
        if self.runtime != other.runtime {
            return false;
        }
        self.identities == other.identities
    }
}
impl Eq for AssetServer {}
impl AsRef<nara_asset_core::AssetServer> for AssetServer {
    fn as_ref(&self) -> &nara_asset_core::AssetServer {
        &self.identities
    }
}

impl AsMut<nara_asset_core::AssetServer> for AssetServer {
    fn as_mut(&mut self) -> &mut nara_asset_core::AssetServer {
        &mut self.identities
    }
}

impl nara_asset_core::AssetIdentityAccess for AssetServer {
    fn identities_mut(&mut self) -> &mut nara_asset_core::AssetServer {
        &mut self.identities
    }
}
