use crate::{
    AssetDatabaseError, AssetError, AssetHandleId, AssetId, AssetPathError, AssetPathScope,
    AssetProductRef, AssetRef, AssetServer, AssetSourceKind, AssetSourcePath, CatalogRecord,
    CatalogResolver, Handle, ImportedProductId,
};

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

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssetRefError {
    #[error("invalid asset path: {0}")]
    InvalidPath(#[from] AssetPathError),
    #[error("stable asset id '{0}' requires a project asset database")]
    MissingProjectDatabase(AssetId),
    #[error("asset product '{0}' cannot be selected by a primary runtime handle")]
    UnsupportedProductSelection(AssetProductRef),
    #[error("asset reference '{asset_ref}' expected source kind '{expected}', got '{actual}'")]
    UnexpectedSourceKind {
        asset_ref: String,
        expected: AssetSourceKind,
        actual: AssetSourceKind,
    },
    #[error("asset handle {0:?} has no known path")]
    UnknownHandle(AssetHandleId),
    #[error("asset source '{0}' has no authored alias in the selected scope")]
    SourceOutsideScope(AssetSourcePath),
    #[error(transparent)]
    Database(#[from] AssetDatabaseError),
    #[error(transparent)]
    Asset(#[from] AssetError),
}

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
        resolver: CatalogResolver<'_, impl Sized, impl Clone + Eq>,
    ) -> Result<Handle<T>, AssetRefError>;

    /// Resolves a primary product handle after checking the registered source kind.
    fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: CatalogResolver<'_, impl Sized, impl Clone + Eq>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError>;

    /// Checks a primary selection's enclosing source identity and kind without reserving a handle.
    ///
    /// Auxiliary selections are rejected. Use [`CatalogResolver::resolve_ref`] to look up
    /// their source, then let the concrete domain check membership in its admitted product.
    fn validate_with_database_as<'a, M: Clone + Eq>(
        &self,
        resolver: CatalogResolver<'a, impl Sized, M>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a CatalogRecord<M>, AssetRefError>;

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

    fn resolve_with_database<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: CatalogResolver<'_, impl Sized, impl Clone + Eq>,
    ) -> Result<Handle<T>, AssetRefError> {
        validate_primary_selection(self)?;
        let record = resolver.resolve_ref(self)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: CatalogResolver<'_, impl Sized, impl Clone + Eq>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError> {
        let record = self.validate_with_database_as(resolver, expected_source_kind)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    fn validate_with_database_as<'a, M: Clone + Eq>(
        &self,
        resolver: CatalogResolver<'a, impl Sized, M>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a CatalogRecord<M>, AssetRefError> {
        validate_primary_selection(self)?;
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

    fn from_handle<T: 'static>(
        asset_server: &AssetServer,
        handle: Handle<T>,
        scope: &AssetPathScope,
    ) -> Result<Self, AssetRefError> {
        Self::from_handle_with_policy(asset_server, handle, scope, AssetRefExportPolicy::Path)
    }

    fn from_handle_with_policy<T: 'static>(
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
                return Ok(Self::StableId(product.source_id()));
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

fn validate_primary_selection(reference: &AssetRef) -> Result<(), AssetRefError> {
    match reference {
        AssetRef::Product(product) if !product.is_primary() => {
            Err(AssetRefError::UnsupportedProductSelection(*product))
        }
        _ => Ok(()),
    }
}
