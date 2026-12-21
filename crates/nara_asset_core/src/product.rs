//! Products shared by import adapters and their consumers.
use crate::{
    AssetId, AssetProductIdentityError, AssetProductRef, NpakEntryKind, ProductCompression,
};
use std::{error::Error, io, iter};

/// A single cooked product and the exact product references needed to load it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedProduct {
    pub reference: AssetProductRef,
    pub kind: NpakEntryKind,
    pub bytes: Vec<u8>,
    pub dependencies: Vec<AssetProductRef>,
    pub compression: ProductCompression,
}

impl ImportedProduct {
    #[must_use]
    pub fn new(
        reference: AssetProductRef,
        kind: NpakEntryKind,
        bytes: Vec<u8>,
        dependencies: Vec<AssetProductRef>,
    ) -> Self {
        Self {
            reference,
            kind,
            bytes,
            dependencies,
            compression: ProductCompression::Auto,
        }
    }

    /// Sets the preferred storage encoding. The archive may store incompressible data raw.
    #[must_use]
    pub fn with_compression(mut self, compression: ProductCompression) -> Self {
        self.compression = compression;
        self
    }
}

/// All products published for a single source. Subproducts are ordered by identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedBundle {
    primary: ImportedProduct,
    subproducts: Vec<ImportedProduct>,
}

impl ImportedBundle {
    /// Validates that the bundle has one primary and unique subproducts of the same source.
    pub fn new(
        primary: ImportedProduct,
        mut subproducts: Vec<ImportedProduct>,
    ) -> Result<Self, ImportError> {
        if !primary.reference.is_primary() {
            return Err(ImportError::ExpectedPrimary(primary.reference));
        }
        let source_id = primary.reference.source_id();
        subproducts.sort_unstable_by_key(|product| product.reference);
        let mut previous = None;
        for product in &subproducts {
            let reference = product.reference;
            if reference.source_id() != source_id {
                return Err(ImportError::WrongSource {
                    expected: source_id,
                    actual: reference.source_id(),
                });
            }
            if reference.is_primary() || previous == Some(reference) {
                return Err(ImportError::DuplicateProduct(reference));
            }
            previous = Some(reference);
        }
        Ok(Self {
            primary,
            subproducts,
        })
    }

    /// Builds a bundle for an importer that produces only one product.
    #[must_use]
    pub fn primary_only(
        source_id: AssetId,
        kind: NpakEntryKind,
        bytes: Vec<u8>,
        dependencies: Vec<AssetProductRef>,
    ) -> Self {
        Self {
            primary: ImportedProduct::new(
                AssetProductRef::primary(source_id),
                kind,
                bytes,
                dependencies,
            ),
            subproducts: Vec::new(),
        }
    }

    #[must_use]
    pub const fn source_id(&self) -> AssetId {
        self.primary.reference.source_id()
    }

    #[must_use]
    pub const fn primary(&self) -> &ImportedProduct {
        &self.primary
    }

    #[must_use]
    pub fn subproducts(&self) -> &[ImportedProduct] {
        &self.subproducts
    }

    #[must_use]
    pub fn get(&self, reference: AssetProductRef) -> Option<&ImportedProduct> {
        if reference == self.primary.reference {
            return Some(&self.primary);
        }
        let index = self
            .subproducts
            .binary_search_by_key(&reference, |product| product.reference)
            .ok()?;
        self.subproducts.get(index)
    }

    pub fn products(&self) -> impl Iterator<Item = &ImportedProduct> {
        iter::once(&self.primary).chain(&self.subproducts)
    }

    pub fn into_products(self) -> impl Iterator<Item = ImportedProduct> {
        iter::once(self.primary).chain(self.subproducts)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    #[error("no asset importer is registered for '{0}'")]
    UnknownImporter(String),
    #[error(
        "asset importer ID '{0}' must be nonempty and contain no whitespace or control characters"
    )]
    InvalidImporterId(String),
    #[error("asset importer '{0}' must have a nonempty cache version")]
    EmptyImporterVersion(String),
    #[error("asset importer '{0}' is already registered")]
    DuplicateImporter(String),
    #[error("invalid asset importer extension '{0}'")]
    InvalidImporterExtension(String),
    #[error(
        "extension '{extension}' is already registered by '{existing}', requested by '{requested}'"
    )]
    DuplicateImporterExtension {
        extension: String,
        existing: String,
        requested: String,
    },
    #[error("source has {actual} bytes, exceeding the importer's {limit}-byte limit")]
    SourceTooLarge { actual: usize, limit: usize },
    #[error("a subproduct name must be nonempty")]
    EmptyProductName,
    #[error(transparent)]
    Identity(#[from] AssetProductIdentityError),
    #[error("expected a primary product, got '{0}'")]
    ExpectedPrimary(AssetProductRef),
    #[error("expected products of source '{expected}', got source '{actual}'")]
    WrongSource { expected: AssetId, actual: AssetId },
    #[error("the import bundle contains duplicate product '{0}'")]
    DuplicateProduct(AssetProductRef),
    #[error("no dependency source is available to read asset '{0}'")]
    NoDependencySource(AssetId),
    #[error("no scoped project source is available for this import")]
    NoProjectSource,
    #[error("could not resolve companion asset '{path}': {source}")]
    ResolveDependency { path: String, source: io::Error },
    #[error("importers that read dependency source '{0}' must opt out of shared caching")]
    CachedDependencyRead(AssetId),
    #[error("could not read dependency source '{id}': {source}")]
    ReadDependency { id: AssetId, source: io::Error },
    #[error("import adapter failed: {0}")]
    Adapter(#[source] Box<dyn Error + Send + Sync>),
}

impl ImportError {
    #[must_use]
    pub fn adapter(error: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self::Adapter(error.into())
    }
}
