//! Source importers shared by project Cook and development asset sources.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    error::Error,
    io, iter,
    sync::Arc,
};

use nara_core::{AssetId, vfs::AssetSource};

use crate::{
    AssetDependencyEdge, AssetMeta, AssetProductIdentityError, AssetProductRef, AssetSourcePath,
    NpakEntryKind, ProductCompression, SuffixClassification, classification::dot_suffixes,
    classify_authoring_suffix,
};

#[cfg(any(unix, windows))]
use crate::{AssetPathScope, source::ProjectAssetSource};

#[cfg(any(unix, windows))]
pub(crate) mod project_dependencies;
#[cfg(any(unix, windows))]
pub use project_dependencies::ImportDependencyIo;
#[cfg(all(any(unix, windows), any(feature = "cook", feature = "runtime")))]
use project_dependencies::{DependencyManifest, DependencyRecorder};

pub(crate) const DEFAULT_SOURCE_LIMIT: usize = 256 * 1024 * 1024;

/// Registers the built-in importer for source bytes stored directly as raw products.
#[cfg(all(feature = "cooked", any(unix, windows)))]
pub fn register_raw_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        crate::RAW_IMPORTER,
        "nara.raw.v1",
        crate::cooked::MAX_NPAK_ENTRY_BYTES,
        crate::RAW_EXTENSIONS,
        |bytes, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                Vec::new(),
            ))
        },
    )
}

/// Converts a source asset into the products it publishes for one target.
pub trait AssetImporter: Send + Sync + 'static {
    /// The case-sensitive importer ID written in the source's `.meta` file.
    fn id(&self) -> &str;

    /// Stable cache version. Change it whenever the same inputs can produce a different bundle.
    fn version(&self) -> &str;

    /// Filename suffixes used to choose this importer for newly discovered sources.
    fn extensions(&self) -> &[&str] {
        &[]
    }

    /// Whether this adapter needs the source path or scoped companion access. Returning `false`
    /// gives the adapter a path-free context and permits cache reuse after the source moves.
    fn uses_source_path(&self) -> bool {
        true
    }

    /// Maximum source bytes to read before calling the importer. The default is 256 MiB.
    fn source_limit(&self) -> usize {
        DEFAULT_SOURCE_LIMIT
    }

    /// Whether Cook and the development runtime can reuse this importer's outputs. Use the
    /// scoped companion reader to track project files, and return `false` for untracked inputs.
    fn caches_outputs(&self) -> bool {
        true
    }

    /// Optional semantic settings fingerprint mixed into the contextual cache key alongside the
    /// complete sidecar. Derive it without reading project files or importing source bytes.
    fn cache_settings_fingerprint(
        &self,
        _ctx: &ImportContext<'_>,
    ) -> Result<Option<u64>, ImportError> {
        Ok(None)
    }

    /// Produces the source's complete bundle. Use [`ImporterRegistry::import`] to enforce
    /// the target's cache contract and this importer's source limit.
    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError>;

    /// Derives typed runtime links from a cooked product, including deferred references.
    /// Project mounts inspect both freshly imported and cached products. This method only
    /// inspects the product and must not read other project files.
    fn product_dependency_edges(
        &self,
        _product: &ImportedProduct,
    ) -> Result<Vec<AssetDependencyEdge>, ImportError> {
        Ok(Vec::new())
    }
}

/// The sidecar, target, and optional UUID-addressed source available to an importer.
#[derive(Clone)]
pub struct ImportContext<'a> {
    source_id: AssetId,
    meta: &'a AssetMeta,
    target: &'a str,
    source: DependencySource<'a>,
    source_path: Option<&'a AssetSourcePath>,
    #[cfg(any(unix, windows))]
    project: Option<ImportDependencyIo>,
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
            #[cfg(any(unix, windows))]
            project: None,
        }
    }

    /// Gives uncached importers access to raw source bytes through the standard UUID paths.
    #[must_use]
    pub fn with_source(mut self, source: &'a dyn AssetSource) -> Self {
        self.source = DependencySource::Available(source);
        self
    }

    /// Attaches the project's logical source path for diagnostics and contextual cache keys.
    #[must_use]
    pub fn with_source_path(mut self, path: &'a AssetSourcePath) -> Self {
        self.source_path = Some(path);
        self
    }

    /// Attaches a project catalogue snapshot and grants companion access within `scope`.
    /// The entry's catalogue record supplies its logical path.
    #[cfg(any(unix, windows))]
    #[must_use]
    pub fn with_project_source(
        mut self,
        source: &ProjectAssetSource<'a>,
        scope: AssetPathScope,
    ) -> Self {
        if let Some(record) = source.record(self.source_id) {
            self.source_path = Some(record.path());
            self.project = ImportDependencyIo::new(source, scope, record.path());
        } else {
            self.project = None;
        }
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

    /// Deserializes the sidecar's RON settings into the importer's settings type.
    pub fn settings<T: serde::Deserialize<'a>>(&self) -> Result<T, ImportError> {
        self.meta.settings().map_err(ImportError::adapter)
    }

    #[must_use]
    pub const fn target(&self) -> &'a str {
        self.target
    }

    #[must_use]
    pub const fn source_path(&self) -> Option<&'a AssetSourcePath> {
        self.source_path
    }

    /// Resolves a portable path relative to the entry file. Parent segments may walk up to the
    /// selected asset root. Failed lookups disable reuse of this import's bundle.
    #[cfg(any(unix, windows))]
    pub fn resolve_relative_path(&self, rel: &str) -> Result<AssetId, ImportError> {
        let project = self.project.as_ref().ok_or(ImportError::NoProjectSource)?;
        project
            .resolve_relative(rel)
            .map_err(|source| ImportError::ResolveDependency {
                path: rel.to_owned(),
                source,
            })
    }

    /// Reads a registered companion within the scope and records its content and sidecar.
    /// The read must fit both `limit` and the project companion limit (256 MiB).
    #[cfg(any(unix, windows))]
    pub fn read_dependency_source(
        &self,
        id: AssetId,
        limit: usize,
    ) -> Result<Vec<u8>, ImportError> {
        let project = self.project.as_ref().ok_or(ImportError::NoProjectSource)?;
        project
            .read_id(id, limit.min(DEFAULT_SOURCE_LIMIT))
            .map_err(|source| ImportError::ReadDependency { id, source })
    }

    /// Reads a tracked source and its verified sidecar from the same project lookup.
    #[cfg(any(unix, windows))]
    pub fn read_dependency_source_with_meta(
        &self,
        id: AssetId,
        limit: usize,
    ) -> Result<(Vec<u8>, AssetMeta), ImportError> {
        self.project
            .as_ref()
            .ok_or(ImportError::NoProjectSource)?
            .read_id_with_meta(id, limit.min(DEFAULT_SOURCE_LIMIT))
            .map_err(|source| ImportError::ReadDependency { id, source })
    }

    /// Clones the scoped reader for parsers that require owned, unwind-safe I/O.
    #[cfg(any(unix, windows))]
    #[must_use]
    pub fn dependency_io(&self) -> Option<ImportDependencyIo> {
        self.project.clone()
    }

    #[cfg(all(any(unix, windows), any(feature = "cook", feature = "runtime")))]
    pub(crate) fn dependencies_match(&self, manifest: &DependencyManifest) -> bool {
        manifest.is_empty()
            || self
                .project
                .as_ref()
                .is_some_and(|project| project.matches(manifest))
    }

    /// Derives a subproduct UUIDv5 from the source UUID and the exact bytes of a stable name.
    /// Use an intrinsic name that survives edits and reordering.
    pub fn named_subproduct(&self, name: &str) -> Result<AssetProductRef, ImportError> {
        AssetProductRef::named(self.source_id, name).ok_or(ImportError::EmptyProductName)
    }

    /// Reads another source by stable ID. Registry dispatch enables this for importers that
    /// opt out of caching. Declare product dependencies on the products that use them.
    pub fn read_source(&self, id: AssetId) -> Result<Vec<u8>, ImportError> {
        let source = match self.source {
            DependencySource::Available(source) => source,
            DependencySource::Unavailable => {
                #[cfg(any(unix, windows))]
                if let Some(project) = &self.project {
                    return project
                        .read_id(id, usize::MAX)
                        .map_err(|source| ImportError::ReadDependency { id, source });
                }
                return Err(ImportError::NoDependencySource(id));
            }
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

/// Importers indexed by the exact ID stored in a sidecar. Clones share registered adapters.
#[derive(Clone, Default)]
pub struct ImporterRegistry {
    importers: BTreeMap<String, Arc<dyn AssetImporter>>,
    extensions: BTreeMap<String, String>,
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
                let mut extensions = BTreeSet::new();
                for &suffix in importer.extensions() {
                    let extension = suffix.strip_prefix('.').unwrap_or(suffix);
                    if !extension.split('.').all(|part| {
                        !part.is_empty()
                            && part.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                            })
                    }) {
                        return Err(ImportError::InvalidImporterExtension(suffix.to_owned()));
                    }
                    let extension = extension.to_ascii_lowercase();
                    if let Some(existing) = self.extensions.get(&extension) {
                        return Err(ImportError::DuplicateImporterExtension {
                            extension,
                            existing: existing.clone(),
                            requested: id.to_owned(),
                        });
                    }
                    extensions.insert(extension);
                }
                self.extensions
                    .extend(extensions.into_iter().map(|suffix| (suffix, id.to_owned())));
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
            extensions: &[],
            source_limit,
            uses_source_path: true,
            import,
        })
    }

    /// Registers a byte adapter whose result can be reused when the source moves.
    pub fn register_path_independent_adapter(
        &mut self,
        id: impl Into<String>,
        version: impl Into<String>,
        import: impl Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), ImportError> {
        self.register_limited_path_independent_adapter(id, version, DEFAULT_SOURCE_LIMIT, import)
    }

    /// Registers a path-independent byte adapter with a format-specific source byte limit.
    pub fn register_limited_path_independent_adapter(
        &mut self,
        id: impl Into<String>,
        version: impl Into<String>,
        source_limit: usize,
        import: impl Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), ImportError> {
        self.register_limited_path_independent_adapter_with_extensions(
            id,
            version,
            source_limit,
            &[],
            import,
        )
    }

    /// Registers a path-independent byte adapter and its filename suffixes for discovery.
    pub fn register_limited_path_independent_adapter_with_extensions(
        &mut self,
        id: impl Into<String>,
        version: impl Into<String>,
        source_limit: usize,
        extensions: &'static [&'static str],
        import: impl Fn(&[u8], &ImportContext<'_>) -> Result<ImportedBundle, ImportError>
        + Send
        + Sync
        + 'static,
    ) -> Result<(), ImportError> {
        self.register(Adapter {
            id: id.into(),
            version: version.into(),
            extensions,
            source_limit,
            uses_source_path: false,
            import,
        })
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&dyn AssetImporter> {
        self.importers.get(id).map(Arc::as_ref)
    }

    /// Selects the importer that discovery would assign for the longest recognized suffix,
    /// ignoring ASCII case. Ambiguous formats requiring explicit `.meta` return `None`.
    #[must_use]
    pub fn importer_for_path(&self, path: &AssetSourcePath) -> Option<&str> {
        self.match_importer_for_path(path)
            .map(|(_, importer)| importer)
    }

    /// Returns the matched suffix and importer ID using the same discovery rules as
    /// [`crate::ProjectAssetDatabase::scan_with_importers`]. Registrations win ties.
    #[must_use]
    pub fn match_importer_for_path(&self, path: &AssetSourcePath) -> Option<(&str, &str)> {
        match self.classify_for_discovery(path)? {
            SuffixClassification::Importer {
                suffix, importer, ..
            } => Some((suffix, importer)),
            SuffixClassification::RequiresExplicitMeta { .. }
            | SuffixClassification::UnsupportedDiscovery { .. } => None,
        }
    }

    /// Classifies `path` for asset discovery using both registered suffixes and canonical built-in
    /// rules. Longest dot-delimited suffix wins; explicit registrations win exact-length ties.
    #[must_use]
    pub fn classify_for_discovery(
        &self,
        path: &AssetSourcePath,
    ) -> Option<SuffixClassification<'_>> {
        let registered = self.registered_importer_for_path(path);
        let builtin = classify_authoring_suffix(path);
        match registered {
            Some((suffix, importer))
                if builtin.is_none_or(|rule| suffix.len() >= rule.suffix().len()) =>
            {
                Some(SuffixClassification::Importer {
                    suffix,
                    importer,
                    primary_kind: None,
                })
            }
            _ => builtin,
        }
    }

    /// Returns the longest suffix and importer explicitly registered on this registry, ignoring
    /// built-in authoring defaults.
    #[must_use]
    pub fn registered_importer_for_path(&self, path: &AssetSourcePath) -> Option<(&str, &str)> {
        let lowercase = path.as_str().to_ascii_lowercase();
        dot_suffixes(&lowercase)
            .find_map(|suffix| self.extensions.get_key_value(suffix))
            .map(|(suffix, importer)| (suffix.as_str(), importer.as_str()))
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
        let importer = self.resolve_for_input(ctx.meta(), bytes.len())?;
        let mut ctx = ctx.clone();
        if importer.caches_outputs() {
            ctx.source = DependencySource::CacheableImporter;
        }
        if !importer.uses_source_path() {
            ctx.source_path = None;
            #[cfg(any(unix, windows))]
            {
                ctx.project = None;
            }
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

    pub(crate) fn resolve_for_input(
        &self,
        meta: &AssetMeta,
        len: usize,
    ) -> Result<&dyn AssetImporter, ImportError> {
        let importer = self.resolve(meta)?;
        let limit = importer.source_limit();
        if len > limit {
            return Err(ImportError::SourceTooLarge { actual: len, limit });
        }
        Ok(importer)
    }

    #[cfg(all(any(unix, windows), any(feature = "cook", feature = "runtime")))]
    pub fn import_with_dependencies(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>), ImportError> {
        if !self
            .resolve_for_input(ctx.meta(), bytes.len())?
            .caches_outputs()
        {
            return self.import(bytes, ctx).map(|bundle| (bundle, None));
        }
        let mut ctx = ctx.clone();
        let recorder = DependencyRecorder::default();
        if let Some(project) = &mut ctx.project {
            project.record_to(recorder.clone());
        }
        let result = self.import(bytes, &ctx);
        let dependencies = recorder.finish();
        result.map(|bundle| (bundle, dependencies))
    }
}

struct Adapter<F> {
    id: String,
    version: String,
    extensions: &'static [&'static str],
    source_limit: usize,
    uses_source_path: bool,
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

    fn extensions(&self) -> &[&str] {
        self.extensions
    }

    fn source_limit(&self) -> usize {
        self.source_limit
    }

    fn uses_source_path(&self) -> bool {
        self.uses_source_path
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
