use std::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use crate::{
    AssetDatabaseError, AssetError, AssetHandleId, AssetId, AssetPathError, AssetPathScope,
    AssetProductRef, AssetRecord, AssetRef, AssetReferenceResolver, AssetServer, AssetSourceKind,
    AssetSourcePath, Handle, ImportedProductId,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetRefError {
    InvalidPath(AssetPathError),
    MissingProjectDatabase(AssetId),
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
        resolver: AssetReferenceResolver<'_>,
    ) -> Result<Handle<T>, AssetRefError> {
        validate_primary_selection(self)?;
        let record = resolver.resolve_ref(self)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    fn resolve_with_database_as<T: 'static>(
        &self,
        asset_server: &mut AssetServer,
        resolver: AssetReferenceResolver<'_>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<Handle<T>, AssetRefError> {
        let record = self.validate_with_database_as(resolver, expected_source_kind)?;
        asset_server.reserve_record(record).map_err(Into::into)
    }

    fn validate_with_database_as<'a>(
        &self,
        resolver: AssetReferenceResolver<'a>,
        expected_source_kind: &AssetSourceKind,
    ) -> Result<&'a AssetRecord, AssetRefError> {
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
