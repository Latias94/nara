use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap},
    error::Error,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use nara_app::{App, CoreStage, PluginError};
use nara_core::AssetId;
use nara_ecs::{
    World,
    schedule::{IntoScheduleConfigs, SystemSet},
};

#[cfg(all(
    test,
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows)
))]
use crate::LoadState;
use crate::{
    ASSET_PLUGIN_ID, Asset, AssetDependencyEdge, AssetError, AssetEvents, AssetHandleId,
    AssetPathError, AssetProductRef, AssetServer, AssetStateError, AssetStates, AssetVersion,
    Assets, Handle, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
    plugin::publish_asset_version,
};

mod loader;
mod pending;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
mod project_reload;

use loader::RegisteredLoader;
pub use loader::{prepare_asset, prepare_asset_product};
#[cfg(all(
    feature = "tasks",
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows),
    not(target_arch = "wasm32")
))]
pub(crate) use pending::invalidate_pending_project_imports;
use pending::{already_settled, load_sync};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use project_reload::{ProjectImportObservations, record_project_import_observations};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use project_reload::{
    prune_project_imports, refresh_project_import, resident_project_import_sources,
};

const MAX_DEPENDENCY_DECODE_DEPTH: usize = 64;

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
    #[error("the runtime source does not contain asset product '{reference}'")]
    NotFound { reference: AssetProductRef },
    #[error("asset product '{reference}' is not resident; request it before loading")]
    NotResident { reference: AssetProductRef },
    #[error("active GPU staging leases leave fewer than {requested} of {limit} bytes available")]
    GpuStagingBusy { requested: usize, limit: usize },
    #[cfg(feature = "cooked")]
    #[error(transparent)]
    Segment(#[from] crate::SegmentError),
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
    #[error("asset dependency decode cycle at '{reference}'")]
    DependencyDecodeCycle { reference: AssetProductRef },
    #[error("asset dependency '{reference}' exceeds the decode depth limit of {limit}")]
    DependencyDecodeDepth {
        reference: AssetProductRef,
        limit: usize,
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

/// Reads all bytes for one load from the same source and records dependency edges.
pub struct AssetLoadContext<'a> {
    reference: AssetProductRef,
    mode: RuntimeAssetMode,
    source: &'a RuntimeAssetSource,
    dependencies: Vec<AssetDependencyEdge>,
    active_decodes: Vec<AssetProductRef>,
    not_resident: Option<AssetProductRef>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    staged_imports: Option<&'a mut BTreeMap<AssetId, Arc<ProjectImport>>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_imports: BTreeMap<AssetId, Arc<ProjectImport>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    raw_products: BTreeMap<AssetProductRef, blake3::Hash>,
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

    /// Reports whether a tracked project import can retain its published value after decoding.
    /// The watcher also requires the same product dependencies and a current, loaded slot.
    /// By default, each decoded reload publishes a new version.
    fn equivalent_on_reload(&self, _previous: &Self::Asset, _candidate: &Self::Asset) -> bool {
        false
    }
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
    dependency_edges: Vec<AssetDependencyEdge>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    project_inputs: ProjectImportObservations,
}

impl<T: Asset> PreparedAsset<T> {
    /// Wraps an already prepared value without any external byte dependencies.
    pub fn from_value(value: T) -> Self {
        Self {
            value,
            dependencies: Vec::new(),
            dependency_edges: Vec::new(),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            project_inputs: ProjectImportObservations::default(),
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

    #[must_use]
    pub fn dependency_edges(&self) -> &[AssetDependencyEdge] {
        &self.dependency_edges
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
        world
            .resource_mut::<AssetStates>()
            .set_dependencies(handle.id(), self.dependencies);
        if let Some(mut server) = world.get_resource_mut::<AssetServer>()
            && let Some(owner) = server.product(handle.id())
        {
            server.set_dependencies(owner, self.dependency_edges);
        }
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        record_project_import_observations(world, handle.id(), self.project_inputs);
        previous
    }

    fn into_publication(self, handle: AssetHandleId) -> DecodedAsset {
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
pub(crate) struct PublishedProjectImports {
    entries: BTreeMap<AssetHandleId, (crate::AssetSlotRevision, Arc<ProjectImportObservations>)>,
    removal_epoch: u64,
    next_prune: Option<std::time::Instant>,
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

type DecodedAsset =
    Box<dyn FnOnce(&mut World, AssetVersion) -> Option<Box<dyn Asset>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Request {
    reference: AssetProductRef,
    handle: AssetHandleId,
    asset_type: TypeId,
    requested_at: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeLoading {
    source: Option<RuntimeAssetSource>,
    source_generation: u64,
    registry: AssetLoaderRegistry,
    requests: BTreeMap<AssetHandleId, Request>,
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
    source.backend().attach_lease_registry(server.leases());
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    let clear_project_imports = {
        let previous_root = server
            .runtime
            .source
            .as_ref()
            .and_then(RuntimeAssetSource::project_import_watch_root);
        let new_root = source.project_import_watch_root();
        new_root.is_none() || new_root != previous_root
    };
    server.runtime.source = Some(source.clone());
    server.runtime.source_generation = server.runtime.source_generation.wrapping_add(1);
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    {
        if clear_project_imports
            && let Some(mut imports) = world.get_resource_mut::<PublishedProjectImports>()
        {
            imports.entries.clear();
        }
        crate::watch::project_import_mount_changed(world, &source);
    }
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

/// Publishes a dependency immediately using the unique loader for its source kind.
pub fn load_dependency_sync(
    world: &mut World,
    id: AssetId,
) -> Result<AssetHandleId, AssetLoadError> {
    load_product_dependency_sync(world, AssetProductRef::primary(id))
}

pub fn load_product_dependency_sync(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<AssetHandleId, AssetLoadError> {
    load_sync(world, false, |server| {
        server.load_product_dependency(reference)
    })
}

/// Evicts an unleased product from typed storage. The lease check and removal share one
/// reservation boundary, so concurrent lease acquisition cannot slip between them.
pub fn evict_runtime_asset<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Result<Option<T>, AssetLoadError> {
    publication_states(world)?;
    let server = world
        .get_resource::<AssetServer>()
        .ok_or(AssetLoadError::MissingPlugin)?;
    let Some(handle) = server.get_product_handle::<T>(reference) else {
        return Ok(None);
    };
    let leases = server.leases().clone();
    leases
        .if_unleased(reference, || {
            let removed = world
                .try_resource_scope(|world, mut assets: nara_ecs::Mut<Assets<T>>| {
                    if !assets.contains_id(handle.id()) {
                        return Ok(None);
                    }
                    world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                        assets.remove_with_state(
                            handle,
                            &mut states,
                            &mut world.resource_mut::<AssetEvents>(),
                        )
                    })
                })
                .transpose()?
                .flatten();
            if removed.is_some() {
                world
                    .resource_mut::<AssetServer>()
                    .dependency_graph_mut()
                    .remove_owner(reference);
            }
            Ok(removed)
        })
        .transpose()
        .map(Option::flatten)
}

/// Checks that a runtime load still has a usable state and a value in its typed asset storage.
/// For source bytes, use [`RuntimeAssetSource::is_resident`].
#[must_use]
pub fn is_runtime_asset_resident(world: &World, id: AssetHandleId) -> bool {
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

fn runtime_storage_contains(world: &World, id: AssetHandleId) -> bool {
    let Some(server) = world.get_resource::<AssetServer>() else {
        return false;
    };
    server
        .claimed_type(id)
        .and_then(|asset_type| server.runtime.registry.loaders.get(&asset_type))
        .is_some_and(|loader| loader.0.is_resident(world, id))
}

/// Asset publication in `CoreStage::TaskUpdate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum AssetLoadSet {
    Publish,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
    app.init_resource::<pending::PendingLoads>()?;
    app.add_systems(
        CoreStage::TaskUpdate,
        update_loads.in_set(AssetLoadSet::Publish),
    )?;
    Ok(())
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

fn finish(
    world: &mut World,
    handle: AssetHandleId,
    result: Result<DecodedAsset, AssetLoadError>,
) -> Result<(), AssetLoadError> {
    let result = result.and_then(|publish| {
        let version = publication_states(world)?.next_version(handle)?;
        publish(world, version);
        Ok(())
    });
    if let Err(AssetLoadError::NotResident { reference }) = &result
        && publication_states(world).is_ok()
    {
        world
            .resource_mut::<AssetStates>()
            .defer_loading(handle, *reference);
    } else if let Err(error) = &result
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
