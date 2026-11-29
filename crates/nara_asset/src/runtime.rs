use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap},
    error::Error,
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use nara_app::{App, CoreStage, PluginError};
use nara_core::AssetId;
use nara_ecs::{
    World,
    schedule::{IntoScheduleConfigs, SystemSet},
};

use crate::{
    ASSET_PLUGIN_ID, Asset, AssetError, AssetEvents, AssetId as RuntimeId, AssetPath,
    AssetPathError, AssetProductRef, AssetServer, AssetStateError, AssetStates, AssetVersion,
    Assets, Handle, LoadState, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode,
    RuntimeAssetSource, plugin::publish_asset_version,
};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AssetLoadError {
    #[error("install AssetPlugin before loading runtime assets")]
    MissingPlugin,
    #[error(transparent)]
    Request(#[from] AssetError),
    #[error(transparent)]
    Path(#[from] AssetPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    #[error(transparent)]
    Scan(#[from] crate::AssetScanError),
    #[cfg(feature = "cooked")]
    #[error(transparent)]
    Archive(#[from] crate::cooked::NpakError),
    #[error("could not read asset '{id}': {source}")]
    Read { id: AssetId, source: io::Error },
    #[error("could not read asset product '{reference}': {source}")]
    ReadProduct {
        reference: AssetProductRef,
        source: io::Error,
    },
    #[error("the runtime source does not contain asset product '{0}'")]
    MissingProduct(AssetProductRef),
    #[cfg(feature = "authoring")]
    #[error("could not import asset product '{reference}': {source}")]
    ImportProduct {
        reference: AssetProductRef,
        source: crate::ImportError,
    },
    #[error("asset '{id}' has kind {actual:?}; expected {expected:?}")]
    WrongKind {
        id: AssetId,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("could not decode asset product '{reference}': {source}")]
    Decode {
        reference: AssetProductRef,
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("asset product '{reference}' loader panicked: {message}")]
    LoaderPanicked {
        reference: AssetProductRef,
        message: String,
    },
    #[error("asset product '{reference}' failed to load: {message}")]
    PreviouslyFailed {
        reference: AssetProductRef,
        message: String,
    },
    #[error(transparent)]
    Publish(#[from] AssetStateError),
}

impl AssetLoadError {
    pub(crate) fn into_kind_request(self, reference: AssetProductRef) -> AssetError {
        match self {
            Self::Request(error) => error,
            error => AssetError::RuntimeProductLookup {
                reference,
                message: error.to_string(),
            },
        }
    }
}

/// Reads all bytes for one load from the same source and records dependency edges.
pub struct AssetLoadContext<'a> {
    reference: AssetProductRef,
    mode: RuntimeAssetMode,
    backend: &'a dyn RuntimeAssetBackend,
    dependencies: Vec<AssetProductRef>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_import: Option<&'a ProjectImport>,
}

impl AssetLoadContext<'_> {
    #[must_use]
    pub const fn id(&self) -> AssetId {
        self.reference.source_id()
    }

    #[must_use]
    pub const fn reference(&self) -> AssetProductRef {
        self.reference
    }

    #[must_use]
    pub const fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    #[cfg(feature = "authoring")]
    #[must_use]
    pub fn meta(&self) -> Option<crate::AssetMeta> {
        self.meta_for(self.id())
    }

    #[cfg(feature = "authoring")]
    #[must_use]
    pub fn meta_for(&self, id: AssetId) -> Option<crate::AssetMeta> {
        self.backend.meta(id)
    }

    /// Checks a reference using the mounted source's kind metadata.
    pub fn validate_dependency_kind(
        &self,
        id: AssetId,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.validate_product_dependency_kind(AssetProductRef::primary(id), expected)
    }

    pub fn validate_product_dependency_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if let Some(import) = self.local_import(reference) {
            return import.validate_product_kind(reference, expected);
        }
        self.backend.validate_product_kind(reference, expected)
    }

    /// Records a linked product after validating its known kind. Its bytes load independently.
    pub fn depend_on_product(
        &mut self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        self.validate_product_dependency_kind(reference, expected)?;
        self.dependencies.push(reference);
        Ok(())
    }

    pub fn read_dependency(
        &mut self,
        id: AssetId,
        expected_cooked_kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product_dependency(AssetProductRef::primary(id), expected_cooked_kind)
    }

    pub fn read_product_dependency(
        &mut self,
        reference: AssetProductRef,
        expected_cooked_kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        let payload = self.local_import(reference).map_or_else(
            || self.backend.read_product(reference, expected_cooked_kind),
            |import| import.read_product(reference, expected_cooked_kind),
        )?;
        #[cfg(not(all(feature = "authoring", feature = "hot-reload", any(unix, windows))))]
        let payload = self.backend.read_product(reference, expected_cooked_kind)?;
        self.dependencies.push(reference);
        self.dependencies.extend(payload.dependencies);
        Ok(payload.bytes)
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn local_import(&self, reference: AssetProductRef) -> Option<&ProjectImport> {
        self.project_import
            .filter(|import| import.bundle.source_id() == reference.source_id())
    }
}

/// Decodes one type of runtime asset on the asset server's worker or synchronous path.
pub trait AssetLoader: Send + Sync + 'static {
    type Asset: Asset;
    type Error: Error + Send + Sync + 'static;

    fn cooked_kind(&self) -> Option<NpakEntryKind>;

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error>;
}

/// Decodes an asset without publishing it. Authoring workflows can validate a replacement
/// against a staged byte source before changing the live world.
pub fn prepare_asset<L: AssetLoader>(
    source: &RuntimeAssetSource,
    id: AssetId,
    loader: &L,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    prepare_asset_product(source, AssetProductRef::primary(id), loader)
}

/// Decodes an exact product without publishing it.
pub fn prepare_asset_product<L: AssetLoader>(
    source: &RuntimeAssetSource,
    reference: AssetProductRef,
    loader: &L,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    catch_asset_load(reference, || {
        let backend = source.backend();
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if let Some(import) = source.project_import(reference)? {
            return prepare_project_product(source, &import, reference, loader);
        }
        let payload = backend.read_product(reference, AssetLoader::cooked_kind(loader))?;
        decode_asset_product(
            backend,
            reference,
            payload,
            loader,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            None,
        )
    })
}

fn decode_asset_product<L: AssetLoader>(
    backend: &dyn RuntimeAssetBackend,
    reference: AssetProductRef,
    payload: crate::RuntimeAssetPayload,
    loader: &L,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_import: Option<&ProjectImport>,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    let mut context = AssetLoadContext {
        reference,
        mode: payload.mode,
        backend,
        dependencies: payload.dependencies,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        project_import,
    };
    let value = loader
        .load(&payload.bytes, &mut context)
        .map_err(|source| AssetLoadError::Decode {
            reference,
            source: Box::new(source),
        })?;
    context.dependencies.sort_unstable();
    context.dependencies.dedup();
    Ok(PreparedAsset {
        value,
        dependencies: context.dependencies,
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        project_inputs: project_import.map(|import| Arc::clone(&import.inputs)),
    })
}

pub(crate) fn catch_asset_load<T>(
    reference: AssetProductRef,
    load: impl FnOnce() -> Result<T, AssetLoadError>,
) -> Result<T, AssetLoadError> {
    catch_unwind(AssertUnwindSafe(load)).unwrap_or_else(|mut panic| {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("non-string panic payload")
            .to_owned();
        // Dropping a custom panic payload can unwind too.
        while let Err(next) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
            panic = next;
        }
        Err(AssetLoadError::LoaderPanicked { reference, message })
    })
}

/// A decoded value with the byte dependencies observed while preparing it.
pub struct PreparedAsset<T> {
    value: T,
    dependencies: Vec<AssetProductRef>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_inputs: Option<Arc<ProjectImportInputs>>,
}

impl<T: Asset> PreparedAsset<T> {
    /// Wraps an already prepared value without any external byte dependencies.
    pub fn from_value(value: T) -> Self {
        Self {
            value,
            dependencies: Vec::new(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project_inputs: None,
        }
    }

    #[must_use]
    pub fn value(&self) -> &T {
        &self.value
    }

    #[must_use]
    pub fn dependencies(&self) -> &[AssetProductRef] {
        &self.dependencies
    }

    /// Commits the value, load state, dependency edges, and asset event together.
    pub fn publish(self, world: &mut World, handle: Handle<T>) -> Result<(), AssetLoadError> {
        let version = publication_states(world)?.next_version(handle.id())?;
        self.publish_version(world, handle, version);
        Ok(())
    }

    fn publish_version(
        self,
        world: &mut World,
        handle: Handle<T>,
        version: AssetVersion,
    ) -> Option<T> {
        let previous = publish_asset_version(world, handle, self.value, version);
        let mut states = world.resource_mut::<AssetStates>();
        states.set_dependencies(handle.id(), self.dependencies);
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        if let Some(slot) = states.published_slot_revision(handle.id()).cloned()
            && let Some(mut imports) = world.get_resource_mut::<PublishedProjectImports>()
        {
            if let Some(inputs) = self.project_inputs {
                imports.0.insert(handle.id(), (slot, inputs));
            } else {
                imports.0.remove(&handle.id());
            }
        }
        previous
    }

    fn into_publication(self, handle: RuntimeId) -> DecodedAsset {
        Box::new(move |world, version| {
            self.publish_version(world, Handle::new(handle), version)
                .map(|previous| Box::new(previous) as Box<dyn Asset>)
        })
    }
}

fn publication_states(world: &World) -> Result<&AssetStates, AssetLoadError> {
    if !world.contains_resource::<AssetEvents>() {
        return Err(AssetLoadError::MissingPlugin);
    }
    world
        .get_resource::<AssetStates>()
        .ok_or(AssetLoadError::MissingPlugin)
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
pub(crate) struct ProjectImport {
    pub(crate) bundle: crate::ImportedBundle,
    pub(crate) inputs: Arc<ProjectImportInputs>,
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[cfg_attr(feature = "hot-reload", derive(PartialEq, Eq))]
pub(crate) struct ProjectImportInputs {
    #[cfg(feature = "hot-reload")]
    pub(crate) mount: crate::revision::RevisionIdentity,
    pub(crate) content: blake3::Hash,
    pub(crate) sidecar: blake3::Hash,
    pub(crate) dependencies: Option<crate::importer::project_dependencies::DependencyManifest>,
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
#[derive(Default, nara_ecs::Resource)]
struct PublishedProjectImports(
    BTreeMap<RuntimeId, (crate::AssetSlotRevision, Arc<ProjectImportInputs>)>,
);

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
fn prepare_project_product<L: AssetLoader>(
    source: &RuntimeAssetSource,
    import: &ProjectImport,
    reference: AssetProductRef,
    loader: &L,
) -> Result<PreparedAsset<L::Asset>, AssetLoadError> {
    let payload = import.read_product(reference, AssetLoader::cooked_kind(loader))?;
    decode_asset_product(source.backend(), reference, payload, loader, Some(import))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AssetLoaderRegistry {
    loaders: HashMap<TypeId, RegisteredLoader>,
}

impl AssetLoaderRegistry {
    #[must_use]
    pub fn contains<T: Asset>(&self) -> bool {
        self.loaders.contains_key(&TypeId::of::<T>())
    }
}

#[derive(Clone)]
struct RegisteredLoader(Arc<dyn ErasedLoader>);

impl fmt::Debug for RegisteredLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredLoader").finish_non_exhaustive()
    }
}

impl PartialEq for RegisteredLoader {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RegisteredLoader {}

type DecodedAsset =
    Box<dyn FnOnce(&mut World, AssetVersion) -> Option<Box<dyn Asset>> + Send + Sync>;

trait ErasedLoader: Send + Sync {
    fn cooked_kind(&self) -> Option<NpakEntryKind>;
    fn request(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<RuntimeId, AssetError>;
    fn read(
        &self,
        request: Request,
        source: &RuntimeAssetSource,
    ) -> Result<DecodedAsset, AssetLoadError>;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn read_project_import(
        &self,
        reference: AssetProductRef,
        handle: RuntimeId,
        source: &RuntimeAssetSource,
        import: &ProjectImport,
    ) -> Result<DecodedAsset, AssetLoadError>;
    fn is_resident(&self, world: &World, handle: RuntimeId) -> bool;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn published_slot_matches(
        &self,
        world: &World,
        handle: RuntimeId,
        slot: &crate::AssetSlotRevision,
    ) -> bool;
}

impl<L: AssetLoader> ErasedLoader for L {
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        AssetLoader::cooked_kind(self)
    }

    fn request(
        &self,
        server: &mut AssetServer,
        reference: AssetProductRef,
    ) -> Result<RuntimeId, AssetError> {
        server.load_product::<L::Asset>(reference).map(Handle::id)
    }

    fn read(
        &self,
        request: Request,
        source: &RuntimeAssetSource,
    ) -> Result<DecodedAsset, AssetLoadError> {
        let prepared = prepare_asset_product(source, request.reference, self)?;
        Ok(prepared.into_publication(request.handle))
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn read_project_import(
        &self,
        reference: AssetProductRef,
        handle: RuntimeId,
        source: &RuntimeAssetSource,
        import: &ProjectImport,
    ) -> Result<DecodedAsset, AssetLoadError> {
        let prepared = catch_asset_load(reference, || {
            prepare_project_product(source, import, reference, self)
        })?;
        Ok(prepared.into_publication(handle))
    }

    fn is_resident(&self, world: &World, handle: RuntimeId) -> bool {
        world
            .get_resource::<Assets<L::Asset>>()
            .is_some_and(|assets| assets.contains_id(handle))
    }

    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    fn published_slot_matches(
        &self,
        world: &World,
        handle: RuntimeId,
        slot: &crate::AssetSlotRevision,
    ) -> bool {
        world
            .get_resource::<Assets<L::Asset>>()
            .is_some_and(|assets| &assets.slot_revision(Handle::new(handle)) == slot)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Request {
    reference: AssetProductRef,
    handle: RuntimeId,
    asset_type: TypeId,
    requested_at: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeLoading {
    source: Option<RuntimeAssetSource>,
    source_generation: u64,
    registry: AssetLoaderRegistry,
    requests: BTreeMap<RuntimeId, Request>,
}

/// Installs a byte source and registers typed loaders for an App with `AssetPlugin`.
pub trait AssetAppExt {
    fn set_asset_source(&mut self, source: RuntimeAssetSource) -> Result<&mut Self, PluginError>;

    fn register_asset_loader<L: AssetLoader>(
        &mut self,
        loader: L,
    ) -> Result<&mut Self, PluginError>;
}

impl AssetAppExt for App {
    fn set_asset_source(&mut self, source: RuntimeAssetSource) -> Result<&mut Self, PluginError> {
        set_runtime_asset_source(self.world_mut()?, source).map_err(|error| {
            PluginError::SetupFailed {
                plugin: ASSET_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        Ok(self)
    }

    fn register_asset_loader<L: AssetLoader>(
        &mut self,
        loader: L,
    ) -> Result<&mut Self, PluginError> {
        let world = self.world_mut()?;
        let mut server = world
            .get_resource_mut::<AssetServer>()
            .ok_or_else(missing_plugin)?;
        let loaders = &mut server.runtime.registry.loaders;
        if loaders.contains_key(&TypeId::of::<L::Asset>()) {
            return Err(PluginError::SetupFailed {
                plugin: ASSET_PLUGIN_ID,
                message: format!(
                    "an asset loader is already registered for {}",
                    type_name::<L::Asset>()
                ),
            });
        }
        loaders.insert(TypeId::of::<L::Asset>(), RegisteredLoader(Arc::new(loader)));
        world.init_resource::<Assets<L::Asset>>();
        Ok(self)
    }
}

/// Mounts a byte source for future requests and restarts unfinished loads with that source.
/// Published versions remain resident until their owner replaces or removes them. Failed first
/// loads can be requested against the new source using the same handles.
pub fn set_runtime_asset_source(
    world: &mut World,
    source: RuntimeAssetSource,
) -> Result<(), AssetLoadError> {
    let mut server = world
        .get_resource_mut::<AssetServer>()
        .ok_or(AssetLoadError::MissingPlugin)?;
    if server.runtime.source.as_ref() == Some(&source) {
        return Ok(());
    }
    server.runtime.source = Some(source.clone());
    server.runtime.source_generation = server.runtime.source_generation.wrapping_add(1);
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    crate::watch::project_import_mount_changed(world, &source);
    world.insert_resource(source);
    if world.contains_resource::<AssetStates>() {
        world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
            states.reset_unpublished_failures(|id| runtime_storage_contains(world, id));
        });
    }
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    pending::restart(world);
    Ok(())
}

fn missing_plugin() -> PluginError {
    PluginError::SetupFailed {
        plugin: ASSET_PLUGIN_ID,
        message: AssetLoadError::MissingPlugin.to_string(),
    }
}

impl AssetServer {
    #[must_use]
    pub fn loader_registry(&self) -> &AssetLoaderRegistry {
        &self.runtime.registry
    }

    /// Identifies the current mount for callers that cache asset requests between updates.
    #[must_use]
    pub fn runtime_source_generation(&self) -> u64 {
        self.runtime.source_generation
    }

    /// Requests a persistent UUID and returns its typed handle immediately. Decode errors are
    /// available through [`AssetStates`] after `TaskUpdate` publishes the result.
    pub fn load_id<T: Asset>(&mut self, id: AssetId) -> Result<Handle<T>, AssetError> {
        self.load_product(AssetProductRef::primary(id))
    }

    /// Requests one exact product, including the primary product of a source.
    pub fn load_product<T: Asset>(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Handle<T>, AssetError> {
        let source = self
            .runtime
            .source
            .as_ref()
            .ok_or(AssetError::MissingRuntimeSource)?;
        let loader = self
            .runtime
            .registry
            .loaders
            .get(&TypeId::of::<T>())
            .ok_or(AssetError::MissingLoader(type_name::<T>()))?;
        if let Some(expected) = loader.0.cooked_kind() {
            source
                .backend()
                .validate_product_kind(reference, expected)?;
        }
        let handle = self.reserve_product(reference)?;
        self.runtime.requests.insert(
            handle.id(),
            Request {
                reference,
                handle: handle.id(),
                asset_type: TypeId::of::<T>(),
                requested_at: AssetStates::removal_epoch(),
            },
        );
        Ok(handle)
    }

    /// Resolves a logical path through the configured source before requesting its UUID.
    pub fn load_path<T: Asset>(&mut self, path: &str) -> Result<Handle<T>, AssetError> {
        let path = AssetPath::new(path).map_err(AssetError::InvalidPath)?;
        let id = self
            .runtime
            .source
            .as_ref()
            .ok_or(AssetError::MissingRuntimeSource)?
            .backend()
            .resolve_path(&path)
            .ok_or(AssetError::UnresolvedPath(path))?;
        self.load_id(id)
    }

    /// Requests a persistent dependency using the unique registered loader for its kind.
    /// The returned runtime ID can be queried in [`AssetStates`].
    pub fn load_dependency(&mut self, id: AssetId) -> Result<RuntimeId, AssetError> {
        self.load_product_dependency(AssetProductRef::primary(id))
    }

    /// Requests a product using the unique registered loader for its exact kind.
    pub fn load_product_dependency(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<RuntimeId, AssetError> {
        let kind = self
            .runtime
            .source
            .as_ref()
            .ok_or(AssetError::MissingRuntimeSource)?
            .backend()
            .product_kind(reference)
            .map_err(|error| error.into_kind_request(reference))?
            .ok_or_else(|| {
                if reference.is_primary() {
                    AssetError::UnknownRuntimeKind(reference.source_id())
                } else {
                    AssetError::UnknownRuntimeProductKind(reference)
                }
            })?;
        let mut loaders = self
            .runtime
            .registry
            .loaders
            .values()
            .filter(|loader| loader.0.cooked_kind() == Some(kind));
        let loader = loaders
            .next()
            .ok_or(AssetError::MissingKindLoader(kind))?
            .clone();
        if loaders.next().is_some() {
            return Err(AssetError::AmbiguousKindLoader(kind));
        }
        loader.0.request(self, reference)
    }
}

/// Returns a typed asset with its value already published. A pending request for the same UUID
/// shares its decode with the caller.
pub fn load_asset_sync<T: Asset>(
    world: &mut World,
    id: AssetId,
) -> Result<Handle<T>, AssetLoadError> {
    load_asset_product_sync(world, AssetProductRef::primary(id))
}

/// Publishes a typed product with the same identity used by asynchronous requests.
pub fn load_asset_product_sync<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Handle<T>, AssetLoadError> {
    load_sync(world, false, |server| {
        server.load_product::<T>(reference).map(Handle::id)
    })
    .map(Handle::new)
}

/// Refreshes a product from the current source while retaining its last usable value on error.
pub fn reload_asset_product_sync<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Handle<T>, AssetLoadError> {
    load_sync(world, true, |server| {
        server.load_product::<T>(reference).map(Handle::id)
    })
    .map(Handle::new)
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) fn resident_project_import_sources(
    world: &mut World,
) -> std::collections::BTreeSet<AssetId> {
    let mut sources = std::collections::BTreeSet::new();
    world.resource_scope(
        |world, mut imports: nara_ecs::Mut<PublishedProjectImports>| {
            imports.0.retain(|&handle, (slot, _)| {
                if let Some((reference, _)) = published_project_product(world, handle, slot) {
                    sources.insert(reference.source_id());
                    true
                } else {
                    false
                }
            });
        },
    );
    sources
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
fn published_project_product<'w>(
    world: &'w World,
    handle: RuntimeId,
    slot: &crate::AssetSlotRevision,
) -> Option<(AssetProductRef, &'w RegisteredLoader)> {
    let server = world.get_resource::<AssetServer>()?;
    let reference = server.product(handle)?;
    let asset_type = server.claimed_type(handle)?;
    let loader = server.runtime.registry.loaders.get(&asset_type)?;
    (world
        .get_resource::<AssetStates>()?
        .published_slot_revision(handle)
        == Some(slot)
        && loader.0.published_slot_matches(world, handle, slot))
    .then_some((reference, loader))
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) fn refresh_project_import(
    world: &mut World,
    source: &RuntimeAssetSource,
    id: AssetId,
) -> Result<(), AssetLoadError> {
    let states = publication_states(world)?;
    let products: Vec<_> = world
        .get_resource::<PublishedProjectImports>()
        .ok_or(AssetLoadError::MissingPlugin)?
        .0
        .iter()
        .filter_map(|(&handle, (slot, inputs))| {
            let (reference, loader) = published_project_product(world, handle, slot)?;
            (reference.source_id() == id)
                .then(|| (reference, handle, loader.clone(), Arc::clone(inputs)))
        })
        .collect();
    if products.is_empty() {
        return Ok(());
    }

    let staged = (|| -> Result<_, AssetLoadError> {
        let Some(import) = source.project_import(AssetProductRef::primary(id))? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let mut removed = Vec::new();
        let mut staged = Vec::new();
        for (reference, handle, loader, previous) in &products {
            if import.bundle.get(*reference).is_none() {
                removed.push((*handle, *reference));
                continue;
            }
            if import.inputs.dependencies.is_some()
                && (Arc::ptr_eq(previous, &import.inputs) || previous == &import.inputs)
                && states
                    .state(*handle)
                    .is_some_and(|state| state.load_state() == &LoadState::Loaded)
            {
                continue;
            }
            let publish = loader
                .0
                .read_project_import(*reference, *handle, source, &import)?;
            staged.push((states.next_version(*handle)?, publish));
        }
        Ok((staged, removed))
    })();
    let (staged, removed) = match staged {
        Ok(batch) => batch,
        Err(error) => {
            let message = error.to_string();
            for (_, handle, _, _) in products {
                record_project_reload_failure(world, handle, &message);
            }
            return Err(error);
        }
    };

    // Hold the old values until the whole batch is published. An asset's Drop can run code.
    let mut retired = Vec::with_capacity(staged.len());
    for (version, publish) in staged {
        retired.extend(publish(world, version));
    }
    for (handle, reference) in removed {
        record_project_reload_failure(
            world,
            handle,
            &AssetLoadError::MissingProduct(reference).to_string(),
        );
    }
    Ok(())
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
fn record_project_reload_failure(world: &mut World, handle: RuntimeId, message: &str) {
    world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
        if !matches!(states.state(handle).map(crate::AssetState::load_state), Some(LoadState::Failed { message: previous }) if previous == message) {
            states.fail_loading(handle, message.to_owned(), &mut world.resource_mut::<AssetEvents>());
        }
    });
}

/// Publishes a dependency immediately using the unique loader for its source kind.
pub fn load_dependency_sync(world: &mut World, id: AssetId) -> Result<RuntimeId, AssetLoadError> {
    load_product_dependency_sync(world, AssetProductRef::primary(id))
}

pub fn load_product_dependency_sync(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<RuntimeId, AssetLoadError> {
    load_sync(world, false, |server| {
        server.load_product_dependency(reference)
    })
}

/// Checks that a runtime load still has a usable state and a value in its typed asset storage.
#[must_use]
pub fn is_runtime_asset_resident(world: &World, id: RuntimeId) -> bool {
    if world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(id))
        .and_then(crate::AssetState::usable_version)
        .is_none()
    {
        return false;
    }
    runtime_storage_contains(world, id)
}

fn runtime_storage_contains(world: &World, id: RuntimeId) -> bool {
    let Some(server) = world.get_resource::<AssetServer>() else {
        return false;
    };
    server
        .claimed_type(id)
        .and_then(|asset_type| server.runtime.registry.loaders.get(&asset_type))
        .is_some_and(|loader| loader.0.is_resident(world, id))
}

fn load_sync(
    world: &mut World,
    refresh: bool,
    request_load: impl FnOnce(&mut AssetServer) -> Result<RuntimeId, AssetError>,
) -> Result<RuntimeId, AssetLoadError> {
    publication_states(world)?;
    let (handle, request, source, loader) = {
        let mut server = world
            .get_resource_mut::<AssetServer>()
            .ok_or(AssetLoadError::MissingPlugin)?;
        let handle = request_load(&mut server)?;
        let request = server
            .runtime
            .requests
            .remove(&handle)
            .ok_or(AssetLoadError::MissingPlugin)?;
        let source = server
            .runtime
            .source
            .clone()
            .ok_or(AssetError::MissingRuntimeSource)?;
        let loader = server
            .runtime
            .registry
            .loaders
            .get(&request.asset_type)
            .ok_or(AssetLoadError::MissingPlugin)?
            .clone();
        (handle, request, source, loader)
    };
    if !refresh && already_settled(world, request, &loader)? {
        return Ok(handle);
    }
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    let task = pending::take_current(world, handle).filter(|_| !refresh);
    let resident = loader.0.is_resident(world, handle);
    world
        .resource_mut::<AssetStates>()
        .set_loading(handle, resident);
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    let result = task.map_or_else(
        || loader.0.read(request, &source),
        nara_app::tasks::block_on,
    );
    #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
    let result = loader.0.read(request, &source);
    finish(world, handle, result)?;
    Ok(handle)
}

/// Asset publication in `CoreStage::TaskUpdate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum AssetLoadSet {
    Publish,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    app.init_resource::<pending::PendingLoads>()?;
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    app.init_resource::<PublishedProjectImports>()?;
    app.add_systems(
        CoreStage::TaskUpdate,
        update_loads.in_set(AssetLoadSet::Publish),
    )?;
    Ok(())
}

#[cfg(all(
    feature = "tasks",
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows),
    not(target_arch = "wasm32")
))]
pub(crate) fn invalidate_pending_project_imports(world: &mut World) {
    if let Some(mut pending) = world.get_resource_mut::<pending::PendingLoads>() {
        pending.bump_watch_epoch();
    }
}

fn update_loads(world: &mut World) {
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    pending::publish_ready(world);
    let (source, requests) = {
        let mut server = world.resource_mut::<AssetServer>();
        (
            server.runtime.source.clone(),
            std::mem::take(&mut server.runtime.requests),
        )
    };
    let Some(source) = source else { return };
    for request in requests.into_values() {
        if !world
            .resource::<AssetStates>()
            .request_is_current(request.handle, request.requested_at)
        {
            continue;
        }
        let Some(loader) = world
            .resource::<AssetServer>()
            .runtime
            .registry
            .loaders
            .get(&request.asset_type)
            .cloned()
        else {
            continue;
        };
        if !matches!(already_settled(world, request, &loader), Ok(false)) {
            continue;
        }
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        if pending::contains(world, request.handle) {
            continue;
        }
        let resident = loader.0.is_resident(world, request.handle);
        world
            .resource_mut::<AssetStates>()
            .set_loading(request.handle, resident);
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        pending::spawn(world, request, source.clone(), loader);
        #[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
        let _ = finish(world, request.handle, loader.0.read(request, &source));
    }
}

fn already_settled(
    world: &World,
    request: Request,
    loader: &RegisteredLoader,
) -> Result<bool, AssetLoadError> {
    let Some(state) = world.resource::<AssetStates>().state(request.handle) else {
        return Ok(false);
    };
    if state.usable_version().is_some() {
        return Ok(loader.0.is_resident(world, request.handle));
    }
    if let LoadState::Failed { message } = state.load_state() {
        return Err(AssetLoadError::PreviouslyFailed {
            reference: request.reference,
            message: message.clone(),
        });
    }
    Ok(false)
}

fn finish(
    world: &mut World,
    handle: RuntimeId,
    result: Result<DecodedAsset, AssetLoadError>,
) -> Result<(), AssetLoadError> {
    let result = result.and_then(|publish| {
        let version = publication_states(world)?.next_version(handle)?;
        publish(world, version);
        Ok(())
    });
    if let Err(error) = &result
        && publication_states(world).is_ok()
    {
        world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
            states.fail_loading(
                handle,
                error.to_string(),
                &mut world.resource_mut::<AssetEvents>(),
            );
        });
    }
    result
}

#[cfg(all(
    test,
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows)
))]
mod tests;

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
mod pending {
    use nara_app::tasks::{Task, block_on, io_pool};
    use nara_ecs::{Mut, Resource};

    use super::*;

    type Job = Task<Result<DecodedAsset, AssetLoadError>>;

    #[derive(Default, Resource)]
    pub(super) struct PendingLoads {
        loads: BTreeMap<RuntimeId, PendingLoad>,
        watch_epoch: u64,
    }

    impl PendingLoads {
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        pub(super) fn bump_watch_epoch(&mut self) {
            self.watch_epoch = self.watch_epoch.wrapping_add(1);
        }
    }

    struct PendingLoad {
        request: Request,
        version: AssetVersion,
        watch_epoch: u64,
        task: Job,
    }

    impl PendingLoad {
        fn is_current(&self, world: &World) -> bool {
            world
                .resource::<AssetStates>()
                .state(self.request.handle)
                .is_some_and(|state| {
                    state.version() == self.version
                        && matches!(state.load_state(), LoadState::Loading)
                })
        }
    }

    pub(super) fn contains(world: &World, handle: RuntimeId) -> bool {
        world.resource::<PendingLoads>().loads.contains_key(&handle)
    }

    pub(super) fn take_current(world: &mut World, handle: RuntimeId) -> Option<Job> {
        let mut pending = world.get_resource_mut::<PendingLoads>()?;
        let load = pending.loads.remove(&handle)?;
        (load.watch_epoch == pending.watch_epoch && load.is_current(world)).then_some(load.task)
    }

    fn requeue(world: &mut World, request: Request) {
        world
            .resource_mut::<AssetServer>()
            .runtime
            .requests
            .entry(request.handle)
            .or_insert(request);
    }

    pub(super) fn restart(world: &mut World) {
        let Some(mut pending) = world.get_resource_mut::<PendingLoads>() else {
            return;
        };
        let jobs = std::mem::take(&mut pending.loads);
        for load in jobs.into_values() {
            if load.is_current(world) {
                requeue(world, load.request);
            }
        }
    }

    pub(super) fn spawn(
        world: &mut World,
        request: Request,
        source: RuntimeAssetSource,
        loader: RegisteredLoader,
    ) {
        let version = world
            .resource::<AssetStates>()
            .version(request.handle)
            .unwrap_or(AssetVersion::ZERO);
        let task = io_pool().spawn(async move { loader.0.read(request, &source) });
        let mut pending = world.resource_mut::<PendingLoads>();
        let watch_epoch = pending.watch_epoch;
        pending.loads.insert(
            request.handle,
            PendingLoad {
                request,
                version,
                watch_epoch,
                task,
            },
        );
    }

    pub(super) fn publish_ready(world: &mut World) {
        let (watch_epoch, completed) =
            world.resource_scope(|world, mut pending: Mut<PendingLoads>| {
                let completed = pending
                    .loads
                    .extract_if(.., |_, load| {
                        !load.is_current(world) || load.task.is_finished()
                    })
                    .collect::<Vec<_>>();
                (pending.watch_epoch, completed)
            });
        for (handle, load) in completed {
            if !load.is_current(world) {
                continue;
            }
            if load.watch_epoch != watch_epoch {
                requeue(world, load.request);
            } else {
                let _ = finish(world, handle, block_on(load.task));
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn completed_worker_cannot_overwrite_a_newer_publication() {
        use std::time::{Duration, Instant};

        struct Bytes;
        impl AssetLoader for Bytes {
            type Asset = Vec<u8>;
            type Error = std::convert::Infallible;

            fn cooked_kind(&self) -> Option<NpakEntryKind> {
                None
            }

            fn load(
                &self,
                bytes: &[u8],
                _: &mut AssetLoadContext<'_>,
            ) -> Result<Vec<u8>, Self::Error> {
                Ok(bytes.to_vec())
            }
        }

        let id = "0193a100-1111-7000-8000-000000000009".parse().unwrap();
        let mut bytes = crate::source::MemoryAssetSource::new();
        bytes
            .insert(&crate::source::asset_id_path(id), b"previous")
            .unwrap();
        let mut app = App::new();
        app.add_plugin(crate::AssetPlugin).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Cooked,
            bytes,
        ))
        .unwrap();
        app.register_asset_loader(Bytes).unwrap();
        let handle = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_id::<Vec<u8>>(id)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.world().resource::<PendingLoads>().loads[&handle.id()]
            .task
            .is_finished()
        {
            assert!(Instant::now() < deadline, "the asset worker did not finish");
            std::thread::yield_now();
        }
        crate::plugin::publish_asset(app.world_mut().unwrap(), handle, b"new".to_vec()).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<Assets<Vec<u8>>>()
                .get(handle)
                .unwrap(),
            b"new"
        );
    }
}
