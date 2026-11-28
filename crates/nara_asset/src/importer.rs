//! Source importers shared by project Cook and development asset sources.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    error::Error,
    io, iter,
    sync::Arc,
};

use nara_core::{AssetId, vfs::AssetSource};
use uuid::Uuid;

use crate::{
    AssetMeta, AssetProductIdentityError, AssetProductRef, AssetSourcePath, ImportedProductId,
    NpakEntryKind,
};

const DEFAULT_SOURCE_LIMIT: usize = 256 * 1024 * 1024;

/// Converts a source asset into the products it publishes for one target.
pub trait AssetImporter: Send + Sync + 'static {
    /// The case-sensitive importer ID written in the source's `.meta` file.
    fn id(&self) -> &str;

    /// Stable cache version. Change it whenever the same inputs can produce a different bundle.
    fn version(&self) -> &str;

    /// Maximum source bytes to read before calling the importer. The default is 256 MiB.
    fn source_limit(&self) -> usize {
        DEFAULT_SOURCE_LIMIT
    }

    /// Whether the bundle depends only on the source bytes, sidecar, version, and target.
    /// Callers skip the shared cache for importers that return `false`.
    fn caches_outputs(&self) -> bool {
        true
    }

    /// Produces the source's complete bundle. Use [`ImporterRegistry::import`] to enforce
    /// the target's cache contract and this importer's source limit.
    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError>;
}

/// The sidecar, target, and optional UUID-addressed source available to an importer.
#[derive(Clone, Copy)]
pub struct ImportContext<'a> {
    source_id: AssetId,
    meta: &'a AssetMeta,
    target: &'a str,
    source: DependencySource<'a>,
    source_path: Option<&'a AssetSourcePath>,
}

#[derive(Clone, Copy)]
enum DependencySource<'a> {
    Unavailable,
    Available(&'a dyn AssetSource),
    CacheableImporter,
}

impl<'a> ImportContext<'a> {
    #[must_use]
    pub fn new(meta: &'a AssetMeta, target: &'a str) -> Self {
        let source_id = AssetId::try_from(meta.id()).expect("asset sidecars have non-nil IDs");
        Self {
            source_id,
            meta,
            target,
            source: DependencySource::Unavailable,
            source_path: None,
        }
    }

    /// Gives uncached importers access to raw source bytes through the standard UUID paths.
    #[must_use]
    pub fn with_source(mut self, source: &'a dyn AssetSource) -> Self {
        self.source = DependencySource::Available(source);
        self
    }

    /// Attaches the project's logical source path for diagnostics. The cache key omits it.
    #[must_use]
    pub fn with_source_path(mut self, path: &'a AssetSourcePath) -> Self {
        self.source_path = Some(path);
        self
    }

    #[must_use]
    pub const fn source_id(&self) -> AssetId {
        self.source_id
    }

    #[must_use]
    pub const fn meta(&self) -> &'a AssetMeta {
        self.meta
    }

    #[must_use]
    pub const fn target(&self) -> &'a str {
        self.target
    }

    #[must_use]
    pub const fn source_path(&self) -> Option<&'a AssetSourcePath> {
        self.source_path
    }

    /// Derives a subproduct UUIDv5 from the source UUID and the exact bytes of a stable name.
    /// Use an intrinsic name that survives edits and reordering.
    pub fn named_subproduct(&self, name: &str) -> Result<AssetProductRef, ImportError> {
        if name.is_empty() {
            return Err(ImportError::EmptyProductName);
        }
        let uuid = Uuid::new_v5(&self.source_id.as_uuid(), name.as_bytes());
        let product = ImportedProductId::subproduct(uuid)?;
        Ok(AssetProductRef::from_asset_id(self.source_id, product))
    }

    /// Reads another source by stable ID. Registry dispatch enables this for importers that
    /// opt out of caching. Declare product dependencies on the products that use them.
    pub fn read_source(&self, id: AssetId) -> Result<Vec<u8>, ImportError> {
        let source = match self.source {
            DependencySource::Available(source) => source,
            DependencySource::Unavailable => return Err(ImportError::NoDependencySource(id)),
            DependencySource::CacheableImporter => {
                return Err(ImportError::CachedDependencyRead(id));
            }
        };
        crate::source::read_asset(source, id)
            .map_err(|source| ImportError::ReadDependency { id, source })
    }
}

/// A single cooked product and the exact product references needed to load it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedProduct {
    pub reference: AssetProductRef,
    pub kind: NpakEntryKind,
    pub bytes: Vec<u8>,
    pub dependencies: Vec<AssetProductRef>,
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
        }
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

/// Importers indexed by the exact ID stored in a sidecar. Clones share registered adapters.
#[derive(Clone, Default)]
pub struct ImporterRegistry {
    importers: BTreeMap<String, Arc<dyn AssetImporter>>,
}

impl ImporterRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an importer under its ID. A duplicate leaves the first registration in place.
    pub fn register(&mut self, importer: impl AssetImporter) -> Result<(), ImportError> {
        let id = importer.id();
        if id.is_empty()
            || id
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(ImportError::InvalidImporterId(id.to_owned()));
        }
        if importer.version().is_empty() {
            return Err(ImportError::EmptyImporterVersion(id.to_owned()));
        }
        match self.importers.entry(id.to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(Arc::new(importer));
                Ok(())
            }
            Entry::Occupied(entry) => Err(ImportError::DuplicateImporter(entry.key().clone())),
        }
    }

    /// Registers a function or closure that adapts an existing codec to this interface.
    pub fn register_adapter(
        &mut self,
        id: impl Into<String>,
        version: impl Into<String>,
        import: impl Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), ImportError> {
        self.register_limited_adapter(id, version, DEFAULT_SOURCE_LIMIT, import)
    }

    /// Registers a cacheable adapter with a format-specific source byte limit.
    pub fn register_limited_adapter(
        &mut self,
        id: impl Into<String>,
        version: impl Into<String>,
        source_limit: usize,
        import: impl Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), ImportError> {
        self.register(Adapter {
            id: id.into(),
            version: version.into(),
            source_limit,
            import,
        })
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&dyn AssetImporter> {
        self.importers.get(id).map(Arc::as_ref)
    }

    /// Looks up the sidecar's importer so callers can retrieve its cache version.
    pub fn resolve(&self, meta: &AssetMeta) -> Result<&dyn AssetImporter, ImportError> {
        self.get(meta.importer())
            .ok_or_else(|| ImportError::UnknownImporter(meta.importer().to_owned()))
    }

    /// Dispatches to the sidecar's importer, enforcing its source limit and cache contract.
    pub fn import(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let importer = self.resolve(ctx.meta())?;
        let limit = importer.source_limit();
        if bytes.len() > limit {
            return Err(ImportError::SourceTooLarge {
                actual: bytes.len(),
                limit,
            });
        }
        let mut ctx = *ctx;
        if importer.caches_outputs() {
            ctx.source = DependencySource::CacheableImporter;
        }
        let bundle = importer.import(bytes, &ctx)?;
        if bundle.source_id() != ctx.source_id() {
            return Err(ImportError::WrongSource {
                expected: ctx.source_id(),
                actual: bundle.source_id(),
            });
        }
        Ok(bundle)
    }
}

struct Adapter<F> {
    id: String,
    version: String,
    source_limit: usize,
    import: F,
}

impl<F> AssetImporter for Adapter<F>
where
    F: Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError> + Send + Sync + 'static,
{
    fn id(&self) -> &str {
        &self.id
    }

    fn version(&self) -> &str {
        &self.version
    }

    fn source_limit(&self) -> usize {
        self.source_limit
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        (self.import)(bytes, ctx)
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
