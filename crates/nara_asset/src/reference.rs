use crate::{
    AssetPathScope, AssetRecord, AssetRef, AssetRefError, AssetRefExportPolicy,
    AssetReferenceResolver, AssetServer, AssetSourceKind, Handle,
};

/// Resolves authored references and exports live handle bindings.
pub trait AssetRefExt: Sized {
    /// Resolves an existing complete product binding or reserves a source-path handle.
    ///
    /// Product lookup supports primary and auxiliary selections without a source database. Unknown
    /// products reject without allocating an identity. Stable source IDs require a real project
    /// database. A successful resolution proves no actual content existence or residency.
    fn resolve<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        scope: &AssetPathScope,
    ) -> Result<Handle<T>, AssetRefError>;

    /// Resolves a primary product handle through its registered source.
    ///
    /// A source record proves only its primary product. Auxiliary selections reject before any
    /// allocation or binding, even when the server already has their complete product identity.
    fn resolve_with_database<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
    ) -> Result<Handle<T>, AssetRefError>;

    /// Resolves a primary product handle after checking the registered source kind.
    fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError>;

    /// Checks a primary selection's enclosing source identity and kind without reserving a handle.
    ///
    /// Auxiliary selections are rejected. Use [`AssetReferenceResolver::resolve_ref`] to look up
    /// their source, then let the concrete domain check membership in its admitted product.
    fn validate_with_database_as<'a>(
        &self,
        resolver: AssetReferenceResolver<'a>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a AssetRecord, AssetRefError>;

    fn from_handle<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
    ) -> Result<Self, AssetRefError>;

    /// Exports a handle while preserving complete auxiliary and pathless primary product identity.
    ///
    /// The policy selects a scoped alias or stable source ID only for a source-bound primary
    /// product. An unrepresentable preferred path preserves the complete Product, while a
    /// path-only handle outside the scope returns [`AssetRefError::SourceOutsideScope`].
    fn from_handle_with_policy<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
        policy: AssetRefExportPolicy,
    ) -> Result<Self, AssetRefError>;
}

impl AssetRefExt for AssetRef {
    fn resolve<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        scope: &AssetPathScope,
    ) -> Result<Handle<T>, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::resolve(self, asset_server.as_mut(), scope)
    }

    fn resolve_with_database<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
    ) -> Result<Handle<T>, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::resolve_with_database(
            self,
            asset_server.as_mut(),
            resolver,
        )
    }

    fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::resolve_with_database_as(
            self,
            asset_server.as_mut(),
            resolver,
            expected_source_kind,
        )
    }

    fn validate_with_database_as<'a>(
        &self,
        resolver: AssetReferenceResolver<'a>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a AssetRecord, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::validate_with_database_as(
            self,
            resolver,
            expected_source_kind,
        )
    }

    fn from_handle<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
    ) -> Result<Self, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::from_handle(
            asset_server.as_ref(),
            handle,
            scope,
        )
    }

    fn from_handle_with_policy<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
        policy: AssetRefExportPolicy,
    ) -> Result<Self, AssetRefError> {
        <AssetRef as nara_asset_core::AssetRefExt>::from_handle_with_policy(
            asset_server.as_ref(),
            handle,
            scope,
            policy,
        )
    }
}
