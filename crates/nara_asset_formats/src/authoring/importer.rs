//! Source importers shared by project Cook and development asset sources.

pub use nara_asset_core::{ImportError, ImportedBundle, ImportedProduct};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};

use nara_core::{AssetId, vfs::AssetSource};

use crate::{
    AssetDependencyEdge, AssetMeta, AssetProductRef, AssetSourcePath, SuffixClassification,
    classify_authoring_suffix, dot_suffixes,
};

#[cfg(all(feature = "project-import", any(unix, windows)))]
use crate::AssetPathScope;

#[cfg(all(feature = "project-import", any(unix, windows)))]
pub mod project_dependencies;
#[cfg(all(feature = "project-import", any(unix, windows)))]
use project_dependencies::DependencyManifest;
#[cfg(all(feature = "project-import", any(unix, windows)))]
pub use project_dependencies::{ImportDependencyIo, ProjectImportSource};

pub use nara_asset_core::source::DEFAULT_SOURCE_LIMIT;

/// Converts a source asset into the products it publishes for one target.
/// The concrete implementation identity is available through [`std::any::Any`]
/// for comparing registrations within a process. Only IDs and versions go on disk.
pub trait AssetImporter: Send + Sync + std::any::Any {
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
    texture_profile: nara_asset_core::TextureProfile,
    texture_constraints: Option<&'a nara_asset_core::TextureConstraints>,
    source: DependencySource<'a>,
    source_path: Option<&'a AssetSourcePath>,
    #[cfg(all(feature = "project-import", any(unix, windows)))]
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
        let source_id = meta.id();
        Self {
            source_id,
            meta,
            target,
            texture_profile: Default::default(),
            texture_constraints: None,
            source: DependencySource::Unavailable,
            source_path: None,
            #[cfg(all(feature = "project-import", any(unix, windows)))]
            project: None,
        }
    }

    #[must_use]
    pub fn with_texture_profile(mut self, profile: nara_asset_core::TextureProfile) -> Self {
        self.texture_profile = profile;
        self
    }

    /// Consumer constraints for this source, including named image subproducts.
    #[must_use]
    pub fn with_texture_constraints(
        mut self,
        constraints: &'a nara_asset_core::TextureConstraints,
    ) -> Self {
        self.texture_constraints = Some(constraints);
        self
    }

    pub const fn texture_constraints(&self) -> Option<&nara_asset_core::TextureConstraints> {
        self.texture_constraints
    }

    pub fn product_texture_profile(
        &self,
        product: AssetProductRef,
    ) -> nara_asset_core::TextureProfile {
        self.resolve_texture_profile(product, false)
    }

    /// The requested target before applying any per-product constraints.
    pub fn requested_texture_profile(&self) -> nara_asset_core::TextureProfile {
        self.texture_profile
    }

    /// Resolve storage for a raster importer that can verify decoded cutout coverage.
    pub fn resolve_texture_profile(
        &self,
        product: AssetProductRef,
        explicit_cutout: bool,
    ) -> nara_asset_core::TextureProfile {
        if self
            .texture_constraints
            .is_some_and(|c| c.requires_rgba8(product, explicit_cutout))
        {
            nara_asset_core::TextureProfile::Rgba8
        } else {
            self.texture_profile
        }
    }

    pub fn texture_profile(&self) -> nara_asset_core::TextureProfile {
        self.product_texture_profile(AssetProductRef::primary(self.source_id))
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
    #[cfg(all(feature = "project-import", any(unix, windows)))]
    #[must_use]
    pub fn with_project_source(
        mut self,
        source: &impl ProjectImportSource<'a>,
        scope: AssetPathScope,
    ) -> Self {
        if let Some(record) = source.record(self.source_id) {
            self.source_path = Some(record.path());
            self.project = source.dependency_io(scope, record.path());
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
    #[cfg(all(feature = "project-import", any(unix, windows)))]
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
    #[cfg(all(feature = "project-import", any(unix, windows)))]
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
    #[cfg(all(feature = "project-import", any(unix, windows)))]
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
    #[cfg(all(feature = "project-import", any(unix, windows)))]
    #[must_use]
    pub fn dependency_io(&self) -> Option<ImportDependencyIo> {
        self.project.clone()
    }

    #[cfg(all(feature = "project-import", any(unix, windows)))]
    pub fn observe_dependencies<T>(
        &self,
        read: impl FnOnce(&Self) -> T,
    ) -> (T, Option<DependencyManifest>) {
        let Some(project) = &self.project else {
            return (read(self), Some(DependencyManifest::default()));
        };
        project.observe_dependencies(|project| {
            let mut ctx = self.clone();
            ctx.project = Some(project);
            read(&ctx)
        })
    }

    #[cfg(all(feature = "project-import", any(unix, windows)))]
    pub fn dependencies_match(&self, manifest: &DependencyManifest) -> bool {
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
                #[cfg(all(feature = "project-import", any(unix, windows)))]
                if let Some(project) = &self.project {
                    return project
                        .read_id(id, DEFAULT_SOURCE_LIMIT)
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

    /// Remove the adapter and its suffix claims from this registry only.
    pub fn unregister(&mut self, id: &str) {
        self.importers.remove(id);
        self.extensions.retain(|_, owner| owner != id);
    }

    /// Adds an importer under its ID. A duplicate leaves the first registration in place.
    pub fn register(&mut self, importer: impl AssetImporter) -> Result<(), ImportError> {
        let id = importer.id();
        if AssetMeta::validate_importer(id).is_err() {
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
    /// [`Self::classify_for_discovery`]. Registrations win ties.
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
            #[cfg(all(feature = "project-import", any(unix, windows)))]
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
        for product in bundle.products() {
            if let Some(limit) = product.kind.default_max_product_bytes()
                && product.bytes.len() > limit
            {
                return Err(ImportError::adapter(std::io::Error::new(
                    std::io::ErrorKind::FileTooLarge,
                    format!("{:?} product exceeds {limit} bytes", product.kind),
                )));
            }
        }
        Ok(bundle)
    }

    pub fn resolve_for_input(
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

    #[cfg(all(feature = "project-import", any(unix, windows)))]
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
        let (result, dependencies) = ctx.observe_dependencies(|ctx| self.import(bytes, ctx));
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
